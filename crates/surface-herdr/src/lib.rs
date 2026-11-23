//! 唯讀 Herdr 探測；探測成功不代表 provider 具備生命週期能力。

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use agent_proc_core::protocol::HerdrTarget;
use agent_proc_core::surface::SurfaceAvailability;
use serde_json::{Value, json};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

mod label;
mod launch;
mod quoting;
mod readonly;
mod reconnect;
mod selection;
mod stop;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

pub use label::workspace_label;
pub use launch::{
    ForegroundProcess, HERDR_IDENTITY_CONFIRM_TIMEOUT, HERDR_LAUNCH_TIMEOUT, LaunchError,
    LaunchLocation, LaunchOutcome, LaunchProgress, LaunchRequest, LaunchVerifier, PendingResource,
};
pub use quoting::{QuoteError, encode_pwsh_argv};
pub use readonly::{
    DiscoveryCandidate, DiscoveryRequest, HERDR_READ_TIMEOUT, MAX_PANE_READ_LINES, PaneReadRequest,
    PaneReadSnapshot, ReadonlyError,
};
pub use reconnect::{HERDR_RECONCILE_TIMEOUT, ReconcileOutcome, ReconcileRequest};
pub use selection::{
    CwdResolver, OsCwdResolver, PaneInfo, WorkspaceDecision, WorkspaceInfo, WorkspaceIssue,
    WorkspaceSnapshot, select_workspace,
};
pub use stop::{
    HERDR_INTERRUPT_KEY, HERDR_STOP_GRACE, HERDR_STOP_TIMEOUT, StopCheck, StopFault, StopLiveness,
    StopObserver, StopOperation, StopSurfaceRequest,
};

pub const HERDR_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
pub const MAX_HERDR_LINE_BYTES: usize = 1024 * 1024;
pub const MAX_DISCOVERY_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeError {
    Busy,
    Timeout,
    CliNotFound,
    NotFound,
    PermissionDenied,
    Discovery,
    Incompatible,
    InvalidResponse,
    ResponseTooLarge,
    Io,
}

impl ProbeError {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Busy => "probe_busy: 前次探測仍在清理",
            Self::Timeout => "probe_timeout: Herdr 探測超過期限",
            Self::CliNotFound => "cli_not_found: 找不到 Herdr CLI，無法解析 session",
            Self::NotFound => "endpoint_not_found: 找不到指定的 Herdr session 或端點",
            Self::PermissionDenied => "permission_denied: 無法存取 Herdr 端點",
            Self::Discovery => "discovery_failed: 無法解析 Herdr session 清單",
            Self::Incompatible => "incompatible: Herdr 方法或回應封套不相容",
            Self::InvalidResponse => "invalid_response: Herdr 回應格式錯誤",
            Self::ResponseTooLarge => "response_too_large: Herdr 回應超過上限",
            Self::Io => "transport_error: Herdr 本機連線失敗",
        }
    }
}

pub fn classify_io(error: &std::io::Error) -> ProbeError {
    match error.kind() {
        std::io::ErrorKind::NotFound => ProbeError::NotFound,
        std::io::ErrorKind::PermissionDenied => ProbeError::PermissionDenied,
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => ProbeError::Timeout,
        _ => ProbeError::Io,
    }
}

fn classify_cli_spawn(error: &std::io::Error) -> ProbeError {
    if error.kind() == std::io::ErrorKind::NotFound {
        ProbeError::CliNotFound
    } else {
        classify_io(error)
    }
}

pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;

    fn wait(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

pub trait EndpointResolver: Send + Sync {
    fn resolve(
        &self,
        target: &HerdrTarget,
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<String, ProbeError>;
}

mod endpoint_cache;
pub use endpoint_cache::EndpointCache;
use endpoint_cache::{CachingResolver, InvalidatingTransport};

/// 只補充已辨識 shell 的直接 OS 子程序候選；是否為原服務仍由 daemon 核身分。
pub trait ShellChildSource: Send + Sync {
    fn direct_children(&self, shell_pid: u32) -> Result<Vec<ForegroundProcess>, ProbeError>;
}

struct NoShellChildren;
impl ShellChildSource for NoShellChildren {
    fn direct_children(&self, _: u32) -> Result<Vec<ForegroundProcess>, ProbeError> {
        Ok(Vec::new())
    }
}

pub trait Transport: Send + Sync {
    /// 傳回包含換行符號的單一回應；實作須遵守期限與單行上限。
    fn exchange(
        &self,
        endpoint: &str,
        request: &[u8],
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<Vec<u8>, ProbeError>;
}

pub trait AdapterReadiness: Send + Sync {
    fn ready(&self) -> bool;
}

/// 6.3 的正式 adapter 尚不具備 spawn／查詢／安全停止能力。
pub struct PendingAdapter;
impl AdapterReadiness for PendingAdapter {
    fn ready(&self) -> bool {
        false
    }
}

pub struct CliResolver;

impl EndpointResolver for CliResolver {
    fn resolve(
        &self,
        target: &HerdrTarget,
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<String, ProbeError> {
        if let HerdrTarget::Endpoint(endpoint) = target {
            return if endpoint.is_empty() {
                Err(ProbeError::NotFound)
            } else {
                Ok(endpoint.clone())
            };
        }
        parse_session_list(&session_list(deadline, clock)?, target)
    }
}

impl CliResolver {
    /// 僅供隔離驗收：必須是唯一、執行中且非 default 的命名 session。
    pub fn isolated_session_endpoint(
        &self,
        name: &str,
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<String, ProbeError> {
        parse_isolated_session_list(&session_list(deadline, clock)?, name)
    }
}

fn session_list(deadline: Instant, clock: &dyn Clock) -> Result<Vec<u8>, ProbeError> {
    if clock.now() >= deadline {
        return Err(ProbeError::Timeout);
    }
    let mut command = Command::new("herdr");
    command
        .args(["session", "list", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let mut child = command
        .spawn()
        .map_err(|error| classify_cli_spawn(&error))?;
    let mut stdout = child.stdout.take().ok_or(ProbeError::Discovery)?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .by_ref()
            .take((MAX_DISCOVERY_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let status = loop {
        if clock.now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            // 保留 reader 至 pipe 關閉，避免逾時後累積讀取執行緒。
            let _ = reader.join();
            return Err(ProbeError::Timeout);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(
                Duration::from_millis(2).min(deadline.saturating_duration_since(clock.now())),
            ),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(ProbeError::Discovery);
            }
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| ProbeError::Discovery)?
        .map_err(|_| ProbeError::Discovery)?;
    if clock.now() >= deadline {
        return Err(ProbeError::Timeout);
    }
    if !status.success() || bytes.len() > MAX_DISCOVERY_BYTES {
        return Err(ProbeError::Discovery);
    }
    Ok(bytes)
}

fn parse_session_list(bytes: &[u8], target: &HerdrTarget) -> Result<String, ProbeError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ProbeError::Discovery)?;
    let sessions = value["sessions"].as_array().ok_or(ProbeError::Discovery)?;
    sessions
        .iter()
        .find(|entry| match target {
            HerdrTarget::Session(name) => entry["name"].as_str() == Some(name.as_str()),
            HerdrTarget::Default => entry["default"].as_bool() == Some(true),
            HerdrTarget::Endpoint(_) => false,
        })
        .and_then(|entry| entry["socket_path"].as_str())
        .filter(|endpoint| !endpoint.is_empty())
        .map(str::to_owned)
        .ok_or(ProbeError::NotFound)
}

fn parse_isolated_session_list(bytes: &[u8], name: &str) -> Result<String, ProbeError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ProbeError::Discovery)?;
    let sessions = value["sessions"].as_array().ok_or(ProbeError::Discovery)?;
    let mut matches = sessions
        .iter()
        .filter(|entry| entry["name"].as_str() == Some(name));
    let only = matches.next().ok_or(ProbeError::NotFound)?;
    if matches.next().is_some()
        || only["default"].as_bool() != Some(false)
        || only["running"].as_bool() != Some(true)
    {
        return Err(ProbeError::Incompatible);
    }
    only["socket_path"]
        .as_str()
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .ok_or(ProbeError::NotFound)
}

pub struct NativeTransport;
impl Transport for NativeTransport {
    fn exchange(
        &self,
        endpoint: &str,
        request: &[u8],
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<Vec<u8>, ProbeError> {
        #[cfg(windows)]
        return windows::exchange(endpoint, request, deadline, clock);
        #[cfg(unix)]
        return unix::exchange(endpoint, request, deadline, clock);
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (endpoint, request, deadline, clock);
            Err(ProbeError::Io)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeSuccess {
    pub version: String,
    pub protocol: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub result: Result<ProbeSuccess, ProbeError>,
    pub availability: SurfaceAvailability,
}

pub struct HerdrProbe {
    resolver: Arc<dyn EndpointResolver>,
    transport: Arc<dyn Transport>,
    clock: Arc<dyn Clock>,
    readiness: Arc<dyn AdapterReadiness>,
    cwd_resolver: Arc<dyn CwdResolver>,
    children: Arc<dyn ShellChildSource>,
    pending: Mutex<Option<Arc<AtomicBool>>>,
}

impl HerdrProbe {
    pub fn new(
        resolver: Arc<dyn EndpointResolver>,
        transport: Arc<dyn Transport>,
        clock: Arc<dyn Clock>,
        readiness: Arc<dyn AdapterReadiness>,
    ) -> Self {
        Self {
            resolver,
            transport,
            clock,
            readiness,
            cwd_resolver: Arc::new(OsCwdResolver),
            children: Arc::new(NoShellChildren),
            pending: Mutex::new(None),
        }
    }

    pub fn native() -> Self {
        let cache = Arc::new(EndpointCache::default());
        let resolver = Arc::new(CliResolver);
        Self::new(
            resolver.clone(),
            Arc::new(NativeTransport),
            Arc::new(SystemClock),
            Arc::new(PendingAdapter),
        )
        .with_cached_endpoint_resolver(
            Arc::new(CachingResolver {
                cache: Arc::clone(&cache),
                inner: resolver,
            }),
            cache,
        )
    }

    /// 替換端點解析來源；傳輸失敗會清除同一份快取。
    pub fn with_cached_endpoint_resolver(
        mut self,
        resolver: Arc<dyn EndpointResolver>,
        cache: Arc<EndpointCache>,
    ) -> Self {
        self.resolver = resolver;
        self.transport = Arc::new(InvalidatingTransport {
            cache,
            inner: self.transport,
        });
        self
    }

    /// 在現有傳輸外加上呼叫端提供的包裝層。
    pub fn with_transport_wrapper(
        mut self,
        wrap: impl FnOnce(Arc<dyn Transport>) -> Arc<dyn Transport>,
    ) -> Self {
        self.transport = wrap(self.transport);
        self
    }

    /// 可注入 canonical cwd 解析器，測試不依賴使用者檔案系統。
    pub fn with_cwd_resolver(mut self, resolver: Arc<dyn CwdResolver>) -> Self {
        self.cwd_resolver = resolver;
        self
    }

    pub fn with_shell_children(mut self, source: Arc<dyn ShellChildSource>) -> Self {
        self.children = source;
        self
    }

    /// 此結果可供 HostSurfaceProvider::availability 使用，不授予 spawn 能力。
    pub fn probe(&self, target: &HerdrTarget) -> ProbeReport {
        // adapter 未就緒仍可獨立進行診斷；絕不將成功的 ping 當作 provider 可用。
        let result = self.run(target.clone());
        let availability = if !self.readiness.ready() {
            SurfaceAvailability {
                available: false,
                reason: Some("provider_not_ready: Herdr adapter 尚未具備服務生命週期能力".into()),
            }
        } else {
            SurfaceAvailability {
                available: result.is_ok(),
                reason: result.as_ref().err().map(|error| error.reason().into()),
            }
        };
        ProbeReport {
            result,
            availability,
        }
    }

    pub fn availability(&self, target: &HerdrTarget) -> SurfaceAvailability {
        self.probe(target).availability
    }

    fn run(&self, target: HerdrTarget) -> Result<ProbeSuccess, ProbeError> {
        let mut pending = self.pending.lock().map_err(|_| ProbeError::Busy)?;
        if let Some(done) = pending.as_ref()
            && !done.load(Ordering::Acquire)
        {
            return Err(ProbeError::Busy);
        }
        let deadline = self.clock.now() + HERDR_PROBE_TIMEOUT;
        let (sender, receiver) = mpsc::channel();
        let resolver = Arc::clone(&self.resolver);
        let transport = Arc::clone(&self.transport);
        let clock = Arc::clone(&self.clock);
        let done = Arc::new(AtomicBool::new(false));
        let worker_done = Arc::clone(&done);
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                probe_inner(
                    &target,
                    resolver.as_ref(),
                    transport.as_ref(),
                    clock.as_ref(),
                    deadline,
                )
            }))
            .unwrap_or(Err(ProbeError::Io));
            worker_done.store(true, Ordering::Release);
            // 完成旗標必須先於結果可見，避免下一次探測誤判為仍在清理。
            let _ = sender.send(result);
        });
        *pending = Some(done);
        drop(pending);
        // 只占用一筆操作；呼叫者到期可返回，worker 完成清理後才接納下一筆。
        let remaining = deadline.saturating_duration_since(self.clock.now());
        let result = receiver.recv_timeout(remaining);
        match result {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(ProbeError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ProbeError::Io),
        }
    }
}

fn probe_inner(
    target: &HerdrTarget,
    resolver: &dyn EndpointResolver,
    transport: &dyn Transport,
    clock: &dyn Clock,
    deadline: Instant,
) -> Result<ProbeSuccess, ProbeError> {
    let endpoint = resolver.resolve(target, deadline, clock)?;
    probe_at_endpoint(&endpoint, transport, clock, deadline)
}

fn probe_at_endpoint(
    endpoint: &str,
    transport: &dyn Transport,
    clock: &dyn Clock,
    deadline: Instant,
) -> Result<ProbeSuccess, ProbeError> {
    let ping = request(transport, endpoint, "probe:ping", "ping", deadline, clock)?;
    if ping["type"].as_str() != Some("pong") {
        return Err(ProbeError::Incompatible);
    }
    let snapshot = request(
        transport,
        endpoint,
        "probe:snapshot",
        "session.snapshot",
        deadline,
        clock,
    )?;
    if snapshot["type"].as_str() != Some("session_snapshot") {
        return Err(ProbeError::Incompatible);
    }
    let version = snapshot["snapshot"]["version"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or(ProbeError::Incompatible)?;
    let protocol = snapshot["snapshot"]["protocol"]
        .as_u64()
        .ok_or(ProbeError::Incompatible)?;
    Ok(ProbeSuccess {
        version: version.to_owned(),
        protocol,
    })
}

fn request(
    transport: &dyn Transport,
    endpoint: &str,
    id: &str,
    method: &str,
    deadline: Instant,
    clock: &dyn Clock,
) -> Result<Value, ProbeError> {
    request_params(transport, endpoint, id, method, json!({}), deadline, clock)
}

fn request_params(
    transport: &dyn Transport,
    endpoint: &str,
    id: &str,
    method: &str,
    params: Value,
    deadline: Instant,
    clock: &dyn Clock,
) -> Result<Value, ProbeError> {
    let value = request_envelope(transport, endpoint, id, method, params, deadline, clock)?;
    if !value["error"].is_null() {
        return Err(ProbeError::Incompatible);
    }
    value
        .get("result")
        .filter(|result| result.is_object())
        .cloned()
        .ok_or(ProbeError::Incompatible)
}

fn request_envelope(
    transport: &dyn Transport,
    endpoint: &str,
    id: &str,
    method: &str,
    params: Value,
    deadline: Instant,
    clock: &dyn Clock,
) -> Result<Value, ProbeError> {
    if clock.now() >= deadline {
        return Err(ProbeError::Timeout);
    }
    let mut bytes = serde_json::to_vec(&json!({"id": id, "method": method, "params": params}))
        .map_err(|_| ProbeError::InvalidResponse)?;
    bytes.push(b'\n');
    let response = transport.exchange(endpoint, &bytes, deadline, clock)?;
    if clock.now() >= deadline {
        return Err(ProbeError::Timeout);
    }
    if response.len() > MAX_HERDR_LINE_BYTES {
        return Err(ProbeError::ResponseTooLarge);
    }
    if response.last() != Some(&b'\n') || response[..response.len() - 1].contains(&b'\n') {
        return Err(ProbeError::InvalidResponse);
    }
    let text = std::str::from_utf8(&response).map_err(|_| ProbeError::InvalidResponse)?;
    let value: Value = serde_json::from_str(text).map_err(|_| ProbeError::InvalidResponse)?;
    if value["id"].as_str() != Some(id) {
        return Err(ProbeError::InvalidResponse);
    }
    Ok(value)
}

#[cfg(test)]
mod tests;
