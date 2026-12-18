//! 具名 Windows Job 邊界；只有重新驗證身分及成員資格後才允許停止。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, c_void};
use std::io;
use std::mem::{MaybeUninit, size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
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
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, FILETIME, GetLastError,
    HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree, STILL_ACTIVE,
    SetHandleInformation, SetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_GENERIC_READ, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx, OPEN_EXISTING,
};
use windows_sys::Win32::Storage::Packaging::Appx::GetPackageFullName;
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
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, GetProcessTimes, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess, OpenProcessToken,
    PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows_sys::Win32::System::WindowsProgramming::PROCESS_CREATION_DESKTOP_APP_BREAKAWAY_DISABLE_PROCESS_TREE;

use crate::command_resolution;
use crate::observer::WindowsObserver;
use crate::{herdr_tree, system};

/// 以原生控制代碼取得不受路徑改名影響的檔案身分。
pub fn log_file_identity(file: &std::fs::File) -> io::Result<String> {
    log_handle_identity(file.as_raw_handle())
}

fn log_handle_identity(handle: HANDLE) -> io::Result<String> {
    let mut basic = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: 在成功時 API 完整初始化輸出結構。
    if unsafe { GetFileInformationByHandle(handle, basic.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let basic = unsafe { basic.assume_init() };
    if basic.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || basic.nNumberOfLinks != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "日誌是連結或重新解析點",
        ));
    }
    let mut id = MaybeUninit::<FILE_ID_INFO>::uninit();
    // SAFETY: 資料指標及大小符合 FileIdInfo；成功時完整初始化結構。
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            id.as_mut_ptr().cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let id = unsafe { id.assume_init() };
    Ok(format!(
        "win:{}:{:032x}:{}:{}",
        id.VolumeSerialNumber,
        u128::from_le_bytes(id.FileId.Identifier),
        basic.ftCreationTime.dwHighDateTime,
        basic.ftCreationTime.dwLowDateTime,
    ))
}
use agent_proc_core::evidence::MissingReason;

const JOB_ACCESS: u32 = JOB_OBJECT_ASSIGN_PROCESS | JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE;
const WAIT_TIMEOUT_MS: u32 = 5_000;
static NEXT_SCOPE: AtomicU64 = AtomicU64::new(0);
/// 子程序以 bInheritHandles 建立，會繼承當下所有可繼承 handle；序列化整段 spawn，
/// 避免並行啟動時服務繼承其他 scope 的 Job（完整存取權）或日誌 handle。
static SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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

pub(crate) fn quote(arg: &str) -> String {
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
    let attributes = descriptor.attributes(false);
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

struct ProcessAttributes {
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    _buffer: Vec<usize>,
    policy: Box<u32>,
}

impl ProcessAttributes {
    fn desktop_app_policy() -> io::Result<Self> {
        let mut size = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0_usize; size.div_ceil(size_of::<usize>())];
        let list = buffer.as_mut_ptr().cast();
        if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = Self {
            list,
            _buffer: buffer,
            policy: Box::new(PROCESS_CREATION_DESKTOP_APP_BREAKAWAY_DISABLE_PROCESS_TREE),
        };
        if unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY as usize,
                std::ptr::from_mut(attributes.policy.as_mut()).cast(),
                size_of::<u32>(),
                null_mut(),
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(attributes)
    }
}

impl Drop for ProcessAttributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

/// 回復前若任一步驟失敗，以建立時取得的 handle 清理自己建立的程序。
struct PendingProcess {
    process: Handle,
    thread: Handle,
    pid: u32,
    committed: bool,
}

impl PendingProcess {
    fn assign(&self, job: &Handle) -> io::Result<()> {
        if unsafe { AssignProcessToJobObject(job.0, self.process.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn resume(&self) -> io::Result<()> {
        if unsafe { ResumeThread(self.thread.0) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for PendingProcess {
    fn drop(&mut self) {
        if !self.committed {
            unsafe {
                TerminateProcess(self.process.0, 1);
                WaitForSingleObject(self.process.0, WAIT_TIMEOUT_MS);
            }
        }
    }
}

fn start_process(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    input: HANDLE,
    output: HANDLE,
    command_line: Option<&[u16]>,
    attributes: Option<&ProcessAttributes>,
) -> io::Result<(PendingProcess, bool)> {
    let command = command_line.map_or_else(
        || {
            wide(OsStr::new(
                &std::iter::once(quote(&exe.to_string_lossy()))
                    .chain(args.iter().map(|arg| quote(arg)))
                    .collect::<Vec<_>>()
                    .join(" "),
            ))
        },
        |line| line.to_vec(),
    );
    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    let mut flags = CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
    startup.StartupInfo.cb = size_of::<STARTUPINFOW>() as u32;
    if let Some(attributes) = attributes {
        flags |= EXTENDED_STARTUPINFO_PRESENT;
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = attributes.list;
    }
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = input;
    startup.StartupInfo.hStdOutput = output;
    startup.StartupInfo.hStdError = output;
    let cwd = cwd.map(|path| wide(path.as_os_str()));
    let exe = wide(exe.as_os_str());
    for breakaway in [CREATE_BREAKAWAY_FROM_JOB, 0] {
        let mut command = command.clone();
        let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
        if unsafe {
            CreateProcessW(
                exe.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                flags | breakaway,
                null(),
                cwd.as_ref().map_or(null(), |dir| dir.as_ptr()),
                &startup.StartupInfo,
                &mut info,
            )
        } != 0
        {
            return Ok((
                PendingProcess {
                    process: Handle(info.hProcess),
                    thread: Handle(info.hThread),
                    pid: info.dwProcessId,
                    committed: false,
                },
                breakaway == 0,
            ));
        }
        let error = io::Error::last_os_error();
        if breakaway == 0 || error.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) {
            return Err(error);
        }
    }
    unreachable!("未要求 breakaway 的那次必定回傳結果")
}

fn job_assignment_failure(root: &PendingProcess, context: &str, error: io::Error) -> CoreError {
    let mut size = 0;
    let packaged = unsafe { GetPackageFullName(root.process.0, &mut size, null_mut()) }
        == ERROR_INSUFFICIENT_BUFFER;
    if packaged {
        return failure(
            ErrorCode::StartFailed,
            &format!(
                "{context}（此程式有 Windows 套件身分；若 daemon 的外層 Job 禁止 breakaway，可能無法合併 Job 階層。請改用 powershell.exe 或非 Store 版程式）"
            ),
            error,
        );
    }
    failure(ErrorCode::StartFailed, context, error)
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

fn is_console_host(image: &Path) -> bool {
    image.file_name().is_some_and(|name| {
        name.eq_ignore_ascii_case("conhost.exe") || name.eq_ignore_ascii_case("OpenConsole.exe")
    })
}

type EscapedDescendants = BTreeMap<(u32, u64), PathBuf>;

/// 以已驗證成員為起點，只有建立時間相符的親子鏈才會往下追蹤。
fn escaped_descendants<T>(
    relationships: &[(u32, u32)],
    seeds: impl IntoIterator<Item = (u32, u64)>,
    mut lookup: impl FnMut(u32) -> io::Result<Option<(u64, T)>>,
    mut outside_image: impl FnMut(T) -> io::Result<Option<PathBuf>>,
) -> (EscapedDescendants, Vec<io::Error>) {
    let mut children = HashMap::<_, Vec<_>>::new();
    for &(pid, parent) in relationships {
        children.entry(parent).or_default().push(pid);
    }
    let mut pending = seeds.into_iter().collect::<Vec<_>>();
    let mut visited = pending.iter().map(|&(pid, _)| pid).collect::<HashSet<_>>();
    let mut escaped = BTreeMap::new();
    let mut errors = Vec::new();
    while let Some((parent, parent_start)) = pending.pop() {
        for &pid in children.get(&parent).into_iter().flatten() {
            if !visited.insert(pid) {
                continue;
            }
            match lookup(pid) {
                Ok(Some((start_time, process))) if start_time >= parent_start => {
                    pending.push((pid, start_time));
                    match outside_image(process) {
                        Ok(Some(image)) if !is_console_host(&image) => {
                            escaped.insert((pid, start_time), image);
                        }
                        Ok(_) => {}
                        Err(error) => errors.push(error),
                    }
                }
                Ok(_) => {}
                Err(error) => errors.push(error),
            }
        }
    }
    (escaped, errors)
}

#[derive(Default)]
struct EscapeInventory {
    job_seeds: HashMap<(u32, u64), Handle>,
    known: BTreeMap<(u32, u64), (PathBuf, Handle)>,
    errors: Vec<String>,
}

impl EscapeInventory {
    fn capture(&mut self, job: HANDLE, job_members: &[ProcessIdentity]) {
        // 保留原始 Job 成員的身分：寬限期內退出的父程序仍可能留下新後代。
        for member in job_members {
            let identity = (member.pid, member.start_time);
            if let std::collections::hash_map::Entry::Vacant(seed) = self.job_seeds.entry(identity)
                && let Ok(process) = Handle::new(unsafe {
                    OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, member.pid)
                })
                && created(process.0).ok() == Some(member.start_time)
            {
                seed.insert(process);
            }
        }
        let relationships = match system::process_parent_ids() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.errors.push(format!("無法盤點 Job 外程序：{error}"));
                return;
            }
        };
        let seeds = self
            .job_seeds
            .keys()
            .copied()
            .chain(self.known.keys().copied());
        let (escaped, errors) = escaped_descendants(
            &relationships,
            seeds,
            |pid| match Handle::new(unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)
            }) {
                Ok(process) => created(process.0).map(|time| Some((time, process))),
                Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {
                    Ok(None)
                }
                Err(error) => Err(io::Error::other(format!("無法查詢 PID {pid}：{error}"))),
            },
            |process| {
                let mut in_job = 0;
                if unsafe { IsProcessInJob(process.0, job, &mut in_job) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                if in_job != 0 {
                    return Ok(None);
                }
                match process_image(process.0) {
                    Ok(image) => Ok(Some(image)),
                    Err(error) => {
                        let mut exit = 0;
                        if unsafe { GetExitCodeProcess(process.0, &mut exit) } != 0
                            && exit != STILL_ACTIVE as u32
                        {
                            return Ok(None);
                        }
                        Err(error)
                    }
                }
            },
        );
        for ((pid, start_time), image) in escaped {
            match Handle::new(unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    0,
                    pid,
                )
            }) {
                Ok(process) => match created(process.0) {
                    Ok(time) if time == start_time => {
                        self.known.insert((pid, start_time), (image, process));
                    }
                    Ok(_) => {}
                    Err(error) => self
                        .errors
                        .push(format!("無法核對 Job 外 PID {pid}：{error}")),
                },
                Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {}
                Err(error) => self
                    .errors
                    .push(format!("無法等待 Job 外 PID {pid}：{error}")),
            }
        }
        self.errors.extend(
            errors
                .into_iter()
                .map(|error| format!("無法盤點 Job 外程序：{error}")),
        );
    }

    fn verify_exit(mut self) -> Result<(), CoreError> {
        // CTRL_BREAK 可能也通知到 Job 外的後代；給它們共用的收尾期限。
        let deadline = Instant::now() + Duration::from_secs(2);
        for (_, process) in self.known.values() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            unsafe { WaitForSingleObject(process.0, remaining.as_millis() as u32) };
        }
        let mut remaining = Vec::new();
        for ((pid, start_time), (image, process)) in self.known {
            match unsafe { WaitForSingleObject(process.0, 0) } {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT if created(process.0).ok() == Some(start_time) => {
                    let name = image.file_name().unwrap_or(image.as_os_str());
                    remaining.push(format!("PID {pid} ({})", name.to_string_lossy()));
                }
                _ => self
                    .errors
                    .push(format!("無法確認 Job 外 PID {pid} 是否已退出")),
            }
        }
        if !remaining.is_empty() {
            self.errors
                .push(format!("Job 外仍有逃逸程序：{}", remaining.join("、")));
        }
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(CoreError {
                code: ErrorCode::CleanupIncomplete,
                message: self.errors.join("；"),
            })
        }
    }
}

/// 重新盤點 Job 的結果；不可停止時帶出可供 registry／doctor 顯示的原因。
#[derive(Debug)]
pub struct JobInspection {
    pub status: ProcessStatus,
    pub stoppable: bool,
    pub members: Vec<ProcessIdentity>,
    pub reason: Option<String>,
}

/// Job 成員在邊界內的角色；只有 Root 與 Service 屬於服務程序。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberRole {
    Root,
    /// 與 root 同 PID 但建立時間更早：不可能是 root 退出後才產生的後代，代表身分不符。
    RootMismatch,
    Holder,
    ConsoleHost,
    Service,
}

/// 依 PID＋建立時間辨識 root；持有程序必須通過映像與引數驗證，不能只憑映像名稱排除。
fn classify_member(
    pid: u32,
    created: u64,
    image: &Path,
    holder_image: &Path,
    identity: &ProcessIdentity,
    verify_holder: impl FnOnce() -> bool,
) -> MemberRole {
    if pid == identity.pid {
        // PID 只能在 root 退出後重用，因此 Job 內的重用者必然晚於 root 建立。
        if created == identity.start_time {
            return MemberRole::Root;
        }
        if created < identity.start_time {
            return MemberRole::RootMismatch;
        }
    }
    if image
        .to_string_lossy()
        .eq_ignore_ascii_case(&holder_image.to_string_lossy())
        && verify_holder()
    {
        return MemberRole::Holder;
    }
    if is_console_host(image) {
        return MemberRole::ConsoleHost;
    }
    MemberRole::Service
}

/// 持有程序確認 Job 清空後留下的證明檔路徑；Job 名稱只含英數、連字號與 `\`。
fn exit_marker_path(directory: &Path, job_name: &str) -> PathBuf {
    directory.join(job_name.replace('\\', "_"))
}

/// 持有程序的映像路徑與固定引數前綴由呼叫端注入。
pub struct WindowsJobBackend {
    holder_executable: PathBuf,
    holder_prefix: Vec<String>,
    grace: Duration,
    exit_marker_dir: Option<PathBuf>,
}

impl WindowsJobBackend {
    pub fn new(holder_executable: PathBuf, grace: Duration) -> Self {
        Self {
            holder_executable,
            holder_prefix: Vec::new(),
            grace,
            exit_marker_dir: None,
        }
    }

    /// 指定持有程序寫入「服務已全部結束」證明的目錄，須與 `run_holder` 使用的目錄一致。
    pub fn with_exit_marker_dir(mut self, directory: PathBuf) -> Self {
        self.exit_marker_dir = Some(directory);
        self
    }

    fn exit_attested(&self, job_name: &str) -> bool {
        self.exit_marker_dir
            .as_deref()
            .is_some_and(|directory| exit_marker_path(directory, job_name).is_file())
    }

    fn member_role(
        &self,
        pid: u32,
        created: u64,
        image: &Path,
        process: HANDLE,
        job_name: &str,
        identity: &ProcessIdentity,
    ) -> MemberRole {
        classify_member(
            pid,
            created,
            image,
            &self.holder_executable,
            identity,
            || self.is_holder(pid, process, job_name),
        )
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
            exit_marker_dir: None,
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
        let prepared =
            command_resolution::prepare(&request.argv[0], &request.argv[1..]).map_err(|cause| {
                failure(
                    if cause.kind() == io::ErrorKind::InvalidInput {
                        ErrorCode::InvalidRequest
                    } else {
                        ErrorCode::StartFailed
                    },
                    "解析 Windows 啟動命令失敗",
                    cause,
                )
            })?;
        let name = format!("Local\\agent-proc-{sid}-{scope_id}");
        // 鎖在所有可繼承 handle 之前取得、於其關閉後才釋放（宣告順序決定 drop 順序）。
        let _spawning = SPAWN_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let descriptor = Descriptor::new(&sid)
            .map_err(|e| failure(ErrorCode::StartFailed, "建立 DACL 失敗", e))?;
        let job = create_job(&name, &descriptor)
            .map_err(|e| failure(ErrorCode::StartFailed, "建立 Job 失敗", e))?;
        let input = open_file(Path::new("NUL"), FILE_GENERIC_READ, OPEN_EXISTING, None)
            .map_err(|e| failure(ErrorCode::StartFailed, "開啟 NUL 失敗", e))?;
        let log = open_file(
            Path::new(&request.log_path),
            FILE_APPEND_DATA | FILE_READ_ATTRIBUTES,
            CREATE_NEW,
            Some(&descriptor),
        )
        .map_err(|e| failure(ErrorCode::StartFailed, "建立受限日誌失敗", e))?;
        let log_file_id = log_handle_identity(log.0).ok();
        let attributes = ProcessAttributes::desktop_app_policy().map_err(|e| {
            failure(
                ErrorCode::StartFailed,
                "設定 Windows 桌面應用程式政策失敗",
                e,
            )
        })?;
        let (mut root, root_degraded) = start_process(
            &prepared.application,
            &request.argv[1..],
            Some(Path::new(&request.cwd)),
            input.0,
            log.0,
            Some(&prepared.command_line),
            Some(&attributes),
        )
        .map_err(|e| failure(ErrorCode::StartFailed, "啟動服務失敗", e))?;
        drop(log); // root 已繼承日誌；後續建立的持有程序不可繼承。
        let start_time = created(root.process.0)
            .map_err(|e| failure(ErrorCode::StartFailed, "取得 root 建立時間失敗", e))?;
        // 已在套件 Job 內的程序，必須先納入空的 Job。
        root.assign(&job)
            .map_err(|error| job_assignment_failure(&root, "服務程序納入 Job 失敗", error))?;
        // root 建立時 Job handle 不可繼承；現在只讓持有程序繼承。
        if unsafe { SetHandleInformation(job.0, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            return Err(failure(
                ErrorCode::StartFailed,
                "設定 Job 繼承旗標失敗",
                io::Error::last_os_error(),
            ));
        }
        let holder_args = self
            .holder_prefix
            .iter()
            .cloned()
            .chain([format!("{}", job.0 as usize), name.clone()])
            .collect::<Vec<_>>();
        let (mut holder, holder_degraded) = start_process(
            &self.holder_executable,
            &holder_args,
            None,
            input.0,
            input.0,
            None,
            None,
        )
        .map_err(|e| failure(ErrorCode::StartFailed, "建立 Job 持有程序失敗", e))?;
        holder
            .assign(&job)
            .map_err(|error| job_assignment_failure(&root, "持有程序納入 Job 失敗", error))?;
        holder
            .resume()
            .map_err(|e| failure(ErrorCode::StartFailed, "啟動 Job 持有程序失敗", e))?;
        root.resume()
            .map_err(|e| failure(ErrorCode::StartFailed, "恢復服務程序失敗", e))?;
        root.committed = true;
        holder.committed = true;
        Ok(SpawnedProcess {
            identity: ProcessIdentity {
                domain: request.service_key.domain.clone(),
                pid: root.pid,
                start_time,
            },
            boundary: BoundaryReference::WindowsJob { name },
            log_file_id,
            boundary_quality: if root_degraded || holder_degraded {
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
                // 最後一個 Job handle 關閉後名稱即消失，但成員程序仍可能存活（例如持有程序被終止）；
                // 只有持有程序在 Job 確認清空後留下的證明，才能判定服務已全部結束。
                if self.exit_attested(name) {
                    return Ok(JobInspection {
                        status: ProcessStatus::Stopped,
                        stoppable: false,
                        members: Vec::new(),
                        reason: Some("持有程序已確認 Job 內服務程序全部結束".into()),
                    });
                }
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
            // 成員可能在盤點後立即退出，映像已不可讀時略過該快照成員。
            let Ok(image) = process_image(process.0) else {
                continue;
            };
            match self.member_role(pid, time, &image, process.0, name, identity) {
                MemberRole::Root => {
                    root_present = true;
                    result.status = ProcessStatus::Running;
                }
                MemberRole::RootMismatch => {
                    return Err(failure(
                        ErrorCode::IdentityUnverified,
                        "root PID 已重用",
                        pid,
                    ));
                }
                MemberRole::Holder => holder_present = true,
                MemberRole::ConsoleHost => {}
                MemberRole::Service => result.status = ProcessStatus::Running,
            }
            result.members.push(ProcessIdentity {
                domain: identity.domain.clone(),
                pid,
                start_time: time,
            });
        }
        // Job 內以相同 PID 出現的新程序屬於邊界內後代，不視為外部重用。
        if !root_present
            && !holder_present
            && !result
                .members
                .iter()
                .any(|member| member.pid == identity.pid)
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
    fn validate_stop(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        let inspected = self.inspect_boundary(boundary, identity)?;
        if inspected.stoppable {
            Ok(())
        } else {
            Err(failure(
                ErrorCode::PolicyDenied,
                "無法驗證 Job 的停止權",
                inspected.reason.unwrap_or_else(|| "持有程序不存在".into()),
            ))
        }
    }

    fn members(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<Vec<ProcessIdentity>, CoreError> {
        if matches!(boundary, BoundaryReference::HerdrPane { .. }) {
            // 僅唯讀盤點；validate_stop／terminate 仍不接受 HerdrPane，不能當作 Job 停止權。
            let relationships = system::process_parent_ids().map_err(|cause| {
                failure(
                    ErrorCode::IdentityUnverified,
                    "無法盤點 Herdr OS 程序樹",
                    cause,
                )
            })?;
            let observe = |pid| match WindowsObserver.observe(pid).start_time {
                Evidence::Present(start_time) => Ok(Some(ProcessIdentity {
                    domain: identity.domain.clone(),
                    pid,
                    start_time,
                })),
                Evidence::Missing(MissingReason::ProcessExited) => Ok(None),
                Evidence::Missing(_) => Err(failure(
                    ErrorCode::IdentityUnverified,
                    "Herdr 程序樹身分無法讀取",
                    pid,
                )),
            };
            let parent = |pid| match WindowsObserver.parent_pid(pid) {
                Ok(pid) => Ok(Some(pid)),
                Err(MissingReason::ProcessExited) => Ok(None),
                Err(_) => Err(failure(
                    ErrorCode::IdentityUnverified,
                    "Herdr 程序樹 parent 無法核對",
                    pid,
                )),
            };
            return herdr_tree::members(identity, &relationships, observe, parent);
        }
        let inspected = self.inspect_boundary(boundary, identity)?;
        let BoundaryReference::WindowsJob { name } = boundary else {
            unreachable!("inspect_boundary 已拒絕非 Job 邊界")
        };
        let mut verified = Vec::new();
        for member in inspected.members {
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
            // 只排除經映像、引數與 Job 名稱驗證的持有程序；同映像的服務程序仍列入停止範圍。
            if matches!(
                self.member_role(
                    member.pid,
                    member.start_time,
                    &image,
                    process.0,
                    name,
                    identity
                ),
                MemberRole::Root | MemberRole::Service
            ) {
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
        let inspected = self.inspect_boundary(boundary, identity)?;
        if !inspected.stoppable {
            return Err(failure(
                ErrorCode::IdentityUnverified,
                "停止前 Job 身分已變動",
                name,
            ));
        }
        // 只有 PID 與建立時間都相符的成員才是 root；Job 內重用同 PID 的後代不送 root 訊號。
        let root = if inspected.members.iter().any(|member| member == identity) {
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
        let mut escapes = EscapeInventory::default();
        escapes.capture(job.0, &inspected.members);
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
        let inspected = self.inspect_boundary(boundary, identity)?;
        escapes.capture(job.0, &inspected.members);
        if !inspected.stoppable {
            // 持有程序可能在寬限期內正常退出；只對已核對且持續持有的 Job 查詢是否已清空。
            if members(job.0).is_ok_and(|pids| pids.is_empty()) {
                return escapes.verify_exit();
            }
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
                return escapes.verify_exit();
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
/// `exit_marker_dir` 存在時，確認 Job 只剩持有程序與 console host 後先寫入結束證明再退出。
pub fn run_holder(args: &[String], exit_marker_dir: Option<&Path>) -> io::Result<()> {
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
            Ok(false) => {
                // Job 只剩持有程序時已無其他 handle 能再加入成員；寫入失敗則保守地不留證明。
                if let Some(directory) = exit_marker_dir {
                    let _ = std::fs::create_dir_all(directory)
                        .and_then(|()| std::fs::write(exit_marker_path(directory, &args[1]), b""));
                }
                return Ok(());
            }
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
        if !is_console_host(&process_image(process.0)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use agent_proc_core::types::{
        BoundaryReference, ExecutionDomain, ProcessIdentity, ProcessStatus,
    };

    use super::{
        EscapeInventory, Handle, MemberRole, WindowsJobBackend, classify_member, created,
        escaped_descendants, exit_marker_path, holder_arguments_match, quote, token_sid,
    };

    #[test]
    fn escape_detection_follows_verified_parent_chains_and_excludes_console_hosts() {
        let relationships = [
            (6, 3),
            (3, 2),
            (2, 1),
            (4, 1),
            (5, 4),
            (7, 1),
            (8, 1),
            (9, 10),
            (11, 10),
        ];
        let (escaped, errors) = escaped_descendants(
            &relationships,
            [(1, 10), (10, 20)],
            |pid| {
                let time = match pid {
                    2 | 3 => 11,
                    4 => 9,
                    5 => panic!("不應沿 PID 重用的關係往下追蹤"),
                    6..=9 => pid as u64 + 6,
                    11 => return Ok(None),
                    _ => unreachable!(),
                };
                Ok(Some((if pid == 9 { 21 } else { time }, pid)))
            },
            |pid| {
                let image = match pid {
                    2 => "pwsh.exe",
                    3 => "node.exe",
                    4 => panic!("早於父程序時不可進一步查詢"),
                    6 => return Ok(None), // Job 內程序
                    7 => "ConHost.EXE",
                    8 => "OpenConsole.exe",
                    9 => "second-root-child.exe",
                    _ => unreachable!(),
                };
                Ok(Some(PathBuf::from(image)))
            },
        );
        assert!(errors.is_empty());
        assert_eq!(
            escaped.into_iter().collect::<Vec<_>>(),
            vec![
                ((2, 11), PathBuf::from("pwsh.exe")),
                ((3, 11), PathBuf::from("node.exe")),
                ((9, 21), PathBuf::from("second-root-child.exe")),
            ]
        );
    }

    #[test]
    fn escape_detection_reports_unreadable_creation_time() {
        let (_, errors) = escaped_descendants(
            &[(2, 1)],
            [(1, 10)],
            |_| Err::<Option<(u64, ())>, _>(io::Error::from(io::ErrorKind::PermissionDenied)),
            |()| unreachable!("建立時間未知時不可進一步查詢"),
        );
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn escape_inventory_allows_delayed_exit() {
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        };

        let mut child = Command::new("ping.exe")
            .args(["-n", "2", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let start_time = created(child.as_raw_handle()).unwrap();
        let process = Handle::new(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        })
        .unwrap();
        assert!(child.try_wait().unwrap().is_none());
        let mut inventory = EscapeInventory::default();
        inventory
            .known
            .insert((pid, start_time), (PathBuf::from("ping.exe"), process));
        inventory.verify_exit().unwrap();
        assert!(child.wait().unwrap().success());
    }

    fn root() -> ProcessIdentity {
        ProcessIdentity {
            domain: ExecutionDomain("local".into()),
            pid: 100,
            start_time: 42,
        }
    }

    #[test]
    fn member_roles_use_identity_and_verified_holder_not_image_name() {
        let holder = Path::new(r"C:\bin\agent-proc.exe");
        let service = Path::new(r"C:\bin\node.exe");
        let identity = root();
        let classify = |pid, created, image: &Path, verified| {
            classify_member(pid, created, image, holder, &identity, || verified)
        };
        assert_eq!(classify(100, 42, service, false), MemberRole::Root);
        // Job 內以 root PID 重新出現且晚於 root 建立者，是邊界內後代而非 root。
        assert_eq!(classify(100, 43, service, false), MemberRole::Service);
        // 早於 root 建立者不可能是後代重用，必須視為身分不符。
        assert_eq!(classify(100, 41, service, false), MemberRole::RootMismatch);
        // 服務自己執行同映像程式時，未通過持有程序驗證就必須列入服務成員。
        assert_eq!(classify(200, 50, holder, false), MemberRole::Service);
        assert_eq!(classify(200, 50, holder, true), MemberRole::Holder);
        assert_eq!(
            classify(
                300,
                60,
                Path::new(r"C:\Windows\System32\conhost.exe"),
                false
            ),
            MemberRole::ConsoleHost
        );
    }

    #[test]
    fn vanished_job_name_is_stopped_only_with_holder_attestation() {
        let directory = std::env::temp_dir().join(format!(
            "agent-proc-exit-marker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let name = format!(
            "Local\\agent-proc-{}-missing-job-test",
            token_sid().unwrap()
        );
        let boundary = BoundaryReference::WindowsJob { name: name.clone() };
        let plain = WindowsJobBackend::new(PathBuf::from("holder.exe"), Duration::ZERO);
        let attested = WindowsJobBackend::new(PathBuf::from("holder.exe"), Duration::ZERO)
            .with_exit_marker_dir(directory.clone());
        // 名稱消失本身不代表成員已退出（持有程序可能被終止而服務仍在）。
        assert_eq!(
            plain.inspect_boundary(&boundary, &root()).unwrap().status,
            ProcessStatus::Unknown
        );
        assert_eq!(
            attested
                .inspect_boundary(&boundary, &root())
                .unwrap()
                .status,
            ProcessStatus::Unknown
        );
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(exit_marker_path(&directory, &name), b"").unwrap();
        let inspected = attested.inspect_boundary(&boundary, &root()).unwrap();
        assert_eq!(inspected.status, ProcessStatus::Stopped);
        assert!(!inspected.stoppable && inspected.members.is_empty());
        std::fs::remove_dir_all(&directory).unwrap();
    }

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
