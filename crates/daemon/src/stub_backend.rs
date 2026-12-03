//! 無保留保證的暫代 ProcessBackend（tasks 3.6b），第 5 組完成後由真實 backend 取代。
//!
//! `spawn` 的 `boundary_quality` 永遠是 `Unverified`，呼叫端必須同時標示
//! `ErrorCode::PersistenceUnverified`（PERSISTENCE_UNVERIFIED），不可據此授予
//! 已驗證邊界的停止權。這個 backend 只可停止同一實例仍持有的子程序。

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

use agent_proc_core::{
    BoundaryQuality, BoundaryReference, CoreError, ErrorCode, ProcessBackend, ProcessIdentity,
    ProcessStatus, SpawnRequest, SpawnedProcess,
};

struct TrackedProcess {
    child: Child,
    identity: ProcessIdentity,
    boundary: BoundaryReference,
}

/// 日誌路徑由每次 `SpawnRequest` 提供；drop 不會停止已啟動的程序。
pub struct StubBackend {
    children: Mutex<HashMap<u32, TrackedProcess>>,
}

impl StubBackend {
    /// 每次成功啟動都必須連同 `Unverified` 品質向呼叫端顯示此警示。
    pub const PERSISTENCE_WARNING: ErrorCode = ErrorCode::PersistenceUnverified;

    pub fn new() -> Self {
        Self {
            children: Mutex::new(HashMap::new()),
        }
    }
}

impl ProcessBackend for StubBackend {
    fn members(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<Vec<ProcessIdentity>, CoreError> {
        Ok(
            if self.inspect(boundary, identity)? == ProcessStatus::Running {
                vec![identity.clone()]
            } else {
                Vec::new()
            },
        )
    }

    fn spawn(&self, request: &SpawnRequest) -> Result<SpawnedProcess, CoreError> {
        let (program, args) = request.argv.split_first().ok_or_else(|| CoreError {
            code: ErrorCode::StartFailed,
            message: "啟動命令不得為空".into(),
        })?;
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let stdout = options.open(&request.log_path).map_err(start_error)?;
        let stderr = stdout.try_clone().map_err(start_error)?;
        let mut child = Command::new(program)
            .args(args)
            .current_dir(&request.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .map_err(start_error)?;

        let pid = child.id();
        let start_time = match process_start_time(pid) {
            Ok(Some(time)) => time,
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CoreError {
                    code: ErrorCode::IdentityUnverified,
                    message: "啟動後無法取得程序建立時間".into(),
                });
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(identity_error(error));
            }
        };
        let identity = ProcessIdentity {
            domain: request.service_key.domain.clone(),
            pid,
            start_time,
        };
        let boundary = BoundaryReference::Stub {
            root_start_time: start_time,
        };
        let mut children = match self.children.lock() {
            Ok(children) => children,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CoreError {
                    code: ErrorCode::IdentityUnverified,
                    message: "程序追蹤狀態無法存取".into(),
                });
            }
        };
        children.insert(
            pid,
            TrackedProcess {
                child,
                identity: identity.clone(),
                boundary: boundary.clone(),
            },
        );
        Ok(SpawnedProcess {
            identity,
            boundary,
            boundary_quality: BoundaryQuality::Unverified,
            log_file_id: None,
        })
    }

    fn inspect(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        let mut children = self.children.lock().map_err(|_| CoreError {
            code: ErrorCode::IdentityUnverified,
            message: "程序追蹤狀態無法存取".into(),
        })?;
        let Some(tracked) = children.get_mut(&identity.pid) else {
            return Ok(ProcessStatus::Unknown);
        };
        if tracked.identity != *identity || tracked.boundary != *boundary {
            return Ok(ProcessStatus::Stopped);
        }
        if tracked.child.try_wait().map_err(identity_error)?.is_some() {
            return Ok(ProcessStatus::Stopped);
        }
        match process_start_time(identity.pid) {
            Ok(Some(time)) if time == identity.start_time => Ok(ProcessStatus::Running),
            Ok(_) => Ok(ProcessStatus::Stopped),
            Err(_) => Ok(ProcessStatus::Unknown),
        }
    }

    fn terminate(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        let mut children = self.children.lock().map_err(|_| CoreError {
            code: ErrorCode::IdentityUnverified,
            message: "程序追蹤狀態無法存取".into(),
        })?;
        let tracked = children.get_mut(&identity.pid).ok_or_else(|| CoreError {
            code: ErrorCode::PolicyDenied,
            message: "此 backend 未啟動指定程序".into(),
        })?;
        if tracked.identity != *identity || tracked.boundary != *boundary {
            return Err(CoreError {
                code: ErrorCode::IdentityUnverified,
                message: "程序身分或暫代邊界不相符".into(),
            });
        }
        if tracked.child.try_wait().map_err(identity_error)?.is_some() {
            return Ok(());
        }
        if process_start_time(identity.pid).map_err(identity_error)? != Some(identity.start_time) {
            return Err(CoreError {
                code: ErrorCode::IdentityUnverified,
                message: "程序建立時間不相符，拒絕停止".into(),
            });
        }
        tracked.child.kill().map_err(identity_error)?;
        tracked.child.wait().map_err(identity_error)?;
        Ok(())
    }
}

fn start_error(error: io::Error) -> CoreError {
    CoreError {
        code: ErrorCode::StartFailed,
        message: error.to_string(),
    }
}

fn identity_error(error: io::Error) -> CoreError {
    CoreError {
        code: ErrorCode::IdentityUnverified,
        message: error.to_string(),
    }
}

#[cfg(windows)]
fn process_start_time(pid: u32) -> io::Result<Option<u64>> {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetProcessTimes(
            handle: *mut c_void,
            created: *mut FileTime,
            exited: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    // SAFETY: 使用最小查詢權限取得 handle，完成查詢後無論成功與否都關閉。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(87) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let (mut created, mut exited, mut kernel, mut user) = (
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
    );
    // SAFETY: 四個輸出指標均指向有效的 FILETIME 緩衝區。
    let success =
        unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
    let error = io::Error::last_os_error();
    // SAFETY: handle 由 OpenProcess 回傳且只關閉一次。
    unsafe { CloseHandle(handle) };
    if success == 0 {
        return Err(error);
    }
    Ok(Some(
        (u64::from(created.high) << 32) | u64::from(created.low),
    ))
}

#[cfg(target_os = "linux")]
fn process_start_time(pid: u32) -> io::Result<Option<u64>> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    parse_linux_stat(&stat)
}

#[cfg(target_os = "linux")]
fn parse_linux_stat(stat: &str) -> io::Result<Option<u64>> {
    let fields = stat
        .rsplit_once(") ")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "程序 stat 格式無效"))?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    if fields
        .first()
        .is_some_and(|state| *state == "Z" || *state == "X")
    {
        return Ok(None);
    }
    fields
        .get(19)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "程序 stat 缺少建立時間"))?
        .parse()
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(target_os = "macos")]
fn process_start_time(pid: u32) -> io::Result<Option<u64>> {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct ProcBsdInfo {
        fields: [u32; 12],
        comm: [u8; 16],
        name: [u8; 32],
        trailing: [u32; 6],
        start_seconds: u64,
        start_microseconds: u64,
    }
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, size: i32) -> i32;
    }
    const PROC_PIDTBSDINFO: i32 = 3;
    let mut info = ProcBsdInfo::default();
    let size = std::mem::size_of::<ProcBsdInfo>() as i32;
    // SAFETY: buffer 指向與 SDK 中 proc_bsdinfo 同尺寸及欄位布局的可寫結構。
    let read = unsafe {
        proc_pidinfo(
            pid as i32,
            PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut ProcBsdInfo).cast(),
            size,
        )
    };
    if read != size {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(
        info.start_seconds * 1_000_000 + info.start_microseconds,
    ))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn process_start_time(_pid: u32) -> io::Result<Option<u64>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "目前平台無法驗證程序建立時間",
    ))
}

impl Default for StubBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_stat_handles_spaces_and_parentheses() {
        let stat = format!("42 (a ) b) S {} 987", "0 ".repeat(18));
        assert_eq!(super::parse_linux_stat(&stat).unwrap(), Some(987));
        let zombie = stat.replacen(") S ", ") Z ", 1);
        assert_eq!(super::parse_linux_stat(&zombie).unwrap(), None);
    }
}
