//! POSIX 程序邊界：以獨立 session 與可複驗的程序群組管理服務。

#[cfg(target_os = "linux")]
use std::fs;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use agent_proc_core::evidence::Evidence;
use agent_proc_core::traits::{ProcessBackend, SpawnRequest, SpawnedProcess};
use agent_proc_core::types::{BoundaryQuality, BoundaryReference, ProcessIdentity, ProcessStatus};
use agent_proc_core::{CoreError, ErrorCode};

use crate::observer::PosixObserver;

#[cfg(target_os = "linux")]
#[path = "linux_backend.rs"]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{kill_user_processes, user_linger};

/// 包含建立時間，避免檔案系統重用 inode 時把替代檔誤認為原日誌。
pub fn log_file_identity(file: &File) -> io::Result<String> {
    let metadata = file.metadata()?;
    let birth = metadata
        .created()?
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    Ok(format!(
        "unix:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        birth.as_nanos()
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Member {
    pub pid: u32,
    pub pgid: i64,
    pub session: i64,
    #[cfg(target_os = "linux")]
    pub start_time: u64,
    pub zombie: bool,
}

#[cfg(target_os = "linux")]
use linux::members;

#[cfg(not(target_os = "linux"))]
pub(crate) fn members(pgid: i64) -> io::Result<Vec<Member>> {
    use std::process::Command;
    let output = Command::new("ps")
        .args(["-axo", "pid=,pgid=,stat="])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("ps 無法盤點程序"));
    }
    let mut result = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let parts: Vec<_> = line.split_whitespace().collect();
        if parts.len() != 3 {
            return Err(io::Error::other("ps 輸出格式無法辨識"));
        }
        let member_pgid: i64 = parts[1].parse().map_err(io::Error::other)?;
        if member_pgid != pgid || parts[2].starts_with('Z') {
            continue;
        }
        let pid: u32 = parts[0].parse().map_err(io::Error::other)?;
        let pid_t = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
        // macOS 的 ps sess 欄其實是核心 session 指標；用 getsid 取得真正的 SID。
        let session = unsafe { libc::getsid(pid_t) };
        if session < 0 {
            let cause = io::Error::last_os_error();
            if cause.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(cause);
        }
        result.push(Member {
            pid,
            pgid: member_pgid,
            session: i64::from(session),
            zombie: false,
        });
    }
    Ok(result)
}

fn error(code: ErrorCode, message: impl Into<String>) -> CoreError {
    CoreError {
        code,
        message: message.into(),
    }
}

fn system_error(context: &str, cause: io::Error) -> CoreError {
    error(ErrorCode::BoundaryDegraded, format!("{context}：{cause}"))
}

pub struct PosixBackend {
    grace: Duration,
    #[cfg(target_os = "linux")]
    cgroup_parent: Option<std::path::PathBuf>,
}

impl PosixBackend {
    pub fn new(grace: Duration) -> Self {
        Self {
            grace,
            #[cfg(target_os = "linux")]
            cgroup_parent: linux::delegated_parent(),
        }
    }

    /// 指定已委派的子樹；None 可用於驗證沒有委派時的降級路徑。
    #[cfg(target_os = "linux")]
    pub fn with_cgroup_parent(grace: Duration, parent: Option<std::path::PathBuf>) -> Self {
        Self {
            grace,
            cgroup_parent: parent,
        }
    }

    fn group_state(
        &self,
        pgid: i64,
        start: u64,
        identity: &ProcessIdentity,
    ) -> Result<bool, CoreError> {
        if pgid <= 1
            || pgid != i64::from(identity.pid)
            || start == 0
            || start != identity.start_time
        {
            return Err(error(
                ErrorCode::IdentityUnverified,
                "程序群組與 root 識別不符",
            ));
        }
        #[cfg(target_os = "linux")]
        let list = members().map_err(|cause| system_error("盤點程序群組失敗", cause))?;
        #[cfg(not(target_os = "linux"))]
        let list = members(pgid).map_err(|cause| system_error("盤點程序群組失敗", cause))?;
        let in_group: Vec<_> = list
            .iter()
            .filter(|member| member.pgid == pgid && !member.zombie)
            .collect();
        // 程序群組已無成員即代表服務全部結束；此後 root PID 被無關程序重用不影響結論，
        // 呼叫端停止時仍會另行回報 PID 重用且絕不碰觸該程序。
        if in_group.is_empty() {
            return Ok(false);
        }
        if let Evidence::Present(observed) = PosixObserver.observe(identity.pid).start_time
            && observed != start
        {
            return Err(error(ErrorCode::IdentityUnverified, "root PID 已被重用"));
        }
        if in_group.iter().any(|member| member.session != pgid) {
            return Err(error(
                ErrorCode::IdentityUnverified,
                "程序群組 session 不符",
            ));
        }
        if let Some(root) = list.iter().find(|member| member.pid == identity.pid) {
            // root 仍佔用 PID 時，observer 必須證明其啟動時間相符；不可只憑 pgid。
            let observed = PosixObserver.observe(identity.pid).start_time;
            #[cfg(target_os = "linux")]
            let root_matches = root.start_time == start
                && (observed == Evidence::Present(start)
                    || observed
                        == Evidence::Missing(
                            agent_proc_core::evidence::MissingReason::ProcessExited,
                        ));
            #[cfg(not(target_os = "linux"))]
            let root_matches = observed == Evidence::Present(start);
            if root.pgid != pgid || !root_matches {
                return Err(error(
                    ErrorCode::IdentityUnverified,
                    "root PID 已被重用或無法驗證",
                ));
            }
        }
        Ok(true)
    }

    fn signal_group(&self, pgid: i64, signal: libc::c_int) -> Result<(), CoreError> {
        if pgid <= 1 || pgid > i64::from(libc::pid_t::MAX) {
            return Err(error(
                ErrorCode::IdentityUnverified,
                "拒絕對無效 pgid 送訊號",
            ));
        }
        if unsafe { libc::killpg(pgid as libc::pid_t, signal) } != 0 {
            let cause = io::Error::last_os_error();
            if cause.raw_os_error() != Some(libc::ESRCH) {
                return Err(system_error("傳送程序群組訊號失敗", cause));
            }
        }
        Ok(())
    }

    fn stop_group(
        &self,
        pgid: i64,
        start: u64,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        if !self.group_state(pgid, start, identity)? {
            return Ok(());
        }
        self.signal_group(pgid, libc::SIGTERM)?;
        let deadline = Instant::now() + self.grace;
        loop {
            if !self.group_state(pgid, start, identity)? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(
                Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
        // 再次驗證，避免在等待期間程序群組消失後重用其識別。
        if self.group_state(pgid, start, identity)? {
            self.signal_group(pgid, libc::SIGKILL)?;
        }
        for _ in 0..50 {
            if !self.group_state(pgid, start, identity)? {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(error(
            ErrorCode::CleanupIncomplete,
            "停止後程序群組仍有存活成員",
        ))
    }
}

fn command_for(
    request: &SpawnRequest,
    program: &str,
    args: &[String],
    log: &File,
) -> Result<Command, CoreError> {
    let stderr = log
        .try_clone()
        .map_err(|cause| system_error("複製日誌 handle 失敗", cause))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(&request.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            log.try_clone()
                .map_err(|cause| system_error("複製日誌 handle 失敗", cause))?,
        ))
        .stderr(Stdio::from(stderr));
    Ok(command)
}

fn spawn_identified(
    mut command: Command,
    #[cfg(target_os = "linux")] cgroup_fd: Option<libc::c_int>,
    observe_start: impl FnOnce(u32) -> Option<u64>,
) -> Result<(Child, u64), CoreError> {
    let (mut parent, child_channel) =
        UnixStream::pair().map_err(|cause| system_error("建立啟動握手通道失敗", cause))?;
    let parent_fd = parent.as_raw_fd();
    let child_fd = child_channel.as_raw_fd();
    // spawn 會等待 exec；由另一條執行緒呼叫，父執行緒才能在 exec 前讀取身分並放行。
    // pre_exec 只使用 close、setsid、getpid、read、write 及既有的 cgroup write。
    unsafe {
        command.pre_exec(move || {
            libc::close(parent_fd);
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            if let Some(fd) = cgroup_fd {
                linux::join_child(fd)?;
            }
            let pid = libc::getpid();
            if libc::write(child_fd, (&raw const pid).cast(), size_of::<libc::pid_t>())
                != size_of::<libc::pid_t>() as isize
            {
                return Err(io::Error::last_os_error());
            }
            let mut release = 0u8;
            if libc::read(child_fd, (&raw mut release).cast(), 1) != 1 || release != 1 {
                return Err(io::Error::from_raw_os_error(libc::EPIPE));
            }
            Ok(())
        });
    }
    thread::scope(|scope| {
        let worker = scope.spawn(move || {
            let result = command.spawn();
            // exec 失敗時關閉通道，讓父執行緒的 read_exact 不會永遠等待。
            drop(child_channel);
            result
        });
        let identified = (|| -> io::Result<u64> {
            let mut pid_bytes = [0u8; size_of::<libc::pid_t>()];
            parent.read_exact(&mut pid_bytes)?;
            let pid = libc::pid_t::from_ne_bytes(pid_bytes);
            if pid <= 1 {
                return Err(io::Error::other("子程序回報的 PID 無效"));
            }
            let Some(start) = observe_start(pid as u32) else {
                return Err(io::Error::other("啟動前無法讀取 root start time"));
            };
            if start == 0 {
                return Err(io::Error::other("root start time 無效"));
            }
            parent.write_all(&[1])?;
            Ok(start)
        })();
        if identified.is_err() {
            // EOF 讓尚未 exec 的子程序直接失敗，不能遺留未確認身分的服務。
            let _ = parent.shutdown(Shutdown::Write);
        }
        let spawned = worker.join().expect("啟動執行緒不應 panic");
        match (identified, spawned) {
            (Ok(start), Ok(child)) => Ok((child, start)),
            (Err(cause), Ok(mut child)) => {
                // 只對本次新建且仍由 Child 持有 PID 的 session 送訊號。
                let signaled = unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
                let signal_error = (signaled != 0).then(io::Error::last_os_error);
                let waited = child.wait();
                if let Some(problem) =
                    signal_error.filter(|err| err.raw_os_error() != Some(libc::ESRCH))
                {
                    return Err(error(
                        ErrorCode::CleanupIncomplete,
                        format!("回收新建程序群組失敗：{problem}"),
                    ));
                }
                if let Err(problem) = waited {
                    return Err(error(
                        ErrorCode::CleanupIncomplete,
                        format!("回收 root 失敗：{problem}"),
                    ));
                }
                Err(error(
                    ErrorCode::IdentityUnverified,
                    format!("啟動身分握手失敗：{cause}"),
                ))
            }
            (Err(cause), Err(spawn_error)) if cause.kind() == io::ErrorKind::UnexpectedEof => {
                Err(system_error("啟動服務失敗", spawn_error))
            }
            (Err(cause), Err(_)) => Err(error(
                ErrorCode::IdentityUnverified,
                format!("啟動身分握手失敗：{cause}"),
            )),
            (Ok(_), Err(cause)) => Err(system_error("啟動服務失敗", cause)),
        }
    })
}

impl ProcessBackend for PosixBackend {
    /// 直接以群組／cgroup 即時狀態驗證停止權；不經 `inspect`，避免錯誤被轉成 UNKNOWN 而失去原因。
    fn validate_stop(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        let alive = match boundary {
            BoundaryReference::ProcessGroup {
                pgid,
                root_start_time,
            } => self.group_state(*pgid, *root_start_time, identity)?,
            #[cfg(target_os = "linux")]
            BoundaryReference::LinuxCgroup { path } => {
                linux::state(self.cgroup_parent.as_deref(), path, identity)?
            }
            _ => {
                return Err(error(
                    ErrorCode::IdentityUnverified,
                    "不支援的 POSIX boundary",
                ));
            }
        };
        if alive {
            Ok(())
        } else {
            Err(error(
                ErrorCode::PolicyDenied,
                "程序邊界內已無存活成員，沒有可停止的對象",
            ))
        }
    }

    fn members(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<Vec<ProcessIdentity>, CoreError> {
        match boundary {
            BoundaryReference::ProcessGroup {
                pgid,
                root_start_time,
            } => {
                if !self.group_state(*pgid, *root_start_time, identity)? {
                    return Ok(Vec::new());
                }
                #[cfg(target_os = "linux")]
                let list = members().map_err(|cause| system_error("盤點程序群組失敗", cause))?;
                #[cfg(not(target_os = "linux"))]
                let list =
                    members(*pgid).map_err(|cause| system_error("盤點程序群組失敗", cause))?;
                let mut verified = Vec::new();
                for member in list.into_iter().filter(|member| {
                    member.pgid == *pgid && member.session == *pgid && !member.zombie
                }) {
                    #[cfg(target_os = "linux")]
                    let start_time = member.start_time;
                    #[cfg(not(target_os = "linux"))]
                    let start_time = match PosixObserver.observe(member.pid).start_time {
                        Evidence::Present(time) => time,
                        Evidence::Missing(_) => continue,
                    };
                    if start_time >= identity.start_time {
                        verified.push(ProcessIdentity {
                            domain: identity.domain.clone(),
                            pid: member.pid,
                            start_time,
                        });
                    }
                }
                Ok(verified)
            }
            #[cfg(target_os = "linux")]
            BoundaryReference::LinuxCgroup { path } => {
                linux::verified_members(self.cgroup_parent.as_deref(), path, identity)
            }
            _ => Err(error(
                ErrorCode::IdentityUnverified,
                "不支援的 POSIX boundary",
            )),
        }
    }

    fn spawn(&self, request: &SpawnRequest) -> Result<SpawnedProcess, CoreError> {
        let (program, args) = request
            .argv
            .split_first()
            .ok_or_else(|| error(ErrorCode::InvalidRequest, "argv 不可為空"))?;
        let log = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&request.log_path)
            .map_err(|cause| system_error("建立專屬日誌失敗", cause))?;
        // stdout、stderr 與繼承它們的後代共用同一開檔描述；最後一個關閉時才釋放鎖。
        log.try_lock()
            .map_err(|cause| system_error("無法保護執行中的日誌", cause.into()))?;
        let log_file_id = log_file_identity(&log).ok();
        let command = command_for(request, program, args, &log)?;

        #[cfg(target_os = "linux")]
        let cgroup = self
            .cgroup_parent
            .as_ref()
            .and_then(|parent| linux::prepare(parent).ok());
        #[cfg(target_os = "linux")]
        let cgroup_fd = cgroup.as_ref().map(|(_, file)| file.as_raw_fd());
        let child = spawn_identified(
            command,
            #[cfg(target_os = "linux")]
            cgroup_fd,
            |pid| match PosixObserver.observe(pid).start_time {
                Evidence::Present(start) => Some(start),
                Evidence::Missing(_) => None,
            },
        );
        #[cfg(target_os = "linux")]
        let mut child = child;
        #[cfg(target_os = "linux")]
        let fallback_used = cgroup.is_some()
            && child
                .as_ref()
                .is_err_and(|cause| cause.code == ErrorCode::BoundaryDegraded);
        #[cfg(target_os = "linux")]
        if fallback_used {
            if let Some((path, _)) = &cgroup {
                let _ = fs::remove_dir(path);
            }
            let fallback = command_for(request, program, args, &log)?;
            child = spawn_identified(fallback, None, |pid| {
                match PosixObserver.observe(pid).start_time {
                    Evidence::Present(start) => Some(start),
                    Evidence::Missing(_) => None,
                }
            });
        }
        let (child, start_time) = match child {
            Ok(spawned) => spawned,
            Err(cause) => {
                #[cfg(target_os = "linux")]
                if let Some((path, _)) = &cgroup {
                    let _ = fs::remove_dir(path);
                }
                return Err(cause);
            }
        };
        let pid = child.id();
        // daemon 不持有停止權，但仍需回收直屬子程序的殭屍；wait 不會停止服務。
        thread::spawn(move || {
            let mut child = child;
            let _ = child.wait();
        });
        let identity = ProcessIdentity {
            domain: request.service_key.domain.clone(),
            pid,
            start_time,
        };
        #[cfg(target_os = "linux")]
        let (boundary, quality) = if let Some((path, _)) = cgroup.filter(|_| !fallback_used) {
            (
                BoundaryReference::LinuxCgroup {
                    path: path.to_string_lossy().into_owned(),
                },
                if linux::persistence_unverified() {
                    BoundaryQuality::Unverified
                } else {
                    BoundaryQuality::Verified
                },
            )
        } else {
            (
                BoundaryReference::ProcessGroup {
                    pgid: i64::from(pid),
                    root_start_time: start_time,
                },
                if linux::persistence_unverified() {
                    BoundaryQuality::Unverified
                } else {
                    BoundaryQuality::Degraded
                },
            )
        };
        #[cfg(not(target_os = "linux"))]
        let (boundary, quality) = (
            BoundaryReference::ProcessGroup {
                pgid: i64::from(pid),
                root_start_time: start_time,
            },
            BoundaryQuality::Degraded,
        );
        Ok(SpawnedProcess {
            identity,
            boundary,
            boundary_quality: quality,
            log_file_id,
        })
    }

    fn inspect(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        let alive = match boundary {
            BoundaryReference::ProcessGroup {
                pgid,
                root_start_time,
            } => self.group_state(*pgid, *root_start_time, identity),
            #[cfg(target_os = "linux")]
            BoundaryReference::LinuxCgroup { path } => {
                linux::state(self.cgroup_parent.as_deref(), path, identity)
            }
            _ => {
                return Err(error(
                    ErrorCode::IdentityUnverified,
                    "不支援的 POSIX boundary",
                ));
            }
        };
        match alive {
            Ok(true) => Ok(ProcessStatus::Running),
            Ok(false) => Ok(ProcessStatus::Stopped),
            Err(_) => Ok(ProcessStatus::Unknown),
        }
    }

    fn terminate(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        match boundary {
            BoundaryReference::ProcessGroup {
                pgid,
                root_start_time,
            } => self.stop_group(*pgid, *root_start_time, identity),
            #[cfg(target_os = "linux")]
            BoundaryReference::LinuxCgroup { path } => {
                linux::stop(self.cgroup_parent.as_deref(), path, identity, self.grace)
            }
            _ => Err(error(
                ErrorCode::IdentityUnverified,
                "不支援的 POSIX boundary",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn unverified_start_never_executes_child() {
        let pid = Cell::new(0);
        let mut command = Command::new("sh");
        command.args(["-c", "exit 0"]);
        let result = spawn_identified(
            command,
            #[cfg(target_os = "linux")]
            None,
            |child_pid| {
                pid.set(child_pid);
                None
            },
        );
        assert!(matches!(
            result,
            Err(CoreError {
                code: ErrorCode::IdentityUnverified,
                ..
            })
        ));
        assert!(pid.get() > 1);
        assert_eq!(unsafe { libc::kill(pid.get() as libc::pid_t, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }
}
