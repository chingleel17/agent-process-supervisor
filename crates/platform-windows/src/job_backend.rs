//! 具名 Windows Job 邊界；只有重新驗證身分及成員資格後才允許停止。

use std::ffi::{OsStr, c_void};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_proc_core::CoreError;
use agent_proc_core::error::ErrorCode;
use agent_proc_core::evidence::Evidence;
use agent_proc_core::traits::{ProcessBackend, SpawnRequest, SpawnedProcess};
use agent_proc_core::types::{BoundaryQuality, BoundaryReference, ProcessIdentity, ProcessStatus};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BAD_LENGTH, ERROR_FILE_NOT_FOUND,
    ERROR_MORE_DATA, FILETIME, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    LocalFree, SetHandleInformation, SetLastError,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOBOBJECT_BASIC_PROCESS_ID_LIST,
    JobObjectBasicProcessIdList, OpenJobObjectW, QueryInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_ASSIGN_PROCESS, JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    CreateProcessW, GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

use crate::observer::WindowsObserver;

const JOB_ACCESS: u32 = JOB_OBJECT_ASSIGN_PROCESS | JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE;
const WAIT_TIMEOUT_MS: u32 = 5_000;
static NEXT_SCOPE: AtomicU64 = AtomicU64::new(0);

struct Handle(HANDLE);

impl Handle {
    fn new(raw: HANDLE) -> io::Result<Self> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

fn quote(arg: &str) -> String {
    let mut result = String::from("\"");
    let mut slashes = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            slashes += 1;
        } else {
            result.extend(std::iter::repeat_n(
                '\\',
                slashes * if ch == '"' { 2 } else { 1 },
            ));
            slashes = 0;
            if ch == '"' {
                result.push('\\');
            }
            result.push(ch);
        }
    }
    result.extend(std::iter::repeat_n('\\', slashes * 2));
    result.push('"');
    result
}

fn failure(code: ErrorCode, context: &str, error: impl std::fmt::Display) -> CoreError {
    CoreError {
        code,
        message: format!("{context}：{error}"),
    }
}

fn token_sid() -> io::Result<String> {
    let token = Handle::new(unsafe { open_token()? })?;
    let mut size = 0;
    unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut size) };
    if size == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0_u64; (size as usize).div_ceil(8)];
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
    let mut string = null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut string) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let text = unsafe {
        let len = (0..).take_while(|&i| *string.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(string, len))
    };
    unsafe { LocalFree(string.cast()) };
    Ok(text)
}

unsafe fn open_token() -> io::Result<HANDLE> {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(token)
    }
}

struct Descriptor(*mut c_void);

impl Descriptor {
    fn new(sid: &str) -> io::Result<Self> {
        let sddl = format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)");
        let mut descriptor = null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(OsStr::new(&sddl)).as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(descriptor))
        }
    }

    fn attributes(&self, inherit: bool) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: i32::from(inherit),
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn create_job(name: &str, descriptor: &Descriptor) -> io::Result<Handle> {
    let attributes = descriptor.attributes(true);
    unsafe { SetLastError(0) };
    let raw = unsafe { CreateJobObjectW(&attributes, wide(OsStr::new(name)).as_ptr()) };
    let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let handle = Handle::new(raw)?;
    if exists {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Job 名稱已存在",
        ));
    }
    Ok(handle)
}

fn open_job(name: &str) -> io::Result<Handle> {
    Handle::new(unsafe { OpenJobObjectW(JOB_ACCESS, 0, wide(OsStr::new(name)).as_ptr()) })
}

fn open_file(
    path: &Path,
    access: u32,
    disposition: u32,
    descriptor: Option<&Descriptor>,
) -> io::Result<Handle> {
    let attributes = descriptor.map_or(
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 1,
        },
        |security| security.attributes(true),
    );
    Handle::new(unsafe {
        CreateFileW(
            wide(path.as_os_str()).as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes,
            disposition,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    })
}

fn start_process(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    input: HANDLE,
    output: HANDLE,
    flags: u32,
) -> io::Result<(Handle, Handle, u32)> {
    let mut command = wide(OsStr::new(
        &std::iter::once(quote(&exe.to_string_lossy()))
            .chain(args.iter().map(|arg| quote(arg)))
            .collect::<Vec<_>>()
            .join(" "),
    ));
    let mut startup: STARTUPINFOW = unsafe { zeroed() };
    startup.cb = size_of::<STARTUPINFOW>() as u32;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = input;
    startup.hStdOutput = output;
    startup.hStdError = output;
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    let cwd = cwd.map(|path| wide(path.as_os_str()));
    if unsafe {
        CreateProcessW(
            wide(exe.as_os_str()).as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            flags | CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
            null(),
            cwd.as_ref().map_or(null(), |dir| dir.as_ptr()),
            &startup,
            &mut info,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((
        Handle::new(info.hProcess)?,
        Handle::new(info.hThread)?,
        info.dwProcessId,
    ))
}

fn assign_resume(job: &Handle, process: &Handle, thread: &Handle) -> io::Result<()> {
    if unsafe { AssignProcessToJobObject(job.0, process.0) } == 0 {
        let cause = io::Error::last_os_error();
        unsafe {
            TerminateProcess(process.0, 1);
            WaitForSingleObject(process.0, WAIT_TIMEOUT_MS);
        }
        return Err(cause);
    }
    if unsafe { ResumeThread(thread.0) } == u32::MAX {
        let cause = io::Error::last_os_error();
        unsafe {
            TerminateProcess(process.0, 1);
            WaitForSingleObject(process.0, WAIT_TIMEOUT_MS);
        }
        return Err(cause);
    }
    Ok(())
}

fn created(process: HANDLE) -> io::Result<u64> {
    let (mut creation, mut exit, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) =
        unsafe { zeroed() };
    if unsafe { GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

fn members(job: HANDLE) -> io::Result<Vec<u32>> {
    let mut count = 32_usize;
    loop {
        let mut buffer = vec![0_u64; count + 1];
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                null_mut(),
            )
        };
        if ok != 0 {
            let header = unsafe { &*(buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()) };
            if header.NumberOfAssignedProcesses > header.NumberOfProcessIdsInList {
                count = (header.NumberOfAssignedProcesses as usize).max(count * 2);
                continue;
            }
            let offset =
                (std::ptr::addr_of!(header.ProcessIdList) as usize - buffer.as_ptr() as usize) / 8;
            return Ok(
                buffer[offset..offset + header.NumberOfProcessIdsInList as usize]
                    .iter()
                    .map(|&pid| pid as u32)
                    .collect(),
            );
        }
        let error = io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(code) if [ERROR_MORE_DATA, ERROR_BAD_LENGTH].contains(&(code as u32)))
            && count < 1_048_576
        {
            count *= 2;
        } else {
            return Err(error);
        }
    }
}

fn process_image(process: HANDLE) -> io::Result<PathBuf> {
    let mut buffer = vec![0_u16; 32768];
    let mut length = buffer.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut length) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(String::from_utf16_lossy(
        &buffer[..length as usize],
    )))
}

/// 重新盤點 Job 的結果；不可停止時帶出可供 registry／doctor 顯示的原因。
#[derive(Debug)]
pub struct JobInspection {
    pub status: ProcessStatus,
    pub stoppable: bool,
    pub members: Vec<ProcessIdentity>,
    pub reason: Option<String>,
}

/// 持有程序的映像路徑與固定引數前綴由呼叫端注入。
pub struct WindowsJobBackend {
    holder_executable: PathBuf,
    holder_prefix: Vec<String>,
    grace: Duration,
}

impl WindowsJobBackend {
    pub fn new(holder_executable: PathBuf, grace: Duration) -> Self {
        Self {
            holder_executable,
            holder_prefix: Vec::new(),
            grace,
        }
    }

    /// 使用隱藏子命令時，須同時驗證映像路徑、引數前綴與 Job 名稱。
    pub fn with_holder_args(
        holder_executable: PathBuf,
        holder_prefix: Vec<String>,
        grace: Duration,
    ) -> Self {
        Self {
            holder_executable,
            holder_prefix,
            grace,
        }
    }

    fn is_holder(&self, pid: u32, process: HANDLE, job_name: &str) -> bool {
        let Ok(image) = process_image(process) else {
            return false;
        };
        if !image
            .to_string_lossy()
            .eq_ignore_ascii_case(&self.holder_executable.to_string_lossy())
        {
            return false;
        }
        if self.holder_prefix.is_empty() {
            return true;
        }
        let Evidence::Present(argv) = WindowsObserver.observe(pid).argv else {
            return false;
        };
        holder_arguments_match(&argv, &self.holder_prefix, job_name)
    }

    pub fn spawn_scope(
        &self,
        request: &SpawnRequest,
        scope_id: &str,
    ) -> Result<SpawnedProcess, CoreError> {
        let sid =
            token_sid().map_err(|e| failure(ErrorCode::StartFailed, "取得使用者 SID 失敗", e))?;
        if scope_id.is_empty()
            || !scope_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(failure(
                ErrorCode::InvalidRequest,
                "scope 識別含無效字元",
                scope_id,
            ));
        }
        if request.argv.is_empty() || request.argv.iter().any(|arg| arg.contains('\0')) {
            return Err(failure(ErrorCode::InvalidRequest, "argv 為空或含 NUL", ""));
        }
        let name = format!("Local\\agent-proc-{sid}-{scope_id}");
        let descriptor = Descriptor::new(&sid)
            .map_err(|e| failure(ErrorCode::StartFailed, "建立 DACL 失敗", e))?;
        let job = create_job(&name, &descriptor)
            .map_err(|e| failure(ErrorCode::StartFailed, "建立 Job 失敗", e))?;
        let input = open_file(Path::new("NUL"), FILE_GENERIC_READ, OPEN_EXISTING, None)
            .map_err(|e| failure(ErrorCode::StartFailed, "開啟 NUL 失敗", e))?;
        let holder_args = self
            .holder_prefix
            .iter()
            .cloned()
            .chain([format!("{}", job.0 as usize), name.clone()])
            .collect::<Vec<_>>();
        let mut degraded = false;
        let holder_start = start_process(
            &self.holder_executable,
            &holder_args,
            None,
            input.0,
            input.0,
            CREATE_BREAKAWAY_FROM_JOB,
        );
        let (holder, holder_thread, _) = match holder_start {
            Ok(process) => process,
            Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                degraded = true;
                start_process(
                    &self.holder_executable,
                    &holder_args,
                    None,
                    input.0,
                    input.0,
                    0,
                )
                .map_err(|e| failure(ErrorCode::StartFailed, "降級啟動 Job 持有程序失敗", e))?
            }
            Err(error) => {
                return Err(failure(
                    ErrorCode::StartFailed,
                    "建立 Job 持有程序失敗",
                    error,
                ));
            }
        };
        if let Err(error) = assign_resume(&job, &holder, &holder_thread) {
            return Err(failure(
                ErrorCode::StartFailed,
                "啟動 Job 持有程序失敗",
                error,
            ));
        }
        // 持有程序已繼承 Job handle；服務本身不得繼承該 handle。
        if unsafe { SetHandleInformation(job.0, HANDLE_FLAG_INHERIT, 0) } == 0 {
            unsafe { TerminateJobObject(job.0, 1) };
            return Err(failure(
                ErrorCode::StartFailed,
                "清除 Job 繼承旗標失敗",
                io::Error::last_os_error(),
            ));
        }
        let log = open_file(
            Path::new(&request.log_path),
            FILE_APPEND_DATA,
            CREATE_NEW,
            Some(&descriptor),
        )
        .map_err(|e| {
            unsafe { TerminateJobObject(job.0, 1) };
            failure(ErrorCode::StartFailed, "建立受限日誌失敗", e)
        })?;
        let exe = Path::new(&request.argv[0]);
        let args = &request.argv[1..];
        let root = start_process(
            exe,
            args,
            Some(Path::new(&request.cwd)),
            input.0,
            log.0,
            CREATE_BREAKAWAY_FROM_JOB,
        );
        let (root, root_thread, pid) = match root {
            Ok(process) => process,
            Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                degraded = true;
                match start_process(exe, args, Some(Path::new(&request.cwd)), input.0, log.0, 0) {
                    Ok(process) => process,
                    Err(cause) => {
                        unsafe { TerminateJobObject(job.0, 1) };
                        return Err(failure(ErrorCode::StartFailed, "降級啟動服務失敗", cause));
                    }
                }
            }
            Err(error) => {
                unsafe { TerminateJobObject(job.0, 1) };
                return Err(failure(ErrorCode::StartFailed, "啟動服務失敗", error));
            }
        };
        let start_time = created(root.0).map_err(|e| {
            unsafe {
                TerminateProcess(root.0, 1);
                TerminateJobObject(job.0, 1)
            };
            failure(ErrorCode::StartFailed, "取得 root 建立時間失敗", e)
        })?;
        if let Err(error) = assign_resume(&job, &root, &root_thread) {
            unsafe { TerminateJobObject(job.0, 1) };
            return Err(failure(ErrorCode::StartFailed, "納入 Job 失敗", error));
        }
        Ok(SpawnedProcess {
            identity: ProcessIdentity {
                domain: request.service_key.domain.clone(),
                pid,
                start_time,
            },
            boundary: BoundaryReference::WindowsJob { name },
            boundary_quality: if degraded {
                BoundaryQuality::Unverified
            } else {
                BoundaryQuality::Verified
            },
        })
    }

    pub fn inspect_boundary(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<JobInspection, CoreError> {
        let BoundaryReference::WindowsJob { name } = boundary else {
            return Err(failure(
                ErrorCode::InvalidRequest,
                "不是 Windows Job 邊界",
                "",
            ));
        };
        let prefix = format!(
            "Local\\agent-proc-{}-",
            token_sid().map_err(|e| failure(
                ErrorCode::IdentityUnverified,
                "取得使用者 SID 失敗",
                e
            ))?
        );
        if !name.starts_with(&prefix) || name.len() <= prefix.len() {
            return Err(failure(
                ErrorCode::IdentityUnverified,
                "Job 名稱不屬於目前使用者",
                name,
            ));
        }
        let job = match open_job(name) {
            Ok(job) => job,
            Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                return Ok(JobInspection {
                    status: ProcessStatus::Unknown,
                    stoppable: false,
                    members: Vec::new(),
                    reason: Some("Job 已無持有者，無法依名稱重新開啟；不可停止".into()),
                });
            }
            Err(error) => {
                return Ok(JobInspection {
                    status: ProcessStatus::Unknown,
                    stoppable: false,
                    members: Vec::new(),
                    reason: Some(format!("無法重新開啟 Job：{error}")),
                });
            }
        };
        let pids = members(job.0)
            .map_err(|e| failure(ErrorCode::BoundaryDegraded, "列出 Job 成員失敗", e))?;
        let mut result = JobInspection {
            status: ProcessStatus::Stopped,
            stoppable: false,
            members: Vec::new(),
            reason: None,
        };
        let mut holder_present = false;
        let mut root_present = false;
        for pid in pids {
            let process =
                Handle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
                    .map_err(|e| failure(ErrorCode::IdentityUnverified, "無法驗證 Job 成員", e))?;
            let mut member = 0;
            if unsafe { IsProcessInJob(process.0, job.0, &mut member) } == 0 || member == 0 {
                return Err(failure(
                    ErrorCode::IdentityUnverified,
                    "Job 成員資格改變",
                    pid,
                ));
            }
            let time = created(process.0)
                .map_err(|e| failure(ErrorCode::IdentityUnverified, "無法讀取成員建立時間", e))?;
            if pid == identity.pid {
                if time != identity.start_time {
                    return Err(failure(
                        ErrorCode::IdentityUnverified,
                        "root PID 已重用",
                        pid,
                    ));
                }
                root_present = true;
            }
            // 成員可能在盤點後立即退出，映像已不可讀時略過該快照成員。
            let Ok(image) = process_image(process.0) else {
                continue;
            };
            let holder_candidate = pid != identity.pid
                && image
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&self.holder_executable.to_string_lossy());
            let holder = holder_candidate && self.is_holder(pid, process.0, name);
            let console_host = image.file_name().is_some_and(|name| {
                name.eq_ignore_ascii_case("conhost.exe")
                    || name.eq_ignore_ascii_case("OpenConsole.exe")
            });
            if holder {
                holder_present = true;
            } else if !console_host && !holder_candidate {
                result.status = ProcessStatus::Running;
            }
            result.members.push(ProcessIdentity {
                domain: identity.domain.clone(),
                pid,
                start_time: time,
            });
        }
        if !root_present
            && let Ok(process) = Handle::new(unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, identity.pid)
            })
            && created(process.0)
                .ok()
                .is_some_and(|time| time != identity.start_time)
        {
            return Err(failure(
                ErrorCode::IdentityUnverified,
                "root PID 已重用",
                identity.pid,
            ));
        }
        result.stoppable = holder_present;
        if !holder_present {
            result.reason = Some("Job 持有程序不在成員清單，無法確認持續控制權".into());
        }
        Ok(result)
    }

    /// 提供 ensure 呼叫端可直接查詢的降級錯誤碼與原因。
    pub fn persistence_warning(process: &SpawnedProcess) -> Option<CoreError> {
        (process.boundary_quality == BoundaryQuality::Unverified).then(|| CoreError {
            code: ErrorCode::PersistenceUnverified,
            message: "外層 Job 拒絕 breakaway；服務或持有程序可能隨外層 Job 結束".into(),
        })
    }
}

impl ProcessBackend for WindowsJobBackend {
    fn members(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<Vec<ProcessIdentity>, CoreError> {
        let mut verified = Vec::new();
        for member in self.inspect_boundary(boundary, identity)?.members {
            let Ok(process) = Handle::new(unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, member.pid)
            }) else {
                continue;
            };
            if created(process.0).ok() != Some(member.start_time) {
                continue;
            }
            let Ok(image) = process_image(process.0) else {
                continue;
            };
            let holder_candidate = member.pid != identity.pid
                && image
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&self.holder_executable.to_string_lossy());
            let console_host = image.file_name().is_some_and(|file| {
                file.eq_ignore_ascii_case("conhost.exe")
                    || file.eq_ignore_ascii_case("OpenConsole.exe")
            });
            if !holder_candidate && !console_host {
                verified.push(member);
            }
        }
        Ok(verified)
    }

    fn spawn(&self, request: &SpawnRequest) -> Result<SpawnedProcess, CoreError> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| failure(ErrorCode::StartFailed, "系統時間無效", e))?
            .as_nanos();
        self.spawn_scope(
            request,
            &format!(
                "{}-{nonce}-{}",
                std::process::id(),
                NEXT_SCOPE.fetch_add(1, Ordering::Relaxed)
            ),
        )
    }

    fn inspect(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        Ok(self.inspect_boundary(boundary, identity)?.status)
    }

    fn terminate(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        let inspected = self.inspect_boundary(boundary, identity)?;
        if !inspected.stoppable {
            return Err(failure(
                ErrorCode::BoundaryDegraded,
                "無法停止未驗證的 Job",
                inspected
                    .reason
                    .unwrap_or_else(|| "沒有存活的服務成員".into()),
            ));
        }
        let BoundaryReference::WindowsJob { name } = boundary else {
            unreachable!()
        };
        let job = open_job(name)
            .map_err(|e| failure(ErrorCode::BoundaryDegraded, "重新開啟 Job 失敗", e))?;
        // 在送出訊號前再次核對 Job 與 root 建立時間；PID 不能取代 boundary。
        if !self.inspect_boundary(boundary, identity)?.stoppable {
            return Err(failure(
                ErrorCode::IdentityUnverified,
                "停止前 Job 身分已變動",
                name,
            ));
        }
        let root = if inspected
            .members
            .iter()
            .any(|member| member.pid == identity.pid)
        {
            let process = Handle::new(unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, identity.pid)
            })
            .map_err(|e| failure(ErrorCode::IdentityUnverified, "開啟 root 失敗", e))?;
            if created(process.0).ok() != Some(identity.start_time) {
                return Err(failure(
                    ErrorCode::IdentityUnverified,
                    "root PID 已重用",
                    identity.pid,
                ));
            }
            Some(process)
        } else {
            None
        };
        if root.is_some() {
            // 保留 root handle，避免身分核對與送出訊號間發生 PID 重用。
            let _ = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, identity.pid) };
        }
        let start = Instant::now();
        while start.elapsed() < self.grace {
            if members(job.0)
                .map_err(|e| failure(ErrorCode::BoundaryDegraded, "重新盤點 Job 失敗", e))?
                .iter()
                .all(|&pid| {
                    Handle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
                        .is_ok_and(|process| self.is_holder(pid, process.0, name))
                })
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if !self.inspect_boundary(boundary, identity)?.stoppable {
            return Err(failure(
                ErrorCode::BoundaryDegraded,
                "強制停止前 Job 已失去驗證",
                name,
            ));
        }
        if unsafe { TerminateJobObject(job.0, 0) } == 0 {
            return Err(failure(
                ErrorCode::BoundaryDegraded,
                "終止 Job 失敗",
                io::Error::last_os_error(),
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if members(job.0)
                .map_err(|e| failure(ErrorCode::CleanupIncomplete, "停止後盤點 Job 失敗", e))?
                .is_empty()
            {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(failure(
            ErrorCode::CleanupIncomplete,
            "Job 尚有殘留成員",
            format!("{:?}", members(job.0)),
        ))
    }
}

fn holder_arguments_match(argv: &[String], prefix: &[String], job_name: &str) -> bool {
    argv.len() == prefix.len() + 3
        && argv.get(1..1 + prefix.len()) == Some(prefix)
        && argv[prefix.len() + 1].parse::<usize>().is_ok()
        && argv[prefix.len() + 2] == job_name
}

/// 持有程序的入口點：驗證繼承的 handle 確實指向指定 Job 後持續持有。
pub fn run_holder(args: &[String]) -> io::Result<()> {
    if args.len() != 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "需要 Job handle 與名稱",
        ));
    }
    let raw: usize = args[0]
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Job handle 無效"))?;
    let job = Handle::new(raw as HANDLE)?;
    let opened = open_job(&args[1])?;
    let mut member = 0;
    if unsafe { IsProcessInJob(GetCurrentProcess(), job.0, &mut member) } == 0
        || member == 0
        || members(opened.0)?
            .iter()
            .all(|&pid| pid != std::process::id())
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "持有程序不屬於指定 Job",
        ));
    }
    drop(opened);
    // 服務程序樹全部結束後持有程序也必須退出，否則每個自行退出的服務都會留下孤兒程序。
    // 只依 Job 成員判斷，不以 PID 或 port 推論；console host 是系統為 console 程式附帶建立的成員。
    loop {
        thread::sleep(HOLDER_POLL);
        match service_members_remain(job.0) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            // 暫時無法查詢時保守地繼續持有，避免服務仍在時失去重連能力。
            Err(_) => {}
        }
    }
}

/// 持有程序檢查服務是否仍存活的間隔。
const HOLDER_POLL: Duration = Duration::from_secs(2);

/// Job 內是否仍有持有程序與 console host 以外的成員。
fn service_members_remain(job: HANDLE) -> io::Result<bool> {
    let own = std::process::id();
    for pid in members(job)? {
        if pid == own {
            continue;
        }
        // 無法開啟通常表示程序剛結束；保守視為仍存在，下一輪再確認。
        let Ok(process) =
            Handle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
        else {
            return Ok(true);
        };
        let console_host = process_image(process.0)?.file_name().is_some_and(|name| {
            name.eq_ignore_ascii_case("conhost.exe") || name.eq_ignore_ascii_case("OpenConsole.exe")
        });
        if !console_host {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::{holder_arguments_match, quote};

    #[test]
    fn windows_argument_quoting() {
        assert_eq!(quote("a b\\"), "\"a b\\\\\"");
        assert_eq!(quote("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn holder_marker_needs_exact_prefix_handle_and_job() {
        let args = ["agent-proc.exe", "__job-holder", "123", "Local\\job"].map(str::to_owned);
        assert!(holder_arguments_match(
            &args,
            &["__job-holder".into()],
            "Local\\job"
        ));
        assert!(!holder_arguments_match(
            &args,
            &["daemon".into()],
            "Local\\job"
        ));
        assert!(!holder_arguments_match(
            &args,
            &["__job-holder".into()],
            "Local\\other"
        ));
        assert!(!holder_arguments_match(
            &args[..2],
            &["__job-holder".into()],
            "Local\\job"
        ));
    }
}
