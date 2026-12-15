//! Linux cgroup v2 委派、程序盤點與登出保留能力探測。

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_proc_core::evidence::Evidence;
use agent_proc_core::types::ProcessIdentity;
use agent_proc_core::{CoreError, ErrorCode};

use super::{Member, error};
use crate::observer::PosixObserver;

static NEXT_CGROUP: AtomicU64 = AtomicU64::new(0);

fn parse_stat(stat: &str) -> io::Result<Member> {
    let (_, rest) = stat
        .rsplit_once(')')
        .ok_or_else(|| io::Error::other("stat 格式錯誤"))?;
    let parts: Vec<_> = rest.split_whitespace().collect();
    if parts.len() < 20 {
        return Err(io::Error::other("stat 欄位不足"));
    }
    Ok(Member {
        pid: stat
            .split_once(' ')
            .ok_or_else(|| io::Error::other("stat PID 缺失"))?
            .0
            .parse()
            .map_err(io::Error::other)?,
        zombie: parts[0] == "Z" || parts[0] == "X",
        pgid: parts[2].parse().map_err(io::Error::other)?,
        session: parts[3].parse().map_err(io::Error::other)?,
        start_time: parts[19].parse().map_err(io::Error::other)?,
    })
}

fn process_disappeared(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

pub(super) fn members() -> io::Result<Vec<Member>> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        match fs::read_to_string(entry.path().join("stat")) {
            Ok(stat) => found.push(parse_stat(&stat)?),
            Err(cause) if process_disappeared(&cause) => {}
            Err(cause) => return Err(cause),
        }
    }
    Ok(found)
}

pub(super) fn delegated_parent() -> Option<PathBuf> {
    // 只採用標準 cgroup2 掛載點；未知的 mount namespace 保守退回程序群組。
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").ok()?;
    if !mountinfo.lines().any(|line| {
        line.split_once(" - ")
            .is_some_and(|(_, fs)| fs.starts_with("cgroup2 "))
            && line.split_whitespace().nth(4) == Some("/sys/fs/cgroup")
    }) {
        return None;
    }
    let cgroup = fs::read_to_string("/proc/self/cgroup").ok()?;
    let relative = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    if relative.split('/').any(|component| component == "..") {
        return None;
    }
    let parent = Path::new("/sys/fs/cgroup").join(relative.trim_start_matches('/'));
    // 嘗試建立並刪除子樹，比單純檢查可寫位元更接近實際委派能力。
    let probe = parent.join(format!("agent-proc-probe-{}", std::process::id()));
    fs::create_dir(&probe).ok()?;
    let writable = OpenOptions::new()
        .write(true)
        .open(probe.join("cgroup.procs"))
        .is_ok();
    let _ = fs::remove_dir(&probe);
    writable.then_some(parent)
}

pub(super) fn prepare(parent: &Path) -> io::Result<(PathBuf, File)> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let number = NEXT_CGROUP.fetch_add(1, Ordering::Relaxed);
    let path = parent.join(format!(
        "agent-proc-{}-{stamp}-{number}",
        std::process::id()
    ));
    fs::create_dir(&path)?;
    match OpenOptions::new()
        .write(true)
        .open(path.join("cgroup.procs"))
    {
        Ok(file) => Ok((path, file)),
        Err(cause) => {
            let _ = fs::remove_dir(&path);
            Err(cause)
        }
    }
}

pub(super) fn join_child(fd: libc::c_int) -> io::Result<()> {
    let mut digits = [0u8; 20];
    let mut pid = unsafe { libc::getpid() } as u32;
    let mut index = digits.len();
    loop {
        index -= 1;
        digits[index] = b'0' + (pid % 10) as u8;
        pid /= 10;
        if pid == 0 {
            break;
        }
    }
    let bytes = &digits[index..];
    let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    if written != bytes.len() as isize {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn checked_path(parent: Option<&Path>, raw: &str) -> Result<PathBuf, CoreError> {
    let parent =
        parent.ok_or_else(|| error(ErrorCode::IdentityUnverified, "無法確認 cgroup 委派子樹"))?;
    let path = Path::new(raw);
    if !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("agent-proc-"))
        || path.parent() != Some(parent)
    {
        return Err(error(
            ErrorCode::IdentityUnverified,
            "cgroup 路徑不在委派子樹",
        ));
    }
    if path.exists()
        && fs::canonicalize(path)
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            != fs::canonicalize(parent).ok()
    {
        return Err(error(ErrorCode::IdentityUnverified, "cgroup 實際路徑不符"));
    }
    Ok(path.to_path_buf())
}

fn cgroup_members(path: &Path) -> io::Result<Vec<Member>> {
    let mut all = Vec::new();
    for line in fs::read_to_string(path.join("cgroup.procs"))?.lines() {
        let pid: u32 = line.parse().map_err(io::Error::other)?;
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => all.push(parse_stat(&stat)?),
            Err(cause) if process_disappeared(&cause) => {}
            Err(cause) => return Err(cause),
        }
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            all.extend(cgroup_members(&entry.path())?);
        }
    }
    Ok(all)
}

pub(super) fn verified_members(
    parent: Option<&Path>,
    raw: &str,
    identity: &ProcessIdentity,
) -> Result<Vec<ProcessIdentity>, CoreError> {
    if !state(parent, raw, identity)? {
        return Ok(Vec::new());
    }
    let path = checked_path(parent, raw)?;
    let list = cgroup_members(&path)
        .map_err(|cause| error(ErrorCode::BoundaryDegraded, cause.to_string()))?;
    Ok(list
        .into_iter()
        .filter(|member| !member.zombie && member.start_time >= identity.start_time)
        .map(|member| ProcessIdentity {
            domain: identity.domain.clone(),
            pid: member.pid,
            start_time: member.start_time,
        })
        .collect())
}

fn signal_members(path: &Path, signal: libc::c_int) -> Result<(), CoreError> {
    let list = cgroup_members(path)
        .map_err(|cause| error(ErrorCode::BoundaryDegraded, cause.to_string()))?;
    for member in list.into_iter().filter(|member| !member.zombie) {
        if cgroup_members(path)
            .map_err(|cause| error(ErrorCode::BoundaryDegraded, cause.to_string()))?
            .iter()
            .any(|current| current.pid == member.pid && current.start_time == member.start_time)
            && unsafe { libc::kill(member.pid as libc::pid_t, signal) } != 0
        {
            let cause = io::Error::last_os_error();
            if cause.raw_os_error() != Some(libc::ESRCH) {
                return Err(error(
                    ErrorCode::CleanupIncomplete,
                    format!("cgroup 成員訊號失敗：{cause}"),
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn state(
    parent: Option<&Path>,
    raw: &str,
    identity: &ProcessIdentity,
) -> Result<bool, CoreError> {
    if identity.pid <= 1 || identity.start_time == 0 {
        return Err(error(ErrorCode::IdentityUnverified, "root 識別無效"));
    }
    let path = checked_path(parent, raw)?;
    let list = match cgroup_members(&path) {
        Ok(list) => list,
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(cause) => {
            return Err(error(
                ErrorCode::BoundaryDegraded,
                format!("盤點 cgroup 失敗：{cause}"),
            ));
        }
    };
    let live: Vec<_> = list.iter().filter(|member| !member.zombie).collect();
    if live.is_empty() {
        return Ok(false);
    }
    if live
        .iter()
        .any(|member| member.start_time < identity.start_time)
    {
        return Err(error(ErrorCode::IdentityUnverified, "cgroup 成員早於 root"));
    }
    if let Some(root) = list.iter().find(|member| member.pid == identity.pid) {
        let observed = PosixObserver.observe(identity.pid).start_time;
        if root.start_time != identity.start_time
            || (observed != Evidence::Present(identity.start_time)
                && observed
                    != Evidence::Missing(agent_proc_core::evidence::MissingReason::ProcessExited))
        {
            return Err(error(
                ErrorCode::IdentityUnverified,
                "cgroup root PID 已重用",
            ));
        }
    } else {
        if let Ok(stat) = fs::read_to_string(format!("/proc/{}/stat", identity.pid))
            && parse_stat(&stat)
                .map_err(|cause| error(ErrorCode::IdentityUnverified, cause.to_string()))?
                .start_time
                != identity.start_time
        {
            return Err(error(
                ErrorCode::IdentityUnverified,
                "cgroup root PID 已被其他程序重用",
            ));
        }
        if live.iter().any(|member| {
            member.pgid == i64::from(identity.pid) && member.session != i64::from(identity.pid)
        }) {
            return Err(error(
                ErrorCode::IdentityUnverified,
                "cgroup 成員 session 不符",
            ));
        }
    }
    Ok(true)
}

pub(super) fn stop(
    parent: Option<&Path>,
    raw: &str,
    identity: &ProcessIdentity,
    grace: Duration,
) -> Result<(), CoreError> {
    if !state(parent, raw, identity)? {
        if let Ok(path) = checked_path(parent, raw) {
            let _ = fs::remove_dir(path);
        }
        return Ok(());
    }
    let path = checked_path(parent, raw)?;
    // 只對已盤點且仍位於同一 cgroup 的成員送 SIGTERM；脫離群組者仍由 cgroup.kill 收尾。
    signal_members(&path, libc::SIGTERM)?;
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if !state(parent, raw, identity)? {
            let _ = fs::remove_dir(&path);
            return Ok(());
        }
        thread::sleep(
            Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    if state(parent, raw, identity)? {
        match fs::write(path.join("cgroup.kill"), b"1") {
            Ok(()) => {}
            Err(cause)
                if cause.kind() == io::ErrorKind::NotFound
                    || cause.raw_os_error() == Some(libc::EOPNOTSUPP) =>
            {
                // Linux 5.14 以前沒有 cgroup.kill；逐一複驗並傳送 SIGKILL。
                signal_members(&path, libc::SIGKILL)?;
            }
            Err(cause) => {
                return Err(error(
                    ErrorCode::CleanupIncomplete,
                    format!("cgroup.kill 失敗：{cause}"),
                ));
            }
        }
    }
    for _ in 0..50 {
        if !state(parent, raw, identity)? {
            let _ = fs::remove_dir(&path);
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(error(
        ErrorCode::CleanupIncomplete,
        "cgroup 停止後仍有存活成員",
    ))
}

fn login_property(path: &str, interface: &str, property: &str) -> Option<bool> {
    let output = std::process::Command::new("busctl")
        .args([
            "--timeout=1s",
            "get-property",
            "org.freedesktop.login1",
            path,
            interface,
            property,
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    match std::str::from_utf8(&output.stdout).ok()?.trim() {
        "b true" => Some(true),
        "b false" => Some(false),
        _ => None,
    }
}

pub fn kill_user_processes() -> Option<bool> {
    login_property(
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        "KillUserProcesses",
    )
}

pub fn user_linger() -> Option<bool> {
    let uid = unsafe { libc::getuid() };
    login_property(
        &format!("/org/freedesktop/login1/user/_{uid}"),
        "org.freedesktop.login1.User",
        "Linger",
    )
}

pub(super) fn persistence_unverified() -> bool {
    // linger 保留 user manager，不能證明服務不在登入 session scope 內。
    kill_user_processes() != Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stat_after_parenthesis_in_comm() {
        let mut fields = vec!["0"; 20];
        fields[0] = "S";
        fields[2] = "123";
        fields[3] = "123";
        fields[19] = "456";
        let stat = format!("123 (a ) name) {}", fields.join(" "));
        let member = parse_stat(&stat).unwrap();
        assert_eq!(
            (member.pid, member.pgid, member.session, member.start_time),
            (123, 123, 123, 456)
        );
    }

    #[test]
    fn vanished_proc_entry_is_not_a_failed_group_inventory() {
        assert!(process_disappeared(&io::Error::from(
            io::ErrorKind::NotFound
        )));
        assert!(process_disappeared(&io::Error::from_raw_os_error(
            libc::ESRCH
        )));
        assert!(!process_disappeared(&io::Error::from_raw_os_error(
            libc::EACCES
        )));
    }
}
