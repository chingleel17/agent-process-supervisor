use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TIMEOUT: Duration = Duration::from_secs(6);

struct Fixture {
    root: Child,
    lines: Receiver<String>,
    pids: Vec<u32>,
    expected_processes: usize,
    cleaned: bool,
}

impl Fixture {
    fn start(args: &[&str], expected_processes: usize) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-proc-fixture"));
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        if args.contains(&"--ignore-stop") {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0000_0200); // CREATE_NEW_PROCESS_GROUP
        }
        let mut root = command.spawn().expect("啟動 fixture");
        let stdout = root.stdout.take().expect("取得 fixture 輸出");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            root,
            lines,
            pids: Vec::new(),
            expected_processes,
            cleaned: false,
        }
    }

    fn next_line(&mut self) -> String {
        let line = self.lines.recv_timeout(TIMEOUT).expect("等待 fixture 輸出");
        if line.starts_with('{') {
            let pid = number(&line, "pid") as u32;
            assert!(!self.pids.contains(&pid), "PID 不得重複：{line}");
            self.pids.push(pid);
            assert!(number(&line, "start_timestamp_ms") > 0, "{line}");
            assert!(line.contains("\"actual_port\":"), "{line}");
            assert!(line.contains("\"mode\":\""), "{line}");
        }
        line
    }

    fn startup(&mut self) -> String {
        let line = self.next_line();
        assert!(line.starts_with('{'), "預期啟動 JSON：{line}");
        line
    }

    fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        let deadline = Instant::now() + TIMEOUT;
        while self.pids.len() < self.expected_processes && Instant::now() < deadline {
            if let Ok(line) = self.lines.recv_timeout(Duration::from_millis(100))
                && line.starts_with('{')
            {
                let pid = number(&line, "pid") as u32;
                if !self.pids.contains(&pid) {
                    self.pids.push(pid);
                }
            }
        }
        assert_eq!(self.pids.len(), self.expected_processes, "後代未完整登記");
        // 先由最深層往 root 終止，以便仍在執行的父程序回收自己的子程序。
        for &pid in self.pids.iter().rev() {
            terminate(pid);
        }
        self.root.wait().expect("回收 root handle");
        for &pid in &self.pids {
            assert!(!alive(pid), "fixture 程序殘留：{pid}");
        }
        self.cleaned = true;
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !self.cleaned {
            // 即使斷言失敗，也要回收已識別的所有程序。
            let deadline = Instant::now() + Duration::from_secs(2);
            while self.pids.len() < self.expected_processes && Instant::now() < deadline {
                if let Ok(line) = self.lines.recv_timeout(Duration::from_millis(50))
                    && line.starts_with('{')
                {
                    let pid = number(&line, "pid") as u32;
                    if !self.pids.contains(&pid) {
                        self.pids.push(pid);
                    }
                }
            }
            for &pid in self.pids.iter().rev() {
                terminate(pid);
            }
            let _ = self.root.kill();
            let _ = self.root.wait();
        }
    }
}

fn number(line: &str, key: &str) -> u64 {
    let prefix = format!("\"{key}\":");
    line.split(&prefix)
        .nth(1)
        .expect("JSON 欄位存在")
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .expect("JSON 數字欄位")
}

fn port(line: &str) -> u16 {
    number(line, "actual_port") as u16
}

fn response(address: SocketAddr) -> String {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    stream.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    // 只需驗證 HTTP 狀態行；不把連線關閉的時序當成 readiness 證據。
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    line
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;

    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn TerminateProcess(handle: *mut c_void, code: u32) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn AllocConsole() -> i32;
        fn FreeConsole() -> i32;
        fn GetConsoleProcessList(processes: *mut u32, count: u32) -> u32;
        fn GetConsoleWindow() -> *mut c_void;
        fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
    }

    #[link(name = "User32")]
    unsafe extern "system" {
        fn ShowWindow(window: *mut c_void, command: i32) -> i32;
    }

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;

    pub struct Console {
        allocated: bool,
    }

    impl Console {
        pub fn new() -> Self {
            let mut processes = [0; 32];
            let allocated = if unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 32) } == 0 {
                assert_ne!(unsafe { AllocConsole() }, 0, "配置測試用 console");
                let window = unsafe { GetConsoleWindow() };
                if !window.is_null() {
                    unsafe { ShowWindow(window, 0) }; // SW_HIDE
                }
                true
            } else {
                false
            };
            Self { allocated }
        }

        pub fn contains(&self, pid: u32) -> bool {
            let mut processes = [0; 32];
            let count = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 32) } as usize;
            assert!(
                count > 0 && count <= processes.len(),
                "取得 console 程序清單"
            );
            processes[..count].contains(&pid)
        }

        pub fn send_break(&self, group: u32) {
            assert_ne!(unsafe { GenerateConsoleCtrlEvent(1, group) }, 0);
        }
    }

    impl Drop for Console {
        fn drop(&mut self) {
            if self.allocated {
                unsafe { FreeConsole() };
            }
        }
    }

    pub fn alive(pid: u32) -> bool {
        let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let result = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
        unsafe { CloseHandle(handle) };
        result
    }

    pub fn terminate(pid: u32) {
        let handle = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
        if handle.is_null() {
            return;
        }
        if unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT {
            assert_ne!(unsafe { TerminateProcess(handle, 1) }, 0, "終止 PID {pid}");
        }
        assert_eq!(
            unsafe { WaitForSingleObject(handle, 5000) },
            0,
            "等待 PID {pid}"
        );
        unsafe { CloseHandle(handle) };
    }
}

#[cfg(unix)]
mod platform {
    use std::thread;
    use std::time::{Duration, Instant};

    pub fn alive(pid: u32) -> bool {
        if unsafe { libc::kill(pid as i32, 0) } != 0 {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && stat
                .rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z'))
        {
            return false;
        }
        true
    }

    pub fn terminate(pid: u32) {
        if !alive(pid) {
            return;
        }
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

use platform::{alive, terminate};

#[test]
fn ipv4_listener_and_startup_metadata() {
    let mut fixture = Fixture::start(&["--ip", "4", "--port", "0"], 1);
    let line = fixture.startup();
    assert!(line.contains("\"mode\":\"listen\""));
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port(&line)));
    drop(TcpStream::connect(address).unwrap());
    thread::sleep(Duration::from_millis(30));
    assert!(response(address).starts_with("HTTP/1.1 200"));
    fixture.cleanup();
}

#[test]
fn ipv6_listener() {
    let mut fixture = Fixture::start(&["--ip", "6", "--port", "0"], 1);
    let line = fixture.startup();
    assert!(
        response(SocketAddr::from((Ipv6Addr::LOCALHOST, port(&line)))).starts_with("HTTP/1.1 200")
    );
    fixture.cleanup();
}

#[test]
fn occupied_port_drifts_to_next_port() {
    let occupied = loop {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        if listener.local_addr().unwrap().port() < u16::MAX {
            break listener;
        }
    };
    let declared = occupied.local_addr().unwrap().port();
    let mut fixture = Fixture::start(&["--port", &declared.to_string(), "--drift"], 1);
    let line = fixture.startup();
    // 平行測試可能搶走相鄰的臨時埠，因此只要求漂移到宣告埠之後、漂移上限內的埠。
    let actual = port(&line);
    assert!(actual > declared && actual <= declared.saturating_add(10));
    fixture.cleanup();
}

#[test]
fn readiness_failure_returns_error_on_live_listener() {
    let mut fixture = Fixture::start(&["--port", "0", "--readiness-fail"], 1);
    let line = fixture.startup();
    assert!(
        response(SocketAddr::from((Ipv4Addr::LOCALHOST, port(&line)))).starts_with("HTTP/1.1 503")
    );
    fixture.cleanup();
}

#[test]
fn delayed_start_does_not_listen_early() {
    let reserved = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = reserved.local_addr().unwrap();
    drop(reserved);
    let mut fixture = Fixture::start(
        &["--port", &address.port().to_string(), "--delay-secs", "1"],
        1,
    );
    assert!(
        fixture
            .lines
            .recv_timeout(Duration::from_millis(250))
            .is_err()
    );
    assert!(TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err());
    let line = fixture.startup();
    assert!(line.contains("delayed"));
    assert_eq!(port(&line), address.port());
    assert!(response(address).starts_with("HTTP/1.1 200"));
    fixture.cleanup();
}

#[test]
fn timed_exit_uses_requested_code() {
    let mut fixture = Fixture::start(&["--exit-after-secs", "1", "--exit-code", "23"], 1);
    assert!(fixture.startup().contains("timed_exit"));
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = fixture.root.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "等待定時退出逾時");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(23));
    fixture.cleanup();
}

#[test]
fn descendants_form_three_generations() {
    let mut fixture = Fixture::start(&["--descendants", "2"], 3);
    assert!(fixture.startup().contains("\"generation\":0"));
    assert!(fixture.startup().contains("\"generation\":1"));
    assert!(fixture.startup().contains("\"generation\":2"));
    assert!(fixture.pids.iter().all(|&pid| alive(pid)));
    fixture.cleanup();
}

#[test]
fn descendants_outlive_root() {
    let mut fixture = Fixture::start(&["--descendants", "2", "--root-exits"], 3);
    assert!(fixture.startup().contains("root_exits"));
    fixture.startup();
    fixture.startup();
    assert!(fixture.root.wait().unwrap().success());
    assert!(!alive(fixture.pids[0]));
    assert!(fixture.pids[1..].iter().all(|&pid| alive(pid)));
    fixture.cleanup();
}

#[test]
fn special_arguments_are_preserved_as_json_array() {
    let mut fixture = Fixture::start(&["--", "with space", "a\"b", "繁體中文", "x\\y"], 1);
    let line = fixture.startup();
    assert!(line.contains("\"argv\":[\"with space\",\"a\\\"b\",\"繁體中文\",\"x\\\\y\"]"));
    fixture.cleanup();
}

#[test]
fn continuous_output_produces_multiple_lines() {
    let mut fixture = Fixture::start(&["--continuous-output"], 1);
    assert!(fixture.startup().contains("continuous_output"));
    assert!(fixture.next_line().starts_with("tick "));
    assert!(fixture.next_line().starts_with("tick "));
    fixture.cleanup();
}

#[cfg(unix)]
#[test]
fn ignores_sigterm() {
    let mut fixture = Fixture::start(&["--ignore-stop"], 1);
    assert!(fixture.startup().contains("ignore_stop"));
    assert_eq!(
        unsafe { libc::kill(fixture.root.id() as i32, libc::SIGTERM) },
        0
    );
    thread::sleep(Duration::from_millis(100));
    assert!(fixture.root.try_wait().unwrap().is_none());
    fixture.cleanup();
}

#[cfg(windows)]
#[test]
fn registers_ctrl_break_handler() {
    let console = platform::Console::new();
    let mut fixture = Fixture::start(&["--ignore-stop"], 1);
    assert!(fixture.startup().contains("ignore_stop"));
    assert!(console.contains(fixture.root.id()));
    console.send_break(fixture.root.id());
    assert_eq!(
        fixture.next_line(),
        format!("ctrl_break_received {}", fixture.root.id())
    );
    assert!(fixture.root.try_wait().unwrap().is_none());
    fixture.cleanup();
}

#[test]
fn timestamp_is_near_current_time() {
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let mut fixture = Fixture::start(&[], 1);
    let timestamp = number(&fixture.startup(), "start_timestamp_ms") as u128;
    assert!(timestamp >= before && timestamp <= before + TIMEOUT.as_millis());
    fixture.cleanup();
}
