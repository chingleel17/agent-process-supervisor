//! POSIX 程序邊界：以獨立 session 與可複驗的程序群組管理服務。

#[cfg(target_os = "linux")]
use std::fs;
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use agent_proc_core::evidence::Evidence;
use agent_proc_core::traits::{ProcessBackend, SpawnRequest, SpawnedProcess};
use agent_proc_core::types::{BoundaryQuality, BoundaryReference, ProcessIdentity, ProcessStatus};
use agent_proc_core::{CoreError, ErrorCode};

use crate::observer::PosixObserver;

#[cfg(target_os = "linux")]
#[path = "linux_backend.rs"]
mod linux;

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
        if let Evidence::Present(observed) = PosixObserver.observe(identity.pid).start_time
            && observed != start
        {
            return Err(error(ErrorCode::IdentityUnverified, "root PID 已被重用"));
        }
        let in_group: Vec<_> = list
            .iter()
            .filter(|member| member.pgid == pgid && !member.zombie)
            .collect();
        if in_group.is_empty() {
            return Ok(false);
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
            if root.pgid != pgid || observed != Evidence::Present(start) {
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

impl ProcessBackend for PosixBackend {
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
        let mut command = command_for(request, program, args, &log)?;

        #[cfg(target_os = "linux")]
        let cgroup = self
            .cgroup_parent
            .as_ref()
            .and_then(|parent| linux::prepare(parent).ok());
        #[cfg(target_os = "linux")]
        let cgroup_fd = cgroup.as_ref().map(|(_, file)| file.as_raw_fd());
        // fork 後只執行 libc 的 async-signal-safe 呼叫；cgroup 的 fd 在 exec 時自動關閉。
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                if let Some(fd) = cgroup_fd {
                    linux::join_child(fd)?;
                }
                Ok(())
            });
        }
        let child = command.spawn();
        #[cfg(target_os = "linux")]
        let mut child = child;
        #[cfg(target_os = "linux")]
        let fallback_used = child.is_err() && cgroup.is_some();
        #[cfg(target_os = "linux")]
        if fallback_used {
            if let Some((path, _)) = &cgroup {
                let _ = fs::remove_dir(path);
            }
            let mut fallback = command_for(request, program, args, &log)?;
            unsafe {
                fallback.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            child = fallback.spawn();
        }
        let child = child.map_err(|cause| system_error("啟動服務失敗", cause))?;
        let pid = child.id();
        // 不保留 Child；daemon／client 離開不會停止服務。
        drop(child);
        let mut start_time = None;
        for _ in 0..50 {
            if let Evidence::Present(value) = PosixObserver.observe(pid).start_time {
                start_time = Some(value);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let start_time = start_time.ok_or_else(|| {
            error(
                ErrorCode::IdentityUnverified,
                "啟動後無法讀取 root start time",
            )
        })?;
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
