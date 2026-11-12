#![cfg(windows)]

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, FILETIME, GetLastError, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation, SetLastError,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_ALWAYS,
};
use windows_sys::Win32::System::Console::GetConsoleWindow;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_PROCESS_ID_LIST,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, OpenJobObjectW, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    CREATE_SUSPENDED, CreateProcessW, DETACHED_PROCESS, GetCurrentProcess, GetCurrentProcessId,
    GetProcessHandleCount, GetProcessTimes, OpenProcess, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW,
    TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindowVisible, PostMessageW, WM_CLOSE};

const WAIT_MS: u64 = 5000;
// job-object-security-and-access-rights 定義的 QUERY | TERMINATE | ASSIGN_PROCESS。
const ACCESS: u32 = 0x0004 | 0x0008 | 0x0001;
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn error() -> io::Error {
    io::Error::last_os_error()
}

struct Handle(HANDLE);
impl Handle {
    fn new(value: HANDLE) -> io::Result<Self> {
        if value.is_null() || value == INVALID_HANDLE_VALUE {
            Err(error())
        } else {
            Ok(Self(value))
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn job_name() -> OsString {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("Local\\m0-s7-{}-{nonce}", std::process::id()).into()
}

fn create_job(name: &OsStr) -> io::Result<Handle> {
    create_job_with_inheritance(name, false)
}

fn create_job_with_inheritance(name: &OsStr, inherit: bool) -> io::Result<Handle> {
    // OW 限於物件擁有者，SY 保留系統存取；不設 kill-on-close。
    let sddl = wide(OsStr::new("D:P(A;;GA;;;OW)(A;;GA;;;SY)"));
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: i32::from(inherit),
    };
    unsafe { SetLastError(0) };
    let raw = unsafe { CreateJobObjectW(&attributes, wide(name).as_ptr()) };
    let already_exists = unsafe { GetLastError() } == 183;
    let result = Handle::new(raw);
    unsafe { LocalFree(descriptor) };
    if already_exists {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "測試 Job 名稱已存在",
        ));
    }
    result
}

fn open_job(name: &OsStr, access: u32) -> io::Result<Handle> {
    Handle::new(unsafe { OpenJobObjectW(access, 0, wide(name).as_ptr()) })
}

fn members(job: &Handle) -> io::Result<Vec<u32>> {
    // 結構最後欄位是可變長度陣列；固定配置 256 個項目供此 spike 使用。
    let mut buffer = vec![0_u64; 256];
    let ok = unsafe {
        QueryInformationJobObject(
            job.0,
            JobObjectBasicProcessIdList,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * size_of::<u64>()) as u32,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(error());
    }
    let header = unsafe { &*(buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()) };
    let count = header.NumberOfProcessIdsInList as usize;
    let offset = (std::ptr::addr_of!(header.ProcessIdList) as usize - buffer.as_ptr() as usize) / 8;
    Ok(buffer[offset..offset + count]
        .iter()
        .map(|pid| *pid as u32)
        .collect())
}

fn limit_flags(job: &Handle) -> io::Result<u32> {
    limit_flags_raw(job.0)
}

fn limit_flags_raw(handle: HANDLE) -> io::Result<u32> {
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    if unsafe {
        QueryInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            null_mut(),
        )
    } == 0
    {
        return Err(error());
    }
    Ok(limits.BasicLimitInformation.LimitFlags)
}

fn probe() -> io::Result<()> {
    let pid = unsafe { GetCurrentProcessId() };
    let mut in_job = 0;
    if unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job) } == 0 {
        return Err(error());
    }
    println!("probe_pid={pid} in_job={}", in_job != 0);
    if in_job != 0 {
        let flags = limit_flags_raw(null_mut())?;
        println!(
            "job_limit_flags=0x{flags:x} breakaway_ok={} silent_breakaway_ok={} kill_on_close={}",
            flags & JOB_OBJECT_LIMIT_BREAKAWAY_OK != 0,
            flags & windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK
                != 0,
            flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0,
        );
    } else {
        println!("job_limit_flags=unavailable(no-job)");
    }

    let snapshot = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
    let mut entries = Vec::new();
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut ok = unsafe { Process32FirstW(snapshot.0, &mut entry) };
    while ok != 0 {
        let end = entry
            .szExeFile
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        entries.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
        ok = unsafe { Process32NextW(snapshot.0, &mut entry) };
    }
    let mut cursor = pid;
    for depth in 0..32 {
        let Some((_, parent, name)) = entries
            .iter()
            .find(|(process_id, _, _)| *process_id == cursor)
        else {
            break;
        };
        let process_membership = if cursor == pid {
            Ok(in_job != 0)
        } else {
            Handle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, cursor) })
                .and_then(|process| {
                    let mut member = 0;
                    if unsafe { IsProcessInJob(process.0, null_mut(), &mut member) } == 0 {
                        Err(error())
                    } else {
                        Ok(member != 0)
                    }
                })
        };
        println!("parent_chain[{depth}] pid={cursor} image={name} in_job={process_membership:?}");
        if *parent == 0 || *parent == cursor {
            break;
        }
        cursor = *parent;
    }
    Ok(())
}

fn process_resources(process: HANDLE) -> io::Result<(usize, u32)> {
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { zeroed() };
    counters.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut handles = 0;
    let counter_size = counters.cb;
    if unsafe { GetProcessMemoryInfo(process, &mut counters, counter_size) } == 0
        || unsafe { GetProcessHandleCount(process, &mut handles) } == 0
    {
        return Err(error());
    }
    Ok((counters.WorkingSetSize, handles))
}

fn identity(pid: u32, job: &Handle) -> io::Result<(u64, bool)> {
    let process = Handle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
    let created = creation_time(&process)?;
    let mut in_job = 0;
    if unsafe { IsProcessInJob(process.0, job.0, &mut in_job) } == 0 {
        return Err(error());
    }
    Ok((created, in_job != 0))
}

fn creation_time(process: &Handle) -> io::Result<u64> {
    let mut creation: FILETIME = unsafe { zeroed() };
    let mut exit: FILETIME = unsafe { zeroed() };
    let mut kernel: FILETIME = unsafe { zeroed() };
    let mut user: FILETIME = unsafe { zeroed() };
    if unsafe { GetProcessTimes(process.0, &mut creation, &mut exit, &mut kernel, &mut user) } == 0
    {
        return Err(error());
    }
    Ok(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
}

fn log_handle(path: &Path) -> io::Result<Handle> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    Handle::new(unsafe {
        CreateFileW(
            wide(path.as_os_str()).as_ptr(),
            FILE_APPEND_DATA,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes,
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    })
}

fn nul_handle() -> io::Result<Handle> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    Handle::new(unsafe {
        CreateFileW(
            wide(OsStr::new("NUL")).as_ptr(),
            0x8000_0000,
            FILE_SHARE_READ,
            &attributes,
            3,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    })
}

fn start_root(
    job: &Handle,
    dir: &Path,
    root_first: bool,
    console_flag: u32,
    duplicate_job: bool,
) -> io::Result<(Handle, u32)> {
    let log = log_handle(&dir.join("output.log"))?;
    let input = nul_handle()?;
    let exe = env::current_exe()?;
    let cmd = format!(
        "\"{}\" worker root \"{}\" {}",
        exe.display(),
        dir.display(),
        root_first
    );
    let mut command = wide(OsStr::new(&cmd));
    let mut startup: STARTUPINFOW = unsafe { zeroed() };
    startup.cb = size_of::<STARTUPINFOW>() as u32;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = input.0;
    startup.hStdOutput = log.0;
    startup.hStdError = log.0;
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    if unsafe {
        CreateProcessW(
            wide(exe.as_os_str()).as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | console_flag,
            null(),
            null(),
            &startup,
            &mut info,
        )
    } == 0
    {
        return Err(error());
    }
    let process = Handle::new(info.hProcess)?;
    let thread_handle = Handle::new(info.hThread)?;
    if duplicate_job {
        let mut duplicate = null_mut();
        if unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                job.0,
                process.0,
                &mut duplicate,
                0,
                0,
                2,
            )
        } == 0
        {
            unsafe { TerminateProcess(process.0, 1) };
            return Err(error());
        }
    }
    if unsafe { AssignProcessToJobObject(job.0, process.0) } == 0 {
        let cause = error();
        unsafe {
            TerminateProcess(process.0, 1);
            WaitForSingleObject(process.0, 5000);
        }
        return Err(cause);
    }
    if unsafe { ResumeThread(thread_handle.0) } == u32::MAX {
        let cause = error();
        unsafe {
            TerminateProcess(process.0, 1);
            WaitForSingleObject(process.0, 5000);
        }
        return Err(cause);
    }
    Ok((process, info.dwProcessId))
}

fn worker(args: &[String]) -> io::Result<()> {
    let role = &args[2];
    let dir = Path::new(&args[3]);
    let root_first = args[4] == "true";
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("pids.txt"))?;
    let hwnd = unsafe { GetConsoleWindow() };
    writeln!(
        file,
        "{role} {} console_hwnd={} visible={}",
        std::process::id(),
        hwnd as usize,
        if hwnd.is_null() {
            0
        } else {
            unsafe { IsWindowVisible(hwnd) }
        }
    )?;
    if role != "grandchild" {
        Command::new(env::current_exe()?)
            .args([
                "worker",
                if role == "root" {
                    "child"
                } else {
                    "grandchild"
                },
                &args[3],
                &args[4],
            ])
            .spawn()?;
    }
    if role == "root" && root_first {
        return Ok(());
    }
    for sequence in 0..300 {
        println!("{role} stdout {sequence}");
        eprintln!("{role} stderr {sequence}");
        thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

fn daemon(args: &[String]) -> io::Result<()> {
    let dir = Path::new(&args[2]);
    let name = OsStr::new(&args[3]);
    let root_first = args[4] == "true";
    let console_flag = if args[5] == "no-window" {
        CREATE_NO_WINDOW
    } else {
        DETACHED_PROCESS
    };
    let job = create_job(name)?;
    let (_root_process, pid) = start_root(&job, dir, root_first, console_flag, false)?;
    fs::write(
        dir.join("ready.txt"),
        format!("{pid} {}", std::process::id()),
    )?;
    loop {
        if dir.join("stop-daemon.txt").exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn spawn_job_holder(job: &Handle, dir: &Path) -> io::Result<(Handle, u32)> {
    let executable = env::current_exe()?;
    let command_line = format!("\"{}\" holder \"{}\"", executable.display(), dir.display());
    let mut command_line = wide(OsStr::new(&command_line));
    let input = nul_handle()?;
    let mut startup: STARTUPINFOW = unsafe { zeroed() };
    startup.cb = size_of::<STARTUPINFOW>() as u32;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = input.0;
    startup.hStdOutput = input.0;
    startup.hStdError = input.0;
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    if unsafe {
        CreateProcessW(
            wide(executable.as_os_str()).as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED | CREATE_NO_WINDOW,
            null(),
            null(),
            &startup,
            &mut info,
        )
    } == 0
    {
        return Err(error());
    }
    let process = Handle::new(info.hProcess)?;
    let thread_handle = Handle::new(info.hThread)?;
    if unsafe { AssignProcessToJobObject(job.0, process.0) } == 0 {
        let cause = error();
        unsafe {
            TerminateProcess(process.0, 1);
            WaitForSingleObject(process.0, 5000);
        }
        return Err(cause);
    }
    if unsafe { ResumeThread(thread_handle.0) } == u32::MAX {
        let cause = error();
        unsafe {
            TerminateProcess(process.0, 1);
            WaitForSingleObject(process.0, 5000);
        }
        return Err(cause);
    }
    Ok((process, info.dwProcessId))
}

fn holder_daemon(args: &[String]) -> io::Result<()> {
    let dir = Path::new(&args[2]);
    let name = OsStr::new(&args[3]);
    let candidate = &args[4];
    let root_first = args[5] == "true";
    let job = create_job_with_inheritance(name, candidate == "A")?;
    let holder = if candidate == "A" {
        Some(spawn_job_holder(&job, dir)?)
    } else {
        None
    };
    if candidate == "A" && unsafe { SetHandleInformation(job.0, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(error());
    }
    let (_root_process, root_pid) =
        start_root(&job, dir, root_first, CREATE_NO_WINDOW, candidate == "B")?;
    let holder_pid = holder.as_ref().map(|(_, pid)| *pid).unwrap_or(root_pid);
    fs::write(dir.join("holder-pid.txt"), holder_pid.to_string())?;
    fs::write(dir.join("ready.txt"), format!("{root_pid} {holder_pid}"))?;
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

fn holder(args: &[String]) -> io::Result<()> {
    let dir = Path::new(&args[2]);
    let process = unsafe { GetCurrentProcess() };
    let (working_set, handles) = process_resources(process)?;
    let window = unsafe { GetConsoleWindow() };
    fs::write(
        dir.join("holder-info.txt"),
        format!(
            "pid={} visible={} working_set={working_set} handles={handles}",
            unsafe { GetCurrentProcessId() },
            !window.is_null() && unsafe { IsWindowVisible(window) } != 0
        ),
    )?;
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

struct HolderCleanup {
    job_name: OsString,
    job: Option<Handle>,
    daemon: Option<Child>,
    known_processes: Vec<(u32, u64)>,
}

impl Drop for HolderCleanup {
    fn drop(&mut self) {
        if self.job.is_none() {
            self.job = open_job(&self.job_name, ACCESS).ok();
        }
        if let Some(job) = &self.job {
            unsafe {
                TerminateJobObject(job.0, 0);
                WaitForSingleObject(job.0, 5000);
            }
        }
        for &(pid, created) in &self.known_processes {
            if let Ok(process) = Handle::new(unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | 0x0001 | SYNCHRONIZE_ACCESS,
                    0,
                    pid,
                )
            }) && creation_time(&process).ok() == Some(created)
                && unsafe { WaitForSingleObject(process.0, 0) } != 0
            {
                unsafe {
                    TerminateProcess(process.0, 0);
                    WaitForSingleObject(process.0, 5000);
                }
            }
        }
        if let Some(daemon) = &mut self.daemon {
            if daemon.try_wait().ok().flatten().is_none() {
                let _ = daemon.kill();
            }
            let _ = daemon.wait();
        }
    }
}

fn inspect_process(pid: u32) -> io::Result<(Handle, u64, usize, u32)> {
    let process = Handle::new(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | 0x0001 | SYNCHRONIZE_ACCESS,
            0,
            pid,
        )
    })?;
    let created = creation_time(&process)?;
    let (working_set, handles) = process_resources(process.0)?;
    Ok((process, created, working_set, handles))
}

fn run_holder_case(root: &Path, candidate: &str, scenario: &str) -> io::Result<()> {
    let dir = root.join(format!("{candidate}-{scenario}"));
    fs::create_dir_all(&dir)?;
    let name = job_name();
    let mut cleanup = HolderCleanup {
        job_name: name.clone(),
        job: None,
        daemon: None,
        known_processes: Vec::new(),
    };
    let mut daemon = Command::new(env::current_exe()?);
    daemon.args([
        "holder-daemon",
        &dir.display().to_string(),
        &name.to_string_lossy(),
        candidate,
        &(scenario == "root-first").to_string(),
    ]);
    daemon.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    cleanup.daemon = Some(daemon.spawn()?);
    let ready = wait_for(&dir.join("ready.txt"))?;
    let mut values = ready.split_whitespace();
    let root_pid: u32 = values.next().unwrap().parse().unwrap();
    let holder_pid: u32 = values.next().unwrap().parse().unwrap();
    if candidate == "A" {
        wait_for(&dir.join("holder-info.txt"))?;
    }
    if scenario == "root-first" {
        let root = Handle::new(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE_ACCESS,
                0,
                root_pid,
            )
        })?;
        let result = unsafe { WaitForSingleObject(root.0, 5000) };
        println!(
            "candidate={candidate} root_first_root_exit_observed={}",
            result == 0
        );
        if result != 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "root 未於期限內退出",
            ));
        }
    }
    wait_for_lines(&dir.join("pids.txt"), 3)?;
    let job = open_job(&name, ACCESS)?;
    let members_before = members(&job)?;
    let process_log = fs::read_to_string(dir.join("pids.txt")).unwrap_or_default();
    for pid in process_log
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1)?.parse::<u32>().ok())
        .chain([holder_pid])
    {
        if members_before.contains(&pid)
            && !cleanup
                .known_processes
                .iter()
                .any(|(known, _)| *known == pid)
            && let Ok((_, created, _, _)) = inspect_process(pid)
        {
            cleanup.known_processes.push((pid, created));
        }
    }
    if scenario == "root-first" {
        let descendants: Vec<_> = cleanup
            .known_processes
            .iter()
            .map(|&(pid, created)| {
                let alive = Handle::new(unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE_ACCESS,
                        0,
                        pid,
                    )
                })
                .map(|process| {
                    creation_time(&process).ok() == Some(created)
                        && unsafe { WaitForSingleObject(process.0, 0) } != 0
                })
                .unwrap_or(false);
                (pid, alive)
            })
            .collect();
        println!("candidate={candidate} root_first_remaining_members={descendants:?}");
    }
    let root_resources = inspect_process(root_pid).map(|(_, _, memory, handles)| (memory, handles));
    let holder_resources =
        inspect_process(holder_pid).map(|(_, _, memory, handles)| (memory, handles));
    println!(
        "candidate={candidate} scenario={scenario} members_before={members_before:?} root_pid={root_pid} holder_pid={holder_pid} root_resources={root_resources:?} holder_resources={holder_resources:?} holder_info={}",
        fs::read_to_string(dir.join("holder-info.txt")).unwrap_or_else(|_| "root-is-holder".into())
    );
    cleanup.job = Some(job);

    if scenario == "external-holder-kill" {
        let (holder, _, _, _) = inspect_process(holder_pid)?;
        unsafe {
            TerminateProcess(holder.0, 91);
            let wait = WaitForSingleObject(holder.0, 5000);
            println!("external_holder_terminated=true pid={holder_pid} process_wait={wait}");
        }
    }
    if scenario == "external-root-kill" {
        let (root, _, _, _) = inspect_process(root_pid)?;
        unsafe {
            TerminateProcess(root.0, 92);
            let wait = WaitForSingleObject(root.0, 5000);
            println!("external_root_terminated=true pid={root_pid} process_wait={wait}");
        }
    }
    if scenario == "external-holder-kill" || scenario == "external-root-kill" {
        println!(
            "external_holder_loss_live_daemon=true members_after={:?} job_name_open={}",
            members(cleanup.job.as_ref().unwrap())?,
            open_job(&name, ACCESS).is_ok()
        );
    }

    // 關閉 daemon 對 Job 的 handle 後強制結束 daemon，模擬 daemon 被強殺。
    cleanup.job.take();
    let daemon = cleanup.daemon.as_mut().unwrap();
    daemon.kill()?;
    daemon.wait()?;

    if scenario == "external-holder-kill" || scenario == "external-root-kill" {
        let survivors: Vec<_> = cleanup
            .known_processes
            .iter()
            .map(|&(pid, created)| {
                let alive = Handle::new(unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE_ACCESS,
                        0,
                        pid,
                    )
                })
                .map(|process| {
                    creation_time(&process).ok() == Some(created)
                        && unsafe { WaitForSingleObject(process.0, 0) } != 0
                })
                .unwrap_or(false);
                (pid, alive)
            })
            .collect();
        println!("external_holder_loss_survivors={survivors:?}");
    }

    let reopened = open_job(&name, ACCESS);
    match reopened {
        Ok(job) => {
            let current = members(&job)?;
            println!("candidate={candidate} scenario={scenario} reopen=true members={current:?}");
            if scenario == "explicit-stop" {
                let holder = Handle::new(unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE_ACCESS,
                        0,
                        holder_pid,
                    )
                })?;
                let stopped = unsafe { TerminateJobObject(job.0, 0) };
                let holder_wait = unsafe { WaitForSingleObject(holder.0, 5000) };
                println!(
                    "explicit_stop_ok={} holder_wait={} holder_signaled={}",
                    stopped != 0,
                    holder_wait,
                    holder_wait == 0
                );
            }
            cleanup.job = Some(job);
        }
        Err(cause) => println!(
            "candidate={candidate} scenario={scenario} reopen=false error={cause} verdict=stoppable_false"
        ),
    }
    Ok(())
}

fn run_holders(root: &Path) -> io::Result<()> {
    for candidate in ["A", "B"] {
        for scenario in [
            "normal",
            "root-first",
            "explicit-stop",
            if candidate == "A" {
                "external-holder-kill"
            } else {
                "external-root-kill"
            },
        ] {
            run_holder_case(root, candidate, scenario)?;
        }
        run_holder_outer_case(root, candidate)?;
    }
    Ok(())
}

fn run_holder_outer_case(root: &Path, candidate: &str) -> io::Result<()> {
    let dir = root.join(format!("{candidate}-outer-job-forbidden"));
    fs::create_dir_all(&dir)?;
    let scope_name = job_name();
    let outer_name = job_name();
    let outer = create_job(&outer_name)?;
    let mut guard = OuterCaseCleanup {
        outer: Some(outer),
        daemon: None,
    };
    let executable = env::current_exe()?;
    let command_text = format!(
        "\"{}\" holder-daemon \"{}\" \"{}\" {candidate} false",
        executable.display(),
        dir.display(),
        scope_name.to_string_lossy()
    );
    let mut command = wide(OsStr::new(&command_text));
    let mut startup: STARTUPINFOW = unsafe { zeroed() };
    startup.cb = size_of::<STARTUPINFOW>() as u32;
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    if unsafe {
        CreateProcessW(
            wide(executable.as_os_str()).as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_SUSPENDED | CREATE_NO_WINDOW,
            null(),
            null(),
            &startup,
            &mut info,
        )
    } == 0
    {
        return Err(error());
    }
    let daemon = Handle::new(info.hProcess)?;
    let daemon_thread = Handle::new(info.hThread)?;
    guard.daemon = Some(daemon);
    if unsafe {
        AssignProcessToJobObject(
            guard.outer.as_ref().unwrap().0,
            guard.daemon.as_ref().unwrap().0,
        )
    } == 0
    {
        let cause = error();
        return Err(cause);
    }
    if unsafe { ResumeThread(daemon_thread.0) } == u32::MAX {
        let cause = error();
        return Err(cause);
    }
    let ready = wait_for(&dir.join("ready.txt"))?;
    let mut values = ready.split_whitespace();
    let root_pid: u32 = values.next().unwrap().parse().unwrap();
    let holder_pid: u32 = values.next().unwrap().parse().unwrap();
    if candidate == "A" {
        wait_for(&dir.join("holder-info.txt"))?;
    }
    wait_for_lines(&dir.join("pids.txt"), 3)?;
    let root = Handle::new(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE_ACCESS,
            0,
            root_pid,
        )
    })?;
    let root_exit = unsafe { WaitForSingleObject(root.0, 5000) } == 0;
    let scoped = open_job(&scope_name, ACCESS)?;
    let before = members(&scoped)?;
    let mut watched = Vec::new();
    let process_log = fs::read_to_string(dir.join("pids.txt")).unwrap_or_default();
    for pid in process_log
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1)?.parse::<u32>().ok())
        .chain([root_pid, holder_pid])
    {
        if before.contains(&pid)
            && let Ok((process, _, _, _)) = inspect_process(pid)
        {
            watched.push((pid, process));
        }
    }
    println!(
        "candidate={candidate} outer_forbidden daemon_pid={} root_exit={root_exit} outer_members={:?} scope_members={before:?} holder={}",
        info.dwProcessId,
        members(guard.outer.as_ref().unwrap())?,
        fs::read_to_string(dir.join("holder-info.txt")).unwrap_or_else(|_| "root-is-holder".into())
    );
    unsafe {
        TerminateProcess(guard.daemon.as_ref().unwrap().0, 0);
        WaitForSingleObject(guard.daemon.as_ref().unwrap().0, 5000);
    }
    println!(
        "candidate={candidate} outer_forbidden scope_reopen_after_daemon={}",
        open_job(&scope_name, ACCESS).is_ok()
    );
    let outer_stop = unsafe { TerminateJobObject(guard.outer.as_ref().unwrap().0, 0) };
    let stopped: Vec<_> = watched
        .iter()
        .map(|(pid, process)| (*pid, unsafe { WaitForSingleObject(process.0, 5000) } == 0))
        .collect();
    println!(
        "candidate={candidate} outer_forbidden outer_terminate_ok={} members_stopped={stopped:?}",
        outer_stop != 0
    );
    drop(scoped);
    drop(watched);
    Ok(())
}

struct OuterCaseCleanup {
    outer: Option<Handle>,
    daemon: Option<Handle>,
}

impl Drop for OuterCaseCleanup {
    fn drop(&mut self) {
        if let Some(outer) = &self.outer {
            unsafe {
                TerminateJobObject(outer.0, 0);
                WaitForSingleObject(outer.0, 5000);
            }
        }
        if let Some(daemon) = &self.daemon {
            unsafe {
                TerminateProcess(daemon.0, 0);
                WaitForSingleObject(daemon.0, 5000);
            }
        }
    }
}

struct Cleanup {
    job_name: OsString,
    job: Option<Handle>,
    outer_job: Option<Handle>,
    daemon: Option<Child>,
    daemon_handle: Option<Handle>,
    actor: Option<Child>,
    workers: Vec<(u32, u64)>,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        if self.job.is_none() {
            self.job = open_job(&self.job_name, ACCESS).ok();
        }
        if let Some(job) = &self.job {
            unsafe {
                TerminateJobObject(job.0, 0);
                WaitForSingleObject(job.0, 5000);
            }
        }
        // 僅補救回收先前驗過身分與 Job 成員資格的本次 fixture。
        for &(pid, expected) in &self.workers {
            if let Ok(process) = Handle::new(unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | 0x0001 | SYNCHRONIZE_ACCESS,
                    0,
                    pid,
                )
            }) && creation_time(&process).ok() == Some(expected)
                && unsafe { WaitForSingleObject(process.0, 0) } != 0
            {
                unsafe {
                    TerminateProcess(process.0, 0);
                    WaitForSingleObject(process.0, 5000);
                }
            }
        }
        if let Some(job) = &self.outer_job {
            unsafe {
                TerminateJobObject(job.0, 0);
                WaitForSingleObject(job.0, 5000);
            }
        }
        if let Some(handle) = &self.daemon_handle {
            unsafe {
                TerminateProcess(handle.0, 0);
                WaitForSingleObject(handle.0, 5000);
            }
        }
        for child in [&mut self.daemon, &mut self.actor].into_iter().flatten() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for(path: &Path) -> io::Result<String> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(WAIT_MS) {
        if let Ok(data) = fs::read_to_string(path) {
            return Ok(data);
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("等待 {} 逾時", path.display()),
    ))
}

fn wait_for_lines(path: &Path, count: usize) -> io::Result<String> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(WAIT_MS) {
        if let Ok(data) = fs::read_to_string(path)
            && data.lines().count() >= count
        {
            return Ok(data);
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("等待 {} 至少 {count} 行逾時", path.display()),
    ))
}

fn actor(args: &[String]) -> io::Result<()> {
    let dir = Path::new(&args[2]);
    let name = &args[3];
    let breakaway = args[4] == "true";
    let hwnd = unsafe { GetConsoleWindow() };
    fs::write(
        dir.join("actor.txt"),
        format!("{} {}", std::process::id(), hwnd as usize),
    )?;
    let mut command = Command::new(env::current_exe()?);
    command.args(["daemon", &args[2], name, &args[5], &args[6]]);
    command.creation_flags(
        DETACHED_PROCESS
            | if breakaway {
                CREATE_BREAKAWAY_FROM_JOB
            } else {
                0
            },
    );
    let result = command.spawn();
    fs::write(
        dir.join("spawn.txt"),
        match result {
            Ok(child) => format!("ok {}", child.id()),
            Err(cause) => format!("error {cause}"),
        },
    )?;
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

fn run_case(
    dir: &Path,
    label: &str,
    root_first: bool,
    no_window: bool,
    outer: bool,
    breakaway: bool,
    close_console: bool,
) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let name = job_name();
    let mut cleanup = Cleanup {
        job_name: name.clone(),
        job: None,
        outer_job: None,
        daemon: None,
        daemon_handle: None,
        actor: None,
        workers: Vec::new(),
    };
    println!("CASE {label} job={}", name.to_string_lossy());
    if outer {
        let outer_job = create_job(&job_name())?;
        if breakaway {
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            if unsafe {
                SetInformationJobObject(
                    outer_job.0,
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            } == 0
            {
                return Err(error());
            }
        }
        cleanup.outer_job = Some(outer_job);
        let mut actor = Command::new(env::current_exe()?);
        actor.args([
            "actor",
            &dir.display().to_string(),
            &name.to_string_lossy(),
            &(label != "outer-fallback").to_string(),
            &root_first.to_string(),
            if no_window { "no-window" } else { "detached" },
        ]);
        // actor 在 gate 檔出現前不得繼續，避免尚未納入外層 Job 就建立 daemon。
        actor.creation_flags(CREATE_NEW_CONSOLE);
        let child = actor.spawn()?;
        let actor_pid = child.id();
        cleanup.actor = Some(child);
        let process = Handle::new(unsafe { OpenProcess(0x0100 | 0x0001, 0, actor_pid) })?;
        let assigned =
            unsafe { AssignProcessToJobObject(cleanup.outer_job.as_ref().unwrap().0, process.0) };
        println!(
            "outer_assign={assigned} error={}",
            if assigned == 0 {
                error().to_string()
            } else {
                "none".into()
            }
        );
        if assigned == 0 {
            return Err(error());
        }
        fs::write(dir.join("gate.txt"), "go")?;
        let spawn = wait_for(&dir.join("spawn.txt"))?;
        println!("actor_spawn={spawn}");
        if let Some(pid) = spawn.strip_prefix("ok ") {
            let pid: u32 = pid.trim().parse().unwrap();
            cleanup.daemon_handle = Some(Handle::new(unsafe {
                OpenProcess(
                    0x0001 | SYNCHRONIZE_ACCESS | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                )
            })?);
            let mut member = 0;
            let checked = unsafe {
                IsProcessInJob(
                    cleanup.daemon_handle.as_ref().unwrap().0,
                    cleanup.outer_job.as_ref().unwrap().0,
                    &mut member,
                )
            };
            println!("daemon_in_outer_job={} query_ok={checked}", member != 0);
        }
        if spawn.starts_with("error") {
            return Ok(());
        }
        let _ = wait_for(&dir.join("ready.txt"))?;
        if close_console {
            let actor_data = wait_for(&dir.join("actor.txt"))?;
            let hwnd: usize = actor_data
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            if hwnd != 0 {
                unsafe { PostMessageW(hwnd as *mut _, WM_CLOSE, 0, 0) };
            }
            println!("console_close_posted={}", hwnd != 0);
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                if cleanup.actor.as_mut().unwrap().try_wait()?.is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            println!(
                "actor_after_console_close={:?}",
                cleanup.actor.as_mut().unwrap().try_wait()?
            );
        }
        // 外層 Job 在 case 結束前保持 handle；其成員只包含本測試 actor。
        let job = open_job(&name, ACCESS)?;
        cleanup.job = Some(job);
        observe(dir, &name, &mut cleanup, root_first)?;
    } else {
        let mut command = Command::new(env::current_exe()?);
        command.args([
            "daemon",
            &dir.display().to_string(),
            &name.to_string_lossy(),
            &root_first.to_string(),
            if no_window { "no-window" } else { "detached" },
        ]);
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        cleanup.daemon = Some(command.spawn()?);
        let _ = wait_for(&dir.join("ready.txt"))?;
        cleanup.job = Some(open_job(&name, ACCESS)?);
        observe(dir, &name, &mut cleanup, root_first)?;
    }
    if let Some(job) = &cleanup.job {
        println!("cleanup_members={:?}", members(job)?);
    }
    let workers = cleanup.workers.clone();
    drop(cleanup);
    let remaining: Vec<_> = workers
        .iter()
        .filter_map(|&(pid, created)| {
            Handle::new(unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE_ACCESS,
                    0,
                    pid,
                )
            })
            .ok()
            .filter(|process| {
                creation_time(process).ok() == Some(created)
                    && unsafe { WaitForSingleObject(process.0, 0) } != 0
            })
            .map(|_| pid)
        })
        .collect();
    println!(
        "post_cleanup_remaining={remaining:?} post_cleanup_job_open={}",
        open_job(&name, ACCESS).is_ok()
    );
    if !remaining.is_empty() {
        return Err(io::Error::other("測試 fixture 未完全回收"));
    }
    Ok(())
}

fn observe(dir: &Path, name: &OsStr, cleanup: &mut Cleanup, root_first: bool) -> io::Result<()> {
    let ready = wait_for(&dir.join("ready.txt"))?;
    let root_pid: u32 = ready.split_whitespace().next().unwrap().parse().unwrap();
    let job = cleanup.job.as_ref().unwrap();
    let flags = limit_flags(job)?;
    println!(
        "target_job_limits=0x{flags:x} kill_on_close={}",
        flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0
    );
    thread::sleep(Duration::from_millis(950));
    let before = members(job)?;
    let identities: Vec<_> = before
        .iter()
        .map(|&pid| (pid, identity(pid, job)))
        .collect();
    println!("before={identities:?} root={root_pid} root_first={root_first}");
    let recorded = fs::read_to_string(dir.join("pids.txt"))?;
    println!("pids={}", recorded.trim());
    for line in recorded.lines() {
        let pid: u32 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        if before.contains(&pid) {
            let (created, member) = identity(pid, job)?;
            if member {
                cleanup.workers.push((pid, created));
            }
        }
    }
    let size_before = fs::metadata(dir.join("output.log"))?.len();
    // 刻意關閉 daemon 的 Job handle；此處的 watcher handle 也關閉，確保零 handle。
    cleanup.job.take();
    if let Some(child) = cleanup.daemon.as_mut() {
        if root_first {
            child.kill()?;
        } else {
            fs::write(dir.join("stop-daemon.txt"), "stop")?;
            println!("daemon_normal_exit={}", child.wait()?.success());
        }
        if root_first {
            child.wait()?;
        }
    }
    if let Some(handle) = &cleanup.daemon_handle {
        unsafe {
            TerminateProcess(handle.0, 0);
            WaitForSingleObject(handle.0, 5000);
        }
    }
    if let Some(child) = cleanup.actor.as_mut()
        && child.try_wait()?.is_none()
    {
        child.kill()?;
        child.wait()?;
    } else if let Some(child) = cleanup.actor.as_mut() {
        println!("actor_console_exit={:?}", child.try_wait()?);
    }
    if let Some(job) = &cleanup.outer_job {
        unsafe {
            TerminateJobObject(job.0, 0);
            WaitForSingleObject(job.0, 5000);
        }
        println!("outer_job_terminated=true");
    }
    thread::sleep(Duration::from_millis(800));
    let reopened = open_job(name, ACCESS);
    let size_after = fs::metadata(dir.join("output.log"))?.len();
    match reopened {
        Ok(job) => {
            let after = members(&job)?;
            let verified: Vec<_> = after
                .iter()
                .map(|&pid| (pid, identity(pid, &job)))
                .collect();
            println!(
                "reopen={verified:?} log_bytes={size_before}->{size_after} grew={}",
                size_after > size_before
            );
            cleanup.job = Some(job);
        }
        Err(cause) => {
            let alive: Vec<_> = cleanup
                .workers
                .iter()
                .map(|&(pid, created)| {
                    (
                        pid,
                        Handle::new(unsafe {
                            OpenProcess(
                                PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE_ACCESS,
                                0,
                                pid,
                            )
                        })
                        .map(|process| {
                            creation_time(&process).ok() == Some(created)
                                && unsafe { WaitForSingleObject(process.0, 0) } != 0
                        })
                        .unwrap_or(false),
                    )
                })
                .collect();
            println!(
                "reopen_error={cause} log_bytes={size_before}->{size_after} grew={} workers_alive={alive:?}",
                size_after > size_before
            );
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("probe") => probe(),
        Some("holder") => holder(&args),
        Some("holder-daemon") => holder_daemon(&args),
        Some("holders") => run_holders(&PathBuf::from(&args[2])),
        Some("worker") => worker(&args),
        Some("daemon") => daemon(&args),
        Some("actor") => {
            let dir = Path::new(&args[2]);
            wait_for(&dir.join("gate.txt"))?;
            actor(&args)
        }
        Some("run") => {
            let root = PathBuf::from(&args[2]);
            run_case(
                &root.join("baseline"),
                "baseline",
                false,
                false,
                false,
                false,
                false,
            )?;
            run_case(
                &root.join("root-first"),
                "root-first",
                true,
                true,
                false,
                false,
                false,
            )?;
            run_case(
                &root.join("outer-breakaway"),
                "outer-breakaway",
                false,
                false,
                true,
                true,
                true,
            )?;
            run_case(
                &root.join("outer-denied"),
                "outer-denied",
                false,
                false,
                true,
                false,
                false,
            )?;
            run_case(
                &root.join("outer-fallback"),
                "outer-fallback",
                false,
                true,
                true,
                false,
                false,
            )?;
            Ok(())
        }
        _ => {
            eprintln!("用法：m0-s7-spike run <此 worktree 內的空資料夾>");
            Ok(())
        }
    }
}
