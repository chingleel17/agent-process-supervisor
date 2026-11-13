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
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let timestamp = u64::try_from(timestamp).map_err(io::Error::other)?;
        let previous = NEXT_LOG
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                Some(timestamp.max(previous.saturating_add(1)))
            })
            .expect("更新日誌序號不會失敗");
        Ok(directory.join(format!("{}.log", timestamp.max(previous.saturating_add(1)))))
    }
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
