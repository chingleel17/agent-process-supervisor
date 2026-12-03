use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_proc_core::error::ErrorCode;
use agent_proc_core::evidence::Evidence;
use agent_proc_core::project::{OsProjectFileSystem, ProjectResolver};
use agent_proc_core::protocol::{
    CallerSource, CleanupReport, DiscoveredProcess, HerdrTarget, LogSource, ProcessMember, Request,
    RequestHandler, ResolvePendingResponse, Response, ScopeDetail, ScopeTarget, StopFailure,
    StopResponse, SurfaceReport,
};
use agent_proc_core::readiness::ReadinessBasis;
use agent_proc_core::surface::SurfaceKind;
use agent_proc_core::types::{
    BoundaryQuality, EnsureResponse, EnsureResult, ExecutionDomain, HerdrPendingPhase, OwnerStatus,
    Ownership, ProcessIdentity, ProcessStatus, ProjectId, Readiness, ScopeId, ScopeSummary,
    ServiceKey, SurfaceStatus,
};
use agent_proc_daemon::ipc::{self, Endpoint};
use agent_proc_daemon::server::{BindResult, Listener};
use serde_json::Value;

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn summary() -> ScopeSummary {
    ScopeSummary {
        scope_id: ScopeId("scope-fixture".into()),
        service_key: ServiceKey {
            project: ProjectId("fixture".into()),
            domain: ExecutionDomain("local".into()),
            service_name: "網站".into(),
        },
        process_status: ProcessStatus::Running,
        owner_status: OwnerStatus::Active,
        surface_status: SurfaceStatus::Active,
        readiness: Readiness::Ready,
        host_surface: "managed".into(),
        ownership: Ownership::Observed,
        boundary_quality: BoundaryQuality::Unverified,
        boundary_reference: None,
        boundary_verified: false,
        herdr_stop_verified: false,
        declared_port: Some(5173),
        actual_port: Some(5173),
        port_drifted: false,
        started_by_session_id: None,
        last_verified: Some("now".into()),
        log_size_warning: None,
        readiness_reason: None,
    }
}

struct FakeHandler(Arc<Mutex<Vec<Request>>>);

impl RequestHandler for FakeHandler {
    fn handle(&self, request: Request) -> Response {
        self.0.lock().unwrap().push(request.clone());
        match request {
            Request::Ensure(ensure) if ensure.service_name == "失敗" => Response::Error {
                code: ErrorCode::ServiceConflict,
                message: "服務已存在".into(),
                existing: Some(Box::new(summary())),
                requested: None,
            },
            Request::Ensure(ensure) if ensure.service_name == "降級" => {
                Response::Ensure(Box::new(EnsureResponse {
                    result: EnsureResult::Started,
                    scope: summary(),
                    started_new_process: true,
                    readiness_pending: false,
                    surface_fallback_reason: Some(
                        "provider_not_ready：Herdr adapter 尚未就緒".into(),
                    ),
                    port_conflict: None,
                }))
            }
            Request::Ensure(_) => Response::Ensure(Box::new(EnsureResponse {
                result: EnsureResult::ReusedExisting,
                scope: summary(),
                started_new_process: false,
                readiness_pending: false,
                surface_fallback_reason: None,
                port_conflict: None,
            })),
            Request::List(request) => {
                let mut historical = summary();
                historical.scope_id = ScopeId("scope-history".into());
                historical.process_status = ProcessStatus::Stopped;
                historical.service_key.service_name = "old".into();
                historical.actual_port = None;
                if request.project.is_none() {
                    historical.service_key.project = ProjectId("other".into());
                }
                let scopes = if request
                    .project
                    .as_ref()
                    .is_some_and(|id| id.0.ends_with("/only-history"))
                {
                    vec![historical]
                } else {
                    vec![summary(), historical]
                };
                Response::List { scopes }
            }
            Request::Discover(request) => Response::Discover {
                project: ProjectId(request.project_root.clone()),
                candidates: vec![DiscoveredProcess {
                    pid: 42,
                    ownership: Ownership::Observed,
                    stoppable: false,
                    cwd: Evidence::Present(request.project_root),
                    argv: Evidence::Present(vec!["測試命令".into(), "--token=***".into()]),
                    identity: Evidence::Present(ProcessIdentity {
                        domain: ExecutionDomain("local".into()),
                        pid: 42,
                        start_time: 420,
                    }),
                    sources: vec![],
                    matched_by: vec![],
                }],
                truncated: false,
            },
            Request::Surfaces(_) => Response::Surfaces {
                surfaces: vec![
                    SurfaceReport {
                        kind: SurfaceKind::Managed,
                        available: true,
                        reason: None,
                    },
                    SurfaceReport {
                        kind: SurfaceKind::Herdr,
                        available: false,
                        reason: Some("endpoint_not_found".into()),
                    },
                ],
            },
            Request::Inspect(request) => Response::Inspect(Box::new(ScopeDetail {
                summary: {
                    let mut scope = summary();
                    if matches!(request.target, ScopeTarget::Id { ref scope_id } if scope_id.0 == "scope-herdr")
                    {
                        scope.host_surface = "herdr".into();
                    }
                    if request.refresh
                        && matches!(request.target, ScopeTarget::Id { ref scope_id } if scope_id.0 == "scope-managed-follow")
                        && self.0.lock().unwrap().iter().any(|request| {
                            matches!(request, Request::Logs(logs) if logs.after_offset == Some(8))
                        })
                    {
                        scope.process_status = ProcessStatus::Stopped;
                    }
                    if let ScopeTarget::Id { scope_id } = request.target {
                        scope.scope_id = scope_id;
                    }
                    scope
                },
                argv: vec!["程式".into()],
                cwd: Some("工作目錄".into()),
                log_path: None,
                root_pid: Some(123),
                members: vec![ProcessMember {
                    pid: 123,
                    start_time: Some(42),
                    command: Some("程式".into()),
                }],
                matched_by: vec![],
                unstoppable_reason: Some("外部服務".into()),
                readiness_basis: ReadinessBasis::None,
                http_status: None,
            })),
            Request::Logs(logs) if matches!(&logs.target, ScopeTarget::Id { scope_id } if scope_id.0 == "scope-managed-follow") =>
            {
                let (text, next_offset, reset) = match (logs.follow, logs.after_offset) {
                    (true, None) => ("尾段\n", 100, false),
                    (_, Some(100)) => ("第一行\n", 110, false),
                    (_, Some(110)) => ("第二行\n", 4, true),
                    (_, Some(4)) => ("第三行\n", 8, false),
                    (_, Some(8)) => ("", 8, false),
                    _ => return Response::error(ErrorCode::InvalidRequest, "未依位移續讀"),
                };
                Response::Logs {
                    text: text.into(),
                    truncated: false,
                    source: Some(LogSource::Managed),
                    next_offset: Some(next_offset),
                    reset,
                }
            }
            Request::Logs(_) => Response::Logs {
                text: "日誌內容\n".into(),
                truncated: false,
                source: None,
                next_offset: None,
                reset: false,
            },
            Request::Stop(request) => {
                let denied = matches!(&request.target, ScopeTarget::Id { scope_id } if scope_id.0 == "scope-denied");
                let herdr = matches!(&request.target, ScopeTarget::Id { scope_id } if scope_id.0 == "scope-herdr");
                let mut scope = summary();
                if herdr {
                    scope.host_surface = "herdr".into();
                    scope.ownership = Ownership::Managed;
                    scope.herdr_stop_verified = request.dry_run;
                }
                scope.scope_id = ScopeId("scope-fixture".into());
                if !request.dry_run && !denied {
                    scope.process_status = ProcessStatus::Stopped;
                }
                Response::Stop(Box::new(StopResponse {
                    pane_candidate: herdr.then(|| "fixture-pane".into()),
                    unstoppable_reason: None,
                    scope,
                    dry_run: request.dry_run,
                    source: request.source,
                    argv: vec!["fixture".into()],
                    cwd: Some("fixture-cwd".into()),
                    root_pid: Some(123),
                    members: vec![],
                    cleanup: CleanupReport {
                        attempts: u32::from(!request.dry_run && !denied),
                        complete: !request.dry_run && !denied,
                        remaining: vec![],
                        errors: vec![],
                    },
                    error: denied.then(|| StopFailure {
                        code: ErrorCode::PolicyDenied,
                        message: "外部服務不可停止".into(),
                    }),
                }))
            }
            Request::ResolvePending(request) => Response::ResolvePending(ResolvePendingResponse {
                scope_id: request.scope_id,
                resolution: "released_unverified".into(),
                previous_phase: HerdrPendingPhase::InputMaybeSubmitted,
                process_status: ProcessStatus::ReleasedUnverified,
                stoppable: false,
                risk: "may_duplicate_launch".into(),
            }),
            _ => panic!("IPC 層應直接處理控制請求"),
        }
    }
}

struct Area {
    root: PathBuf,
    endpoint: Endpoint,
    requests: Arc<Mutex<Vec<Request>>>,
    worker: Option<JoinHandle<()>>,
    protocol: u32,
}

impl Area {
    fn new() -> Self {
        Self::with_protocol(ipc::PROTOCOL_VERSION)
    }

    fn with_protocol(protocol: u32) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "aps-cli-{}-{stamp}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let state = root.join("state");
        fs::create_dir(&state).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let endpoint = Endpoint::new(state, Some(root.join("runtime"))).unwrap();
        let listener = match Listener::bind(endpoint.clone()).unwrap() {
            BindResult::Acquired(listener) => listener,
            BindResult::AlreadyRunning => panic!("專用端點已有 daemon"),
        };
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(FakeHandler(requests.clone()));
        let worker =
            std::thread::spawn(move || listener.run_as_protocol(handler, protocol).unwrap());
        Self {
            root,
            endpoint,
            requests,
            worker: Some(worker),
            protocol,
        }
    }

    fn invoke(&self, cwd: &std::path::Path, args: &[&str]) -> Output {
        self.invoke_with_env(cwd, args, &[])
    }

    fn invoke_with_env(
        &self,
        cwd: &Path,
        args: &[&str],
        variables: &[(&str, Option<&str>)],
    ) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-proc"));
        command
            .args(args)
            .current_dir(cwd)
            .env("AGENT_PROC_STATE_DIR", &self.endpoint.state_dir)
            .env("AGENT_PROC_RUNTIME_DIR", self.root.join("runtime"))
            .env_remove("CI")
            .env_remove("HERDR_ENV")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_SESSION");
        for (key, value) in variables {
            match value {
                Some(value) => {
                    command.env(key, value);
                }
                None => {
                    command.env_remove(key);
                }
            }
        }
        command.output().unwrap()
    }

    fn last(&self) -> Request {
        self.requests.lock().unwrap().last().unwrap().clone()
    }
}

impl Drop for Area {
    fn drop(&mut self) {
        let worker = self.worker.take().unwrap();
        // 測試本身可能已透過 CLI 停止 daemon；仍在執行時才以相同協定版本關閉。
        if !worker.is_finished()
            && let Ok(response) = ipc::call(&self.endpoint, self.protocol, Request::Shutdown)
        {
            assert!(matches!(response, Response::Shutdown));
        }
        worker.join().unwrap();
        fs::remove_dir_all(&self.root).unwrap();
        #[cfg(target_os = "macos")]
        if let Some(parent) = self.endpoint.socket.parent()
            && !parent.starts_with(&self.root)
        {
            let _ = fs::remove_dir(parent);
        }
    }
}

#[test]
fn launch_forwards_project_cwd_options_and_argv() {
    let area = Area::new();
    let project = area.root.join("專案 A");
    let cwd = area.root.join("工作 B");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&cwd).unwrap();
    let output = area.invoke(
        &area.root,
        &[
            "ensure",
            "網站",
            "--project",
            project.to_str().unwrap(),
            "--cwd",
            cwd.to_str().unwrap(),
            "--domain",
            "local",
            "--port",
            "5173",
            "--surface",
            "managed",
            "--no-create-workspace",
            "--session",
            "一次",
            "--json",
            "--",
            "echo",
            "a b",
            "\"引號\"",
        ],
    );
    assert!(output.status.success(), "{:?}", output);
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["result"], "REUSED_EXISTING");
    assert_eq!(json["stoppable"], false);
    let Request::Ensure(request) = area.last() else {
        panic!("預期 ensure");
    };
    // 預期值交由與 CLI 相同的解析器計算，才能涵蓋 Windows 短檔名、macOS 的 /private
    // 符號連結與 Linux 區分大小寫等平台差異。
    let expected = agent_proc_core::project::ProjectResolver::new(
        agent_proc_core::project::OsProjectFileSystem,
    )
    .resolve(Some(&project), Some(&cwd))
    .unwrap();
    assert_eq!(request.project, expected.project_id);
    assert_eq!(
        Path::new(&request.cwd),
        expected.cwd.as_path(),
        "解析 project 不得改變服務 cwd"
    );
    assert_ne!(request.cwd, request.project_root);
    assert_eq!(request.argv, ["echo", "a b", "\"引號\""]);
    assert!(!request.create_workspace);
    assert_eq!(request.session_id.as_deref(), Some("一次"));
    assert_eq!(request.herdr_target, HerdrTarget::Default);
    assert!(!request.ci);
    assert_eq!(request.declared_port, Some(5173));
    let output = area.invoke(&area.root, &["start", "網站", "--", "echo"]);
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("不可由工具停止"));
    let Request::Ensure(request) = area.last() else {
        panic!("預期 start");
    };
    assert_eq!(request.mode, agent_proc_core::protocol::LaunchMode::Start);
    let output = area.invoke(&area.root, &["ensure", "失敗", "--json", "--", "echo"]);
    assert!(!output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["error"]["code"], "SERVICE_CONFLICT");
    assert_eq!(json["error"]["existing"]["scope_id"], "scope-fixture");
}

#[test]
fn cli_herdr_target_priority_and_agent_session_are_independent() {
    let area = Area::new();
    let args = [
        "ensure",
        "網站",
        "--session",
        "agent-label",
        "--json",
        "--",
        "echo",
    ];
    let cases = [
        (vec![], HerdrTarget::Default),
        (
            vec![("HERDR_SESSION", Some("env-session"))],
            HerdrTarget::Session("env-session".into()),
        ),
        (
            vec![
                ("HERDR_SOCKET_PATH", Some("inherited.sock")),
                ("HERDR_SESSION", Some("env-session")),
            ],
            HerdrTarget::Endpoint("inherited.sock".into()),
        ),
    ];
    for (variables, expected) in cases {
        let output = area.invoke_with_env(&area.root, &args, &variables);
        assert!(output.status.success(), "{output:?}");
        let Request::Ensure(request) = area.last() else {
            panic!("預期 ensure");
        };
        assert_eq!(request.herdr_target, expected);
        assert_eq!(request.session_id.as_deref(), Some("agent-label"));
    }
    let output = area.invoke_with_env(
        &area.root,
        &[
            "ensure",
            "網站",
            "--herdr-session",
            "explicit",
            "--",
            "echo",
        ],
        &[
            ("HERDR_SOCKET_PATH", Some("inherited.sock")),
            ("HERDR_SESSION", Some("env-session")),
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let Request::Ensure(request) = area.last() else {
        panic!("預期 ensure");
    };
    assert_eq!(
        request.herdr_target,
        HerdrTarget::Session("explicit".into())
    );
    let output = area.invoke_with_env(
        &area.root,
        &["start", "網站", "--herdr-session", "default", "--", "echo"],
        &[("HERDR_SOCKET_PATH", Some("inherited.sock"))],
    );
    assert!(output.status.success(), "{output:?}");
    let Request::Ensure(request) = area.last() else {
        panic!("預期 ensure");
    };
    assert_eq!(request.herdr_target, HerdrTarget::Default);
}

#[test]
fn cli_ci_presence_including_empty_and_false_is_client_context() {
    let area = Area::new();
    for (ci, expected) in [(None, false), (Some(""), true), (Some("false"), true)] {
        let output =
            area.invoke_with_env(&area.root, &["ensure", "網站", "--", "echo"], &[("CI", ci)]);
        assert!(output.status.success(), "{output:?}");
        let Request::Ensure(request) = area.last() else {
            panic!("預期 ensure");
        };
        assert_eq!(request.ci, expected);
    }
}

#[test]
fn invalid_herdr_session_is_rejected_before_ipc() {
    let area = Area::new();
    let count = area.requests.lock().unwrap().len();
    for invalid in [
        "",
        "../prod",
        ".",
        "..",
        "work session",
        "中文",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ] {
        let output = area.invoke(
            &area.root,
            &[
                "ensure",
                "網站",
                "--herdr-session",
                invalid,
                "--json",
                "--",
                "echo",
            ],
        );
        assert!(!output.status.success(), "{output:?}");
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["error"]["code"], "INVALID_REQUEST");
    }
    assert_eq!(area.requests.lock().unwrap().len(), count);
}

#[test]
fn fallback_reason_is_visible_in_text_and_json_and_help_describes_option() {
    let area = Area::new();
    let output = area.invoke(&area.root, &["ensure", "降級", "--json", "--", "echo"]);
    assert!(output.status.success(), "{output:?}");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        json["surface_fallback_reason"]
            .as_str()
            .unwrap()
            .starts_with("provider_not_ready")
    );
    let output = area.invoke(&area.root, &["ensure", "降級", "--", "echo"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("落點降級：provider_not_ready"));
    let help = area.invoke(&area.root, &["--help"]);
    assert!(String::from_utf8_lossy(&help.stdout).contains("--herdr-session"));
}

#[test]
fn discover_requires_explicit_project_and_displays_read_only_candidates() {
    let area = Area::new();
    let project = area.root.join("專案 路徑");
    fs::create_dir(&project).unwrap();
    let output = area.invoke(&area.root, &["discover", "--json"]);
    assert!(!output.status.success());
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["error"]["code"], "INVALID_REQUEST");
    assert!(area.requests.lock().unwrap().is_empty());

    let output = area.invoke(&area.root, &["discover", "--project", "專案 路徑"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("OBSERVED") && text.contains("不可停止"));
    assert!(text.contains("測試命令 --token=***"));
    let Request::Discover(request) = area.last() else {
        panic!("預期 discover 請求");
    };
    let resolved = ProjectResolver::new(OsProjectFileSystem)
        .resolve(Some(&project), None)
        .unwrap();
    assert_eq!(Path::new(&request.project_root), resolved.project_root);
}

#[test]
fn surfaces_uses_caller_context_and_explains_unavailability_in_text() {
    let area = Area::new();
    let output = area.invoke_with_env(
        &area.root,
        &["surfaces"],
        &[
            ("HERDR_SOCKET_PATH", Some("fixture-endpoint")),
            ("HERDR_SESSION", Some("ignored-session")),
            ("CI", Some("true")),
        ],
    );
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("managed：可用"));
    assert!(text.contains("herdr：不可用（endpoint_not_found）"));
    let Request::Surfaces(request) = area.last() else {
        panic!("預期 surfaces 請求");
    };
    assert_eq!(
        request.herdr_target,
        HerdrTarget::Endpoint("fixture-endpoint".into())
    );
}

#[test]
fn list_inspect_and_logs_forward_scopes_and_bounds() {
    let area = Area::new();
    let output = area.invoke(&area.root, &["list", "--refresh", "--json"]);
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["scopes"][0]["last_verified"], "now");
    let Request::List(request) = area.last() else {
        panic!("預期 list");
    };
    assert!(request.project.is_some() && request.refresh);
    let output = area.invoke(&area.root, &["list", "--all", "--json"]);
    assert!(output.status.success());
    let Request::List(request) = area.last() else {
        panic!("預期 list");
    };
    assert!(request.project.is_none());
    let output = area.invoke(
        &area.root,
        &["inspect", "scope-fixture", "--refresh", "--json"],
    );
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["members"][0]["pid"], 123);
    let Request::Inspect(request) = area.last() else {
        panic!("預期 inspect");
    };
    assert!(
        request.refresh
            && !request.skip_readiness
            && matches!(request.target, ScopeTarget::Id { .. })
    );
    let output = area.invoke(
        &area.root,
        &["logs", "網站", "--lines", "12", "--bytes", "1024", "--json"],
    );
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["text"], "日誌內容\n");
    let Request::Logs(request) = area.last() else {
        panic!("預期 logs");
    };
    assert_eq!((request.max_lines, request.max_bytes), (12, 1024));
    assert!(matches!(request.target, ScopeTarget::Name { .. }));
}

#[test]
fn managed_follow_prints_each_new_line_once_and_continues_after_reset() {
    let area = Area::new();
    let output = area.invoke(&area.root, &["logs", "scope-managed-follow", "--follow"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "尾段\n第一行\n第二行\n第三行\n"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("日誌已重設"));
    let requests = area.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .any(|request| matches!(request, Request::Inspect(inspect) if inspect.refresh && inspect.skip_readiness))
    );
    assert!(
        requests
            .iter()
            .all(|request| !matches!(request, Request::Stop(_)))
    );
}

#[test]
fn managed_follow_rejects_legacy_daemon_without_reprinting_tail() {
    let area = Area::new();
    let output = area.invoke(&area.root, &["logs", "scope-fixture", "--follow"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("daemon 版本過舊，不支援 managed 日誌追蹤")
    );
    let requests = area.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| matches!(request, Request::Logs(_)))
            .count(),
        1
    );
}

#[test]
fn herdr_since_rejects_before_logs_ipc_with_exit_one() {
    let area = Area::new();
    let output = area.invoke(
        &area.root,
        &["logs", "scope-herdr", "--since", "2026-11-17T00:00:00Z"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("INVALID_REQUEST"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Herdr pane 日誌不支援 --since"));
    assert!(output.stdout.is_empty());
    let requests = area.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(matches!(requests[0], Request::Inspect(_)));
}

#[test]
fn list_history_filters_json_and_aligns_text_columns() {
    let area = Area::new();
    for (history, count) in [(false, 1), (true, 2)] {
        let mut args = vec!["list", "--json"];
        if history {
            args.push("--history");
        }
        let output = area.invoke(&area.root, &args);
        assert!(output.status.success());
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["scopes"].as_array().unwrap().len(), count);
        if history {
            assert_eq!(value["scopes"][1]["process_status"], "STOPPED");
        }
    }
    let output = area.invoke(&area.root, &["list"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        [
            "NAME", "STATUS", "READY", "PORT", "SURFACE", "OWNER", "SCOPE"
        ]
    );
    assert!(lines[1].starts_with("網站  RUNNING"));
    let output = area.invoke(&area.root, &["list", "--all", "--history"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0].split_whitespace().last(), Some("PROJECT"));
    assert!(lines[1].starts_with("網站  RUNNING"));
    assert!(lines[2].starts_with("old   STOPPED"));
    assert_eq!(lines[2].split_whitespace().collect::<Vec<_>>()[3], "-");
    assert_eq!(lines[2].split_whitespace().last(), Some("other"));
    let project = area.root.join("only-history");
    fs::create_dir(&project).unwrap();
    let output = area.invoke(
        &area.root,
        &["list", "--project", project.to_str().unwrap()],
    );
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim_end(),
        "沒有執行中的服務（加 --history 顯示已停止紀錄）"
    );
    assert!(
        !area
            .invoke(&area.root, &["inspect", "scope-fixture", "--history"])
            .status
            .success()
    );
}

#[cfg(windows)]
#[test]
fn run_resolves_windows_batch_via_pathext_and_rejects_unsafe_args() {
    let area = Area::new();
    let bin = area.root.join("bin with spaces");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("aps-run-fixture.bat"), b"@exit /b 37\r\n").unwrap();
    fs::write(bin.join("aps-run-fixture.cmd"), b"@exit /b 42\r\n").unwrap();
    for (pathext, expected) in [(".BAT;.CMD", 37), (".CMD;.BAT", 42)] {
        let output = area.invoke_with_env(
            &area.root,
            &["run", "--", "aps-run-fixture", "兩個 字"],
            &[("PATH", bin.to_str()), ("PATHEXT", Some(pathext))],
        );
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let output = area.invoke_with_env(
        &area.root,
        &["run", "--", "aps-run-fixture", "a\nb"],
        &[("PATH", bin.to_str()), ("PATHEXT", Some(".CMD"))],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("批次檔引數含換行"));
    assert!(area.requests.lock().unwrap().is_empty());
}

#[test]
fn run_propagates_child_exit_code_without_daemon() {
    let area = Area::new();
    let (program, args): (&str, &[&str]) = if cfg!(windows) {
        ("cmd", &["/C", "exit 37"])
    } else {
        ("sh", &["-c", "exit 37"])
    };
    let mut command = vec!["run", "--", program];
    command.extend(args);
    let output = area.invoke(&area.root, &command);
    assert_eq!(output.status.code(), Some(37));
    assert!(area.requests.lock().unwrap().is_empty());
}

#[test]
fn every_skill_command_example_matches_cli_and_json_contract() {
    let area = Area::new();
    let template = include_str!("../assets/agent-proc/SKILL.md");
    let template = template.replace("\r\n", "\n");
    let help = area.invoke(&area.root, &["--help"]);
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    let mut count = 0;
    for block in template.split("```text\n").skip(1) {
        for line in block.split("```").next().unwrap().lines() {
            let Some(example) = line.strip_prefix("agent-proc ") else {
                continue;
            };
            let args: Vec<String> = example
                .split_whitespace()
                .map(|word| match word.trim_matches('"') {
                    "<project-root>" | "<service-directory>" => {
                        area.root.to_string_lossy().into_owned()
                    }
                    "<scope-id>" => "scope-fixture".into(),
                    word => word.into(),
                })
                .collect();
            assert!(help.contains(&args[0]), "help 未提供 Skill 的命令：{line}");
            let args_ref: Vec<_> = args.iter().map(String::as_str).collect();
            let output = area.invoke(&area.root, &args_ref);
            assert!(
                output.status.success(),
                "Skill 範例無法執行：{line}；{output:?}"
            );
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            match args[0].as_str() {
                "ensure" => {
                    assert_eq!(value["scope_id"], "scope-fixture");
                    assert_eq!(value["actual_port"], 5173);
                    assert_eq!(value["started_new_process"], false);
                    assert!(
                        value.get("scope").is_none(),
                        "Skill 必須遵循 flattened ensure schema"
                    );
                }
                "list" => assert!(value["scopes"].is_array()),
                "inspect" => {
                    assert_eq!(value["scope_id"], "scope-fixture");
                    assert!(value["members"].is_array());
                }
                "logs" => assert!(value["text"].is_string()),
                "stop" => {
                    assert_eq!(value["scope_id"], "scope-fixture");
                    assert!(value["cleanup"].is_object());
                    assert!(value["error"].is_null());
                }
                _ => panic!("範例需要增加合約驗證：{line}"),
            }
            count += 1;
        }
    }
    assert_eq!(count, 6);
    assert!(template.contains("沒有額外的 scope 包裝層"));
}

#[test]
fn stop_forwards_exact_target_preview_and_returns_failure_exit_code() {
    let area = Area::new();
    let output = area.invoke(
        &area.root,
        &["stop", "scope-fixture", "--dry-run", "--json"],
    );
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["dry_run"], true);
    assert_eq!(value["cleanup"]["attempts"], 0);
    let Request::Stop(request) = area.last() else {
        panic!("預期 stop");
    };
    assert!(matches!(request.target, ScopeTarget::Id { .. }));
    assert_eq!(request.source, CallerSource::Cli);
    let output = area.invoke(&area.root, &["stop", "網站", "--json"]);
    assert!(output.status.success());
    let Request::Stop(request) = area.last() else {
        panic!("預期 stop");
    };
    assert!(matches!(request.target, ScopeTarget::Name { .. }));
    assert!(!request.dry_run);
    let output = area.invoke(&area.root, &["stop", "scope-denied", "--json"]);
    assert!(!output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["error"]["code"], "POLICY_DENIED");
    assert_eq!(value["root_pid"], 123);
    let count = area.requests.lock().unwrap().len();
    for args in [
        vec!["stop", "a", "b", "--json"],
        vec!["stop", "scope-fixture", "--all", "--json"],
        vec!["list", "--dry-run", "--json"],
        vec!["stop", "--json"],
    ] {
        assert!(!area.invoke(&area.root, &args).status.success());
    }
    assert_eq!(area.requests.lock().unwrap().len(), count);
}

#[test]
fn herdr_stop_preview_preserves_stoppable_through_ipc_and_cli_json() {
    let area = Area::new();
    let output = area.invoke(&area.root, &["stop", "scope-herdr", "--dry-run", "--json"]);
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["stoppable"], true);
    assert_eq!(value["cleanup"]["attempts"], 0);
    assert_eq!(value["pane_candidate"], "fixture-pane");
}

#[test]
fn pending_resolve_forwards_acknowledged_id_and_rejects_names_before_ipc() {
    let area = Area::new();
    let count = area.requests.lock().unwrap().len();
    let invalid = area.invoke(
        &area.root,
        &[
            "pending",
            "resolve",
            "web",
            "--acknowledge-duplicate-risk",
            "--json",
        ],
    );
    assert!(!invalid.status.success());
    assert_eq!(area.requests.lock().unwrap().len(), count);
    let output = area.invoke(
        &area.root,
        &[
            "pending",
            "resolve",
            "scope-fixture",
            "--acknowledge-duplicate-risk",
            "--json",
        ],
    );
    assert!(output.status.success());
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["process_status"], "RELEASED_UNVERIFIED");
    assert_eq!(document["risk"], "may_duplicate_launch");
    let Request::ResolvePending(request) = area.last() else {
        panic!("預期 resolve_pending");
    };
    assert_eq!(request.scope_id.0, "scope-fixture");
    assert!(request.acknowledge_duplicate_risk);
}

#[test]
fn daemon_status_reports_effective_reconcile_interval() {
    let area = Area::new();
    let output = area.invoke(&area.root, &["daemon", "status", "--json"]);
    assert!(output.status.success());
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["herdr_reconcile_interval_seconds"], 0);
}

#[test]
fn protocol_mismatch_rejects_all_requests_without_downgrade() {
    let area = Area::with_protocol(3);
    for args in [
        vec!["daemon", "status", "--json"],
        vec!["list", "--json"],
        vec!["discover", "--project", ".", "--json"],
        vec!["surfaces", "--json"],
        vec!["daemon", "stop", "--json"],
    ] {
        let output = area.invoke(&area.root, &args);
        assert!(!output.status.success());
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"]["code"], "PROTOCOL_VERSION_MISMATCH");
    }
    assert!(area.requests.lock().unwrap().is_empty());
}
