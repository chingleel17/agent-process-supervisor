#![cfg(windows)]

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_proc_core::error::ErrorCode;
use agent_proc_core::traits::{ProcessBackend, SpawnRequest, SpawnedProcess};
use agent_proc_core::types::BoundaryReference;
use agent_proc_core::types::{ExecutionDomain, ProcessStatus, ProjectId, ServiceKey};
use agent_proc_platform_windows::job_backend::WindowsJobBackend;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, FILETIME, HANDLE};
use windows_sys::Win32::Storage::Packaging::Appx::GetPackageFullName;
use windows_sys::Win32::System::JobObjects::IsProcessInJob;
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, GetCurrentProcess, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
};

fn fixture() -> PathBuf {
    std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("agent-proc-fixture.exe")
}

fn backend(grace: Duration) -> WindowsJobBackend {
    WindowsJobBackend::new(PathBuf::from(env!("CARGO_BIN_EXE_job-holder")), grace)
}

/// 與 `job-holder` 測試程式相同的結束證明目錄。
fn marker_directory() -> PathBuf {
    std::env::temp_dir().join("agent-proc-test-job-exits")
}

fn marker_backend() -> WindowsJobBackend {
    backend(Duration::ZERO).with_exit_marker_dir(marker_directory())
}

fn marker_file(process: &SpawnedProcess) -> PathBuf {
    let agent_proc_core::types::BoundaryReference::WindowsJob { name } = &process.boundary else {
        panic!("預期 Windows Job 邊界");
    };
    marker_directory().join(name.replace('\\', "_"))
}

struct OwnedProcess {
    handle: HANDLE,
    start_time: u64,
}

impl OwnedProcess {
    fn get(pid: u32, time: u64) -> Self {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | 0x0010_0000,
                0,
                pid,
            )
        };
        assert!(!handle.is_null(), "測試程序的 handle 無法開啟：{pid}");
        Self {
            handle,
            start_time: time,
        }
    }

    fn current_time(&self) -> Option<u64> {
        let (mut created, mut exited, mut kernel, mut user): (
            FILETIME,
            FILETIME,
            FILETIME,
            FILETIME,
        ) = unsafe { std::mem::zeroed() };
        if unsafe {
            GetProcessTimes(
                self.handle,
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        } == 0
        {
            return None;
        }
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }

    fn alive(&self) -> bool {
        (unsafe { WaitForSingleObject(self.handle, 0) }) != 0
    }
}

impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if self.current_time() == Some(self.start_time) && self.alive() {
            unsafe {
                TerminateProcess(self.handle, 1);
                WaitForSingleObject(self.handle, 5000);
            }
        }
        unsafe { CloseHandle(self.handle) };
    }
}

struct Case {
    dir: PathBuf,
    process: SpawnedProcess,
    owned: Vec<OwnedProcess>,
}

/// 平行測試可能取得相同的時間戳，以序號確保暫存目錄名稱唯一。
static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Case {
    fn new(args: &[&str], grace: Duration) -> Self {
        let (dir, request) = Self::request(args);
        let process = backend(grace).spawn(&request).unwrap();
        Self {
            dir,
            process,
            owned: Vec::new(),
        }
    }

    fn request(args: &[&str]) -> (PathBuf, SpawnRequest) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "agent-proc-job-{}-{unique}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let request = SpawnRequest {
            service_key: ServiceKey {
                project: ProjectId(dir.to_string_lossy().into()),
                domain: ExecutionDomain("local".into()),
                service_name: "fixture".into(),
            },
            argv: std::iter::once(fixture().to_string_lossy().into_owned())
                .chain(args.iter().map(|a| a.to_string()))
                .collect(),
            cwd: dir.to_string_lossy().into(),
            log_path: dir.join("output.log").to_string_lossy().into(),
        };
        (dir, request)
    }

    fn capture(&mut self, minimum: usize) -> Vec<u32> {
        let expiry = Instant::now() + Duration::from_secs(10);
        let holder = PathBuf::from(env!("CARGO_BIN_EXE_job-holder"));
        let fixture = fixture();
        loop {
            if let Ok(inspected) = backend(Duration::ZERO)
                .inspect_boundary(&self.process.boundary, &self.process.identity)
            {
                let ours: Vec<_> = inspected
                    .members
                    .iter()
                    .filter(|member| {
                        let handle = unsafe {
                            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, member.pid)
                        };
                        if handle.is_null() {
                            return false;
                        }
                        let path = image(handle);
                        unsafe { CloseHandle(handle) };
                        path.eq_ignore_ascii_case(&holder.to_string_lossy())
                            || path.eq_ignore_ascii_case(&fixture.to_string_lossy())
                    })
                    .collect();
                if ours.len() >= minimum {
                    for member in &ours {
                        if !self
                            .owned
                            .iter()
                            .any(|owned| owned.current_time() == Some(member.start_time))
                        {
                            self.owned
                                .push(OwnedProcess::get(member.pid, member.start_time));
                        }
                    }
                    return ours.iter().map(|item| item.pid).collect();
                }
            }
            assert!(Instant::now() < expiry, "等待 Job 成員逾時");
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_exit(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && self.owned.iter().any(OwnedProcess::alive) {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(self.owned.iter().all(|process| !process.alive()));
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = backend(Duration::ZERO).terminate(&self.process.boundary, &self.process.identity);
        self.owned.clear();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn herdr_pane_readonly_tree_follows_owned_fixture_grandchildren_without_job_authority() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = PathBuf::from("target").join(format!("herdr-tree-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let request = SpawnRequest {
        service_key: ServiceKey {
            project: ProjectId(dir.to_string_lossy().into_owned()),
            domain: ExecutionDomain("local".into()),
            service_name: "owned-fixture".into(),
        },
        argv: vec![
            fixture().to_string_lossy().into_owned(),
            "--descendants".into(),
            "2".into(),
        ],
        cwd: dir.to_string_lossy().into_owned(),
        log_path: dir.join("output.log").to_string_lossy().into_owned(),
    };
    let process = backend(Duration::ZERO).spawn(&request).unwrap();
    let mut case = Case {
        dir,
        process,
        owned: Vec::new(),
    };
    case.capture(4);
    let pane = BoundaryReference::HerdrPane {
        scope_id: "scope-test".into(),
    };
    let inspected = backend(Duration::ZERO)
        .members(&pane, &case.process.identity)
        .unwrap();
    let fixture_image = fixture().to_string_lossy().into_owned();
    let service_members = inspected
        .iter()
        .filter(|member| {
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, member.pid) };
            if handle.is_null() {
                return false;
            }
            let path = image(handle);
            unsafe { CloseHandle(handle) };
            path.eq_ignore_ascii_case(&fixture_image)
        })
        .count();
    assert_eq!(service_members, 3);
    assert!(inspected.contains(&case.process.identity));
    assert!(
        inspected
            .iter()
            .all(|member| member.domain == case.process.identity.domain)
    );
    assert_eq!(
        backend(Duration::ZERO)
            .validate_stop(&pane, &case.process.identity)
            .unwrap_err()
            .code,
        ErrorCode::InvalidRequest
    );
}

#[test]
fn concurrent_spawns_do_not_leak_handles_into_other_scopes() {
    // daemon 會在不同連線執行緒同時啟動不同 ServiceKey 的服務。
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
    let mut cases: Vec<Case> = (0..6)
        .map(|_| {
            let (dir, request) = Case::request(&["--exit-after-secs", "30"]);
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                (dir, backend(Duration::ZERO).spawn(&request).unwrap())
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|worker| {
            let (dir, process) = worker.join().unwrap();
            Case {
                dir,
                process,
                owned: Vec::new(),
            }
        })
        .collect();
    for case in &mut cases {
        case.capture(2);
    }
    // 逐一停止 scope；其他服務仍存活時，已停止 scope 的日誌不得仍被他人繼承持有。
    while let Some(case) = cases.pop() {
        backend(Duration::ZERO)
            .terminate(&case.process.boundary, &case.process.identity)
            .unwrap();
        case.wait_exit();
        let log = case.dir.join("output.log");
        let deadline = Instant::now() + Duration::from_secs(5);
        let removed = loop {
            match fs::remove_file(&log) {
                Ok(()) => break Ok(()),
                Err(error) if Instant::now() >= deadline => break Err(error),
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        };
        assert!(
            removed.is_ok(),
            "日誌仍被其他 scope 的程序持有：{removed:?}，剩餘 {} 個 scope 存活",
            cases.len()
        );
    }
}

#[test]
fn descendants_survive_backend_drop_and_reconnect_then_stop() {
    let mut case = Case::new(
        &[
            "--descendants",
            "2",
            "--continuous-output",
            "--",
            "有空白 與中文",
        ],
        Duration::from_millis(50),
    );
    let pids = case.capture(4);
    assert!(matches!(
        case.process.boundary_quality,
        agent_proc_core::types::BoundaryQuality::Verified
            | agent_proc_core::types::BoundaryQuality::Unverified
    ));
    let warning = WindowsJobBackend::persistence_warning(&case.process);
    assert_eq!(
        warning.is_some(),
        case.process.boundary_quality == agent_proc_core::types::BoundaryQuality::Unverified
    );
    if let Some(warning) = warning {
        assert_eq!(warning.code, ErrorCode::PersistenceUnverified);
    }
    assert_eq!(pids.len(), 4);
    let inspected = backend(Duration::ZERO)
        .inspect_boundary(&case.process.boundary, &case.process.identity)
        .unwrap();
    assert!(inspected.stoppable);
    assert_eq!(inspected.status, ProcessStatus::Running);
    assert!(case.owned.iter().all(OwnedProcess::alive));
    thread::sleep(Duration::from_millis(250));
    let log = fs::read_to_string(case.dir.join("output.log")).unwrap();
    assert!(log.contains("tick") && log.contains("\"generation\":2"));
    assert!(case.owned.iter().all(OwnedProcess::alive));
    backend(Duration::from_millis(50))
        .terminate(&case.process.boundary, &case.process.identity)
        .unwrap();
    case.wait_exit();
}

#[test]
fn root_exits_but_descendants_remain_controllable() {
    let mut case = Case::new(
        &["--descendants", "2", "--root-exits"],
        Duration::from_millis(50),
    );
    case.capture(3);
    let deadline = Instant::now() + Duration::from_secs(5);
    let inspected = loop {
        let snapshot = backend(Duration::ZERO)
            .inspect_boundary(&case.process.boundary, &case.process.identity)
            .unwrap();
        if !snapshot
            .members
            .iter()
            .any(|member| member.pid == case.process.identity.pid)
        {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "root 未退出");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        inspected.stoppable
            && !inspected
                .members
                .iter()
                .any(|member| member.pid == case.process.identity.pid)
    );
    backend(Duration::ZERO)
        .terminate(&case.process.boundary, &case.process.identity)
        .unwrap();
    case.wait_exit();
}

#[test]
fn holder_loss_degrades_without_killing_service() {
    let mut case = Case::new(&["--descendants", "2"], Duration::ZERO);
    case.capture(4);
    // 持有程序以 image 辨識，不能把任一後代當成持有者。
    let holder_path = PathBuf::from(env!("CARGO_BIN_EXE_job-holder"));
    let holder = case
        .owned
        .iter()
        .find(|process| image(process.handle).eq_ignore_ascii_case(&holder_path.to_string_lossy()))
        .unwrap();
    unsafe {
        TerminateProcess(holder.handle, 1);
        WaitForSingleObject(holder.handle, 5000);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let inspected = backend(Duration::ZERO)
            .inspect_boundary(&case.process.boundary, &case.process.identity)
            .unwrap();
        assert!(!inspected.stoppable);
        if inspected
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("無法依名稱重新開啟")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Job 仍可開啟：{:?}",
            inspected.reason
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(case.owned.iter().any(|process| process.alive()));
    // root 與後代還存活時名稱已消失，證明它們沒有繼承 Job handle。
    // 沒有持有程序的結束證明，絕不可判定為已停止。
    assert!(!marker_file(&case.process).exists());
    assert_eq!(
        marker_backend()
            .inspect_boundary(&case.process.boundary, &case.process.identity)
            .unwrap()
            .status,
        ProcessStatus::Unknown
    );
    assert!(
        backend(Duration::ZERO)
            .terminate(&case.process.boundary, &case.process.identity)
            .is_err()
    );
    assert!(case.owned.iter().any(|process| process.alive()));
}

#[test]
fn holder_exits_after_service_exits_on_its_own() {
    let mut case = Case::new(&["--exit-after-secs", "1"], Duration::ZERO);
    case.capture(2);
    let holder_path = PathBuf::from(env!("CARGO_BIN_EXE_job-holder"));
    let holder = case
        .owned
        .iter()
        .find(|process| image(process.handle).eq_ignore_ascii_case(&holder_path.to_string_lossy()))
        .expect("找不到持有程序");
    // 服務 1 秒後自行退出；持有程序每 2 秒檢查一次，給足餘裕。
    let deadline = Instant::now() + Duration::from_secs(15);
    while holder.alive() {
        assert!(
            Instant::now() < deadline,
            "服務已退出但持有程序仍存活，會成為孤兒程序"
        );
        thread::sleep(Duration::from_millis(100));
    }
    assert!(case.owned.iter().all(|process| !process.alive()));
    // 正常退出：持有程序確認 Job 清空後留下證明，名稱消失時才可判定為 STOPPED。
    let marker = marker_file(&case.process);
    assert!(marker.is_file(), "持有程序未留下結束證明");
    assert_eq!(
        marker_backend()
            .inspect_boundary(&case.process.boundary, &case.process.identity)
            .unwrap()
            .status,
        ProcessStatus::Stopped
    );
    assert_eq!(
        backend(Duration::ZERO)
            .inspect_boundary(&case.process.boundary, &case.process.identity)
            .unwrap()
            .status,
        ProcessStatus::Unknown
    );
    let _ = fs::remove_file(marker);
}

fn image(handle: HANDLE) -> String {
    let mut text = vec![0_u16; 32768];
    let mut len = text.len() as u32;
    if unsafe {
        windows_sys::Win32::System::Threading::QueryFullProcessImageNameW(
            handle,
            0,
            text.as_mut_ptr(),
            &mut len,
        )
    } == 0
    {
        return String::new();
    }
    String::from_utf16_lossy(&text[..len as usize])
}

#[test]
fn mismatched_start_time_cannot_stop() {
    let mut case = Case::new(&[], Duration::ZERO);
    case.capture(2);
    let mut fake = case.process.identity.clone();
    fake.start_time += 1;
    let error = backend(Duration::ZERO)
        .terminate(&case.process.boundary, &fake)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::IdentityUnverified);
    assert!(case.owned.iter().all(OwnedProcess::alive));
}

#[test]
fn existing_job_name_is_not_reused() {
    let mut case = Case::new(&[], Duration::ZERO);
    case.capture(2);
    let agent_proc_core::types::BoundaryReference::WindowsJob { name } = &case.process.boundary
    else {
        unreachable!()
    };
    let scope_id = name
        .rsplit('-')
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("-");
    let request = SpawnRequest {
        service_key: ServiceKey {
            project: ProjectId(case.dir.to_string_lossy().into()),
            domain: ExecutionDomain("local".into()),
            service_name: "collision".into(),
        },
        argv: vec![fixture().to_string_lossy().into()],
        cwd: case.dir.to_string_lossy().into(),
        log_path: case.dir.join("other.log").to_string_lossy().into(),
    };
    assert_eq!(
        backend(Duration::ZERO)
            .spawn_scope(&request, &scope_id)
            .unwrap_err()
            .code,
        ErrorCode::StartFailed
    );
    assert!(case.owned.iter().all(OwnedProcess::alive));
}

#[test]
fn missing_holder_never_resumes_root() {
    let (dir, request) = Case::request(&["--continuous-output"]);
    let backend = WindowsJobBackend::new(dir.join("missing-holder.exe"), Duration::ZERO);
    let error = backend.spawn(&request).unwrap_err();
    assert_eq!(error.code, ErrorCode::StartFailed);
    assert!(error.message.contains("建立 Job 持有程序失敗"));
    assert_eq!(fs::metadata(&request.log_path).unwrap().len(), 0);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn no_console_window_and_forced_stop_after_grace() {
    let mut case = Case::new(
        &["--descendants", "2", "--ignore-stop"],
        Duration::from_millis(100),
    );
    case.capture(4);
    let pids: Vec<_> = backend(Duration::ZERO)
        .inspect_boundary(&case.process.boundary, &case.process.identity)
        .unwrap()
        .members
        .iter()
        .map(|member| member.pid)
        .collect();
    unsafe extern "system" fn visit(window: HANDLE, context: isize) -> i32 {
        let targets = unsafe { &*(context as *const Vec<u32>) };
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(window, &mut pid) };
        if targets.contains(&pid) && unsafe { IsWindowVisible(window) } != 0 {
            0
        } else {
            1
        }
    }
    assert_ne!(
        unsafe { EnumWindows(Some(visit), &pids as *const Vec<u32> as isize) },
        0
    );
    let start = Instant::now();
    backend(Duration::from_millis(100))
        .terminate(&case.process.boundary, &case.process.identity)
        .unwrap();
    assert!(start.elapsed() >= Duration::from_millis(100));
    case.wait_exit();
}

fn store_pwsh() -> Option<PathBuf> {
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-AppxPackage -Name Microsoft.PowerShell | Select-Object -First 1).InstallLocation",
        ])
        .output();
    let path = output
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            let location = String::from_utf8_lossy(&output.stdout);
            let path = PathBuf::from(location.trim()).join("pwsh.exe");
            (!location.trim().is_empty() && path.is_file()).then_some(path)
        });
    if path.is_none() {
        eprintln!("略過：找不到目前使用者可用的 Microsoft.PowerShell Store 套件");
    }
    path
}

fn store_pwsh_tree(wrapped: bool) {
    let Some(pwsh) = store_pwsh() else {
        return;
    };
    let (dir, mut request) = Case::request(&[]);
    // 工作程序自限時間，即使在取得 handle 前測試中斷也會自行退出。
    fs::write(
        dir.join("root.ps1"),
        r#"
$ErrorActionPreference = 'Stop'
$root = Get-Process -Id $PID
"$PID $($root.StartTime.ToFileTimeUtc())" | Set-Content root.txt
& "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File child.ps1
"#,
    )
    .unwrap();
    fs::write(
        dir.join("child.ps1"),
        r#"
$ErrorActionPreference = 'Stop'
$child = Get-Process -Id $PID
$leaf = Start-Process "$env:SystemRoot\System32\ping.exe" -NoNewWindow -PassThru -ArgumentList '-n','30','127.0.0.1'
@("$PID $($child.StartTime.ToFileTimeUtc())", "$($leaf.Id) $($leaf.StartTime.ToFileTimeUtc())") | Set-Content tree.tmp
Move-Item tree.tmp tree.txt
$leaf.WaitForExit()
"#,
    )
    .unwrap();
    let args = "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File root.ps1";
    request.argv = if wrapped {
        let wrapper = dir.join("wrap.cmd");
        fs::write(&wrapper, format!("@\"{}\" {args}\r\n", pwsh.display())).unwrap();
        vec![wrapper.to_string_lossy().into_owned()]
    } else {
        std::iter::once(pwsh.to_string_lossy().into_owned())
            .chain(args.split_whitespace().map(str::to_owned))
            .collect()
    };
    let backend = backend(Duration::ZERO);
    let process = match backend.spawn(&request) {
        Ok(process) => process,
        Err(error) => {
            if !wrapped
                && in_outer_job()
                && error
                    .message
                    .starts_with("持有程序納入 Job 失敗（此程式有 Windows 套件身分")
                && error.message.ends_with("(os error 5)")
            {
                assert!(!dir.join("root.txt").exists(), "啟動失敗時 root 不應執行");
                fs::remove_dir_all(&dir).unwrap();
                eprintln!(
                    "略過直接啟動：測試宿主的外層 Job 與 Store 套件 Job 階層不相容：{error:?}"
                );
                return;
            }
            fs::remove_dir_all(&dir).unwrap();
            panic!("Store PowerShell 啟動失敗：{error:?}");
        }
    };
    let mut case = Case {
        dir,
        process,
        owned: Vec::new(),
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let tree = loop {
        if let Ok(tree) = fs::read_to_string(case.dir.join("tree.txt")) {
            break tree;
        }
        assert!(
            Instant::now() < deadline,
            "等待 Store PowerShell 程序樹逾時：{:?}",
            fs::read_to_string(&request.log_path)
        );
        thread::sleep(Duration::from_millis(25));
    };
    let root = fs::read_to_string(case.dir.join("root.txt")).unwrap();
    let pids = root
        .lines()
        .chain(tree.lines())
        .map(|line| {
            let (pid, time) = line.split_once(' ').unwrap();
            let pid = pid.parse().unwrap();
            let time = time.parse().unwrap();
            let process = OwnedProcess::get(pid, time);
            assert_eq!(process.current_time(), Some(time));
            case.owned.push(process);
            pid
        })
        .collect::<Vec<u32>>();
    assert_eq!(pids.len(), 3);
    let mut size = 0;
    assert_eq!(
        unsafe { GetPackageFullName(case.owned[0].handle, &mut size, std::ptr::null_mut()) },
        ERROR_INSUFFICIENT_BUFFER
    );
    let inspected = backend
        .inspect_boundary(&case.process.boundary, &case.process.identity)
        .unwrap();
    for pid in &pids {
        assert_eq!(
            inspected.members.iter().any(|member| member.pid == *pid),
            !wrapped
        );
    }
    let stopped = backend.terminate(&case.process.boundary, &case.process.identity);
    if wrapped {
        let error = stopped.unwrap_err();
        assert_eq!(error.code, ErrorCode::CleanupIncomplete);
        for (pid, name) in pids.iter().zip(["pwsh.exe", "powershell.exe", "ping.exe"]) {
            assert!(
                error
                    .message
                    .to_ascii_lowercase()
                    .contains(&format!("pid {pid} ({name})")),
                "{error:?}"
            );
        }
        assert!(case.owned.iter().all(OwnedProcess::alive));
        eprintln!("cmd 包裝：{error:?}");
    } else {
        stopped.unwrap();
        case.wait_exit();
        eprintln!("直接啟動：Job 內 root、子、孫程序已結束：{pids:?}");
    }
}

#[test]
fn direct_store_pwsh_stops_its_grandchildren() {
    // Cargo 在 Windows 可能用 Job 管理測試；可脫離時，改用獨立測試程序驗證 Store 路徑。
    const CHILD: &str = "AGENT_PROC_STORE_TEST_CHILD";
    if in_outer_job() && std::env::var_os(CHILD).is_none() {
        match Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "direct_store_pwsh_stops_its_grandchildren",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
            .output()
        {
            Ok(output) => {
                eprint!("{}", String::from_utf8_lossy(&output.stdout));
                eprint!("{}", String::from_utf8_lossy(&output.stderr));
                assert!(output.status.success(), "獨立測試程序失敗：{output:?}");
                return;
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("外層 Job 禁止測試程序 breakaway：{error}");
            }
            Err(error) => panic!("無法啟動獨立測試程序：{error}"),
        }
    }
    store_pwsh_tree(false);
}

fn in_outer_job() -> bool {
    let mut member = 0;
    (unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut member) }) != 0
        && member != 0
}

#[test]
fn cmd_wrapped_store_pwsh_reports_live_escaped_descendants() {
    store_pwsh_tree(true);
}
