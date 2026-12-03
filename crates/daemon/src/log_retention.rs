//! 日誌保留只信任同一 scope 的啟動紀錄及實際檔案身分。

use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use agent_proc_core::evidence::{Evidence, MissingReason};
use agent_proc_core::types::{
    BoundaryReference, LogSizeWarning, Ownership, ProcessIdentity, ProcessStatus, ScopeLaunch,
    ScopeSummary,
};
use agent_proc_core::{CoreError, ErrorCode};

use super::Coordinator;

#[path = "log_storage.rs"]
mod storage;

const WARNING_BYTES: u64 = 100 * 1024 * 1024;
pub(super) const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const WARNING_ENV: &str = "AGENT_PROC_LOG_WARN_BYTES";
const AGE_ENV: &str = "AGENT_PROC_STOPPED_LOG_MAX_AGE_DAYS";
const SIZE_ENV: &str = "AGENT_PROC_STOPPED_LOG_MAX_TOTAL_BYTES";

pub(crate) struct LogRetention {
    warning_bytes: u64,
    cleanup: Option<Cleanup>,
}

struct Cleanup {
    age: Duration,
    bytes: u64,
}

impl LogRetention {
    pub(crate) fn from_env() -> Result<Self, CoreError> {
        let max_days = positive_setting(AGE_ENV)?;
        let max_bytes = positive_setting(SIZE_ENV)?;
        let cleanup = match (max_days, max_bytes) {
            (None, None) => None,
            (Some(days), Some(bytes)) => Some(Cleanup {
                age: Duration::from_secs(
                    days.checked_mul(86_400)
                        .ok_or_else(|| invalid_setting(AGE_ENV))?,
                ),
                bytes,
            }),
            _ => {
                return Err(CoreError {
                    code: ErrorCode::InvalidRequest,
                    message: format!("啟用停止日誌清除須同時設定 {AGE_ENV} 及 {SIZE_ENV}"),
                });
            }
        };
        Ok(Self {
            warning_bytes: positive_setting(WARNING_ENV)?.unwrap_or(WARNING_BYTES),
            cleanup,
        })
    }

    pub(super) fn cleanup_enabled(&self) -> bool {
        self.cleanup.is_some()
    }
}

fn positive_setting(name: &str) -> Result<Option<u64>, CoreError> {
    let Some(value) = std::env::var_os(name) else {
        return Ok(None);
    };
    value
        .to_str()
        .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&value| value > 0)
        .map(Some)
        .ok_or_else(|| invalid_setting(name))
}

fn invalid_setting(name: &str) -> CoreError {
    CoreError {
        code: ErrorCode::InvalidRequest,
        message: format!("{name} 須為正整數"),
    }
}

fn managed(scope: &ScopeSummary) -> bool {
    scope.ownership == Ownership::Managed
        && scope.host_surface == "managed"
        && scope.service_key.domain.0 == "local"
}

fn log_name<'a>(root: &Path, scope: &str, path: &'a Path) -> Option<&'a OsStr> {
    let name = path.file_name()?;
    let stem = name.to_str()?.strip_suffix(".log")?;
    // 舊版使用 UTC 時間，新版使用 Unix 奈秒；不接受任意副檔名、別名或裝置名稱。
    if !scope.starts_with("scope-")
        || !storage::safe_component(scope)
        || !stem.as_bytes().first().is_some_and(u8::is_ascii_digit)
        || !stem
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'-' | b'T' | b'Z'))
        || path.as_os_str() != root.join(scope).join(name).as_os_str()
    {
        return None;
    }
    Some(name)
}

pub(crate) fn allocate(root: &Path, scope: &str) -> io::Result<PathBuf> {
    if !scope.starts_with("scope-") || !storage::safe_component(scope) {
        return Err(storage::untrusted());
    }
    let state = root.parent().ok_or_else(storage::untrusted)?;
    let state_directory = storage::Directories::open_state(state)?;
    match state_directory.create_child(OsStr::new("logs")) {
        Err(cause) if cause.kind() != io::ErrorKind::AlreadyExists => return Err(cause),
        _ => {}
    }
    storage::Directories::open(root, None)?.create_child(OsStr::new(scope))?;
    crate::platform::next_log_path(&root.join(scope))
}

fn open_log(
    root: &Path,
    scope: &str,
    path: &Path,
    exclusive: bool,
) -> io::Result<storage::LogFile> {
    let name = log_name(root, scope, path).ok_or_else(storage::untrusted)?;
    storage::Directories::open(root, Some(scope))?.open_log(name, exclusive)
}

impl Coordinator {
    pub(super) fn log_warning(&self, scope: &ScopeSummary) -> Option<LogSizeWarning> {
        let policy = self.log_retention.as_ref()?;
        if scope.process_status != ProcessStatus::Running || !managed(scope) {
            return None;
        }
        let launch = self.registry.get_launch(&scope.scope_id).ok()??;
        let file = self.registered_log(scope, &launch, false)?;
        let size_bytes = file.metadata().ok()?.len();
        (size_bytes > policy.warning_bytes).then_some(LogSizeWarning {
            size_bytes,
            threshold_bytes: policy.warning_bytes,
        })
    }

    fn registered_log(
        &self,
        scope: &ScopeSummary,
        launch: &ScopeLaunch,
        exclusive: bool,
    ) -> Option<storage::LogFile> {
        if launch.scope_id != scope.scope_id
            || launch.surface.kind != agent_proc_core::surface::SurfaceKind::Managed
        {
            return None;
        }
        let path = Path::new(launch.log_path.as_deref()?);
        let file = open_log(&self.log_root, &scope.scope_id.0, path, exclusive).ok()?;
        match launch.log_file_id.as_deref() {
            Some(id) if file.identity().ok().as_deref() == Some(id) => Some(file),
            None if !exclusive => Some(file),
            _ => None,
        }
    }

    fn scope_exited(
        &self,
        scope: &ScopeSummary,
        launch: &ScopeLaunch,
        start_time: Option<u64>,
    ) -> bool {
        let identity = match (launch.root_pid, start_time) {
            (Some(pid), Some(start_time)) if pid != 0 => ProcessIdentity {
                domain: scope.service_key.domain.clone(),
                pid,
                start_time,
            },
            _ => return false,
        };
        let root_exited = match self
            .observer
            .observe(&identity.domain, identity.pid)
            .start_time
        {
            Evidence::Missing(MissingReason::ProcessExited) => true,
            Evidence::Present(start) => start != identity.start_time,
            Evidence::Missing(_) => false,
        };
        if !root_exited {
            return false;
        }
        match &scope.boundary_reference {
            None => scope.process_status == ProcessStatus::Stopped,
            Some(
                boundary @ (BoundaryReference::WindowsJob { .. }
                | BoundaryReference::ProcessGroup { .. }
                | BoundaryReference::LinuxCgroup { .. }),
            ) => {
                self.backend.inspect(boundary, &identity).ok() == Some(ProcessStatus::Stopped)
                    && self
                        .backend
                        .members(boundary, &identity)
                        .is_ok_and(|members| members.is_empty())
            }
            _ => false,
        }
    }

    pub(super) fn prune_logs(&self, cancelled: impl Fn() -> bool) {
        let Some(policy) = self
            .log_retention
            .as_ref()
            .and_then(|policy| policy.cleanup.as_ref())
        else {
            return;
        };
        let Ok(scopes) = self.registry.list(None) else {
            return;
        };
        let now = SystemTime::now();
        let mut candidates = Vec::new();
        for scope in scopes {
            if cancelled() {
                return;
            }
            let Some(stamp) = self.stopped_log(&scope, |_, _, stamp| stamp) else {
                continue;
            };
            if stamp.modified <= now {
                candidates.push((stamp, scope));
            }
        }
        candidates.sort_unstable_by(|(a, first), (b, second)| {
            (a.modified, &first.scope_id.0).cmp(&(b.modified, &second.scope_id.0))
        });
        let mut bytes: u128 = candidates
            .iter()
            .map(|(stamp, _)| u128::from(stamp.bytes))
            .sum();
        let mut budget_reliable = true;
        for (stamp, scope) in candidates {
            if cancelled() {
                return;
            }
            let expired = now
                .duration_since(stamp.modified)
                .is_ok_and(|age| age >= policy.age);
            if !expired && (!budget_reliable || bytes <= u128::from(policy.bytes)) {
                break;
            }
            if self.stopped_log(&scope, |current, file, current_stamp| {
                if stamp != current_stamp || cancelled() {
                    return false;
                }
                match file.remove() {
                    Ok(()) => {
                        let _ =
                            self.event(&current.scope_id, "log_pruned", "依已停止日誌保留政策清除");
                        true
                    }
                    Err(_) => false,
                }
            }) == Some(true)
            {
                bytes -= u128::from(stamp.bytes);
            } else {
                // 盤點後有變化時，重新盤點前不依舊總量刪除其他檔案。
                budget_reliable = false;
            }
        }
    }

    fn stopped_log<T>(
        &self,
        prior: &ScopeSummary,
        action: impl FnOnce(&ScopeSummary, storage::LogFile, Stamp) -> T,
    ) -> Option<T> {
        if !managed(prior) {
            return None;
        }
        let mutex = self.service_mutex(&prior.service_key).ok()?;
        let _guard = mutex.try_lock().ok()?;
        let record = self.registry.find(&prior.scope_id).ok()??;
        let scope = record.summary;
        if scope.service_key != prior.service_key
            || !managed(&scope)
            || !matches!(
                scope.process_status,
                ProcessStatus::Running | ProcessStatus::Unknown | ProcessStatus::Stopped
            )
        {
            return None;
        }
        let launch = self.registry.get_launch(&scope.scope_id).ok()??;
        launch.log_file_id.as_ref()?;
        let file = self.registered_log(&scope, &launch, true)?;
        if !self.scope_exited(&scope, &launch, record.pid_start_time) {
            return None;
        }
        let metadata = file.metadata().ok()?;
        let stamp = Stamp {
            modified: metadata.modified().ok()?,
            bytes: metadata.len(),
        };
        Some(action(&scope, file, stamp))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    bytes: u64,
}

fn normal_path(path: &Path) -> bool {
    path.is_absolute()
        && path.components().all(|component| match component {
            #[cfg(windows)]
            Component::Prefix(prefix) => matches!(
                prefix.kind(),
                std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
            ),
            Component::RootDir | Component::Normal(_) => true,
            _ => false,
        })
}
