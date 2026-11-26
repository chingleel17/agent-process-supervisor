//! 只在明確命名的隔離 session 啟用 Herdr 驗收路徑。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use agent_proc_core::discovery::{CandidateEnumerator, CandidateSource, ProcessCandidate};
use agent_proc_core::evidence::Evidence;
use agent_proc_core::protocol::HerdrTarget;
use agent_proc_core::surface::{
    HostSurfaceProvider, OutputLimits, OutputSnapshot, SurfaceAvailability, SurfaceReference,
    SurfaceSpawn,
};
use agent_proc_core::traits::{ProcessObserver, SpawnRequest};
use agent_proc_core::types::{
    BoundaryReference, ExecutionDomain, ProcessIdentity, ProcessStatus, ServiceKey,
};
use agent_proc_core::{CoreError, ErrorCode};
use agent_proc_surface_herdr::{
    CliResolver, Clock, DiscoveryRequest, EndpointCache, EndpointResolver, ForegroundProcess,
    HerdrProbe, LaunchError, LaunchLocation, LaunchOutcome, LaunchProgress, LaunchRequest,
    PaneReadRequest, ProbeError, ReadonlyError, ReconcileOutcome, ReconcileRequest,
    ShellChildSource, StopFault, StopObserver, StopOperation, StopSurfaceRequest, Transport,
};

use crate::placement::{HerdrLaunchContext, HerdrPlacementProvider, UnavailableHerdr};

const ACCEPTANCE_SHELL: &str = "pwsh 7.6.9";
const UNREACHABLE_FLAG: &str = "acceptance-faults/herdr-unreachable";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptanceConfig {
    session: String,
    state_root: PathBuf,
}

impl AcceptanceConfig {
    /// 未達閘門條件一律回固定原因，不記錄使用者的環境變數值。
    pub fn validate(
        session: Option<&str>,
        state: Option<&str>,
        ci: bool,
        state_root: &Path,
    ) -> Result<Self, &'static str> {
        if ci {
            return Err("CI 環境不啟用 Herdr 驗收 provider");
        }
        let name = session.ok_or("缺少驗收 session 名稱")?;
        if !name.starts_with("aps-accept-")
            || name.len() <= "aps-accept-".len()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err("驗收 session 名稱格式無效");
        }
        let state = state
            .filter(|state| !state.is_empty())
            .ok_or("缺少明確的驗收 state 目錄")?;
        if !Path::new(state).is_absolute() || Path::new(state) != state_root {
            return Err("驗收 state 目錄不符合本次 daemon 路徑");
        }
        Ok(Self {
            session: name.to_owned(),
            state_root: state_root.to_path_buf(),
        })
    }

    pub fn from_env(state_root: &Path) -> Result<Self, &'static str> {
        let session = std::env::var("AGENT_PROC_HERDR_ACCEPTANCE_SESSION").ok();
        let state = std::env::var("AGENT_PROC_STATE_DIR").ok();
        Self::validate(
            session.as_deref(),
            state.as_deref(),
            std::env::var_os("CI").is_some(),
            state_root,
        )
    }
}

/// 回傳唯一、執行中、非 default session 的 socket_path；正式實作只讀 session metadata。
pub trait AcceptanceSessionLookup: Send + Sync {
    fn endpoint(
        &self,
        session: &str,
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<String, ProbeError>;
}

pub struct NativeSessionLookup;
impl AcceptanceSessionLookup for NativeSessionLookup {
    fn endpoint(
        &self,
        session: &str,
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<String, ProbeError> {
        CliResolver.isolated_session_endpoint(session, deadline, clock)
    }
}

/// Toolhelp parent PID 僅供候選來源；親子與建立時間、argv/cwd 均以 OS 即時複核。
pub struct ObservedShellChildren {
    observer: Arc<dyn ProcessObserver + Send + Sync>,
    enumerator: Arc<dyn CandidateEnumerator + Send + Sync>,
}

impl ObservedShellChildren {
    pub fn new(
        observer: Arc<dyn ProcessObserver + Send + Sync>,
        enumerator: Arc<dyn CandidateEnumerator + Send + Sync>,
    ) -> Self {
        Self {
            observer,
            enumerator,
        }
    }
}

impl ShellChildSource for ObservedShellChildren {
    fn direct_children(&self, shell_pid: u32) -> Result<Vec<ForegroundProcess>, ProbeError> {
        let domain = ExecutionDomain("local".into());
        let parent = self
            .observer
            .inspect(&domain, shell_pid)
            .map_err(|_| ProbeError::Io)?
            .ok_or(ProbeError::Io)?;
        let children = self
            .enumerator
            .direct_children(&parent)
            .map_err(|_| ProbeError::Io)?;
        let mut result = Vec::new();
        for child in children {
            if child.domain != domain || child.start_time < parent.start_time {
                return Err(ProbeError::Io);
            }
            let evidence = self.observer.observe(&domain, child.pid);
            let (
                Evidence::Present(pid),
                Evidence::Present(start),
                Evidence::Present(argv),
                Evidence::Present(cwd),
            ) = (
                evidence.pid,
                evidence.start_time,
                evidence.argv,
                evidence.cwd,
            )
            else {
                return Err(ProbeError::Io);
            };
            if pid != child.pid
                || start != child.start_time
                || self
                    .observer
                    .inspect(&domain, pid)
                    .map_err(|_| ProbeError::Io)?
                    != Some(child)
            {
                return Err(ProbeError::Io);
            }
            let Some(name) = argv.first() else {
                return Err(ProbeError::Io);
            };
            result.push(ForegroundProcess {
                pid,
                name: std::path::Path::new(name)
                    .file_name()
                    .map_or_else(|| name.clone(), |file| file.to_string_lossy().into_owned()),
                argv0: Some(name.clone()),
                argv: Some(argv),
                cwd: Some(cwd),
                cmdline: None,
            });
        }
        if self
            .observer
            .inspect(&domain, shell_pid)
            .map_err(|_| ProbeError::Io)?
            != Some(parent)
        {
            return Err(ProbeError::Io);
        }
        Ok(result)
    }
}

/// shell 證據只供測試 session；來源可由測試注入，不得用來開放正式 provider。
pub trait AcceptanceShellEvidence: Send + Sync {
    fn observed_shell(&self) -> Option<String>;
}

pub struct EnvironmentShellEvidence(Option<String>);
impl EnvironmentShellEvidence {
    pub fn from_env() -> Self {
        Self(std::env::var("AGENT_PROC_HERDR_ACCEPTANCE_SHELL").ok())
    }
}
impl AcceptanceShellEvidence for EnvironmentShellEvidence {
    fn observed_shell(&self) -> Option<String> {
        self.0.clone()
    }
}

pub struct AcceptanceHerdr {
    resolver: Arc<IsolatedResolver>,
    shell: Arc<dyn AcceptanceShellEvidence>,
    probe: HerdrProbe,
}

struct IsolatedResolver {
    config: AcceptanceConfig,
    lookup: Arc<dyn AcceptanceSessionLookup>,
    cache: Arc<EndpointCache>,
    resolved_endpoint: Arc<Mutex<Option<String>>>,
}

struct FaultInjectingTransport {
    inner: Arc<dyn Transport>,
    resolved_endpoint: Arc<Mutex<Option<String>>>,
    flag: PathBuf,
}

impl Transport for FaultInjectingTransport {
    fn exchange(
        &self,
        endpoint: &str,
        request: &[u8],
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<Vec<u8>, ProbeError> {
        let is_test_endpoint = self
            .resolved_endpoint
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_deref()
            == Some(endpoint);
        if is_test_endpoint && self.flag.is_file() {
            return Err(ProbeError::Io);
        }
        self.inner.exchange(endpoint, request, deadline, clock)
    }
}

impl IsolatedResolver {
    fn allows(&self, target: &HerdrTarget) -> bool {
        matches!(target, HerdrTarget::Session(name) if name == &self.config.session)
            || matches!(target, HerdrTarget::Endpoint(endpoint) if !endpoint.is_empty())
    }
}

impl AcceptanceHerdr {
    pub fn new(
        config: AcceptanceConfig,
        lookup: Arc<dyn AcceptanceSessionLookup>,
        shell: Arc<dyn AcceptanceShellEvidence>,
        probe: HerdrProbe,
    ) -> Self {
        let cache = Arc::new(EndpointCache::default());
        let resolved_endpoint = Arc::new(Mutex::new(None));
        let flag = config.state_root.join(UNREACHABLE_FLAG);
        let resolver = Arc::new(IsolatedResolver {
            config,
            lookup,
            cache: Arc::clone(&cache),
            resolved_endpoint: Arc::clone(&resolved_endpoint),
        });
        Self {
            shell,
            probe: probe
                .with_transport_wrapper(|inner| {
                    Arc::new(FaultInjectingTransport {
                        inner,
                        resolved_endpoint,
                        flag,
                    })
                })
                .with_cached_endpoint_resolver(resolver.clone(), cache),
            resolver,
        }
    }
}

impl EndpointResolver for IsolatedResolver {
    fn resolve(
        &self,
        target: &HerdrTarget,
        deadline: Instant,
        clock: &dyn Clock,
    ) -> Result<String, ProbeError> {
        if !self.allows(target) {
            return Err(ProbeError::NotFound);
        }
        let session = HerdrTarget::Session(self.config.session.clone());
        let lookup = || self.lookup.endpoint(&self.config.session, deadline, clock);
        let (mut endpoint, cached) = self.cache.resolve(&session, lookup)?;
        if let HerdrTarget::Endpoint(requested) = target
            && requested != &endpoint
        {
            if cached {
                self.cache.invalidate_endpoint(&endpoint);
                (endpoint, _) = self.cache.resolve(&session, lookup)?;
            }
            if requested != &endpoint {
                return Err(ProbeError::NotFound);
            }
        }
        // 端點追蹤獨立於快取；快取失效後，同一次操作的後續傳輸仍會受注入影響。
        *self.resolved_endpoint.lock().map_err(|_| ProbeError::Io)? = Some(endpoint.clone());
        Ok(endpoint)
    }
}

/// 無效閘門連 probe 都不執行；預設建置仍沿用原本的正式 PendingAdapter。
pub fn gated_provider(
    config: Result<AcceptanceConfig, &'static str>,
    lookup: Arc<dyn AcceptanceSessionLookup>,
    shell: Arc<dyn AcceptanceShellEvidence>,
    probe: HerdrProbe,
) -> Arc<dyn HerdrPlacementProvider> {
    match config {
        Ok(config) => Arc::new(AcceptanceHerdr::new(config, lookup, shell, probe)),
        Err(_) => Arc::new(UnavailableHerdr),
    }
}

fn unavailable() -> CoreError {
    CoreError {
        code: ErrorCode::SurfaceUnavailable,
        message: "Herdr 驗收 target 或 session 不可用".into(),
    }
}

impl HerdrPlacementProvider for AcceptanceHerdr {
    fn availability_for(&self, target: &HerdrTarget) -> Result<bool, ProbeError> {
        self.probe.probe(target).result.map(|_| true)
    }

    fn launch(&self, context: &HerdrLaunchContext, progress: Arc<LaunchProgress>) -> LaunchOutcome {
        if self.shell.observed_shell().as_deref() != Some(ACCEPTANCE_SHELL) {
            return LaunchOutcome::SafeFallback(LaunchError::ShellUnverified);
        }
        let request = LaunchRequest {
            target: context.target.clone(),
            project_id: context.project.0.clone(),
            cwd: context.cwd.clone(),
            create_workspace: context.create_workspace,
            shell: ACCEPTANCE_SHELL.into(),
            argv: context.argv.clone(),
            windows: cfg!(windows),
        };
        match &context.confirmation {
            Some((deadline, verify)) => {
                self.probe
                    .launch_confirmed(request, progress, *deadline, verify.clone())
            }
            None => self.probe.launch_with_progress(request, progress),
        }
    }

    fn read_pane(
        &self,
        reference: &SurfaceReference,
        max_lines: u32,
    ) -> Result<OutputSnapshot, CoreError> {
        let target = reference.herdr_target.clone().ok_or_else(unavailable)?;
        let location = LaunchLocation {
            workspace_id: reference.workspace_id.clone().ok_or_else(unavailable)?,
            tab_id: reference.tab_id.clone().ok_or_else(unavailable)?,
            pane_id: reference.pane_id.clone().ok_or_else(unavailable)?,
            terminal_id: reference.terminal_id.clone().ok_or_else(unavailable)?,
            created_workspace: reference.created_workspace,
            created_pane: reference.created_pane,
        };
        let result = self
            .probe
            .read_pane(PaneReadRequest {
                target,
                location,
                max_lines,
            })
            .map_err(|_| unavailable())?;
        Ok(OutputSnapshot {
            text: result.text,
            truncated: result.truncated,
        })
    }

    fn discover_project(
        &self,
        target: &HerdrTarget,
        key: &ServiceKey,
        cwd: &str,
    ) -> Result<Vec<ProcessCandidate>, CoreError> {
        let candidates = self
            .probe
            .discover_panes(DiscoveryRequest {
                target: target.clone(),
                project_id: key.project.0.clone(),
                cwd: cwd.to_owned(),
                windows: cfg!(windows) && key.domain.0 == "local",
            })
            .map_err(|_| unavailable())?;
        Ok(candidates
            .into_iter()
            .map(|candidate| ProcessCandidate {
                domain: key.domain.clone(),
                pid: candidate.pid,
                source: CandidateSource::Herdr,
                name: Some(candidate.name),
                port: None,
            })
            .collect())
    }

    fn reconcile(&self, request: ReconcileRequest) -> ReconcileOutcome {
        if request.surface.herdr_target.as_ref() != Some(&request.target) {
            return ReconcileOutcome::Unreachable(ReadonlyError::InvalidReconcileTarget);
        }
        self.probe.reconcile(request)
    }

    fn stop_service(
        &self,
        request: StopSurfaceRequest,
        observer: Arc<StopObserver>,
        dry_run: bool,
    ) -> StopOperation {
        let rejected = || StopOperation {
            attempts: 0,
            fault: Some(StopFault::PolicyDenied),
            transport_uncertain: false,
            pane_id: request.surface.pane_id.clone(),
        };
        if request.surface.herdr_target.as_ref() != Some(&request.target)
            || !self.resolver.allows(&request.target)
        {
            return rejected();
        }
        if dry_run {
            self.probe.preview_stop(request, observer)
        } else {
            self.probe.stop_service(request, observer)
        }
    }
}

impl HostSurfaceProvider for AcceptanceHerdr {
    fn availability(&self) -> Result<SurfaceAvailability, CoreError> {
        Ok(SurfaceAvailability {
            available: false,
            reason: Some("驗收 provider 僅接受明確 target".into()),
        })
    }
    fn spawn(&self, _: &SpawnRequest) -> Result<SurfaceSpawn, CoreError> {
        Err(unavailable())
    }
    fn read_output(&self, _: &SpawnRequest, _: OutputLimits) -> Result<OutputSnapshot, CoreError> {
        Err(unavailable())
    }
    fn liveness(
        &self,
        _: &BoundaryReference,
        _: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        Err(unavailable())
    }
    fn terminate(&self, _: &BoundaryReference, _: &ProcessIdentity) -> Result<(), CoreError> {
        Err(unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use agent_proc_core::evidence::{MissingReason, ProcessEvidence};
    use agent_proc_core::protocol::EnsureRequest;
    use agent_proc_core::surface::SurfaceKind;
    use agent_proc_core::types::{BoundaryQuality, ExecutionDomain, ProjectId};
    use agent_proc_surface_herdr::{
        Clock, CwdResolver, EndpointResolver, PendingAdapter, StopCheck, StopLiveness, SystemClock,
        Transport, workspace_label,
    };
    use serde_json::{Value, json};

    const SESSION: &str = "aps-accept-fixture";
    const ENDPOINT: &str = "isolated-endpoint";

    struct Lookup(Arc<AtomicUsize>);
    impl AcceptanceSessionLookup for Lookup {
        fn endpoint(&self, name: &str, _: Instant, _: &dyn Clock) -> Result<String, ProbeError> {
            assert_eq!(name, SESSION);
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ENDPOINT.into())
        }
    }

    struct Shell(Option<String>);
    impl AcceptanceShellEvidence for Shell {
        fn observed_shell(&self) -> Option<String> {
            self.0.clone()
        }
    }

    struct Resolver(Arc<AtomicUsize>);
    impl EndpointResolver for Resolver {
        fn resolve(
            &self,
            target: &HerdrTarget,
            _: Instant,
            _: &dyn Clock,
        ) -> Result<String, ProbeError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            match target {
                HerdrTarget::Endpoint(value) if value == ENDPOINT => Ok(value.clone()),
                _ => panic!("不得解析其他 session 或 default"),
            }
        }
    }

    struct Paths;
    impl CwdResolver for Paths {
        fn canonicalize(&self, path: &str) -> Option<String> {
            Some(path.into())
        }
    }

    struct FakeTransport {
        expected_endpoint: &'static str,
        methods: Mutex<Vec<String>>,
        created: AtomicBool,
        submitted: AtomicBool,
        shell_name: Mutex<String>,
        shell_only: AtomicBool,
    }
    impl FakeTransport {
        fn methods(&self) -> Vec<String> {
            self.methods.lock().unwrap().clone()
        }
    }
    impl Transport for FakeTransport {
        fn exchange(
            &self,
            endpoint: &str,
            request: &[u8],
            _: Instant,
            _: &dyn Clock,
        ) -> Result<Vec<u8>, ProbeError> {
            assert_eq!(endpoint, self.expected_endpoint);
            let input: Value = serde_json::from_slice(request).unwrap();
            let method = input["method"].as_str().unwrap();
            self.methods.lock().unwrap().push(method.into());
            let created = self.created.load(Ordering::SeqCst);
            let pane = json!({"pane_id":"w1:p1","workspace_id":"w1","tab_id":"w1:t1",
                "terminal_id":"term-1","cwd":"c:/work/app","focused":false,"agent_status":"unknown","revision":1});
            let workspace = json!({"workspace_id":"w1","label":workspace_label("c:/work/app")});
            let result = match method {
                "ping" => json!({"type":"pong"}),
                "session.snapshot" => {
                    json!({"type":"session_snapshot","snapshot":{"version":"fixture","protocol":22,
                    "workspaces": if created { vec![workspace.clone()] } else { vec![] },
                    "tabs": if created { vec![json!({"tab_id":"w1:t1","workspace_id":"w1"})] } else { vec![] },
                    "panes": if created { vec![pane.clone()] } else { vec![] },"layouts":[],"agents":[]}})
                }
                "workspace.list" => {
                    json!({"type":"workspace_list","workspaces": if created { vec![workspace] } else { vec![] }})
                }
                "pane.list" => {
                    json!({"type":"pane_list","panes": if created { vec![pane.clone()] } else { vec![] }})
                }
                "workspace.create" => {
                    self.created.store(true, Ordering::SeqCst);
                    json!({"type":"workspace_created","workspace":{"workspace_id":"w1"},
                        "tab":{"tab_id":"w1:t1","workspace_id":"w1"},"root_pane":pane})
                }
                "pane.get" => json!({"type":"pane_info","pane":pane}),
                "pane.process_info" => {
                    let shell = self.shell_name.lock().unwrap().clone();
                    let mut rows = vec![json!({"pid":10,"name":shell})];
                    if self.submitted.load(Ordering::SeqCst)
                        && !self.shell_only.load(Ordering::SeqCst)
                    {
                        rows.push(json!({"pid":20,"name":"node","argv":["node","app.js"],"cwd":"c:/work/app"}));
                    }
                    json!({"type":"pane_process_info","process_info":{"pane_id":"w1:p1","shell_pid":10,"foreground_processes":rows}})
                }
                "pane.send_input" => {
                    self.submitted.store(true, Ordering::SeqCst);
                    json!({"type":"ok"})
                }
                "pane.read" => {
                    json!({"type":"pane_read","read":{"pane_id":"w1:p1","workspace_id":"w1","tab_id":"w1:t1",
                    "source":"recent_unwrapped","format":"text","text":"fixture log\n","truncated":false,"revision":1}})
                }
                "pane.send_keys" | "pane.close" => json!({"type":"ok"}),
                _ => panic!("不允許未預期的 Herdr 方法：{method}"),
            };
            let mut bytes = serde_json::to_vec(&json!({"id":input["id"],"result":result})).unwrap();
            bytes.push(b'\n');
            Ok(bytes)
        }
    }

    struct Fixture {
        lookup: Arc<AtomicUsize>,
        resolver: Arc<AtomicUsize>,
        transport: Arc<FakeTransport>,
        probe: HerdrProbe,
    }
    impl Fixture {
        fn new() -> Self {
            Self::with_endpoint(ENDPOINT)
        }

        fn with_endpoint(expected_endpoint: &'static str) -> Self {
            let lookup = Arc::new(AtomicUsize::new(0));
            let resolver = Arc::new(AtomicUsize::new(0));
            let transport = Arc::new(FakeTransport {
                expected_endpoint,
                methods: Mutex::new(Vec::new()),
                created: AtomicBool::new(false),
                submitted: AtomicBool::new(false),
                shell_name: Mutex::new("pwsh.exe".into()),
                shell_only: AtomicBool::new(false),
            });
            let probe = HerdrProbe::new(
                Arc::new(Resolver(resolver.clone())),
                transport.clone(),
                Arc::new(SystemClock),
                Arc::new(PendingAdapter),
            )
            .with_cwd_resolver(Arc::new(Paths));
            Self {
                lookup,
                resolver,
                transport,
                probe,
            }
        }
        fn provider(
            self,
            config: Result<AcceptanceConfig, &'static str>,
            shell: Option<&str>,
        ) -> Arc<dyn HerdrPlacementProvider> {
            gated_provider(
                config,
                Arc::new(Lookup(self.lookup)),
                Arc::new(Shell(shell.map(str::to_owned))),
                self.probe,
            )
        }
    }

    struct FakeOs;
    impl ProcessObserver for FakeOs {
        fn inspect(
            &self,
            domain: &ExecutionDomain,
            pid: u32,
        ) -> Result<Option<ProcessIdentity>, CoreError> {
            Ok(matches!(pid, 10 | 20).then(|| ProcessIdentity {
                domain: domain.clone(),
                pid,
                start_time: if pid == 10 { 100 } else { 200 },
            }))
        }
        fn observe(&self, _: &ExecutionDomain, pid: u32) -> ProcessEvidence {
            assert_eq!(pid, 20);
            ProcessEvidence {
                pid: Evidence::Present(pid),
                start_time: Evidence::Present(200),
                argv: Evidence::Present(vec![r"C:\nvm4w\nodejs\node.exe".into(), "app.js".into()]),
                cwd: Evidence::Present(r"\\?\C:\work\app\".into()),
                listeners: Evidence::Missing(MissingReason::Unsupported),
            }
        }
    }

    struct FakeDirectChildren(Arc<AtomicUsize>);
    impl CandidateEnumerator for FakeDirectChildren {
        fn enumerate(&self, _: &ServiceKey) -> Result<Vec<ProcessCandidate>, CoreError> {
            Ok(Vec::new())
        }
        fn direct_children(
            &self,
            parent: &ProcessIdentity,
        ) -> Result<Vec<ProcessIdentity>, CoreError> {
            assert_eq!((parent.pid, parent.start_time), (10, 100));
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![ProcessIdentity {
                domain: parent.domain.clone(),
                pid: 20,
                start_time: 200,
            }])
        }
    }

    fn valid() -> (AcceptanceConfig, String) {
        let state = std::env::current_dir()
            .unwrap()
            .join("target/acceptance/state");
        let name = state.to_string_lossy().into_owned();
        (
            AcceptanceConfig::validate(Some(SESSION), Some(&name), false, &state).unwrap(),
            name,
        )
    }

    #[test]
    fn acceptance_fault_blocks_only_resolved_endpoint_and_recovers_when_flag_is_removed() {
        let fixture = Fixture::new();
        let calls = Arc::clone(&fixture.lookup);
        let transport = Arc::clone(&fixture.transport);
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "acceptance-fault-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        let config =
            AcceptanceConfig::validate(Some(SESSION), root.to_str(), false, &root).unwrap();
        let flag = config.state_root.join(UNREACHABLE_FLAG);
        std::fs::create_dir_all(flag.parent().unwrap()).unwrap();
        std::fs::write(&flag, []).unwrap();
        let provider = AcceptanceHerdr::new(
            config,
            Arc::new(Lookup(calls.clone())),
            Arc::new(Shell(None)),
            fixture.probe,
        );
        let session = HerdrTarget::Session(SESSION.into());
        let explicit = HerdrTarget::Endpoint(ENDPOINT.into());
        let deadline = Instant::now() + Duration::from_secs(2);

        provider
            .resolver
            .resolve(&session, deadline, &SystemClock)
            .unwrap();
        assert_eq!(provider.availability_for(&session), Err(ProbeError::Io));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(provider.availability_for(&explicit), Err(ProbeError::Io));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(transport.methods().is_empty());

        let other = "other-endpoint";
        let other_fixture = Fixture::with_endpoint(other);
        let injector = FaultInjectingTransport {
            inner: other_fixture.transport.clone(),
            resolved_endpoint: provider.resolver.resolved_endpoint.clone(),
            flag: flag.clone(),
        };
        let ping = b"{\"id\":\"fault-test\",\"method\":\"ping\"}\n";
        assert_eq!(
            injector.exchange(ENDPOINT, ping, deadline, &SystemClock),
            Err(ProbeError::Io)
        );
        let response = injector
            .exchange(other, ping, deadline, &SystemClock)
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&response).unwrap(),
            json!({"id":"fault-test","result":{"type":"pong"}})
        );
        assert_eq!(other_fixture.transport.methods(), ["ping"]);

        std::fs::remove_file(flag).unwrap();
        assert_eq!(provider.availability_for(&explicit), Ok(true));
        assert_eq!(transport.methods(), ["ping", "session.snapshot"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn context(target: HerdrTarget) -> HerdrLaunchContext {
        HerdrLaunchContext {
            confirmation: None,
            target,
            project: ProjectId("c:/work/app".into()),
            create_workspace: true,
            argv: vec!["node".into(), "app.js".into()],
            cwd: "c:/work/app".into(),
        }
    }

    #[test]
    fn gate_rejects_missing_invalid_default_ci_and_state_without_any_probe_or_write() {
        let (config, state) = valid();
        assert_eq!(config.session, SESSION);
        for (session, state, ci) in [
            (None, Some(state.as_str()), false),
            (Some("default"), Some(state.as_str()), false),
            (Some("aps-accept-"), Some(state.as_str()), false),
            (Some("aps-accept-不合法"), Some(state.as_str()), false),
            (Some(SESSION), None, false),
            (Some(SESSION), Some(state.as_str()), true),
        ] {
            let fixture = Fixture::new();
            let lookup = fixture.lookup.clone();
            let resolver = fixture.resolver.clone();
            let transport = fixture.transport.clone();
            let config = AcceptanceConfig::validate(
                session,
                state,
                ci,
                Path::new(&state.unwrap_or_default()),
            );
            assert!(config.is_err());
            let provider = fixture.provider(config, Some(ACCEPTANCE_SHELL));
            assert!(
                !provider
                    .availability_for(&HerdrTarget::Session(SESSION.into()))
                    .unwrap()
            );
            assert!(matches!(
                provider.launch(
                    &context(HerdrTarget::Session(SESSION.into())),
                    Arc::new(|_, _| Ok(()))
                ),
                LaunchOutcome::SafeFallback(_)
            ));
            let result = provider.stop_service(
                StopSurfaceRequest {
                    target: HerdrTarget::Session(SESSION.into()),
                    surface: SurfaceReference::default(),
                    deadline: Instant::now() + Duration::from_secs(1),
                },
                Arc::new(|_, _| panic!("不可進入 OS 核對")),
                false,
            );
            assert_eq!(result.attempts, 0);
            assert_eq!(lookup.load(Ordering::SeqCst), 0);
            assert_eq!(resolver.load(Ordering::SeqCst), 0);
            assert!(transport.methods().is_empty());
        }
        let other = std::env::current_dir().unwrap().join("target/other-state");
        assert!(AcceptanceConfig::validate(Some(SESSION), Some(&state), false, &other).is_err());
    }

    #[test]
    fn mismatched_targets_and_absent_shell_evidence_fail_closed() {
        let fixture = Fixture::new();
        let lookup = fixture.lookup.clone();
        let resolver = fixture.resolver.clone();
        let transport = fixture.transport.clone();
        let provider = fixture.provider(Ok(valid().0), Some(ACCEPTANCE_SHELL));
        for target in [HerdrTarget::Default, HerdrTarget::Session("other".into())] {
            assert_eq!(
                provider.availability_for(&target),
                Err(ProbeError::NotFound)
            );
            assert!(matches!(
                provider.launch(&context(target.clone()), Arc::new(|_, _| Ok(()))),
                LaunchOutcome::SafeFallback(_)
            ));
            let reference = SurfaceReference {
                herdr_target: Some(target.clone()),
                ..Default::default()
            };
            assert!(provider.read_pane(&reference, 5).is_err());
            assert!(matches!(
                provider.reconcile(ReconcileRequest {
                    target: target.clone(),
                    project_id: "c:/work/app".into(),
                    cwd: "c:/work/app".into(),
                    windows: true,
                    surface: reference.clone(),
                }),
                ReconcileOutcome::Unreachable(_)
            ));
            let stop = provider.stop_service(
                StopSurfaceRequest {
                    target,
                    surface: reference,
                    deadline: Instant::now() + Duration::from_secs(1),
                },
                Arc::new(|_, _| panic!("其他 session 不得進入停止回呼")),
                false,
            );
            assert_eq!(stop.attempts, 0);
            assert_eq!(stop.fault, Some(StopFault::PolicyDenied));
        }
        assert_eq!(lookup.load(Ordering::SeqCst), 0);
        assert_eq!(
            provider.availability_for(&HerdrTarget::Endpoint("other-endpoint".into())),
            Err(ProbeError::NotFound)
        );
        assert!(lookup.load(Ordering::SeqCst) > 0);
        assert_eq!(resolver.load(Ordering::SeqCst), 0);
        assert!(transport.methods().is_empty());
        let fixture = Fixture::new();
        let lookup = fixture.lookup.clone();
        let provider = fixture.provider(Ok(valid().0), Some("pwsh 7.5"));
        assert!(matches!(
            provider.launch(
                &context(HerdrTarget::Session(SESSION.into())),
                Arc::new(|_, _| Ok(()))
            ),
            LaunchOutcome::SafeFallback(LaunchError::ShellUnverified)
        ));
        assert_eq!(lookup.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn explicit_endpoint_mismatch_refreshes_the_isolated_session_cache() {
        struct MovingLookup(AtomicUsize);
        impl AcceptanceSessionLookup for MovingLookup {
            fn endpoint(
                &self,
                name: &str,
                _: Instant,
                _: &dyn Clock,
            ) -> Result<String, ProbeError> {
                assert_eq!(name, SESSION);
                Ok(if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    "old-endpoint"
                } else {
                    ENDPOINT
                }
                .into())
            }
        }
        let lookup = Arc::new(MovingLookup(AtomicUsize::new(0)));
        let resolver = IsolatedResolver {
            config: valid().0,
            lookup: lookup.clone(),
            cache: Arc::new(EndpointCache::default()),
            resolved_endpoint: Arc::new(Mutex::new(None)),
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        let session = HerdrTarget::Session(SESSION.into());
        assert_eq!(
            resolver.resolve(&session, deadline, &SystemClock).unwrap(),
            "old-endpoint"
        );
        let endpoint = HerdrTarget::Endpoint(ENDPOINT.into());
        assert_eq!(
            resolver.resolve(&endpoint, deadline, &SystemClock).unwrap(),
            ENDPOINT
        );
        assert_eq!(
            resolver.resolve(&session, deadline, &SystemClock).unwrap(),
            ENDPOINT
        );
        assert_eq!(lookup.0.load(Ordering::SeqCst), 2);
        assert_eq!(
            resolver.resolve(&HerdrTarget::Default, deadline, &SystemClock),
            Err(ProbeError::NotFound)
        );
        assert_eq!(lookup.0.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn valid_gate_routes_launch_read_discovery_reconcile_and_stop_to_isolated_endpoint() {
        let fixture = Fixture::new();
        let lookup = fixture.lookup.clone();
        let resolver = fixture.resolver.clone();
        let transport = fixture.transport.clone();
        let provider = fixture.provider(Ok(valid().0), Some(ACCEPTANCE_SHELL));
        let target = HerdrTarget::Session(SESSION.into());
        assert_eq!(provider.availability_for(&target), Ok(true));
        assert_eq!(
            provider.availability_for(&HerdrTarget::Endpoint(ENDPOINT.into())),
            Ok(true)
        );
        let phases = Arc::new(Mutex::new(Vec::new()));
        let captured = phases.clone();
        let launch = provider.launch(
            &context(target.clone()),
            Arc::new(move |phase, _| {
                captured.lock().unwrap().push(phase);
                Ok(())
            }),
        );
        let LaunchOutcome::Candidate { location, .. } = launch else {
            panic!("預期測試 pane 候選");
        };
        assert_eq!(phases.lock().unwrap().len(), 3);
        let reference = SurfaceReference {
            kind: SurfaceKind::Herdr,
            workspace_id: Some(location.workspace_id),
            tab_id: Some(location.tab_id),
            pane_id: Some(location.pane_id),
            terminal_id: Some(location.terminal_id),
            created_workspace: true,
            created_pane: true,
            herdr_target: Some(target.clone()),
            boundary_quality: BoundaryQuality::Degraded,
            stop_authority_lost: false,
        };
        assert_eq!(
            provider.read_pane(&reference, 20).unwrap().text,
            "fixture log\n"
        );
        let request = EnsureRequest {
            project: ProjectId("c:/work/app".into()),
            project_root: "c:/work/app".into(),
            domain: ExecutionDomain("local".into()),
            service_name: "web".into(),
            argv: vec!["node".into(), "app.js".into()],
            cwd: "c:/work/app".into(),
            declared_port: None,
            surface: agent_proc_core::protocol::SurfacePreference::Herdr,
            create_workspace: true,
            session_id: None,
            ci: false,
            herdr_target: target.clone(),
            mode: agent_proc_core::protocol::LaunchMode::Ensure,
            readiness_timeout_ms: 0,
        };
        let key = ServiceKey {
            project: request.project.clone(),
            domain: request.domain.clone(),
            service_name: request.service_name.clone(),
        };
        assert_eq!(provider.discover(&request, &key).unwrap().len(), 1);
        assert!(matches!(
            provider.reconcile(ReconcileRequest {
                target: target.clone(),
                project_id: key.project.0,
                cwd: request.cwd,
                windows: true,
                surface: reference.clone()
            }),
            ReconcileOutcome::Matched { .. }
        ));
        let input = StopSurfaceRequest {
            target,
            surface: reference,
            deadline: Instant::now() + Duration::from_secs(15),
        };
        let observer: Arc<StopObserver> = Arc::new(|check, foreground| {
            if check == StopCheck::AfterInterrupt {
                StopLiveness::Exited
            } else if foreground.len() == 1 {
                StopLiveness::Alive
            } else {
                StopLiveness::Unknown
            }
        });
        assert_eq!(provider.stop_service(input, observer, false).attempts, 1);
        assert_eq!(lookup.load(Ordering::SeqCst), 1);
        assert_eq!(resolver.load(Ordering::SeqCst), 0);
        let methods = transport.methods();
        assert_eq!(
            methods
                .iter()
                .filter(|method| method.as_str() == "workspace.create")
                .count(),
            1
        );
        assert_eq!(
            methods
                .iter()
                .filter(|method| method.as_str() == "pane.send_input")
                .count(),
            1
        );
        assert_eq!(
            methods
                .iter()
                .filter(|method| method.as_str() == "pane.send_keys")
                .count(),
            1
        );
        assert!(!methods.iter().any(|method| method == "pane.close"));
    }

    #[test]
    fn observed_shell_name_mismatch_keeps_created_resource_and_never_sends_input() {
        let fixture = Fixture::new();
        *fixture.transport.shell_name.lock().unwrap() = "cmd.exe".into();
        let transport = fixture.transport.clone();
        let provider = fixture.provider(Ok(valid().0), Some(ACCEPTANCE_SHELL));
        let outcome = provider.launch(
            &context(HerdrTarget::Session(SESSION.into())),
            Arc::new(|_, _| Ok(())),
        );
        assert!(matches!(
            outcome,
            LaunchOutcome::CreatedUnsubmitted {
                resource: agent_proc_surface_herdr::PendingResource {
                    pane_id: Some(_),
                    ..
                },
                error: LaunchError::ShellUnverified
            }
        ));
        assert_eq!(
            transport
                .methods()
                .iter()
                .filter(|method| method.as_str() == "workspace.create")
                .count(),
            1
        );
        assert!(
            !transport
                .methods()
                .iter()
                .any(|method| method == "pane.send_input")
        );
    }

    #[test]
    fn shell_only_real_probe_receives_direct_children_from_injected_os_observer() {
        let mut fixture = Fixture::new();
        fixture.transport.shell_only.store(true, Ordering::SeqCst);
        let methods = fixture.transport.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        fixture.probe = fixture
            .probe
            .with_shell_children(Arc::new(ObservedShellChildren::new(
                Arc::new(FakeOs),
                Arc::new(FakeDirectChildren(calls.clone())),
            )));
        let provider = fixture.provider(Ok(valid().0), Some(ACCEPTANCE_SHELL));
        let LaunchOutcome::Candidate {
            foreground,
            location,
            ..
        } = provider.launch(
            &context(HerdrTarget::Session(SESSION.into())),
            Arc::new(|_, _| Ok(())),
        )
        else {
            panic!("OS 直接子程序應在期限內成為候選");
        };
        assert_eq!(foreground.len(), 1);
        assert_eq!(foreground[0].pid, 20);
        assert_eq!(
            foreground[0].argv.as_ref().unwrap()[0],
            r"C:\nvm4w\nodejs\node.exe"
        );
        assert!(foreground[0].cwd.as_deref().unwrap().starts_with(r"\\?\"));
        let reference = SurfaceReference {
            kind: SurfaceKind::Herdr,
            workspace_id: Some(location.workspace_id),
            tab_id: Some(location.tab_id),
            pane_id: Some(location.pane_id),
            terminal_id: Some(location.terminal_id),
            created_workspace: true,
            created_pane: true,
            herdr_target: Some(HerdrTarget::Session(SESSION.into())),
            boundary_quality: BoundaryQuality::Degraded,
            stop_authority_lost: false,
        };
        assert!(matches!(provider.reconcile(ReconcileRequest {
            target: HerdrTarget::Session(SESSION.into()), project_id: "c:/work/app".into(),
            cwd: "c:/work/app".into(), windows: true, surface: reference.clone(),
        }), ReconcileOutcome::Matched { foreground, .. } if foreground.len() == 1 && foreground[0].pid == 20));
        let request = EnsureRequest {
            project: ProjectId("c:/work/app".into()),
            project_root: "c:/work/app".into(),
            domain: ExecutionDomain("local".into()),
            service_name: "web".into(),
            argv: vec!["node".into(), "app.js".into()],
            cwd: "c:/work/app".into(),
            declared_port: None,
            surface: agent_proc_core::protocol::SurfacePreference::Herdr,
            create_workspace: true,
            session_id: None,
            ci: false,
            herdr_target: HerdrTarget::Session(SESSION.into()),
            mode: agent_proc_core::protocol::LaunchMode::Ensure,
            readiness_timeout_ms: 0,
        };
        let key = ServiceKey {
            project: request.project.clone(),
            domain: request.domain.clone(),
            service_name: request.service_name.clone(),
        };
        assert_eq!(provider.discover(&request, &key).unwrap().len(), 1);
        let stopped = provider.stop_service(
            StopSurfaceRequest {
                target: request.herdr_target,
                surface: reference,
                deadline: Instant::now() + Duration::from_secs(15),
            },
            Arc::new(|check, candidates| {
                if check == StopCheck::AfterInterrupt {
                    StopLiveness::Exited
                } else if candidates.len() == 1 && candidates[0].pid == 20 {
                    StopLiveness::Alive
                } else {
                    StopLiveness::Unknown
                }
            }),
            false,
        );
        assert_eq!(stopped.attempts, 1);
        assert!(calls.load(Ordering::SeqCst) >= 4);
        assert_eq!(
            methods
                .methods()
                .iter()
                .filter(|method| method.as_str() == "pane.send_input")
                .count(),
            1
        );
    }
}
