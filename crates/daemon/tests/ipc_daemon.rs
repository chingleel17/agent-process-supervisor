use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_proc_core::protocol::{
    CallerSource, LogsRequest, Request, RequestHandler, Response, ScopeTarget, StopRequest,
};
use agent_proc_core::traits::{ProcessObserver, Registry};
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

    #[cfg(windows)]
    fn in_worktree() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from("target").join(format!(
            "aps-command-{}-{stamp}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("state")).unwrap();
        let root = root.canonicalize().unwrap();
        let endpoint = Endpoint::new(root.join("state"), Some(root.join("runtime"))).unwrap();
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
            .env_remove("CI")
            .env_remove("HERDR_ENV")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_SESSION")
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
            let mut output = self.invoke("stop", &self.root);
            // 高併行 fixture 測試可能讓控制連線先逾時，但停止請求已被 daemon 受理；
            // 只重試本測試的隔離端點，讓收尾完成後再判定是否仍有殘留。
            for attempt in 1..=3 {
                if output.status.success() {
                    break;
                }
                thread::sleep(Duration::from_millis(50 * attempt));
                output = self.invoke("stop", &self.root);
            }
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

#[cfg(unix)]
#[test]
fn unix_client_disconnect_before_handshake_does_not_stop_listener() {
    struct NoBusiness;
    impl RequestHandler for NoBusiness {
        fn handle(&self, _: Request) -> Response {
            panic!("此測試只有 IPC 控制請求");
        }
    }
    let area = TestArea::new();
    let listener = match Listener::bind(area.endpoint.clone()).unwrap() {
        BindResult::Acquired(listener) => listener,
        BindResult::AlreadyRunning => panic!("測試端點不可被其他 daemon 占用"),
    };
    let worker = thread::spawn(move || listener.run(Arc::new(NoBusiness)).unwrap());
    drop(std::os::unix::net::UnixStream::connect(&area.endpoint.socket).unwrap());
    assert!(matches!(
        ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, Request::Ping).unwrap(),
        Response::Pong
    ));
    assert!(matches!(
        ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, Request::Shutdown).unwrap(),
        Response::Shutdown
    ));
    worker.join().unwrap();
}

/// 以 CLI 對測試專用 daemon 執行命令，回傳 JSON 與是否成功。
fn cli(area: &TestArea, project: &Path, args: &[&str]) -> (bool, Value) {
    let output = Command::new(binary())
        .args(args)
        .env("AGENT_PROC_STATE_DIR", &area.endpoint.state_dir)
        .env("AGENT_PROC_RUNTIME_DIR", area.root.join("runtime"))
        .env_remove("CI")
        .env_remove("HERDR_ENV")
        .env_remove("HERDR_SESSION")
        .env("HERDR_SOCKET_PATH", missing_herdr_endpoint(area))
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

/// 每個測試使用獨立且不存在的原生端點，避免接觸使用者的 Herdr 服務。
fn missing_herdr_endpoint(area: &TestArea) -> String {
    #[cfg(windows)]
    {
        format!(
            r"\\.\pipe\agent-proc-herdr-{}",
            area.root.file_name().unwrap().to_string_lossy()
        )
    }
    #[cfg(unix)]
    {
        area.root
            .join("herdr-absent.sock")
            .to_string_lossy()
            .into_owned()
    }
}

fn fixture_binary() -> PathBuf {
    static BUILT: OnceLock<()> = OnceLock::new();
    BUILT.get_or_init(|| {
        let status = Command::new("cargo")
            .args(["build", "-p", "agent-proc-fixture"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .unwrap();
        assert!(status.success());
    });
    binary().with_file_name(format!(
        "agent-proc-fixture{}",
        std::env::consts::EXE_SUFFIX
    ))
}

struct ExternalFixture(Child);

impl Drop for ExternalFixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 以 fixture 的第一行確認啟動已完成，並取得實際綁定的埠。
fn start_external(fixture: &Path, project: &Path, args: &[&str]) -> (ExternalFixture, Value) {
    let mut child = ExternalFixture(
        Command::new(fixture)
            .args(args)
            .current_dir(project)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let started: Value = serde_json::from_str(&line).expect("fixture 應輸出啟動資訊");
    assert_eq!(started["pid"], child.0.id());
    (child, started)
}

#[test]
fn production_log_retention_warns_and_prunes_only_owned_stopped_files() {
    use agent_proc_core::Registry;
    use agent_proc_daemon::platform::{StatePaths, open_registry};

    let _heavy = heavy();
    let mut area = TestArea::new();
    area.started = true;
    let project = &area.root;
    let (ok, offline) = cli(&area, project, &["doctor", "--json"]);
    assert!(ok, "{offline}");
    assert_eq!(offline["daemon"]["running"], false);
    assert_eq!(offline["registry"]["status"], "daemon_offline");
    let partial = area
        .command("start", project)
        .env("AGENT_PROC_STOPPED_LOG_MAX_AGE_DAYS", "1")
        .env_remove("AGENT_PROC_STOPPED_LOG_MAX_TOTAL_BYTES")
        .output()
        .unwrap();
    assert!(!partial.status.success(), "{partial:?}");
    assert!(
        String::from_utf8_lossy(&partial.stdout).contains("AGENT_PROC_STOPPED_LOG_MAX_TOTAL_BYTES")
            || String::from_utf8_lossy(&partial.stderr)
                .contains("AGENT_PROC_STOPPED_LOG_MAX_TOTAL_BYTES")
    );
    let run_daemon = |age: Option<&str>| {
        let mut command = area.command("start", project);
        command
            .env("AGENT_PROC_LOG_WARN_BYTES", "1")
            .env("AGENT_PROC_HERDR_RECONCILE_INTERVAL_SECONDS", "0")
            .env_remove("AGENT_PROC_STOPPED_LOG_MAX_AGE_DAYS")
            .env_remove("AGENT_PROC_STOPPED_LOG_MAX_TOTAL_BYTES");
        if let Some(age) = age {
            command
                .env("AGENT_PROC_STOPPED_LOG_MAX_AGE_DAYS", age)
                .env("AGENT_PROC_STOPPED_LOG_MAX_TOTAL_BYTES", "80");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    run_daemon(None);
    let fixture = fixture_binary();
    let start = |name| {
        let (ok, result) = cli(
            &area,
            project,
            &[
                "start",
                name,
                "--surface",
                "managed",
                "--json",
                "--",
                fixture.to_str().unwrap(),
                "--exit-after-secs",
                "120",
            ],
        );
        assert!(ok, "{result}");
        let id = result["scope_id"].as_str().unwrap().to_owned();
        let (ok, detail) = cli(&area, project, &["inspect", &id, "--json"]);
        assert!(ok, "{detail}");
        let owned = OwnedPids(vec![tracked_member(
            &detail,
            detail["root_pid"].as_u64().unwrap(),
        )]);
        (
            id,
            PathBuf::from(detail["log_path"].as_str().unwrap()),
            owned,
        )
    };
    let (live, live_path, _live_owned) = start("live-log");
    let started_at = Instant::now();
    loop {
        let (ok, list) = cli(&area, project, &["list", "--json"]);
        assert!(ok, "{list}");
        let scopes = list["scopes"].as_array().unwrap();
        let item = scopes
            .iter()
            .find(|scope| scope["scope_id"] == live)
            .unwrap();
        if item["log_size_warning"]["threshold_bytes"] == 1 {
            assert!(item["log_size_warning"]["size_bytes"].as_u64().unwrap() > 1);
            break;
        }
        assert!(started_at.elapsed() < Duration::from_secs(5), "{list}");
        thread::sleep(Duration::from_millis(30));
    }
    let stop = |id: &str| {
        let (ok, report) = cli(&area, project, &["stop", id, "--json"]);
        assert!(ok, "{report}");
        assert_eq!(report["cleanup"]["complete"], true, "{report}");
    };
    let (ok, report) = cli(&area, project, &["doctor", "--json"]);
    assert!(ok, "{report}");
    let finding = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["scope_id"] == live)
        .unwrap();
    assert_eq!(finding["log_size_warning"]["threshold_bytes"], 1);
    assert_eq!(finding["process_status"], "RUNNING");
    let stopped = |name, age| {
        let (id, path, _owned) = start(name);
        stop(&id);
        fs::write(&path, [b'x'; 48]).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(age))
            .unwrap();
        (ScopeId(id), path)
    };
    let (_, expired) = stopped("old-log", 3 * 86_400);
    let (_, over_budget) = stopped("budget-log", 300);
    let (_, newest) = stopped("retained-log", 30);
    let (_, replaced) = stopped("replaced-log", 3 * 86_400);
    let (redirected_scope, redirected) = stopped("redirected-log", 3 * 86_400);
    let (_, linked) = stopped("linked-log", 3 * 86_400);
    let (_, relinked) = stopped("relinked-directory", 3 * 86_400);
    let scope_dir = relinked.parent().unwrap();
    let moved_scope = project.join("moved-scope");
    fs::rename(scope_dir, &moved_scope).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&moved_scope, scope_dir).unwrap();
    #[cfg(windows)]
    {
        let result = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(scope_dir)
            .arg(&moved_scope)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    }
    let hard_link = project.join("related-but-external.log");
    fs::hard_link(&linked, &hard_link).unwrap();
    let original = replaced.with_extension("original");
    fs::rename(&replaced, &original).unwrap();
    fs::write(&replaced, b"replacement at the registered path").unwrap();
    let external = project.join("external.log");
    fs::write(&external, b"outside the log directory").unwrap();

    assert!(area.invoke("stop", project).status.success());
    let registry = open_registry(&StatePaths::new(&area.endpoint.state_dir)).unwrap();
    let mut launch = registry.get_launch(&redirected_scope).unwrap().unwrap();
    launch.log_path = Some(external.to_str().unwrap().into());
    registry.save_launch(&launch).unwrap();
    drop(registry);

    run_daemon(None);
    assert!(expired.exists() && over_budget.exists());
    assert!(area.invoke("stop", project).status.success());
    run_daemon(Some("1"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while expired.exists() || over_budget.exists() {
        assert!(
            Instant::now() < deadline,
            "到期與超量日誌未清除：{}, {}",
            expired.exists(),
            over_budget.exists()
        );
        thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(fs::read(&newest).unwrap(), [b'x'; 48]);
    assert!(!fs::read(&live_path).unwrap().is_empty());
    let (ok, live_detail) = cli(&area, project, &["inspect", &live, "--refresh", "--json"]);
    assert!(ok, "{live_detail}");
    assert_eq!(live_detail["process_status"], "RUNNING");
    assert_eq!(
        fs::read(&replaced).unwrap(),
        b"replacement at the registered path"
    );
    assert_eq!(fs::read(&original).unwrap(), [b'x'; 48]);
    assert_eq!(fs::read(&external).unwrap(), b"outside the log directory");
    assert_eq!(fs::read(&redirected).unwrap(), [b'x'; 48]);
    assert_eq!(fs::read(&linked).unwrap(), [b'x'; 48]);
    assert_eq!(fs::read(&hard_link).unwrap(), [b'x'; 48]);
    assert_eq!(
        fs::read(moved_scope.join(relinked.file_name().unwrap())).unwrap(),
        [b'x'; 48]
    );
    #[cfg(unix)]
    fs::remove_file(scope_dir).unwrap();
    #[cfg(windows)]
    fs::remove_dir(scope_dir).unwrap();
    stop(&live);
}

#[test]
fn discover_is_project_scoped_and_does_not_register_or_change_external_services() {
    let mut area = TestArea::new();
    let project = area.root.join("project-a");
    let other = area.root.join("project-a-other");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&other).unwrap();
    area.start();
    let binary = fixture_binary();
    let args = [
        "--exit-after-secs",
        "60",
        "--",
        "--token=fixture-marker-a",
        "--password",
        "fixture-marker-b",
    ];
    let (mut external, _) = start_external(&binary, &project, &args);
    let (mut unrelated, _) = start_external(&binary, &other, &args);
    let discover = || {
        let (ok, document) = cli(
            &area,
            &other,
            &["discover", "--project", "../project-a", "--json"],
        );
        assert!(ok, "{document}");
        document
    };
    let list = || cli(&area, &project, &["list", "--all", "--json"]).1;
    let before = list();
    assert_eq!(before["scopes"], serde_json::json!([]));
    let found = discover();
    let candidates = found["candidates"].as_array().unwrap();
    let candidate = candidates
        .iter()
        .find(|item| item["pid"] == external.0.id())
        .unwrap();
    assert_eq!(candidate["ownership"], "OBSERVED");
    assert_eq!(candidate["stoppable"], false);
    assert!(candidate["argv"].to_string().contains("--token=***"));
    assert!(
        candidates
            .iter()
            .all(|item| item["pid"] != unrelated.0.id())
    );
    assert!(!found.to_string().contains("fixture-marker-"));
    assert_eq!(list(), before);

    let executable = binary.to_str().unwrap();
    let mut ensure = vec![
        "ensure",
        "manual",
        "--surface",
        "managed",
        "--json",
        "--",
        executable,
    ];
    ensure.extend(args);
    let (ok, reused) = cli(&area, &project, &ensure);
    assert!(ok, "{reused}");
    assert_eq!(reused["result"], "REUSED_EXISTING");
    let registered = list();
    assert_eq!(registered["scopes"][0]["ownership"], "OBSERVED");
    assert_eq!(registered["scopes"][0]["stoppable"], false);
    let scope = reused["scope_id"].as_str().unwrap();
    let (ok, denied) = cli(&area, &project, &["stop", scope, "--json"]);
    assert!(!ok, "{denied}");
    assert_eq!(denied["error"]["code"], "POLICY_DENIED", "{denied}");
    assert_eq!(denied["cleanup"]["attempts"], 0, "{denied}");
    discover();
    assert_eq!(list(), registered);
    assert!(external.0.try_wait().unwrap().is_none());
    assert!(unrelated.0.try_wait().unwrap().is_none());
}

fn ensure_fixture(
    area: &TestArea,
    project: &Path,
    fixture: &Path,
    name: &str,
    port: Option<&str>,
    fixture_args: &[&str],
) -> (bool, Value) {
    let mut args = vec!["ensure", name, "--surface", "managed", "--json"];
    if let Some(port) = port {
        args.extend(["--port", port]);
    }
    args.extend(["--", fixture.to_str().unwrap()]);
    args.extend_from_slice(fixture_args);
    cli(area, project, &args)
}

fn scope_history(area: &TestArea, project: &Path) -> Vec<Value> {
    let (ok, history) = cli(area, project, &["list", "--history", "--json"]);
    assert!(ok, "{history}");
    history["scopes"].as_array().unwrap().clone()
}

#[test]
fn managed_health_poll_and_explicit_refresh_detect_exit_independently() {
    let _heavy = heavy();
    for interval in ["0", "1"] {
        let mut area = TestArea::new();
        let output = area
            .command("start", &area.root)
            .env("AGENT_PROC_HEALTH_INTERVAL_SECONDS", interval)
            .env("AGENT_PROC_HERDR_RECONCILE_INTERVAL_SECONDS", "0")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        area.started = true;
        let (ok, started) = ensure_fixture(
            &area,
            &area.root,
            &fixture_binary(),
            "health",
            None,
            &["--exit-after-secs", "3"],
        );
        assert!(ok, "{started}");
        assert_eq!(started["result"], "STARTED");
        let id = started["scope_id"].as_str().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let args = if interval == "0" {
                vec!["list", "--refresh", "--history", "--json"]
            } else {
                vec!["list", "--history", "--json"]
            };
            let (ok, list) = cli(&area, &area.root, &args);
            assert!(ok, "{list}");
            let scope = &list["scopes"][0];
            assert_eq!(scope["scope_id"], id);
            assert_eq!(scope["owner_status"], "UNKNOWN");
            if scope["process_status"] == "STOPPED" {
                assert!(scope["last_verified"].is_string());
                break;
            }
            assert!(Instant::now() < deadline, "{list}");
            thread::sleep(Duration::from_millis(200));
        }
    }
}

#[test]
fn fixture_acceptance_reuses_a_drifted_listener_after_declared_port_is_released() {
    assert_drifted_listener_is_reused(false);
}

#[test]
fn fixture_acceptance_reuses_a_drifted_listener_while_declared_port_is_occupied() {
    assert_drifted_listener_is_reused(true);
}

fn assert_drifted_listener_is_reused(keep_blocker: bool) {
    let mut area = TestArea::new();
    area.start();
    let fixture = fixture_binary();
    let blocker = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let declared = blocker.local_addr().unwrap().port();
    let port = declared.to_string();
    let args = ["--port", &port, "--drift", "--exit-after-secs", "60"];
    let (mut external, started) = start_external(&fixture, &area.root, &args);
    let actual = started["actual_port"].as_u64().unwrap();
    assert!((u64::from(declared) + 1..=u64::from(declared) + 10).contains(&actual));
    let _blocker = keep_blocker.then_some(blocker);

    let mut scope_id = None;
    for _ in 0..2 {
        let (ok, reused) = ensure_fixture(&area, &area.root, &fixture, "web", Some(&port), &args);
        assert!(ok, "{reused}");
        assert_eq!(reused["result"], "REUSED_EXISTING", "{reused}");
        assert_eq!(reused["ownership"], "OBSERVED");
        assert_eq!(reused["started_new_process"], false);
        assert_eq!(reused["declared_port"], declared);
        assert_eq!(reused["actual_port"], actual);
        assert_eq!(reused["port_drifted"], true);
        assert_eq!(reused["readiness"], "READY");
        assert_eq!(
            root_identity(&area, &area.root, &reused).0,
            u64::from(external.0.id())
        );
        if let Some(previous) = scope_id.replace(reused["scope_id"].clone()) {
            assert_eq!(reused["scope_id"], previous);
        }
    }
    assert_eq!(scope_history(&area, &area.root).len(), 1);
    assert!(external.0.try_wait().unwrap().is_none());
}

#[test]
fn fixture_acceptance_detects_external_exit_and_does_not_reuse_port_takeover() {
    let mut area = TestArea::new();
    area.start();
    let fixture = fixture_binary();
    let project = area.root.join("project");
    let other_project = area.root.join("other");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&other_project).unwrap();
    // 讓原程序直接取得 OS 配發的 port。此階段只驗證外部身分，不發送
    // readiness 連線，以免 Windows 的 TCP 關閉狀態阻止下一個程序接手。
    let original_args = ["--port", "0"];
    let (mut original, started) = start_external(&fixture, &project, &original_args);
    let port = started["actual_port"].as_u64().unwrap().to_string();
    let args = ["--port", &port];
    let ensure = || ensure_fixture(&area, &project, &fixture, "web", Some(&port), &args);
    let (ok, reused) = ensure_fixture(&area, &project, &fixture, "web", None, &original_args);
    assert!(ok, "{reused}");
    assert_eq!(reused["result"], "REUSED_EXISTING", "{reused}");
    let scope = reused["scope_id"].as_str().unwrap();
    original.0.kill().unwrap();
    original.0.wait().unwrap();

    let takeover_args = ["--port", &port, "--", "takeover"];
    let (mut takeover, _) = start_external(&fixture, &other_project, &takeover_args);
    let (ok, conflict) = ensure();
    assert!(ok, "{conflict}");
    assert_eq!(conflict["result"], "PORT_CONFLICT", "{conflict}");
    assert_eq!(conflict["started_new_process"], false);
    assert_eq!(conflict["declared_port"], port.parse::<u16>().unwrap());
    assert_eq!(
        conflict["port_conflict"],
        serde_json::json!({
            "execution_domain": reused["execution_domain"],
            "port": port.parse::<u16>().unwrap(),
            "listener_pid": takeover.0.id(),
        })
    );
    let (ok, stopped) = cli(&area, &project, &["inspect", scope, "--json"]);
    assert!(ok, "{stopped}");
    assert_eq!(stopped["process_status"], "STOPPED", "{stopped}");
    assert!(stopped["actual_port"].is_null());
    assert_eq!(scope_history(&area, &project).len(), 1);
    assert!(takeover.0.try_wait().unwrap().is_none());

    drop(takeover);
    let (ok, restarted) = ensure();
    assert!(ok, "{restarted}");
    let _owned = OwnedPids(vec![root_identity(&area, &project, &restarted)]);
    assert_eq!(restarted["result"], "STARTED", "{restarted}");
    assert!(restarted.get("port_conflict").is_none());
    assert_eq!(restarted["started_new_process"], true);
    assert_ne!(restarted["scope_id"], reused["scope_id"]);
    assert_eq!(scope_history(&area, &project).len(), 2);
}

#[test]
fn fixture_acceptance_does_not_reuse_stale_scope_when_pid_has_new_start_time() {
    let mut area = TestArea::new();
    area.start();
    let fixture = fixture_binary();
    let args = ["--exit-after-secs", "60"];
    let (mut original, _) = start_external(&fixture, &area.root, &args);
    let (ok, first) = ensure_fixture(&area, &area.root, &fixture, "web", None, &args);
    assert!(ok, "{first}");
    assert_eq!(first["result"], "REUSED_EXISTING");
    let id = ScopeId(first["scope_id"].as_str().unwrap().into());
    original.0.kill().unwrap();
    original.0.wait().unwrap();
    let (mut successor, _) = start_external(&fixture, &area.root, &args);

    let stop = area.invoke("stop", &area.root);
    assert!(stop.status.success(), "{stop:?}");
    {
        // 模擬 PID 重用：保留舊建立時間，將隔離資料庫中的 PID 改為新程序；
        // 兩個 fixture 的 argv 與 cwd 相同，由真實 OS observer 核對建立時間。
        let paths = agent_proc_daemon::platform::StatePaths::new(&area.endpoint.state_dir);
        let registry = agent_proc_daemon::platform::open_registry(&paths).unwrap();
        let record = registry.find(&id).unwrap().unwrap();
        let mut launch = registry.get_launch(&id).unwrap().unwrap();
        assert_eq!(launch.root_pid, Some(original.0.id()));
        let successor_identity = agent_proc_daemon::platform::default_observer()
            .inspect(&ExecutionDomain("local".into()), successor.0.id())
            .unwrap()
            .unwrap();
        assert_ne!(record.pid_start_time, Some(successor_identity.start_time));
        launch.root_pid = Some(successor.0.id());
        registry.save_launch(&launch).unwrap();
    }
    area.start();
    let (ok, old) = cli(
        &area,
        &area.root,
        &["inspect", &id.0, "--refresh", "--json"],
    );
    assert!(ok, "{old}");
    assert_eq!(old["process_status"], "STOPPED", "{old}");
    let (ok, new) = ensure_fixture(&area, &area.root, &fixture, "web", None, &args);
    assert!(ok, "{new}");
    assert_eq!(new["result"], "REUSED_EXISTING");
    assert_eq!(new["started_new_process"], false);
    assert_ne!(new["scope_id"], first["scope_id"]);
    assert_eq!(
        root_identity(&area, &area.root, &new).0,
        u64::from(successor.0.id())
    );
    assert_eq!(scope_history(&area, &area.root).len(), 2);
    assert!(successor.0.try_wait().unwrap().is_none());
}

#[test]
fn fixture_acceptance_rejects_different_command_for_same_service_key() {
    let mut area = TestArea::new();
    area.start();
    let fixture = fixture_binary();
    let args = ["--exit-after-secs", "60", "--", "serve"];
    let (mut external, _) = start_external(&fixture, &area.root, &args);
    let (ok, first) = ensure_fixture(&area, &area.root, &fixture, "web", None, &args);
    assert!(ok, "{first}");
    assert_eq!(first["result"], "REUSED_EXISTING");
    let (ok, conflict) = ensure_fixture(
        &area,
        &area.root,
        &fixture,
        "web",
        None,
        &[
            "--exit-after-secs",
            "60",
            "--",
            "preview",
            "--token=fixture-marker-a",
            "--password",
            "fixture-marker-b",
        ],
    );
    assert!(!ok, "{conflict}");
    assert_eq!(conflict["error"]["code"], "SERVICE_CONFLICT");
    assert_eq!(conflict["error"]["existing"]["scope_id"], first["scope_id"]);
    let requested = &conflict["error"]["requested"];
    assert_eq!(requested["mode"], "ensure");
    assert!(requested["declared_port"].is_null());
    assert_eq!(
        requested["argv_redacted"],
        serde_json::json!([
            fixture.to_str().unwrap(),
            "--exit-after-secs",
            "60",
            "--",
            "preview",
            "--token=***",
            "--password",
            "***"
        ])
    );
    assert!(!conflict.to_string().contains("fixture-marker-"));
    assert_eq!(scope_history(&area, &area.root).len(), 1);
    assert!(external.0.try_wait().unwrap().is_none());
}

#[test]
fn fixture_acceptance_refuses_suspected_service_without_full_identity() {
    let mut area = TestArea::new();
    area.start();
    let fixture = fixture_binary();
    let cwd = area.root.join("candidate");
    fs::create_dir(&cwd).unwrap();
    let args = ["--exit-after-secs", "60", "--", "external"];
    let (mut external, _) = start_external(&fixture, &cwd, &args);
    #[cfg(unix)]
    let (name, request_args) = {
        // 仍有相同 argv，但作業系統無法再提供可解析的 cwd。
        fs::remove_dir(&cwd).unwrap();
        ("web", args)
    };
    #[cfg(windows)]
    let (name, request_args) = (
        // 同專案內有同名候選，但缺少相符的命令證據。
        fixture.file_name().unwrap().to_str().unwrap(),
        ["--exit-after-secs", "60", "--", "requested"],
    );
    #[cfg(unix)]
    let project = &area.root;
    #[cfg(windows)]
    let project = &cwd;
    let (ok, rejected) = ensure_fixture(&area, project, &fixture, name, None, &request_args);
    assert!(!ok, "{rejected}");
    assert_eq!(
        rejected["error"]["code"], "IDENTITY_UNVERIFIED",
        "{rejected}"
    );
    assert!(scope_history(&area, project).is_empty());
    assert!(external.0.try_wait().unwrap().is_none());
}

#[test]
fn fixture_acceptance_reuses_unhealthy_service_without_restarting_it() {
    let mut area = TestArea::new();
    area.start();
    let fixture = fixture_binary();
    let port = free_port();
    let args = [
        "--port",
        &port,
        "--readiness-fail",
        "--continuous-output",
        "--exit-after-secs",
        "60",
    ];
    let ensure = || ensure_fixture(&area, &area.root, &fixture, "web", Some(&port), &args);
    let (ok, first) = ensure();
    assert!(ok, "{first}");
    assert_eq!(first["result"], "STARTED", "{first}");
    let identity = root_identity(&area, &area.root, &first);
    let _owned = OwnedPids(vec![identity]);
    let (ok, reused) = ensure();
    assert!(ok, "{reused}");
    assert_eq!(reused["result"], "REUSED_UNHEALTHY", "{reused}");
    assert_eq!(reused["readiness"], "UNHEALTHY");
    assert_eq!(reused["started_new_process"], false);
    assert_eq!(reused["scope_id"], first["scope_id"]);
    assert_eq!(root_identity(&area, &area.root, &reused), identity);
    assert_eq!(scope_history(&area, &area.root).len(), 1);
    assert!(alive(identity));
}

#[test]
fn surfaces_reports_missing_herdr_on_the_callers_endpoint() {
    let mut area = TestArea::new();
    area.start();
    let (ok, document) = cli(&area, &area.root, &["surfaces", "--json"]);
    assert!(ok, "{document}");
    let surfaces = document["surfaces"].as_array().unwrap();
    assert_eq!(surfaces.len(), 2);
    assert_eq!(surfaces[0]["kind"], "MANAGED");
    assert_eq!(surfaces[0]["available"], true);
    assert_eq!(surfaces[1]["kind"], "HERDR");
    assert_eq!(surfaces[1]["available"], false);
    assert!(
        surfaces[1]["reason"]
            .as_str()
            .unwrap()
            .contains("endpoint_not_found")
    );
    assert!(
        !document
            .to_string()
            .contains(&missing_herdr_endpoint(&area))
    );
}

#[cfg(windows)]
fn windows_bare_command_roundtrip(batch: bool) {
    let fixture = fixture_binary();
    let mut area = TestArea::in_worktree();
    let bin = area.root.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::copy(&fixture, bin.join("agent-proc-fixture.exe")).unwrap();
    let command_name = if batch {
        fs::write(
            bin.join("aps-wrapper.cmd"),
            b"@echo off\r\n\"%~dp0agent-proc-fixture.exe\" %*\r\n",
        )
        .unwrap();
        "aps-wrapper"
    } else {
        fs::copy(&fixture, bin.join("aps-bare-fixture.exe")).unwrap();
        "aps-bare-fixture"
    };
    let mut path = bin.as_os_str().to_os_string();
    path.push(";");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    area.started = true;
    let started = area
        .command("start", &area.root)
        .env("PATH", &path)
        .env("PATHEXT", if batch { ".CMD;.EXE" } else { ".EXE;.CMD" })
        .output()
        .unwrap();
    assert!(started.status.success(), "daemon：{started:?}");
    let output = Command::new(binary())
        .args([
            "ensure",
            "web",
            "--surface",
            "managed",
            "--json",
            "--",
            command_name,
            "--port",
            "0",
            "--continuous-output",
        ])
        .env("AGENT_PROC_STATE_DIR", &area.endpoint.state_dir)
        .env("AGENT_PROC_RUNTIME_DIR", area.root.join("runtime"))
        .env("HERDR_SOCKET_PATH", missing_herdr_endpoint(&area))
        .env_remove("CI")
        .current_dir(&area.root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "ensure：{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let started: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(started["result"], "STARTED");
    assert_eq!(started["host_surface"], "managed");
    let id = started["scope_id"].as_str().unwrap();
    let (ok, detail) = cli(&area, &area.root, &["inspect", id, "--json"]);
    assert!(ok, "{detail}");
    let pid = detail["root_pid"].as_u64().unwrap();
    let _cleanup = OwnedPids(vec![tracked_member(&detail, pid)]);
    if batch {
        assert!(area.invoke("stop", &area.root).status.success());
        let restart = area
            .command("start", &area.root)
            .env("PATH", &path)
            .env("PATHEXT", ".CMD;.EXE")
            .output()
            .unwrap();
        assert!(restart.status.success(), "{restart:?}");
    }
    let (ok, repeated) = cli(
        &area,
        &area.root,
        &[
            "ensure",
            "web",
            "--surface",
            "managed",
            "--json",
            "--",
            command_name,
            "--port",
            "0",
            "--continuous-output",
        ],
    );
    assert!(ok, "{repeated}");
    assert_eq!(
        repeated["scope_id"], id,
        "inspect={detail}; ensure={repeated}"
    );
    assert_eq!(repeated["result"], "REUSED_EXISTING");
    let (ok, stopped) = cli(&area, &area.root, &["stop", id, "--json"]);
    assert!(ok, "{stopped}");
    assert_eq!(stopped["cleanup"]["complete"], true);
    assert_eq!(stopped["process_status"], "STOPPED");
}

#[cfg(windows)]
#[test]
fn managed_bare_executable_from_path_starts_reuses_and_stops() {
    windows_bare_command_roundtrip(false);
}

#[cfg(windows)]
#[test]
fn managed_batch_wrapper_from_pathext_starts_reuses_and_stops() {
    windows_bare_command_roundtrip(true);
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

#[test]
fn client_ci_overrides_opposite_daemon_environment() {
    let fixture = fixture_binary();
    for (daemon_ci, client_ci, reason) in [
        (true, false, "endpoint_not_found"),
        (false, true, "ci_policy"),
    ] {
        let mut area = TestArea::new();
        area.started = true;
        let mut daemon = area.command("start", &area.root);
        daemon
            .env_remove("CI")
            .env_remove("HERDR_ENV")
            .env_remove("HERDR_SESSION")
            .env(
                "HERDR_SOCKET_PATH",
                format!("{}-daemon", missing_herdr_endpoint(&area)),
            );
        if daemon_ci {
            daemon.env("CI", "false");
        }
        let output = daemon.output().unwrap();
        assert!(output.status.success(), "{output:?}");

        let name = if client_ci { "client-ci" } else { "daemon-ci" };
        let mut client = Command::new(binary());
        client
            .args(["ensure", name, "--surface", "auto", "--json", "--"])
            .arg(&fixture)
            .args(["--exit-after-secs", "15"])
            .env("AGENT_PROC_STATE_DIR", &area.endpoint.state_dir)
            .env("AGENT_PROC_RUNTIME_DIR", area.root.join("runtime"))
            .env_remove("CI")
            .env_remove("HERDR_ENV")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_SESSION")
            .env("HERDR_SOCKET_PATH", missing_herdr_endpoint(&area))
            .current_dir(&area.root);
        if client_ci {
            client.env("CI", "");
        }
        let output = client.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["host_surface"], "managed");
        assert!(
            response["surface_fallback_reason"]
                .as_str()
                .unwrap()
                .starts_with(reason)
        );
        let (ok, detail) = cli(
            &area,
            &area.root,
            &["inspect", response["scope_id"].as_str().unwrap(), "--json"],
        );
        assert!(ok, "{detail}");
        let pid = detail["root_pid"].as_u64().unwrap();
        let _cleanup = OwnedPids(vec![tracked_member(&detail, pid)]);
    }
}

#[test]
fn native_probe_missing_client_endpoint_falls_back_and_explicit_herdr_never_spawns() {
    let mut area = TestArea::new();
    area.start();
    let fixture = fixture_binary();
    let fixture = fixture.to_string_lossy();
    let args = ["--json", "--", &fixture, "--exit-after-secs", "15"];
    let mut auto = vec!["ensure", "native-auto", "--surface", "auto"];
    auto.extend(args);
    let (ok, response) = cli(&area, &area.root, &auto);
    assert!(ok, "{response}");
    assert_eq!(response["result"], "STARTED");
    assert_eq!(response["host_surface"], "managed");
    assert!(
        response["surface_fallback_reason"]
            .as_str()
            .unwrap()
            .starts_with("endpoint_not_found")
    );
    let (ok, detail) = cli(
        &area,
        &area.root,
        &["inspect", response["scope_id"].as_str().unwrap(), "--json"],
    );
    assert!(ok, "{detail}");
    let pid = detail["root_pid"].as_u64().unwrap();
    let _cleanup = OwnedPids(vec![tracked_member(&detail, pid)]);

    let mut explicit = vec!["ensure", "native-explicit", "--surface", "herdr"];
    explicit.extend(args);
    let (ok, error) = cli(&area, &area.root, &explicit);
    assert!(!ok, "{error}");
    assert_eq!(error["error"]["code"], "SURFACE_UNAVAILABLE");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("endpoint_not_found")
    );
    let (ok, scopes) = cli(&area, &area.root, &["list", "--all", "--json"]);
    assert!(ok, "{scopes}");
    assert_eq!(scopes["scopes"].as_array().unwrap().len(), 1);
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
    // 同一 PID、同一 boot 的他域記錄不能藉本機的 OS 複驗取得控制權。
    let foreign_id = ScopeId("scope-recovery-foreign".into());
    {
        use agent_proc_daemon::platform::{StatePaths, open_registry};
        let registry = open_registry(&StatePaths::new(&area.endpoint.state_dir)).unwrap();
        let id = ScopeId(scope_id.clone());
        let mut foreign = registry.find(&id).unwrap().unwrap();
        foreign.summary.scope_id = foreign_id.clone();
        foreign.summary.service_key.domain = ExecutionDomain("other-domain".into());
        registry.create(&foreign).unwrap();
        let mut launch = registry.get_launch(&id).unwrap().unwrap();
        launch.scope_id = foreign_id.clone();
        registry.save_launch(&launch).unwrap();
    }
    let restart = area
        .command("start", &project)
        .env("AGENT_PROC_HEALTH_INTERVAL_SECONDS", "0")
        .env("AGENT_PROC_HERDR_RECONCILE_INTERVAL_SECONDS", "0")
        .output()
        .unwrap();
    assert!(restart.status.success(), "{restart:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = scope_history(&area, &project);
        let original = snapshot.iter().find(|s| s["scope_id"] == scope_id).unwrap();
        let foreign = snapshot
            .iter()
            .find(|s| s["scope_id"] == foreign_id.0)
            .unwrap();
        assert_eq!(foreign["process_status"], "UNKNOWN");
        assert_eq!(foreign["stoppable"], false);
        if original["process_status"] == "RUNNING" {
            break;
        }
        assert!(Instant::now() < deadline, "{snapshot:?}");
        thread::sleep(Duration::from_millis(50));
    }
    let (ok, doctor) = cli(&area, &project, &["doctor", "--json"]);
    assert!(ok, "{doctor}");
    assert!(
        doctor["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["scope_id"] == foreign_id.0
                && item["suspected_residue"] == true
                && item["last_verified"].is_null()
                && !item["hints"].as_array().unwrap().is_empty())
    );
    let (ok, foreign) = cli(
        &area,
        &project,
        &["inspect", &foreign_id.0, "--refresh", "--json"],
    );
    assert!(ok, "{foreign}");
    assert_eq!(foreign["stoppable"], false);
    let (ok, preview) = cli(
        &area,
        &project,
        &["stop", &foreign_id.0, "--dry-run", "--json"],
    );
    assert!(!ok, "{preview}");
    assert_eq!(preview["error"]["code"], "IDENTITY_UNVERIFIED");
    assert_eq!(preview["cleanup"]["attempts"], 0);
    let (ok, third) = cli(&area, &project, &ensure);
    assert!(ok, "{third}");
    assert_eq!(third["result"], "REUSED_EXISTING");
    assert_eq!(third["scope_id"], first["scope_id"]);
    assert_eq!(third["started_new_process"], false);

    let (ok, list) = cli(&area, &project, &["list", "--json"]);
    assert!(ok, "{list}");
    assert_eq!(list["scopes"].as_array().unwrap().len(), 2);
    let (ok, recovered) = cli(&area, &project, &["inspect", &scope_id, "--json"]);
    assert!(ok, "{recovered}");
    assert_eq!(recovered["root_pid"], root_pid);
    let (ok, stopped) = cli(&area, &project, &["stop", &scope_id, "--json"]);
    assert!(ok, "{stopped}");
    assert_eq!(stopped["process_status"], "STOPPED");
    assert_eq!(stopped["cleanup"]["complete"], true);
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
#[cfg(windows)]
fn foreground_ctrl_break_stops_tree_and_keeps_daemon_alive() {
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Stdio};
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, GetConsoleProcessList,
    };
    use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP};

    const CONSOLE_CHILD: &str = "APS_FOREGROUND_CONSOLE_TEST_CHILD";
    let mut attached = [0];
    // SAFETY: 緩衝區可寫入一個 PID；回傳值為零表示無法取得目前的 console。
    if unsafe { GetConsoleProcessList(attached.as_mut_ptr(), 1) } == 0 {
        let error = std::io::Error::last_os_error();
        assert!(
            std::env::var_os(CONSOLE_CHILD).is_none(),
            "專用子程序沒有 console：{error}"
        );
        eprintln!(
            "測試執行器未附加 console（{error}），改在專用 console 子程序執行 Ctrl+Break 驗證"
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "foreground_ctrl_break_stops_tree_and_keeps_daemon_alive",
                "--nocapture",
            ])
            .creation_flags(CREATE_NEW_CONSOLE)
            .env(CONSOLE_CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }

    struct Client(Child);
    impl Drop for Client {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let fixture = fixture_binary();
    assert!(fixture.is_file());
    let worktree = binary().ancestors().nth(3).unwrap();
    let mut area = TestArea::in_worktree();
    area.started = true;
    let mut client = Client(
        Command::new(binary())
            .args([
                "ensure",
                "foreground-demo",
                "-f",
                "--surface",
                "managed",
                "--",
                fixture.to_str().unwrap(),
                "--continuous-output",
                "--descendants",
                "2",
                "--exit-after-secs",
                "60",
            ])
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .current_dir(worktree)
            .env("AGENT_PROC_STATE_DIR", &area.endpoint.state_dir)
            .env("AGENT_PROC_RUNTIME_DIR", area.root.join("runtime"))
            .env_remove("CI")
            .env_remove("HERDR_ENV")
            .env_remove("HERDR_SESSION")
            .env("HERDR_SOCKET_PATH", missing_herdr_endpoint(&area))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = client.0.stdout.take().unwrap();
    let (tick_tx, tick_rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut output = String::new();
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            if line.starts_with("tick ") {
                let _ = tick_tx.send(());
            }
            output.push_str(&line);
            output.push('\n');
        }
        output
    });
    tick_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("未收到前景服務日誌");
    let mut owned = OwnedPids(Vec::new());
    let deadline = Instant::now() + Duration::from_secs(6);
    let scope = loop {
        let (ok, detail) = cli(&area, worktree, &["inspect", "foreground-demo", "--json"]);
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
            break detail["scope_id"].as_str().unwrap().to_owned();
        }
        assert!(Instant::now() < deadline, "fixture 後代未啟動：{detail}");
        thread::sleep(Duration::from_millis(30));
    };
    let daemon_pid =
        || match ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, Request::Status).unwrap() {
            Response::Status { pid, .. } => pid,
            response => panic!("daemon 狀態回應錯誤：{response:?}"),
        };
    let before = daemon_pid();
    // SAFETY: 指定本測試以 CREATE_NEW_PROCESS_GROUP 啟動的子程序群組，不廣播至其他群組。
    assert_ne!(
        unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, client.0.id()) },
        0,
        "無法送出 Ctrl+Break：{}",
        std::io::Error::last_os_error()
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = client.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "前景 CLI 收到 Ctrl+Break 後未結束"
        );
        thread::sleep(Duration::from_millis(30));
    };
    let output = reader.join().unwrap();
    assert_eq!(status.code(), Some(0), "{output}");
    assert!(output.contains("清理完整=true"), "{output}");
    assert_eq!(daemon_pid(), before, "收到 Ctrl+Break 後應仍是原 daemon");
    let (ok, detail) = cli(&area, worktree, &["inspect", &scope, "--json"]);
    assert!(ok, "{detail}");
    assert_eq!(detail["process_status"], "STOPPED");
    assert!(
        owned.0.iter().all(|identity| !alive(*identity)),
        "fixture 程序樹未完整結束"
    );
}

#[test]
fn disconnected_stop_client_does_not_cancel_daemon_cleanup() {
    let mut area = TestArea::new();
    let daemon = area.start();
    let fixture = fixture_binary();
    let (ok, launched) = cli(
        &area,
        &area.root,
        &[
            "ensure",
            "disconnect-stop",
            "--surface",
            "managed",
            "--json",
            "--",
            fixture.to_str().unwrap(),
            "--exit-after-secs",
            "30",
        ],
    );
    assert!(ok, "{launched}");
    let scope_id = ScopeId(launched["scope_id"].as_str().unwrap().into());
    let (ok, detail) = cli(&area, &area.root, &["inspect", &scope_id.0, "--json"]);
    assert!(ok, "{detail}");
    let identity = tracked_member(&detail, detail["root_pid"].as_u64().unwrap());
    let _owned = OwnedPids(vec![identity]);
    assert!(alive(identity));

    let mut stream = ipc::connect(&area.endpoint).unwrap();
    ipc::send(
        &mut stream,
        &Message::Hello {
            version: ipc::PROTOCOL_VERSION,
        },
    )
    .unwrap();
    assert!(matches!(
        ipc::receive(&mut stream).unwrap(),
        Message::Welcome { .. }
    ));
    ipc::send(
        &mut stream,
        &Message::Request {
            request: Request::Stop(StopRequest {
                target: ScopeTarget::Id {
                    scope_id: scope_id.clone(),
                },
                dry_run: false,
                source: CallerSource::Cli,
            }),
        },
    )
    .unwrap();
    // 完整送出請求後關閉連線，不讀取回覆。
    drop(stream);

    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let (ok, result) = cli(&area, &area.root, &["inspect", &scope_id.0, "--json"]);
        assert!(ok, "{result}");
        if result["process_status"] == "STOPPED" && !alive(identity) {
            break;
        }
        assert!(Instant::now() < deadline, "daemon 未完成停止：{result}");
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        matches!(ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, Request::Status).unwrap(),
        Response::Status { pid, .. } if u64::from(pid) == daemon["pid"].as_u64().unwrap())
    );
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

/// 大量建立真實程序的測試彼此序列執行，避免互相擠壓慢 ensure 的 10 秒 readiness 窗口。
static HEAVY: Mutex<()> = Mutex::new(());

fn heavy() -> std::sync::MutexGuard<'static, ()> {
    HEAVY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn free_port() -> String {
    // ensure 會盤點 declared..=declared+10；只取一個 ephemeral port 會讓
    // 平行測試的另一個 listener 落在同一個搜尋範圍。
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    for _ in 0..1000 {
        let slot =
            (std::process::id() + NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) % 1000;
        let port = 18000 + slot as u16 * 12;
        let probes: std::io::Result<Vec<_>> = (port..=port + 10)
            .map(|candidate| TcpListener::bind(("127.0.0.1", candidate)))
            .collect();
        if probes.is_ok() {
            return port.to_string();
        }
    }
    panic!("無法取得獨立的測試 port 範圍");
}

/// 讀取 scope 的 root 身分，供測試回收與存活驗證。
fn root_identity(area: &TestArea, project: &Path, scope: &Value) -> (u64, u64) {
    let scope = scope["scope_id"].as_str().unwrap();
    let (ok, detail) = cli(area, project, &["inspect", scope, "--json"]);
    assert!(ok, "{detail}");
    tracked_member(&detail, detail["root_pid"].as_u64().unwrap())
}

fn alive(identity: (u64, u64)) -> bool {
    agent_proc_daemon::platform::default_observer()
        .inspect(&ExecutionDomain("local".into()), identity.0 as u32)
        .ok()
        .flatten()
        .is_some_and(|found| found.start_time == identity.1)
}

#[test]
fn slow_ensure_does_not_block_other_keys_and_daemon_stop_keeps_services() {
    let _heavy = heavy();
    let mut area = TestArea::new();
    area.start();
    let slow_project = area.root.join("project-slow");
    let other_project = area.root.join("project-other");
    fs::create_dir(&slow_project).unwrap();
    fs::create_dir(&other_project).unwrap();
    let fixture = fixture_binary().to_string_lossy().into_owned();
    let port = free_port();
    let slow_args: Vec<String> = [
        "ensure",
        "slow",
        "--port",
        &port,
        "--surface",
        "managed",
        "--json",
        "--",
        &fixture,
        "--port",
        &port,
        "--delay-secs",
        "25",
        "--exit-after-secs",
        "90",
    ]
    .map(String::from)
    .into();
    let (slow_tx, slow_rx) = mpsc::channel();
    {
        let state = area.endpoint.state_dir.clone();
        let runtime = area.root.join("runtime");
        let project = slow_project.clone();
        thread::spawn(move || {
            let output = Command::new(binary())
                .args(&slow_args)
                .env("AGENT_PROC_STATE_DIR", state)
                .env("AGENT_PROC_RUNTIME_DIR", runtime)
                .current_dir(project)
                .output()
                .unwrap();
            let _ = slow_tx.send((Instant::now(), output));
        });
    }
    // 等待慢 ensure 已登記 scope，確認它確實停在 readiness 等待中。
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (ok, list) = cli(&area, &slow_project, &["list", "--json"]);
        assert!(ok, "{list}");
        if !list["scopes"].as_array().unwrap().is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "慢 ensure 未登記 scope");
        thread::sleep(Duration::from_millis(100));
    }
    let mut owned = OwnedPids(Vec::new());

    // 慢 ensure 等待 readiness 期間，其他 ServiceKey 的控制與 ensure 必須有界前進。
    let before = Instant::now();
    let status = area.invoke("status", &other_project);
    assert!(status.status.success(), "{status:?}");
    let (ok, list) = cli(&area, &other_project, &["list", "--all", "--json"]);
    assert!(ok, "{list}");
    // 重新驗證清單時，正在操作中的 scope 保留既有狀態，不讓整份清單等待或失敗。
    let (ok, refreshed) = cli(
        &area,
        &other_project,
        &["list", "--all", "--refresh", "--json"],
    );
    assert!(ok, "{refreshed}");
    let busy = refreshed["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|scope| scope["service_key"]["service_name"] == "slow")
        .expect("清單應包含操作中的 scope");
    assert_eq!(busy["process_status"], "STARTING", "{busy}");
    let fast = [
        "ensure",
        "web",
        "--surface",
        "managed",
        "--json",
        "--",
        &fixture,
        "--exit-after-secs",
        "90",
    ];
    let (ok, web) = cli(&area, &other_project, &fast);
    assert!(ok, "{web}");
    assert_eq!(web["result"], "STARTED");
    // 以先後順序證明未被阻塞：上述操作都在慢 ensure 回應前完成，不依賴機器負載的絕對秒數。
    assert!(
        slow_rx.try_recv().is_err(),
        "其他 ServiceKey 的操作應在慢 ensure 完成前結束，耗時 {:?}",
        before.elapsed()
    );
    owned.0.push(root_identity(&area, &other_project, &web));

    // 慢 ensure 仍在進行時停止監督：daemon 等它完成回應後才離開，服務全部保留。
    let stop = area.invoke("stop", &other_project);
    assert!(stop.status.success(), "{stop:?}");
    let (_, slow) = slow_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("慢 ensure 未有界結束");
    assert!(
        slow.status.success(),
        "停止監督不得中斷進行中的 ensure：{}{}",
        String::from_utf8_lossy(&slow.stdout),
        String::from_utf8_lossy(&slow.stderr)
    );
    let slow: Value = serde_json::from_slice(&slow.stdout).unwrap();
    assert_eq!(slow["result"], "STARTED");
    assert_eq!(slow["readiness_pending"], true);
    let status: Value =
        serde_json::from_slice(&area.invoke("status", &other_project).stdout).unwrap();
    assert_eq!(status["running"], false, "daemon 應已停止");
    // 重新查詢會按需啟動 daemon；回收由 TestArea 負責。
    owned.0.push(root_identity(&area, &slow_project, &slow));
    for &identity in &owned.0 {
        assert!(alive(identity), "停止監督不得終止服務：{identity:?}");
    }
    for (project, scope) in [(&slow_project, &slow), (&other_project, &web)] {
        let (ok, report) = cli(
            &area,
            project,
            &["stop", scope["scope_id"].as_str().unwrap(), "--json"],
        );
        assert!(ok, "{report}");
    }
}

/// 以多個 CLI 程序同時送出命令，回傳各自的 JSON 結果。
fn parallel_cli(area: &TestArea, project: &Path, commands: Vec<Vec<String>>) -> Vec<Value> {
    let workers: Vec<_> = commands
        .into_iter()
        .map(|args| {
            let state = area.endpoint.state_dir.clone();
            let runtime = area.root.join("runtime");
            let project = project.to_path_buf();
            thread::spawn(move || {
                Command::new(binary())
                    .args(&args)
                    .env("AGENT_PROC_STATE_DIR", state)
                    .env("AGENT_PROC_RUNTIME_DIR", runtime)
                    .current_dir(project)
                    .output()
                    .unwrap()
            })
        })
        .collect();
    workers
        .into_iter()
        .map(|worker| {
            let output = worker.join().unwrap();
            assert!(
                output.status.success(),
                "並行 CLI 失敗：{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice(&output.stdout).unwrap()
        })
        .collect()
}

#[test]
fn parallel_ensures_start_distinct_keys_together_and_dedupe_same_key() {
    let _heavy = heavy();
    let mut area = TestArea::new();
    area.start();
    let project = area.root.join("project");
    fs::create_dir(&project).unwrap();
    let fixture = fixture_binary().to_string_lossy().into_owned();
    let ensure = |name: &str, exit_after: &str| -> Vec<String> {
        [
            "ensure",
            name,
            "--surface",
            "managed",
            "--json",
            "--",
            &fixture,
            "--exit-after-secs",
            exit_after,
        ]
        .map(String::from)
        .into()
    };
    let mut owned = OwnedPids(Vec::new());
    // 外層 Job（例如 cargo test）可能禁止 breakaway，邊界品質以同環境的依序啟動為基準。
    let base = parallel_cli(&area, &project, vec![ensure("base", "78")]).remove(0);
    owned.0.push(root_identity(&area, &project, &base));

    // 不同 ServiceKey 同時啟動：各自取得獨立程序，邊界品質不得低於依序啟動。
    let distinct = parallel_cli(
        &area,
        &project,
        (0..5)
            .map(|index| ensure(&format!("svc{index}"), &format!("{}", 80 + index)))
            .collect(),
    );
    for result in &distinct {
        assert_eq!(result["result"], "STARTED", "{result}");
        assert_eq!(
            result["boundary_quality"], base["boundary_quality"],
            "{result}"
        );
        owned.0.push(root_identity(&area, &project, result));
    }
    let mut roots: Vec<_> = owned.0.iter().map(|identity| identity.0).collect();
    roots.sort_unstable();
    roots.dedup();
    assert_eq!(roots.len(), owned.0.len(), "不同鍵應各有自己的 root");

    // 同鍵 10 個並行 ensure 只啟動一次，其餘重用同一 scope。
    let other_project = area.root.join("other-project");
    fs::create_dir(&other_project).unwrap();
    let mut commands = vec![ensure("api", "79"); 10];
    for session in ["agent-a", "agent-b"] {
        let mut command = ensure("api", "79");
        let path = other_project.to_str().unwrap();
        command.splice(
            2..2,
            ["--project", path, "--cwd", path, "--session", session].map(String::from),
        );
        commands.push(command);
    }
    let results = parallel_cli(&area, &project, commands);
    let (same, other) = results.split_at(10);
    let started = same
        .iter()
        .filter(|result| result["started_new_process"] == true)
        .count();
    assert_eq!(started, 1, "同鍵只能啟動一次：{same:?}");
    assert!(
        same.iter()
            .all(|result| result["scope_id"] == same[0]["scope_id"])
    );
    owned.0.push(root_identity(&area, &project, &same[0]));
    assert_eq!(
        other
            .iter()
            .filter(|r| r["started_new_process"] == true)
            .count(),
        1
    );
    assert_eq!(other[0]["scope_id"], other[1]["scope_id"]);
    assert_ne!(other[0]["scope_id"], same[0]["scope_id"]);
    assert_ne!(
        other[0]["service_key"]["project"],
        same[0]["service_key"]["project"]
    );
    owned
        .0
        .push(root_identity(&area, &other_project, &other[0]));

    for scope in distinct.iter().chain([&base, &same[0], &other[0]]) {
        let (ok, report) = cli(
            &area,
            &project,
            &["stop", scope["scope_id"].as_str().unwrap(), "--json"],
        );
        assert!(ok, "{report}");
        assert_eq!(report["cleanup"]["complete"], true, "{report}");
    }
    for &identity in &owned.0 {
        assert!(!alive(identity), "停止後程序仍存活：{identity:?}");
    }
}

#[test]
fn concurrent_stop_and_ensure_on_same_key_are_bounded_and_leave_one_service_at_most() {
    let _heavy = heavy();
    let mut area = TestArea::new();
    area.start();
    let project = area.root.join("project");
    fs::create_dir(&project).unwrap();
    let fixture = fixture_binary().to_string_lossy().into_owned();
    let ensure: Vec<String> = [
        "ensure",
        "web",
        "--surface",
        "managed",
        "--json",
        "--",
        &fixture,
        "--exit-after-secs",
        "90",
    ]
    .map(String::from)
    .into();
    let refs: Vec<&str> = ensure.iter().map(String::as_str).collect();
    let (ok, first) = cli(&area, &project, &refs);
    assert!(ok, "{first}");
    let mut owned = OwnedPids(vec![root_identity(&area, &project, &first)]);
    let scope = first["scope_id"].as_str().unwrap().to_owned();
    let spawn = |args: Vec<String>| {
        let state = area.endpoint.state_dir.clone();
        let runtime = area.root.join("runtime");
        let project = project.clone();
        thread::spawn(move || {
            let before = Instant::now();
            let output = Command::new(binary())
                .args(&args)
                .env("AGENT_PROC_STATE_DIR", state)
                .env("AGENT_PROC_RUNTIME_DIR", runtime)
                .current_dir(project)
                .output()
                .unwrap();
            (before.elapsed(), output)
        })
    };
    let stopper = spawn(vec!["stop".into(), scope.clone(), "--json".into()]);
    let ensurer = spawn(ensure.clone());
    let (stop_elapsed, stop) = stopper.join().unwrap();
    let (ensure_elapsed, again) = ensurer.join().unwrap();
    assert!(
        stop_elapsed < Duration::from_secs(30) && ensure_elapsed < Duration::from_secs(20),
        "stop／ensure 競態未有界：{stop_elapsed:?}／{ensure_elapsed:?}"
    );
    let stop: Value = serde_json::from_slice(&stop.stdout).unwrap();
    let again: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(stop["process_status"], "STOPPED", "{stop}");
    assert_eq!(stop["cleanup"]["complete"], true, "{stop}");
    // ensure 只會在 stop 前重用、或在 stop 後啟動新程序，兩者都有明確結果。
    let result = again["result"].as_str().unwrap_or_default();
    assert!(
        matches!(result, "REUSED_EXISTING" | "STARTED"),
        "ensure 結果不明：{again}"
    );
    assert!(!alive(owned.0[0]), "stop 回報成功但原服務仍存活");
    let (ok, list) = cli(&area, &project, &["list", "--refresh", "--json"]);
    assert!(ok, "{list}");
    let running: Vec<_> = list["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|scope| scope["process_status"] == "RUNNING")
        .collect();
    if result == "STARTED" {
        owned.0.push(root_identity(&area, &project, &again));
        assert_eq!(running.len(), 1, "{list}");
        assert_eq!(running[0]["scope_id"], again["scope_id"]);
        let (ok, report) = cli(
            &area,
            &project,
            &["stop", again["scope_id"].as_str().unwrap(), "--json"],
        );
        assert!(ok, "{report}");
    } else {
        assert!(running.is_empty(), "{list}");
    }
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
            source: None,
            next_offset: None,
            reset: false,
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
        after_offset: None,
        follow: false,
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

/// 以閘門卡住名為 `slow` 的請求，模擬慢 ensure／stop 佔用 daemon。
struct GateHandler {
    entered: Mutex<mpsc::Sender<()>>,
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl RequestHandler for GateHandler {
    fn handle(&self, request: Request) -> Response {
        if let Request::Logs(LogsRequest {
            target: ScopeTarget::Id { scope_id },
            ..
        }) = &request
            && scope_id.0 == "slow"
        {
            let _ = self.entered.lock().unwrap().send(());
            let (flag, signal) = &*self.released;
            let mut released = flag.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !*released && Instant::now() < deadline {
                released = signal
                    .wait_timeout(released, Duration::from_millis(100))
                    .unwrap()
                    .0;
            }
        }
        Response::Logs {
            text: "ok".into(),
            truncated: false,
            source: None,
            next_offset: None,
            reset: false,
        }
    }
}

/// 測試失敗時也釋放閘門，避免 daemon 執行緒永久卡住。
struct Release(Arc<(Mutex<bool>, Condvar)>);

impl Release {
    fn open(&self) {
        *self.0.0.lock().unwrap() = true;
        self.0.1.notify_all();
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        self.open();
    }
}

fn logs(scope: &str) -> Request {
    Request::Logs(LogsRequest {
        target: ScopeTarget::Id {
            scope_id: ScopeId(scope.into()),
        },
        max_lines: 10,
        max_bytes: 1024,
        after_offset: None,
        follow: false,
    })
}

#[test]
fn slow_request_does_not_block_other_clients_and_shutdown_drains_in_flight_work() {
    let area = TestArea::new();
    let listener = match Listener::bind(area.endpoint.clone()).unwrap() {
        BindResult::Acquired(listener) => listener,
        BindResult::AlreadyRunning => panic!("測試端點不應已有 daemon"),
    };
    let (entered_tx, entered_rx) = mpsc::channel();
    let gate = Release(Arc::new((Mutex::new(false), Condvar::new())));
    let handler = Arc::new(GateHandler {
        entered: Mutex::new(entered_tx),
        released: gate.0.clone(),
    });
    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = done_tx.send(listener.run(handler));
    });
    let endpoint = area.endpoint.clone();
    let (slow_tx, slow_rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = slow_tx.send(ipc::call(&endpoint, ipc::PROTOCOL_VERSION, logs("slow")));
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("慢請求未進入 handler");

    // 慢請求進行中，其他連線的控制與業務請求都必須立即完成。
    for request in [Request::Status, logs("fast"), Request::Ping] {
        let before = Instant::now();
        let response = ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, request.clone());
        assert!(
            response.is_ok() && before.elapsed() < Duration::from_secs(1),
            "{request:?} 被慢請求阻塞：{response:?}，耗時 {:?}",
            before.elapsed()
        );
    }
    assert!(slow_rx.try_recv().is_err(), "慢請求應仍在處理中");

    // 停止監督時先回應 Shutdown，等待進行中的請求完成，期間拒絕新的業務請求。
    assert!(matches!(
        ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, Request::Shutdown).unwrap(),
        Response::Shutdown
    ));
    let rejected = ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, logs("fast")).unwrap_err();
    assert!(
        rejected.to_string().contains("DAEMON_STOPPING"),
        "停止中仍接受業務請求：{rejected}"
    );
    assert!(matches!(
        ipc::call(&area.endpoint, ipc::PROTOCOL_VERSION, Request::Status).unwrap(),
        Response::Status { .. }
    ));
    assert!(
        done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "daemon 不得在進行中的請求完成前結束"
    );
    gate.open();
    assert!(matches!(
        slow_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap(),
        Response::Logs { .. }
    ));
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("進行中的請求完成後 daemon 應結束")
        .unwrap();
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
