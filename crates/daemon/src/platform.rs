//! 依平台組裝 registry、backend、程序列舉與開機識別。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_proc_core::discovery::{
    CandidateEnumerator, CandidateSource, ProcessCandidate, ProjectPaths,
};
use agent_proc_core::evidence::{Evidence, MissingReason};
#[cfg(windows)]
use agent_proc_core::traits::ProcessObserver;
#[cfg(windows)]
use agent_proc_core::types::ProcessIdentity;
use agent_proc_core::types::ServiceKey;
use agent_proc_core::{CoreError, ErrorCode};
use agent_proc_registry_sqlite::SqliteRegistry;

#[cfg(unix)]
use agent_proc_platform_posix::{group_backend::PosixBackend, observer::PosixObserver, system};
#[cfg(windows)]
use agent_proc_platform_windows::{
    job_backend::WindowsJobBackend, observer::WindowsObserver, system,
};

static NEXT_LOG: AtomicU64 = AtomicU64::new(0);

/// state 目錄下的持久化位置；呼叫端提供使用者專屬的 state 目錄。
pub struct StatePaths {
    root: PathBuf,
}

impl StatePaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn registry_database(&self) -> io::Result<PathBuf> {
        private_directory(&self.root)?;
        Ok(self.root.join("registry.sqlite"))
    }

    /// 配置唯一日誌位置；實際檔案由 backend 以排他建立和使用者專屬權限建立。
    pub fn log_path(&self, scope_id: &str) -> io::Result<PathBuf> {
        if scope_id.is_empty()
            || !scope_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "scope 識別無效",
            ));
        }
        let directory = self.root.join("logs").join(scope_id);
        private_directory(&self.root)?;
        private_directory(&self.root.join("logs"))?;
        private_directory(&directory)?;
        next_log_path(&directory)
    }
}

pub(crate) fn next_log_path(directory: &Path) -> io::Result<PathBuf> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let timestamp = u64::try_from(timestamp).map_err(io::Error::other)?;
    // 以 compare_exchange 迴圈取得嚴格遞增的序號；不使用新舊版 Rust 命名不同的 fetch_update。
    let mut previous = NEXT_LOG.load(Ordering::Relaxed);
    let next = loop {
        let candidate = timestamp.max(previous.saturating_add(1));
        match NEXT_LOG.compare_exchange_weak(
            previous,
            candidate,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break candidate,
            Err(current) => previous = current,
        }
    };
    Ok(directory.join(format!("{next}.log")))
}

fn private_directory(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn boot_id() -> io::Result<String> {
    system::boot_id()
}

pub fn open_registry(paths: &StatePaths) -> Result<SqliteRegistry, CoreError> {
    let database = paths.registry_database().map_err(platform_error)?;
    SqliteRegistry::open(database, boot_id().map_err(platform_error)?)
}

fn platform_error(error: io::Error) -> CoreError {
    CoreError {
        code: ErrorCode::InvalidRequest,
        message: format!("平台資源無法存取：{error}"),
    }
}

#[cfg(unix)]
pub type DefaultBackend = PosixBackend;
#[cfg(windows)]
pub type DefaultBackend = WindowsJobBackend;

/// Windows 以映像路徑與子命令前綴啟動 holder；Unix 只使用 grace。
pub struct BackendConfig {
    pub grace: Duration,
    pub holder_executable: Option<PathBuf>,
    pub holder_prefix: Vec<String>,
}

#[cfg(unix)]
pub type DefaultObserver = PosixObserver;
#[cfg(windows)]
pub type DefaultObserver = WindowsObserver;

#[cfg(unix)]
pub fn default_backend(config: BackendConfig) -> io::Result<DefaultBackend> {
    Ok(PosixBackend::new(config.grace))
}

#[cfg(windows)]
pub fn default_backend(config: BackendConfig) -> io::Result<DefaultBackend> {
    let holder = config.holder_executable.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Windows 持有程序路徑不可為空")
    })?;
    Ok(WindowsJobBackend::with_holder_args(
        holder,
        config.holder_prefix,
        config.grace,
    ))
}

pub fn default_observer() -> DefaultObserver {
    #[cfg(unix)]
    {
        PosixObserver
    }
    #[cfg(windows)]
    {
        WindowsObserver
    }
}

pub struct SystemEnumerator;

impl CandidateEnumerator for SystemEnumerator {
    fn enumerate(&self, key: &ServiceKey) -> Result<Vec<ProcessCandidate>, CoreError> {
        #[cfg(windows)]
        let processes = system::process_ids().map_err(platform_error)?;
        #[cfg(unix)]
        let processes = system::process_ids()
            .map_err(platform_error)?
            .into_iter()
            .map(|pid| (pid, None))
            .collect::<Vec<_>>();
        let observer = default_observer();
        #[cfg(windows)]
        let listener_snapshot = observer.listeners();
        let mut result = Vec::new();
        for (pid, name) in processes {
            result.push(ProcessCandidate {
                domain: key.domain.clone(),
                pid,
                source: CandidateSource::Process,
                name: name.clone(),
                port: None,
            });
            #[cfg(windows)]
            let listeners = &listener_snapshot;
            #[cfg(unix)]
            let observation = observer.observe(pid);
            #[cfg(unix)]
            let listeners = &observation.listeners;
            if let Evidence::Present(listeners) = listeners {
                for listener in listeners.iter().filter(|listener| listener.pid == pid) {
                    result.push(ProcessCandidate {
                        domain: key.domain.clone(),
                        pid,
                        source: CandidateSource::Listener,
                        name: name.clone(),
                        port: Some(listener.address.port()),
                    });
                }
            }
        }
        Ok(result)
    }

    #[cfg(windows)]
    fn direct_children(&self, parent: &ProcessIdentity) -> Result<Vec<ProcessIdentity>, CoreError> {
        let observer = default_observer();
        if observer.inspect(&parent.domain, parent.pid)? != Some(parent.clone()) {
            return Err(CoreError {
                code: ErrorCode::IdentityUnverified,
                message: "shell 身分已變更，不能列舉子程序".into(),
            });
        }
        let pids = system::direct_child_ids(parent.pid).map_err(platform_error)?;
        let mut children = Vec::new();
        for pid in pids {
            match observer.parent_pid(pid) {
                Ok(actual) if actual == parent.pid => {}
                Ok(_) | Err(MissingReason::ProcessExited) => continue,
                Err(_) => {
                    return Err(CoreError {
                        code: ErrorCode::IdentityUnverified,
                        message: "直接子程序 parent 身分無法讀取".into(),
                    });
                }
            }
            if let Some(child) = observer.inspect(&parent.domain, pid)?
                && child.start_time >= parent.start_time
            {
                children.push(child);
            }
        }
        if observer.inspect(&parent.domain, parent.pid)? != Some(parent.clone()) {
            return Err(CoreError {
                code: ErrorCode::IdentityUnverified,
                message: "shell 在列舉子程序期間已變更".into(),
            });
        }
        Ok(children)
    }
}

pub struct SystemProjectPaths;

impl ProjectPaths for SystemProjectPaths {
    fn canonicalize(&self, path: &Path) -> Result<PathBuf, MissingReason> {
        fs::canonicalize(path).map_err(missing)
    }

    fn project_marker(&self, directory: &Path) -> Evidence<bool> {
        let marker = directory.join(".git");
        match fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.is_dir() => {
                Evidence::Present(marker.join("HEAD").is_file() && marker.join("config").is_file())
            }
            Ok(metadata) if metadata.is_file() => match fs::read_to_string(&marker) {
                Ok(text) => Evidence::Present(valid_worktree_marker(directory, &marker, &text)),
                Err(error) => Evidence::Missing(missing(error)),
            },
            Ok(_) => Evidence::Present(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Evidence::Present(false),
            Err(error) => Evidence::Missing(missing(error)),
        }
    }

    #[cfg(windows)]
    fn resolve_executable(&self, program: &str) -> Option<PathBuf> {
        agent_proc_platform_windows::command_resolution::executable_path(program)
    }
}

fn valid_worktree_marker(directory: &Path, marker: &Path, text: &str) -> bool {
    let Some(gitdir) = text.trim().strip_prefix("gitdir: ") else {
        return false;
    };
    if gitdir.is_empty() {
        return false;
    }
    let gitdir = absolute_from(directory, Path::new(gitdir));
    if !gitdir.join("HEAD").is_file() {
        return false;
    }
    let (Ok(backlink), Ok(common)) = (
        fs::read_to_string(gitdir.join("gitdir")),
        fs::read_to_string(gitdir.join("commondir")),
    ) else {
        return false;
    };
    let common = absolute_from(&gitdir, Path::new(common.trim()));
    if !common.join("config").is_file() {
        return false;
    }
    let backlink = absolute_from(&gitdir, Path::new(backlink.trim()));
    matches!((fs::canonicalize(backlink), fs::canonicalize(marker)), (Ok(left), Ok(right)) if left == right)
}

fn absolute_from(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn missing(error: io::Error) -> MissingReason {
    match error.kind() {
        io::ErrorKind::PermissionDenied => MissingReason::AccessDenied,
        _ => MissingReason::Unavailable(error.to_string()),
    }
}

/// 以系統 listener 快照查詢某個 port 的監聽者 PID；只回報觀測結果，不判定身分。
pub struct SystemPortProbe;

impl crate::coordinator::PortProbe for SystemPortProbe {
    fn owner(
        &self,
        _domain: &agent_proc_core::types::ExecutionDomain,
        port: u16,
    ) -> Result<Evidence<Option<u32>>, CoreError> {
        #[cfg(windows)]
        {
            match default_observer().listeners() {
                Evidence::Present(listeners) => Ok(Evidence::Present(
                    listeners
                        .iter()
                        .find(|listener| listener.address.port() == port)
                        .map(|listener| listener.pid),
                )),
                Evidence::Missing(reason) => Ok(Evidence::Missing(reason)),
            }
        }
        // Linux 讀 /proc，macOS 以 libproc 列舉 socket fd；兩者都由 PosixObserver 提供 listener。
        #[cfg(unix)]
        {
            {
                let observer = default_observer();
                let mut missing_reason = None;
                let pids = match system::process_ids() {
                    Ok(pids) => pids,
                    Err(error) => return Ok(Evidence::Missing(missing(error))),
                };
                for pid in pids {
                    match observer.observe(pid).listeners {
                        Evidence::Present(listeners)
                            if listeners
                                .iter()
                                .any(|listener| listener.address.port() == port) =>
                        {
                            return Ok(Evidence::Present(Some(pid)));
                        }
                        Evidence::Missing(reason) if reason != MissingReason::ProcessExited => {
                            missing_reason = Some(reason);
                        }
                        _ => {}
                    }
                }
                Ok(missing_reason.map_or(Evidence::Present(None), Evidence::Missing))
            }
        }
    }
}

/// 以 UTC 的 RFC 3339 格式輸出目前時間。
pub struct SystemClock;

impl crate::coordinator::Clock for SystemClock {
    fn now(&self) -> String {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        format_utc(seconds)
    }
}

/// 將 Unix 秒數轉為 `YYYY-MM-DDTHH:MM:SSZ`（公曆，Howard Hinnant 的 civil_from_days）。
fn format_utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// 產生 `scope-` 開頭的唯一識別；CLI 以此前綴區分 scope_id 與服務名稱。
pub struct SystemScopeIds {
    counter: AtomicU64,
}

impl Default for SystemScopeIds {
    fn default() -> Self {
        Self {
            counter: AtomicU64::new(0),
        }
    }
}

impl crate::coordinator::ScopeIdGenerator for SystemScopeIds {
    fn next(&self) -> agent_proc_core::types::ScopeId {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        let sequence = self.counter.fetch_add(1, Ordering::Relaxed);
        agent_proc_core::types::ScopeId(format!(
            "scope-{nanos:x}-{:x}-{sequence:x}",
            std::process::id()
        ))
    }
}

/// daemon 的組裝點：以使用者 state 目錄建立 registry、backend 與協調器。
/// `executable` 為目前的 agent-proc 執行檔，Windows 用它擔任 Job handle 持有程序。
pub fn build_handler(
    state_root: &Path,
    executable: PathBuf,
) -> Result<std::sync::Arc<dyn agent_proc_core::protocol::RequestHandler>, CoreError> {
    use agent_proc_core::Registry;
    use std::sync::Arc;
    let retention = crate::coordinator::log_retention::LogRetention::from_env()?;
    let paths = StatePaths::new(state_root);
    let registry = Arc::new(open_registry(&paths)?);
    // 接受 IPC 前先驗證所有未結案 gate 可從 SQLite 重建；每次同鍵請求仍重新查詢。
    registry.pending_keys()?;
    // macOS 的系統暫存路徑常用 /var 或 /tmp 的固定系統別名；其餘路徑仍逐層拒絕連結。
    #[cfg(target_os = "macos")]
    let log_state = [("/var", "/private/var"), ("/tmp", "/private/tmp")]
        .iter()
        .find_map(|(alias, physical)| {
            state_root
                .strip_prefix(alias)
                .ok()
                .filter(|_| {
                    fs::read_link(alias).is_ok_and(|target| target == Path::new(&physical[1..]))
                })
                .map(|rest| Path::new(physical).join(rest))
        })
        .unwrap_or_else(|| state_root.to_owned());
    #[cfg(not(target_os = "macos"))]
    let log_state = state_root;
    let logs = log_state.join("logs");
    let backend = default_backend(BackendConfig {
        grace: DEFAULT_GRACE,
        holder_executable: Some(executable),
        holder_prefix: vec![JOB_HOLDER_COMMAND.into()],
    })
    .map_err(platform_error)?;
    #[cfg(windows)]
    let backend = backend.with_exit_marker_dir(job_exit_directory(state_root));
    let backend = Arc::new(backend);
    let observer = Arc::new(default_observer());
    let enumerator = Arc::new(SystemEnumerator);
    #[cfg(feature = "herdr-acceptance")]
    let herdr = herdr_provider(state_root, observer.clone(), enumerator.clone());
    #[cfg(not(feature = "herdr-acceptance"))]
    let herdr = herdr_provider(state_root);
    Ok(Arc::new(
        crate::coordinator::Coordinator::new(
            registry,
            backend,
            observer,
            enumerator,
            Arc::new(SystemProjectPaths),
            Arc::new(agent_proc_core::readiness::ReadinessProbe::new()),
            Arc::new(SystemPortProbe),
            logs,
            Arc::new(SystemClock),
            Arc::new(SystemScopeIds::default()),
        )
        .with_placement(crate::placement::PlacementEngine::new(herdr))
        .with_log_retention(retention)
        .with_health_interval(crate::coordinator::health_interval_from_env()?)
        .with_reconcile_interval(crate::coordinator::reconcile_interval_from_env()?),
    ))
}

/// 啟動前檢查日誌政策，讓按需啟動的 client 也能顯示設定錯誤。
pub fn validate_log_retention_from_env() -> Result<(), CoreError> {
    crate::coordinator::log_retention::LogRetention::from_env().map(|_| ())
}

#[cfg(feature = "herdr-acceptance")]
fn herdr_provider(
    state_root: &Path,
    observer: std::sync::Arc<dyn agent_proc_core::traits::ProcessObserver + Send + Sync>,
    enumerator: std::sync::Arc<dyn CandidateEnumerator + Send + Sync>,
) -> std::sync::Arc<dyn crate::placement::HerdrPlacementProvider> {
    use std::sync::Arc;
    let gate = crate::acceptance::AcceptanceConfig::from_env(state_root);
    match &gate {
        Ok(_) => eprintln!("Herdr 驗收閘門已啟用：僅限明確測試 session"),
        Err(reason) => eprintln!("Herdr 驗收閘門未啟用：{reason}"),
    }
    crate::acceptance::gated_provider(
        gate,
        Arc::new(crate::acceptance::NativeSessionLookup),
        Arc::new(crate::acceptance::EnvironmentShellEvidence::from_env()),
        agent_proc_surface_herdr::HerdrProbe::native().with_shell_children(Arc::new(
            crate::acceptance::ObservedShellChildren::new(observer, enumerator),
        )),
    )
}

#[cfg(not(feature = "herdr-acceptance"))]
fn herdr_provider(_: &Path) -> std::sync::Arc<dyn crate::placement::HerdrPlacementProvider> {
    std::sync::Arc::new(crate::placement::ProbedHerdr::native())
}

/// Windows Job handle 持有程序的隱藏子命令名稱。
pub const JOB_HOLDER_COMMAND: &str = "__job-holder";

/// Windows 持有程序寫入「Job 內服務已全部結束」證明的目錄；daemon 與持有程序共用此推導。
pub fn job_exit_directory(state_root: &Path) -> PathBuf {
    state_root.join("job-exits")
}

/// 明確停止時的優雅停止等待時間。
pub const DEFAULT_GRACE: Duration = Duration::from_secs(5);

#[cfg(test)]
mod wiring_tests {
    use super::*;
    use crate::coordinator::ScopeIdGenerator;

    #[test]
    fn format_utc_matches_known_dates() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_utc(1_794_528_000), "2026-11-13T00:00:00Z");
    }

    #[test]
    fn scope_ids_are_unique_and_prefixed() {
        let ids = SystemScopeIds::default();
        let first = ids.next();
        let second = ids.next();
        assert!(first.0.starts_with("scope-"));
        assert_ne!(first, second);
        assert!(
            first
                .0
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        );
    }
}
