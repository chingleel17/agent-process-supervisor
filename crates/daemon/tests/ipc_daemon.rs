use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_proc_core::protocol::{LogsRequest, Request, RequestHandler, Response, ScopeTarget};
use agent_proc_core::traits::ProcessObserver;
use agent_proc_core::types::{ExecutionDomain, ScopeId};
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
            // 測試本身已失敗時不可再 panic，否則二次 panic 會中止整個測試程序並遮蔽原始錯誤。
            if !std::thread::panicking() {
                assert!(
                    output.status.success(),
                    "無法回收本次測試啟動的 daemon：{output:?}"
                );
            }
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
            assert!(
                message.contains(&format!("client 版本 {}", ipc::PROTOCOL_VERSION + 1))
                    && message.contains(&format!("daemon 版本 {}", ipc::PROTOCOL_VERSION))
            );
        }
        other => panic!("應拒絕不相容版本：{other:?}"),
    }
    assert!(area.invoke("status", &area.root).status.success());
}

/// 以 CLI 對測試專用 daemon 執行命令，回傳 JSON 與是否成功。
fn cli(area: &TestArea, project: &Path, args: &[&str]) -> (bool, Value) {
    let output = Command::new(binary())
        .args(args)
        .env("AGENT_PROC_STATE_DIR", &area.endpoint.state_dir)
        .env("AGENT_PROC_RUNTIME_DIR", area.root.join("runtime"))
        .current_dir(project)
        .output()
        .unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "輸出不是 JSON：{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.success(), value)
}

fn fixture_binary() -> PathBuf {
    let status = Command::new("cargo")
        .args(["build", "-p", "agent-proc-fixture"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .unwrap();
    assert!(status.success());
    binary().with_file_name(format!(
        "agent-proc-fixture{}",
        std::env::consts::EXE_SUFFIX
    ))
}

/// 測試只回收自己透過 ensure 建立、且仍為 fixture 的程序。
fn kill_pid(pid: u64) {
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
    #[cfg(unix)]
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
}

fn tracked_member(detail: &Value, pid: u64) -> (u64, u64) {
    let start_time = detail["members"]
        .as_array()
        .and_then(|members| members.iter().find(|member| member["pid"] == pid))
        .and_then(|member| member["start_time"].as_u64())
        .expect("測試建立的程序必須有可驗證的建立時間");
    (pid, start_time)
}

struct OwnedPids(Vec<(u64, u64)>);

impl Drop for OwnedPids {
    fn drop(&mut self) {
        let observer = agent_proc_daemon::platform::default_observer();
        let domain = ExecutionDomain("local".into());
        for &(pid, start_time) in self.0.iter().rev() {
            if let Ok(pid) = u32::try_from(pid)
                && observer
                    .inspect(&domain, pid)
                    .ok()
                    .flatten()
                    .is_some_and(|identity| identity.start_time == start_time)
            {
                kill_pid(u64::from(pid));
            }
        }
    }
}

#[test]
fn ensure_reuses_service_and_reconnects_after_daemon_is_killed() {
    let mut area = TestArea::new();
    area.started = true;
    let project = area.root.join("project");
    fs::create_dir(&project).unwrap();
    let fixture = fixture_binary();
    let fixture = fixture.to_string_lossy();
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    // 30 秒後 fixture 自行退出，作為測試失敗時的安全網。
    let ensure = [
        "ensure",
        "web",
        "--port",
        &port,
        "--json",
        "--",
        &fixture,
        "--port",
        &port,
        "--exit-after-secs",
        "30",
    ];

    let (ok, first) = cli(&area, &project, &ensure);
    assert!(ok, "{first}");
    assert_eq!(first["result"], "STARTED");
    assert_eq!(first["started_new_process"], true);
    assert_eq!(first["owner_status"], "UNKNOWN");
    let scope_id = first["scope_id"].as_str().unwrap().to_owned();
    let (ok, detail) = cli(&area, &project, &["inspect", &scope_id, "--json"]);
    assert!(ok, "{detail}");
    let root_pid = detail["root_pid"].as_u64().unwrap();
    let _cleanup = OwnedPids(vec![tracked_member(&detail, root_pid)]);

    let (ok, second) = cli(&area, &project, &ensure);
    assert!(ok, "{second}");
    assert_eq!(second["result"], "REUSED_EXISTING");
    assert_eq!(second["scope_id"], first["scope_id"]);
    assert_eq!(second["started_new_process"], false);

    // 強制終止 daemon：服務必須保留，下一次 ensure 按需重啟 daemon 後重用同一服務。
    let status: Value = serde_json::from_slice(&area.invoke("status", &area.root).stdout).unwrap();
    kill_pid(status["pid"].as_u64().unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while serde_json::from_slice::<Value>(&area.invoke("status", &area.root).stdout).unwrap()["running"]
        == true
    {
        assert!(Instant::now() < deadline, "daemon 未被終止");
        thread::sleep(Duration::from_millis(50));
    }
    let (ok, third) = cli(&area, &project, &ensure);
    assert!(ok, "{third}");
    assert_eq!(third["result"], "REUSED_EXISTING");
    assert_eq!(third["scope_id"], first["scope_id"]);
    assert_eq!(third["started_new_process"], false);

    let (ok, list) = cli(&area, &project, &["list", "--json"]);
    assert!(ok, "{list}");
    assert_eq!(list["scopes"].as_array().unwrap().len(), 1);
}

#[test]
fn ensure_reuses_service_whose_descendant_listens() {
    let mut area = TestArea::new();
    area.started = true;
    let project = area.root.join("project");
    fs::create_dir(&project).unwrap();
    let fixture = fixture_binary();
    let fixture = fixture.to_string_lossy();
    let reserved = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = reserved.local_addr().unwrap().port().to_string();
    drop(reserved);
    let ensure = [
        "ensure",
        "web",
        "--port",
        &port,
        "--json",
        "--",
        &fixture,
        "--port",
        &port,
        "--descendants",
        "1",
        "--descendant-listens",
        "--exit-after-secs",
        "20",
    ];
    let (ok, first) = cli(&area, &project, &ensure);
    assert!(ok, "{first}");
    assert_eq!(first["result"], "STARTED");
    let scope = first["scope_id"].as_str().unwrap();
    let (ok, detail) = cli(&area, &project, &["inspect", scope, "--json"]);
    assert!(ok, "{detail}");
    let root_pid = detail["root_pid"].as_u64().unwrap();
    let mut cleanup = OwnedPids(vec![tracked_member(&detail, root_pid)]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let descendant = loop {
        let (ok, detail) = cli(&area, &project, &["inspect", scope, "--json"]);
        assert!(ok, "{detail}");
        if let Some(pid) = detail["members"].as_array().and_then(|members| {
            members
                .iter()
                .filter_map(|member| member["pid"].as_u64())
                .find(|pid| *pid != cleanup.0[0].0)
        }) {
            break pid;
        }
        assert!(Instant::now() < deadline, "後代未出現在程序邊界");
        thread::sleep(Duration::from_millis(50));
    };
    let (ok, detail) = cli(&area, &project, &["inspect", scope, "--json"]);
    assert!(ok, "{detail}");
    cleanup.0.push(tracked_member(&detail, descendant));
    let (ok, second) = cli(&area, &project, &ensure);
    assert!(ok, "{second}");
    assert_eq!(second["result"], "REUSED_EXISTING");
    assert_eq!(second["scope_id"], first["scope_id"]);
}

#[test]
fn cli_stop_previews_then_reclaims_real_process_tree_without_affecting_other_project() {
    let mut area = TestArea::new();
    area.started = true;
    let project = area.root.join("project-a");
    let other_project = area.root.join("project-b");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&other_project).unwrap();
    let fixture = fixture_binary();
    let fixture = fixture.to_string_lossy();
    let args = [
        "ensure",
        "web",
        "--surface",
        "managed",
        "--json",
        "--",
        &fixture,
        "--descendants",
        "2",
        "--ignore-stop",
        "--exit-after-secs",
        "30",
    ];
    let (ok, first) = cli(&area, &project, &args);
    assert!(ok, "{first}");
    let scope = first["scope_id"].as_str().unwrap();
    let mut owned = OwnedPids(Vec::new());
    let deadline = Instant::now() + Duration::from_secs(5);
    let detail = loop {
        let (ok, detail) = cli(&area, &project, &["inspect", scope, "--json"]);
        assert!(ok, "{detail}");
        for member in detail["members"].as_array().unwrap() {
            let identity = (
                member["pid"].as_u64().unwrap(),
                member["start_time"].as_u64().unwrap(),
            );
            if !owned.0.contains(&identity) {
                owned.0.push(identity);
            }
        }
        if owned.0.len() >= 3 {
            break detail;
        }
        assert!(Instant::now() < deadline, "fixture 後代未啟動");
        thread::sleep(Duration::from_millis(30));
    };
    let (ok, second) = cli(
        &area,
        &other_project,
        &[
            "ensure",
            "web",
            "--surface",
            "managed",
            "--json",
            "--",
            &fixture,
            "--exit-after-secs",
            "30",
        ],
    );
    assert!(ok, "{second}");
    let other_scope = second["scope_id"].as_str().unwrap();
    let (ok, other_detail) = cli(&area, &other_project, &["inspect", other_scope, "--json"]);
    assert!(ok, "{other_detail}");
    let _other_owned = OwnedPids(vec![tracked_member(
        &other_detail,
        other_detail["root_pid"].as_u64().unwrap(),
    )]);
    let (ok, preview) = cli(&area, &project, &["stop", "web", "--dry-run", "--json"]);
    assert!(ok, "{preview}");
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["scope_id"], first["scope_id"]);
    assert_eq!(preview["root_pid"], detail["root_pid"]);
    assert_eq!(preview["cleanup"]["attempts"], 0);
    assert!(preview["members"].as_array().unwrap().len() >= 3);
    let (ok, report) = cli(&area, &project, &["stop", "web", "--json"]);
    assert!(ok, "{report}");
    assert_eq!(report["process_status"], "STOPPED");
    assert_eq!(report["cleanup"]["complete"], true);
    assert_eq!(report["cleanup"]["attempts"], 1);
    assert!(
        report["cleanup"]["remaining"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let observer = agent_proc_daemon::platform::default_observer();
    for &(pid, start) in &owned.0 {
        assert!(
            !observer
                .inspect(&ExecutionDomain("local".into()), pid as u32)
                .unwrap()
                .is_some_and(|identity| identity.start_time == start)
        );
    }
    let (ok, again) = cli(&area, &project, &["stop", scope, "--json"]);
    assert!(ok, "{again}");
    assert_eq!(again["cleanup"]["attempts"], 0);
    let (ok, other_detail) = cli(
        &area,
        &other_project,
        &["inspect", other_scope, "--refresh", "--json"],
    );
    assert!(ok, "{other_detail}");
    assert_eq!(other_detail["process_status"], "RUNNING");
    let (ok, report) = cli(&area, &other_project, &["stop", other_scope, "--json"]);
    assert!(ok, "{report}");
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
