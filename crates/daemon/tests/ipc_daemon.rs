use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_proc_core::protocol::{LogsRequest, Request, RequestHandler, Response, ScopeTarget};
use agent_proc_core::types::ScopeId;
use agent_proc_daemon::ipc::{self, Endpoint, Message};
use agent_proc_daemon::server::{BindResult, Listener};
use serde_json::Value;

struct TestArea {
    root: PathBuf,
    endpoint: Endpoint,
    started: bool,
}

/// 平行測試可能取得相同的時間戳，以序號確保暫存目錄名稱唯一。
static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl TestArea {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "aps-ipc-{}-{stamp}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let state = root.join("state");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::create_dir(&state).unwrap();
            fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let endpoint = Endpoint::new(state, Some(root.join("runtime"))).unwrap();
        Self {
            root,
            endpoint,
            started: false,
        }
    }

    fn command(&self, action: &str, cwd: &Path) -> Command {
        let mut command = Command::new(binary());
        command
            .args(["daemon", action, "--json"])
            .env("AGENT_PROC_STATE_DIR", &self.endpoint.state_dir)
            .env("AGENT_PROC_RUNTIME_DIR", self.root.join("runtime"))
            .current_dir(cwd);
        command
    }

    fn invoke(&self, action: &str, cwd: &Path) -> Output {
        self.command(action, cwd).output().unwrap()
    }

    fn start(&mut self) -> Value {
        self.started = true;
        let output = self.invoke("start", &self.root);
        assert!(
            output.status.success(),
            "啟動失敗：{}",
            String::from_utf8_lossy(&output.stdout)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

impl Drop for TestArea {
    fn drop(&mut self) {
        if self.started {
            let output = self.invoke("stop", &self.root);
            assert!(
                output.status.success(),
                "無法回收本次測試啟動的 daemon：{output:?}"
            );
        }
        let _ = fs::remove_dir_all(&self.root);
        #[cfg(target_os = "macos")]
        if let Some(parent) = self.endpoint.socket.parent()
            && !parent.starts_with(&self.root)
        {
            let _ = fs::remove_dir(parent);
        }
    }
}

fn binary() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("agent-proc{}", std::env::consts::EXE_SUFFIX));
        // 一律重新建置：只在檔案不存在時才建置會誤用過期的執行檔。
        let status = Command::new("cargo")
            .args(["build", "-p", "agent-proc-cli"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .unwrap();
        assert!(status.success());
        path
    })
}

#[test]
fn concurrent_clients_share_daemon_across_directories_and_survive_client_exit() {
    let mut area = TestArea::new();
    let first = area.root.join("project-a");
    let second = area.root.join("project-b");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    // 測試所啟動的 daemon 一律由 TestArea 回收。
    area.started = true;
    let commands: Vec<_> = (0..10)
        .map(|index| area.command("start", if index % 2 == 0 { &first } else { &second }))
        .collect();
    let workers: Vec<_> = commands
        .into_iter()
        .map(|mut command| thread::spawn(move || command.output().unwrap()))
        .collect();
    let results: Vec<Value> = workers
        .into_iter()
        .map(|worker| {
            let output = worker.join().unwrap();
            assert!(
                output.status.success(),
                "並行 client 失敗：{}",
                String::from_utf8_lossy(&output.stdout)
            );
            serde_json::from_slice(&output.stdout).unwrap()
        })
        .collect();
    let pid = results[0]["pid"].clone();
    assert!(pid.as_u64().unwrap() > 0);
    for result in &results {
        assert_eq!(result["pid"], pid);
        assert_eq!(result["endpoint"], results[0]["endpoint"]);
        assert_eq!(result["state_directory"], results[0]["state_directory"]);
    }
    let after = area.invoke("status", &second);
    assert_eq!(
        serde_json::from_slice::<Value>(&after.stdout).unwrap()["pid"],
        pid
    );
    assert_no_network_listener(pid.as_u64().unwrap() as u32);
}

#[test]
fn incompatible_version_returns_both_versions_and_daemon_survives() {
    let mut area = TestArea::new();
    area.start();
    let mut stream = ipc::connect(&area.endpoint).unwrap();
    ipc::send(
        &mut stream,
        &Message::Hello {
            version: ipc::PROTOCOL_VERSION + 1,
        },
    )
    .unwrap();
    match ipc::receive(&mut stream).unwrap() {
        Message::Error { code, message } => {
            assert_eq!(code, "PROTOCOL_VERSION_MISMATCH");
            assert!(message.contains("client 版本 2") && message.contains("daemon 版本 1"));
        }
        other => panic!("應拒絕不相容版本：{other:?}"),
    }
    assert!(area.invoke("status", &area.root).status.success());
}

#[test]
fn cli_starts_daemon_on_demand_and_unwired_handler_reports_business_error() {
    let mut area = TestArea::new();
    // 只有測試專用的獨立端點會被啟動與回收。
    area.started = true;
    let output = Command::new(binary())
        .args(["ensure", "web", "--json", "--", "echo"])
        .env("AGENT_PROC_STATE_DIR", &area.endpoint.state_dir)
        .env("AGENT_PROC_RUNTIME_DIR", area.root.join("runtime"))
        .current_dir(&area.root)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["error"]["code"], "START_FAILED");
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("尚未接線")
    );
    assert!(area.invoke("status", &area.root).status.success());
}

#[test]
fn foreign_endpoint_fails_within_deadline_without_replacement() {
    let area = TestArea::new();
    #[cfg(unix)]
    let foreign = {
        use std::os::unix::fs::PermissionsExt;
        let parent = area.endpoint.socket.parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::net::UnixListener::bind(&area.endpoint.socket).unwrap()
    };
    #[cfg(windows)]
    let foreign = foreign_pipe(&area.endpoint.address);
    // 先完成執行檔建置，避免建置時間被計入有界失敗的時限。
    let _ = binary();
    let before = Instant::now();
    let output = area.invoke("start", &area.root);
    assert!(!output.status.success());
    assert!(
        before.elapsed() < Duration::from_secs(8),
        "外部端點占用未有界失敗"
    );
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["error"]["code"], "ENDPOINT_OCCUPIED");
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("占用")
    );
    #[cfg(unix)]
    {
        assert!(area.endpoint.socket.exists());
        drop(foreign);
    }
    #[cfg(windows)]
    drop(foreign);
}

struct EchoHandler(Arc<Mutex<Vec<Request>>>);

impl RequestHandler for EchoHandler {
    fn handle(&self, request: Request) -> Response {
        self.0.lock().unwrap().push(request);
        Response::Logs {
            text: "日".repeat(40_000),
            truncated: false,
        }
    }
}

#[test]
fn injected_handler_receives_business_requests_and_large_bounded_reply() {
    let area = TestArea::new();
    let listener = match Listener::bind(area.endpoint.clone()).unwrap() {
        BindResult::Acquired(listener) => listener,
        BindResult::AlreadyRunning => panic!("測試端點不應已有 daemon"),
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(EchoHandler(seen.clone()));
    let worker = thread::spawn(move || listener.run(handler).unwrap());
    assert!(matches!(
        ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, Request::Ping).unwrap(),
        Response::Pong
    ));
    let request = Request::Logs(LogsRequest {
        target: ScopeTarget::Id {
            scope_id: ScopeId("scope-test".into()),
        },
        max_lines: 200,
        max_bytes: 128 * 1024,
    });
    let result = ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, request.clone()).unwrap();
    let Response::Logs { text, .. } = result else {
        panic!("預期日誌回應");
    };
    assert_eq!(text.chars().count(), 40_000);
    assert_eq!(*seen.lock().unwrap(), vec![request]);
    assert!(matches!(
        ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, Request::Shutdown).unwrap(),
        Response::Shutdown
    ));
    worker.join().unwrap();
}

#[cfg(unix)]
#[test]
fn unix_socket_and_lock_have_private_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let area = TestArea::new();
    let listener = match Listener::bind(area.endpoint.clone()).unwrap() {
        BindResult::Acquired(listener) => listener,
        BindResult::AlreadyRunning => panic!("測試端點不應已有 daemon"),
    };
    let socket = &area.endpoint.socket;
    assert_eq!(
        fs::metadata(socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(socket.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(area.endpoint.state_dir.join("daemon.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    drop(listener);
    assert!(!socket.exists());
}

#[cfg(windows)]
fn foreign_pipe(name: &str) -> std::fs::File {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE};
    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: 使用測試專用端點，handle 由 File 回收。
    let raw = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE,
            1,
            4096,
            4096,
            0,
            std::ptr::null(),
        )
    };
    assert_ne!(raw, INVALID_HANDLE_VALUE);
    unsafe { fs::File::from_raw_handle(raw) }
}

#[cfg(windows)]
fn assert_no_network_listener(pid: u32) {
    for protocol in ["tcp", "udp"] {
        let output = Command::new("netstat")
            .args(["-ano", "-p", protocol])
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.last().and_then(|part| part.parse::<u32>().ok()) == Some(pid) {
                assert!(
                    protocol == "tcp"
                        && !fields
                            .iter()
                            .any(|part| part.eq_ignore_ascii_case("LISTENING")
                                || part.eq_ignore_ascii_case("LISTEN")),
                    "daemon 不得監聽 {protocol}：{line}"
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn assert_no_network_listener(pid: u32) {
    use std::collections::HashSet;
    let inodes: HashSet<String> = fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .filter_map(|link| {
            link.to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')
                .map(str::to_owned)
        })
        .collect();
    for name in ["tcp", "tcp6", "udp", "udp6"] {
        let table = fs::read_to_string(format!("/proc/net/{name}")).unwrap();
        for line in table.lines().skip(1) {
            let fields: Vec<_> = line.split_whitespace().collect();
            if inodes.contains(fields[9]) && (name.starts_with("udp") || fields[3] == "0A") {
                panic!("daemon 不得監聽 {name}：{line}");
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn assert_no_network_listener(pid: u32) {
    let output = Command::new("lsof")
        .args(["-nP", "-a", "-p", &pid.to_string(), "-iTCP", "-iUDP"])
        .output()
        .unwrap();
    assert!(output.stdout.is_empty(), "daemon 不得開啟網路 socket");
}
