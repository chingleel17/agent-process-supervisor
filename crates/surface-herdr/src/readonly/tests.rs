use super::*;
use crate::AdapterReadiness;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize};

struct TestClock {
    start: Instant,
    elapsed: AtomicU64,
}
impl TestClock {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            elapsed: AtomicU64::new(0),
        }
    }
    fn advance(&self, millis: u64) {
        self.elapsed.fetch_add(millis, Ordering::SeqCst);
    }
}
impl Clock for TestClock {
    fn now(&self) -> Instant {
        self.start + Duration::from_millis(self.elapsed.load(Ordering::SeqCst))
    }
    fn wait(&self, duration: Duration) {
        self.advance(duration.as_millis() as u64);
    }
}

struct TestResolver {
    clock: Arc<TestClock>,
    delay: u64,
    calls: AtomicUsize,
    default_endpoint: Mutex<String>,
}
impl EndpointResolver for TestResolver {
    fn resolve(
        &self,
        target: &HerdrTarget,
        _: Instant,
        _: &dyn Clock,
    ) -> Result<String, ProbeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.clock.advance(self.delay);
        match target {
            HerdrTarget::Endpoint(value) if value == "isolated-endpoint" => Ok(value.clone()),
            HerdrTarget::Session(name) if name == "selected" => Ok("isolated-endpoint".into()),
            HerdrTarget::Default => Ok(self.default_endpoint.lock().unwrap().clone()),
            _ => Err(ProbeError::NotFound),
        }
    }
}

struct TestPaths;
impl CwdResolver for TestPaths {
    fn canonicalize(&self, path: &str) -> Option<String> {
        Some(path.into())
    }
}

type Reply = dyn Fn(usize, &Value) -> Result<Vec<u8>, ProbeError> + Send + Sync;
struct TestTransport {
    requests: Mutex<Vec<Value>>,
    endpoints: Mutex<Vec<String>>,
    clock: Arc<TestClock>,
    delay: u64,
    reply: Box<Reply>,
}
impl TestTransport {
    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
    fn methods(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|row| row["method"].as_str().unwrap().to_owned())
            .collect()
    }
    fn endpoints(&self) -> Vec<String> {
        self.endpoints.lock().unwrap().clone()
    }
}
impl Transport for TestTransport {
    fn exchange(
        &self,
        endpoint: &str,
        request: &[u8],
        _: Instant,
        _: &dyn Clock,
    ) -> Result<Vec<u8>, ProbeError> {
        assert!(matches!(endpoint, "isolated-endpoint" | "other-server"));
        let request: Value = serde_json::from_slice(request).unwrap();
        assert!(matches!(
            request["method"].as_str(),
            Some("pane.get" | "pane.read" | "pane.process_info" | "session.snapshot")
                | Some("pane.send_keys" | "pane.close")
        ));
        let mut calls = self.requests.lock().unwrap();
        let call = calls.len();
        calls.push(request.clone());
        drop(calls);
        self.endpoints.lock().unwrap().push(endpoint.into());
        self.clock.advance(self.delay);
        (self.reply)(call, &request)
    }
}

struct NotReady;
impl AdapterReadiness for NotReady {
    fn ready(&self) -> bool {
        false
    }
}

struct Harness {
    probe: HerdrProbe,
    transport: Arc<TestTransport>,
    resolver: Arc<TestResolver>,
}
fn harness(
    resolver_delay: u64,
    transport_delay: u64,
    reply: impl Fn(usize, &Value) -> Result<Vec<u8>, ProbeError> + Send + Sync + 'static,
) -> Harness {
    let clock = Arc::new(TestClock::new());
    let resolver = Arc::new(TestResolver {
        clock: clock.clone(),
        delay: resolver_delay,
        calls: AtomicUsize::new(0),
        default_endpoint: Mutex::new("isolated-endpoint".into()),
    });
    let transport = Arc::new(TestTransport {
        requests: Mutex::new(Vec::new()),
        endpoints: Mutex::new(Vec::new()),
        clock: clock.clone(),
        delay: transport_delay,
        reply: Box::new(reply),
    });
    let probe = HerdrProbe::new(
        resolver.clone(),
        transport.clone(),
        clock,
        Arc::new(NotReady),
    )
    .with_cwd_resolver(Arc::new(TestPaths));
    Harness {
        probe,
        transport,
        resolver,
    }
}

fn location() -> LaunchLocation {
    LaunchLocation {
        workspace_id: "w".into(),
        tab_id: "w:t".into(),
        pane_id: "w:p".into(),
        terminal_id: "term-w".into(),
        created_workspace: false,
        created_pane: true,
    }
}
fn read_request() -> PaneReadRequest {
    PaneReadRequest {
        target: HerdrTarget::Endpoint("isolated-endpoint".into()),
        location: location(),
        max_lines: u32::MAX,
    }
}
fn discovery_request() -> DiscoveryRequest {
    DiscoveryRequest {
        target: HerdrTarget::Endpoint("isolated-endpoint".into()),
        project_id: "c:/project".into(),
        cwd: "c:/project".into(),
        windows: true,
    }
}
fn pane(id: &str, workspace: &str, terminal: &str, cwd: &str) -> Value {
    json!({"pane_id":id,"workspace_id":workspace,"tab_id":format!("{workspace}:t"),"terminal_id":terminal,"cwd":cwd,"focused":false,"agent_status":"unknown","revision":1})
}
fn result(request: &Value, body: Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&json!({"id":request["id"],"result":body})).unwrap();
    bytes.push(b'\n');
    bytes
}
fn standard(call: usize, request: &Value) -> Vec<u8> {
    match request["method"].as_str().unwrap() {
        "pane.get" => result(
            request,
            json!({"type":"pane_info","pane":pane("w:p","w","term-w","c:/project")}),
        ),
        "pane.read" => result(
            request,
            json!({"type":"pane_read","read":{"pane_id":"w:p","workspace_id":"w","tab_id":"w:t","source":"recent_unwrapped","format":"text","text":"hello\n","truncated":false,"revision":7}}),
        ),
        "session.snapshot" => result(
            request,
            json!({"type":"session_snapshot","snapshot":{"version":"test","protocol":22,"workspaces":[{"workspace_id":"w","label":workspace_label("c:/project")},{"workspace_id":"other","label":"other"}],"panes":[pane("w:p","w","term-w","c:/project"),pane("other:p","other","term-other","c:/elsewhere")],"tabs":[],"layouts":[],"agents":[]}}),
        ),
        "pane.process_info" => result(
            request,
            json!({"type":"pane_process_info","process_info":{"pane_id":request["params"]["pane_id"],"shell_pid":10,"foreground_processes":[{"pid":10,"name":"pwsh.exe"},{"pid":20,"name":"node","argv":["node","app.js"],"cwd":"c:/project"}]}}),
        ),
        _ => panic!("不允許方法：{}（第 {call} 次）", request["method"]),
    }
}

fn reconnect_input() -> crate::ReconcileRequest {
    crate::ReconcileRequest {
        target: HerdrTarget::Endpoint("isolated-endpoint".into()),
        project_id: "c:/project".into(),
        cwd: "c:/project".into(),
        windows: true,
        surface: agent_proc_core::surface::SurfaceReference {
            kind: agent_proc_core::surface::SurfaceKind::Herdr,
            boundary_quality: agent_proc_core::types::BoundaryQuality::Degraded,
            workspace_id: Some("w".into()),
            tab_id: Some("w:t".into()),
            pane_id: Some("w:p".into()),
            terminal_id: Some("term-w".into()),
            herdr_target: Some(HerdrTarget::Endpoint("isolated-endpoint".into())),
            created_pane: true,
            ..Default::default()
        },
    }
}

fn reconnect_snapshot(panes: Vec<Value>, workspaces: Vec<Value>) -> Value {
    let tabs: Vec<_> = workspaces
        .iter()
        .map(|row| {
            let id = row["workspace_id"].as_str().unwrap();
            json!({"tab_id":format!("{id}:t"),"workspace_id":id})
        })
        .collect();
    json!({"type":"session_snapshot","snapshot":{"version":"fixture","protocol":22,
        "workspaces":workspaces,"tabs":tabs,"panes":panes,"layouts":[],"agents":[]}})
}

#[test]
fn reconnect_snapshot_proves_membership_and_never_writes() {
    let scene = reconnect_snapshot(
        vec![pane("w:p", "w", "term-w", "c:/project")],
        vec![json!({"workspace_id":"w","label":workspace_label("c:/project")})],
    );
    let fixture = harness(0, 0, move |_, request| {
        Ok(if request["method"] == "session.snapshot" {
            result(request, scene.clone())
        } else {
            standard(0, request)
        })
    });
    let outcome = fixture.probe.reconcile(reconnect_input());
    assert!(
        matches!(outcome, crate::ReconcileOutcome::Matched { location, foreground }
        if location.pane_id == "w:p" && foreground.len() == 1 && foreground[0].pid == 20)
    );
    assert_eq!(
        fixture.transport.methods(),
        ["session.snapshot", "pane.get", "pane.process_info"]
    );
}

#[test]
fn protocol_22_acceptance_snapshot_and_followup_validation_are_distinct() {
    // 6.7 第二輪 G-snapshot-raw.json；僅遮罩路徑／標題，後續回應依回報結構合成。
    let capture: Value =
        serde_json::from_str(include_str!("fixtures/protocol-22-restarted-snapshot.json")).unwrap();
    let snapshot = &capture["result"];
    for fault in [
        None,
        Some("session.snapshot"),
        Some("pane.get"),
        Some("pane.process_info"),
    ] {
        let scene = snapshot.clone();
        let transport = harness(0, 0, move |_, request| {
            let method = request["method"].as_str().unwrap();
            let mut reply = match method {
                "session.snapshot" => scene.clone(),
                "pane.get" => json!({"type":"pane_info","pane":scene["snapshot"]["panes"][1]}),
                "pane.process_info" => json!({"type":"pane_process_info","process_info":{
                    "pane_id":"w2:p1","shell_pid":10,"foreground_process_group_id":null,
                    "foreground_processes":[{"pid":10,"name":"pwsh.exe","argv":["pwsh.exe"],"argv0":"pwsh.exe","cmdline":"pwsh.exe","cwd":"D:/fixture/project"}]
                }}),
                _ => panic!("未預期的方法：{method}"),
            };
            if fault == Some(method) {
                match method {
                    "session.snapshot" => {
                        reply["snapshot"]["tabs"][1]["workspace_id"] = json!("w1")
                    }
                    "pane.get" => reply["pane"]["tab_id"] = json!("w1:t1"),
                    _ => reply["process_info"]["pane_id"] = json!("w1:p1"),
                }
            }
            Ok(result(request, reply))
        });
        let mut input = reconnect_input();
        input.surface.workspace_id = Some("w2".into());
        input.surface.tab_id = Some("w2:t1".into());
        input.surface.pane_id = Some("w2:p1".into());
        input.surface.terminal_id = Some("term_6609e9f0072812".into());
        let outcome = transport.probe.reconcile(input);
        let expected = match fault {
            None => {
                assert!(
                    matches!(outcome, crate::ReconcileOutcome::Matched { location, .. } if location.pane_id == "w2:p1")
                );
                continue;
            }
            Some("session.snapshot") => ReadonlyError::Incompatible,
            Some("pane.get") => ReadonlyError::InvalidReconcilePane,
            _ => ReadonlyError::InvalidReconcileProcessInfo,
        };
        assert_eq!(outcome, crate::ReconcileOutcome::Unreachable(expected));
    }
}

#[test]
fn shell_only_snapshot_uses_direct_children_for_reconcile_discovery_and_stop() {
    struct Children(AtomicUsize);
    impl crate::ShellChildSource for Children {
        fn direct_children(&self, shell: u32) -> Result<Vec<crate::ForegroundProcess>, ProbeError> {
            assert_eq!(shell, 10);
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(vec![crate::ForegroundProcess {
                pid: 20,
                name: "node.exe".into(),
                argv: Some(vec!["node".into(), "app.js".into()]),
                argv0: None,
                cmdline: None,
                cwd: Some("c:/project".into()),
            }])
        }
    }
    let fixture = harness(0, 0, |_, request| {
        if request["method"] == "session.snapshot" {
            return Ok(result(
                request,
                reconnect_snapshot(
                    vec![pane("w:p", "w", "term-w", "c:/project")],
                    vec![json!({"workspace_id":"w","label":workspace_label("c:/project")})],
                ),
            ));
        }
        if request["method"] == "pane.process_info" {
            return Ok(result(
                request,
                json!({"type":"pane_process_info","process_info":{"pane_id":request["params"]["pane_id"],
                "shell_pid":10,"foreground_processes":[{"pid":10,"name":"pwsh.exe"}]}}),
            ));
        }
        Ok(stop_reply(request))
    });
    let stop_request = stop_request(&fixture);
    let transport = fixture.transport.clone();
    let children = Arc::new(Children(AtomicUsize::new(0)));
    let probe = fixture.probe.with_shell_children(children.clone());
    assert!(
        matches!(probe.reconcile(reconnect_input()), crate::ReconcileOutcome::Matched { foreground, .. }
        if foreground.len() == 1 && foreground[0].pid == 20)
    );
    assert_eq!(probe.discover_panes(discovery_request()).unwrap().len(), 1);
    let callback: Arc<crate::StopObserver> = Arc::new(|check, foreground| {
        if check == crate::StopCheck::AfterInterrupt {
            crate::StopLiveness::Exited
        } else if foreground.len() == 1 && foreground[0].pid == 20 {
            crate::StopLiveness::Alive
        } else {
            crate::StopLiveness::Unknown
        }
    });
    let result = probe.stop_service(stop_request, callback);
    assert_eq!(result.attempts, 1);
    assert_eq!(result.fault, None);
    assert!(children.0.load(Ordering::SeqCst) >= 3);
    assert!(
        !transport
            .methods()
            .iter()
            .any(|method| method == "pane.close")
    );
}

#[test]
fn reconnect_distinguishes_gone_replacement_ambiguous_and_invalid_snapshot() {
    let workspace = vec![json!({"workspace_id":"w","label":workspace_label("c:/project")})];
    for (scene, expected) in [
        (reconnect_snapshot(vec![], workspace.clone()), "gone"),
        (
            reconnect_snapshot(
                vec![pane("w:p", "w", "new-term", "c:/project")],
                workspace.clone(),
            ),
            "changed",
        ),
        (
            reconnect_snapshot(
                vec![pane("other:p", "w", "term-w", "c:/project")],
                workspace.clone(),
            ),
            "matched",
        ),
        (
            reconnect_snapshot(
                vec![pane("other:p", "w", "term-w", "c:/project")],
                vec![json!({"workspace_id":"w","label":"not-labeled"})],
            ),
            "matched",
        ),
        (
            reconnect_snapshot(
                vec![
                    pane("other:p", "w", "term-w", "c:/project"),
                    pane("w2:p", "w2", "term-else", "c:/project"),
                ],
                vec![
                    json!({"workspace_id":"w","label":"one"}),
                    json!({"workspace_id":"w2","label":"two"}),
                ],
            ),
            "ambiguous",
        ),
        (
            reconnect_snapshot(
                vec![
                    pane("other:p", "w", "term-w", "c:/project"),
                    pane("w2:p", "w2", "term-else", "c:/else"),
                ],
                vec![
                    workspace[0].clone(),
                    json!({"workspace_id":"w2","label":workspace_label("c:/project")}),
                ],
            ),
            "ambiguous",
        ),
        (
            reconnect_snapshot(
                vec![pane("w:p", "w", "term-w", "c:/project")],
                vec![
                    workspace[0].clone(),
                    json!({"workspace_id":"w","label":"duplicate"}),
                ],
            ),
            "unreachable",
        ),
        (
            reconnect_snapshot(
                vec![
                    pane("a:p", "w", "term-w", "c:/project"),
                    pane("b:p", "w", "term-w", "c:/project"),
                ],
                workspace.clone(),
            ),
            "ambiguous",
        ),
    ] {
        let fixture = harness(0, 0, move |_, request| {
            Ok(if request["method"] == "session.snapshot" {
                result(request, scene.clone())
            } else if request["method"] == "pane.get" {
                let id = request["params"]["pane_id"].as_str().unwrap();
                result(
                    request,
                    json!({"type":"pane_info","pane":pane(id,"w","term-w","c:/project")}),
                )
            } else if request["method"] == "pane.process_info" {
                result(
                    request,
                    json!({"type":"pane_process_info","process_info":{"pane_id":request["params"]["pane_id"],"shell_pid":10,
                    "foreground_processes":[{"pid":10,"name":"pwsh.exe"},{"pid":20,"name":"node","argv":["node","app.js"],"cwd":"c:/project"}]}}),
                )
            } else {
                standard(0, request)
            })
        });
        let actual = fixture.probe.reconcile(reconnect_input());
        assert_eq!(
            match actual {
                crate::ReconcileOutcome::Gone => "gone",
                crate::ReconcileOutcome::TerminalChanged => "changed",
                crate::ReconcileOutcome::Ambiguous => "ambiguous",
                crate::ReconcileOutcome::Matched { .. } => "matched",
                crate::ReconcileOutcome::Unreachable(_) => "unreachable",
            },
            expected
        );
    }
}

#[test]
fn reconnect_existing_pane_without_saved_terminal_is_unverified_not_gone() {
    let scene = reconnect_snapshot(
        vec![pane("w:p", "w", "term-w", "c:/project")],
        vec![json!({"workspace_id":"w","label":workspace_label("c:/project")})],
    );
    let fixture = harness(0, 0, move |_, request| {
        Ok(if request["method"] == "session.snapshot" {
            result(request, scene.clone())
        } else {
            standard(0, request)
        })
    });
    let mut request = reconnect_input();
    request.surface.terminal_id = None;
    assert_eq!(
        fixture.probe.reconcile(request),
        crate::ReconcileOutcome::Ambiguous
    );
    assert_eq!(fixture.transport.methods(), ["session.snapshot"]);
}

#[test]
fn reconnect_accepts_protocol_23_when_snapshot_envelope_is_compatible() {
    let mut scene = reconnect_snapshot(
        vec![pane("w:p", "w", "term-w", "c:/project")],
        vec![json!({"workspace_id":"w","label":workspace_label("c:/project")})],
    );
    scene["snapshot"]["protocol"] = json!(23);
    let fixture = harness(0, 0, move |_, request| {
        Ok(if request["method"] == "session.snapshot" {
            result(request, scene.clone())
        } else {
            standard(0, request)
        })
    });
    assert!(matches!(fixture.probe.reconcile(reconnect_input()),
        crate::ReconcileOutcome::Matched { location, .. } if location.pane_id == "w:p"));
    assert_eq!(
        fixture.transport.methods(),
        ["session.snapshot", "pane.get", "pane.process_info"]
    );
}

#[test]
fn reconnect_errors_and_cumulative_deadline_do_not_claim_pane() {
    for failure in [
        "socket",
        "permission",
        "wrong_id",
        "incomplete",
        "pane_not_found",
    ] {
        let fixture = harness(0, 0, move |_, request| {
            if failure == "socket" {
                return Err(ProbeError::Io);
            }
            if failure == "permission" {
                return Err(ProbeError::PermissionDenied);
            }
            let snapshot = reconnect_snapshot(
                vec![pane("w:p", "w", "term-w", "c:/project")],
                vec![json!({"workspace_id":"w","label":workspace_label("c:/project")})],
            );
            let mut value = if request["method"] == "session.snapshot" {
                snapshot
            } else {
                let bytes = standard(0, request);
                return if failure == "pane_not_found" && request["method"] == "pane.get" {
                    Ok({
                        let mut bytes = serde_json::to_vec(&json!({"id":request["id"],"error":{"code":"pane_not_found","message":"gone"}})).unwrap();
                        bytes.push(b'\n');
                        bytes
                    })
                } else {
                    Ok(bytes)
                };
            };
            if failure == "incomplete" {
                value["snapshot"].as_object_mut().unwrap().remove("tabs");
            }
            let mut bytes = result(request, value.clone());
            if failure == "wrong_id" {
                bytes = serde_json::to_vec(&json!({"id":"wrong","result":value})).unwrap();
                bytes.push(b'\n');
            }
            Ok(bytes)
        });
        let outcome = fixture.probe.reconcile(reconnect_input());
        match failure {
            "pane_not_found" => assert_eq!(outcome, crate::ReconcileOutcome::Gone),
            "permission" => assert_eq!(
                outcome,
                crate::ReconcileOutcome::Unreachable(ReadonlyError::PermissionDenied)
            ),
            "socket" => assert_eq!(
                outcome,
                crate::ReconcileOutcome::Unreachable(ReadonlyError::Transport(ProbeError::Io))
            ),
            _ => assert_eq!(
                outcome,
                crate::ReconcileOutcome::Unreachable(ReadonlyError::Incompatible)
            ),
        }
    }
    let fixture = harness(300, 400, |_, request| Ok(stop_reply(request)));
    assert!(matches!(
        fixture.probe.reconcile(reconnect_input()),
        crate::ReconcileOutcome::Unreachable(ReadonlyError::Timeout)
    ));
    assert_eq!(fixture.transport.methods().len(), 3);

    let fixture = harness(250, 400, |_, request| Ok(stop_reply(request)));
    assert!(matches!(
        fixture.probe.reconcile(reconnect_input()),
        crate::ReconcileOutcome::Matched { .. }
    ));
}

fn stop_request(fixture: &Harness) -> crate::StopSurfaceRequest {
    crate::StopSurfaceRequest {
        target: HerdrTarget::Endpoint("isolated-endpoint".into()),
        surface: reconnect_input().surface,
        deadline: fixture.transport.clock.now() + crate::HERDR_STOP_TIMEOUT,
    }
}

fn stop_reply(request: &Value) -> Vec<u8> {
    match request["method"].as_str().unwrap() {
        "session.snapshot" => result(
            request,
            reconnect_snapshot(
                vec![pane("w:p", "w", "term-w", "c:/project")],
                vec![json!({"workspace_id":"w","label":workspace_label("c:/project")})],
            ),
        ),
        "pane.send_keys" | "pane.close" => result(request, json!({"type":"ok"})),
        _ => standard(0, request),
    }
}

#[test]
fn stop_preview_and_graceful_exit_only_use_explicit_readonly_and_one_interrupt() {
    let fixture = harness(600, 400, |_, request| Ok(stop_reply(request)));
    let observer: Arc<crate::StopObserver> = Arc::new(|check, foreground| {
        if check == crate::StopCheck::AfterInterrupt {
            crate::StopLiveness::Exited
        } else if foreground.len() == 1 && foreground[0].pid == 20 {
            crate::StopLiveness::Alive
        } else {
            crate::StopLiveness::Unknown
        }
    });
    let preview = fixture
        .probe
        .preview_stop(stop_request(&fixture), observer.clone());
    assert_eq!(preview.attempts, 0);
    assert_eq!(preview.fault, None);
    assert_eq!(
        fixture.transport.methods(),
        ["session.snapshot", "pane.get", "pane.process_info"]
    );
    let result = fixture.probe.stop_service(stop_request(&fixture), observer);
    assert_eq!(result.attempts, 1);
    assert_eq!(result.fault, None);
    assert_eq!(
        fixture
            .transport
            .methods()
            .iter()
            .filter(|method| method.as_str() == "pane.send_keys")
            .count(),
        1
    );
    assert!(
        !fixture
            .transport
            .methods()
            .iter()
            .any(|method| method == "pane.close")
    );
    let sent = fixture
        .transport
        .requests()
        .into_iter()
        .find(|request| request["method"] == "pane.send_keys")
        .unwrap();
    assert_eq!(
        sent["params"],
        json!({"pane_id":"w:p","keys":[crate::HERDR_INTERRUPT_KEY]})
    );
}

#[test]
fn stop_closes_only_after_grace_and_second_pane_verification() {
    let fixture = harness(0, 0, |_, request| Ok(stop_reply(request)));
    let observer: Arc<crate::StopObserver> = Arc::new(|_, foreground| {
        if foreground.is_empty() || foreground[0].pid == 20 {
            crate::StopLiveness::Alive
        } else {
            crate::StopLiveness::Unknown
        }
    });
    let result = fixture.probe.stop_service(stop_request(&fixture), observer);
    assert_eq!(result.attempts, 2);
    assert_eq!(result.fault, None);
    assert_eq!(
        fixture.transport.methods(),
        [
            "session.snapshot",
            "pane.get",
            "pane.process_info",
            "pane.send_keys",
            "session.snapshot",
            "pane.get",
            "pane.process_info",
            "pane.close"
        ]
    );
    assert!(fixture.transport.clock.elapsed.load(Ordering::SeqCst) >= 5000);
}

#[test]
fn stop_lost_write_response_never_retries_or_closes_changed_pane() {
    for lost in ["pane.send_keys", "pane.close"] {
        let fixture = harness(0, 0, move |_, request| {
            if request["method"] == lost {
                return Err(ProbeError::Io);
            }
            Ok(stop_reply(request))
        });
        let observer: Arc<crate::StopObserver> = Arc::new(|_, _| crate::StopLiveness::Alive);
        let result = fixture.probe.stop_service(stop_request(&fixture), observer);
        assert_eq!(result.attempts, 2);
        assert!(result.transport_uncertain);
        assert_eq!(
            fixture
                .transport
                .methods()
                .iter()
                .filter(|method| method.as_str() == lost)
                .count(),
            1
        );
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let changes = Arc::clone(&calls);
    let fixture = harness(0, 0, move |_, request| {
        if request["method"] == "session.snapshot" && changes.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(result(
                request,
                reconnect_snapshot(
                    vec![pane("w:p", "w", "other-terminal", "c:/project")],
                    vec![json!({"workspace_id":"w","label":workspace_label("c:/project")})],
                ),
            ));
        }
        Ok(stop_reply(request))
    });
    let result = fixture.probe.stop_service(
        stop_request(&fixture),
        Arc::new(|_, _| crate::StopLiveness::Alive),
    );
    assert_eq!(result.attempts, 1);
    assert_eq!(result.fault, Some(crate::StopFault::IdentityUnverified));
    assert!(
        !fixture
            .transport
            .methods()
            .iter()
            .any(|method| method == "pane.close")
    );
}

#[test]
fn stop_foreign_process_after_interrupt_never_closes_pane() {
    let process_reads = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&process_reads);
    let fixture = harness(0, 0, move |_, request| {
        if request["method"] == "pane.process_info" && observed.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(result(
                request,
                json!({"type":"pane_process_info","process_info":{
                "pane_id":"w:p","shell_pid":10,"foreground_processes":[
                    {"pid":10,"name":"pwsh.exe"},{"pid":99,"name":"foreign"}]}}),
            ));
        }
        Ok(stop_reply(request))
    });
    let observer: Arc<crate::StopObserver> = Arc::new(|check, foreground| {
        if check == crate::StopCheck::AfterInterrupt
            || foreground.len() == 1 && foreground[0].pid == 20
        {
            crate::StopLiveness::Alive
        } else {
            crate::StopLiveness::Mismatch
        }
    });
    let report = fixture.probe.stop_service(stop_request(&fixture), observer);
    assert_eq!(report.attempts, 1);
    assert_eq!(report.fault, Some(crate::StopFault::IdentityUnverified));
    assert!(
        !fixture
            .transport
            .methods()
            .iter()
            .any(|method| method == "pane.close")
    );
}

#[test]
fn stop_pane_disappearing_after_interrupt_does_not_prove_process_exit() {
    let snapshots = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&snapshots);
    let fixture = harness(0, 0, move |_, request| {
        if request["method"] == "session.snapshot" && seen.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(result(
                request,
                reconnect_snapshot(
                    vec![],
                    vec![json!({"workspace_id":"w","label":workspace_label("c:/project")})],
                ),
            ));
        }
        Ok(stop_reply(request))
    });
    let report = fixture.probe.stop_service(
        stop_request(&fixture),
        Arc::new(|_, _| crate::StopLiveness::Alive),
    );
    assert_eq!(report.attempts, 1);
    assert_eq!(report.fault, Some(crate::StopFault::IdentityUnverified));
    assert!(
        !fixture
            .transport
            .methods()
            .iter()
            .any(|method| method == "pane.close")
    );
}

#[test]
fn stop_shared_deadline_and_no_shell_only_authority() {
    let fixture = harness(0, 0, |_, request| {
        if request["method"] == "pane.process_info" {
            return Ok(result(
                request,
                json!({"type":"pane_process_info","process_info":{
                "pane_id":"w:p","shell_pid":10,"foreground_processes":[{"pid":10,"name":"pwsh.exe"}]}}),
            ));
        }
        Ok(stop_reply(request))
    });
    let observer: Arc<crate::StopObserver> = Arc::new(|_, foreground| {
        if foreground.is_empty() {
            crate::StopLiveness::Unknown
        } else {
            crate::StopLiveness::Alive
        }
    });
    let denied = fixture.probe.stop_service(stop_request(&fixture), observer);
    assert_eq!(denied.attempts, 0);
    assert_eq!(denied.fault, Some(crate::StopFault::IdentityUnverified));
    let fixture = harness(0, 2000, |_, request| Ok(stop_reply(request)));
    let timed = fixture.probe.stop_service(
        stop_request(&fixture),
        Arc::new(|_, _| crate::StopLiveness::Alive),
    );
    assert!(matches!(
        timed.fault,
        Some(crate::StopFault::Timeout | crate::StopFault::SurfaceUnreachable)
    ));
    assert!(timed.attempts <= 1);
    assert!(
        !fixture
            .transport
            .methods()
            .iter()
            .any(|method| method == "pane.close")
    );
}

#[test]
fn stop_timeout_keeps_shared_operation_slot_until_worker_finishes() {
    let released = Arc::new(AtomicBool::new(false));
    let worker_released = Arc::clone(&released);
    let fixture = harness(0, 0, move |_, request| {
        if request["method"] == "pane.get" && !worker_released.load(Ordering::Acquire) {
            while !worker_released.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(stop_reply(request))
    });
    let observer: Arc<crate::StopObserver> = Arc::new(|_, _| crate::StopLiveness::Alive);
    let mut request = stop_request(&fixture);
    request.deadline = fixture.transport.clock.now() + Duration::from_millis(30);
    let timed = fixture.probe.stop_service(request, observer.clone());
    assert_eq!(timed.attempts, 0);
    assert_eq!(timed.fault, Some(crate::StopFault::Timeout));
    let busy = fixture
        .probe
        .preview_stop(stop_request(&fixture), observer.clone());
    assert_eq!(busy.fault, Some(crate::StopFault::SurfaceUnreachable));
    released.store(true, Ordering::Release);
    let start = Instant::now();
    loop {
        let preview = fixture
            .probe
            .preview_stop(stop_request(&fixture), observer.clone());
        if preview.fault.is_none() {
            assert_eq!(preview.attempts, 0);
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !fixture
            .transport
            .methods()
            .iter()
            .any(|method| method == "pane.send_keys")
    );
}

#[test]
fn pane_read_uses_only_explicit_target_and_readonly_methods() {
    let fixture = harness(0, 0, |call, request| Ok(standard(call, request)));
    assert!(!fixture.probe.readiness.ready());
    assert_eq!(
        fixture.probe.read_pane(read_request()).unwrap(),
        PaneReadSnapshot {
            text: "hello\n".into(),
            truncated: false,
            revision: 7
        }
    );
    assert_eq!(
        fixture.transport.methods(),
        ["pane.get", "pane.read", "pane.get"]
    );
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 1);
    let requests = fixture.transport.requests();
    assert_eq!(requests[0]["params"], json!({"pane_id":"w:p"}));
    assert_eq!(
        requests[1]["params"],
        json!({"pane_id":"w:p","source":"recent_unwrapped","format":"text","strip_ansi":true,"lines":256})
    );
    assert_eq!(requests[2]["params"], json!({"pane_id":"w:p"}));
    let fixture = harness(0, 0, |call, request| {
        let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
        if call == 1 {
            body["result"]["read"]["text"] = json!("");
            body["result"]["read"]["truncated"] = json!(true);
        }
        Ok(serde_json::to_vec(&body)
            .unwrap()
            .into_iter()
            .chain(Some(b'\n'))
            .collect())
    });
    assert_eq!(
        fixture.probe.read_pane(read_request()).unwrap(),
        PaneReadSnapshot {
            text: String::new(),
            truncated: true,
            revision: 7,
        }
    );
    let fixture = harness(0, 0, |call, request| Ok(standard(call, request)));
    let mut request = read_request();
    request.max_lines = 0;
    fixture.probe.read_pane(request).unwrap();
    assert_eq!(fixture.transport.requests()[1]["params"]["lines"], 1);
}

#[test]
fn pane_not_found_permission_denied_and_transport_errors_are_distinct() {
    for (code, expected) in [
        ("pane_not_found", ReadonlyError::PaneNotFound),
        ("permission_denied", ReadonlyError::PermissionDenied),
        ("unauthorized", ReadonlyError::PermissionDenied),
        ("unsupported_method", ReadonlyError::Incompatible),
    ] {
        let fixture = harness(0, 0, move |_, request| {
            Ok(format!(
                "{{\"id\":\"{}\",\"error\":{{\"code\":\"{code}\",\"message\":\"hidden\"}}}}\n",
                request["id"].as_str().unwrap()
            )
            .into_bytes())
        });
        assert_eq!(fixture.probe.read_pane(read_request()), Err(expected));
        assert_eq!(fixture.transport.methods(), ["pane.get"]);
    }
    let fixture = harness(0, 0, |_, _| Err(ProbeError::PermissionDenied));
    assert_eq!(
        fixture.probe.read_pane(read_request()),
        Err(ReadonlyError::PermissionDenied)
    );
    let fixture = harness(0, 0, |_, _| Err(ProbeError::NotFound));
    assert_eq!(
        fixture.probe.read_pane(read_request()),
        Err(ReadonlyError::Transport(ProbeError::NotFound))
    );
}

#[test]
fn wrong_id_envelope_and_required_fields_never_return_pane_text() {
    let fixture = harness(0, 0, |call, request| {
        if call == 1 {
            return Ok(b"{\"id\":\"other\",\"result\":{\"type\":\"pane_read\"}}\n".to_vec());
        }
        Ok(standard(call, request))
    });
    assert_eq!(
        fixture.probe.read_pane(read_request()),
        Err(ReadonlyError::Incompatible)
    );
    assert_eq!(fixture.transport.methods(), ["pane.get", "pane.read"]);
    for changed_at in [0, 1, 2] {
        let fixture = harness(0, 0, move |call, request| {
            let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
            if call == changed_at {
                body["result"]["type"] = json!("unexpected");
            }
            Ok(serde_json::to_vec(&body)
                .unwrap()
                .into_iter()
                .chain(Some(b'\n'))
                .collect())
        });
        assert_eq!(
            fixture.probe.read_pane(read_request()),
            Err(ReadonlyError::Incompatible)
        );
    }
    for key in [
        "pane_id",
        "workspace_id",
        "tab_id",
        "source",
        "format",
        "text",
        "truncated",
        "revision",
    ] {
        let fixture = harness(0, 0, move |call, request| {
            if call != 1 {
                return Ok(standard(call, request));
            }
            let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
            body["result"]["read"].as_object_mut().unwrap().remove(key);
            Ok(serde_json::to_vec(&body)
                .unwrap()
                .into_iter()
                .chain(Some(b'\n'))
                .collect())
        });
        assert_eq!(
            fixture.probe.read_pane(read_request()),
            Err(ReadonlyError::Incompatible),
            "缺少 {key}"
        );
    }
    for key in [
        "pane_id",
        "workspace_id",
        "tab_id",
        "terminal_id",
        "focused",
        "agent_status",
        "revision",
    ] {
        let fixture = harness(0, 0, move |call, request| {
            if call != 0 {
                return Ok(standard(call, request));
            }
            let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
            body["result"]["pane"].as_object_mut().unwrap().remove(key);
            Ok(serde_json::to_vec(&body)
                .unwrap()
                .into_iter()
                .chain(Some(b'\n'))
                .collect())
        });
        assert_eq!(
            fixture.probe.read_pane(read_request()),
            Err(ReadonlyError::Incompatible),
            "缺少 {key}"
        );
    }
}

#[test]
fn mismatched_read_fields_and_terminal_replacement_are_rejected() {
    for (key, value) in [
        ("pane_id", "other:p"),
        ("workspace_id", "other"),
        ("tab_id", "other:t"),
        ("source", "visible"),
        ("format", "ansi"),
    ] {
        let fixture = harness(0, 0, move |call, request| {
            if call != 1 {
                return Ok(standard(call, request));
            }
            let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
            body["result"]["read"][key] = json!(value);
            Ok(serde_json::to_vec(&body)
                .unwrap()
                .into_iter()
                .chain(Some(b'\n'))
                .collect())
        });
        assert_eq!(
            fixture.probe.read_pane(read_request()),
            Err(ReadonlyError::Incompatible)
        );
    }
    for replaced_at in [0, 2] {
        let fixture = harness(0, 0, move |call, request| {
            let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
            if call == replaced_at {
                body["result"]["pane"]["terminal_id"] = json!("term-other");
            }
            Ok(serde_json::to_vec(&body)
                .unwrap()
                .into_iter()
                .chain(Some(b'\n'))
                .collect())
        });
        assert_eq!(
            fixture.probe.read_pane(read_request()),
            Err(ReadonlyError::TerminalMismatch)
        );
        assert_eq!(
            fixture.transport.methods().len(),
            if replaced_at == 0 { 1 } else { 3 }
        );
    }
    let fixture = harness(0, 0, |call, request| {
        let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
        if call == 2 {
            body["result"]["pane"]["workspace_id"] = json!("other");
        }
        Ok(serde_json::to_vec(&body)
            .unwrap()
            .into_iter()
            .chain(Some(b'\n'))
            .collect())
    });
    assert_eq!(
        fixture.probe.read_pane(read_request()),
        Err(ReadonlyError::Incompatible)
    );
}

#[test]
fn invalid_utf8_oversized_envelope_and_output_are_rejected() {
    let fixture = harness(0, 0, |call, request| {
        if call == 1 {
            Ok(vec![0xff, b'\n'])
        } else {
            Ok(standard(call, request))
        }
    });
    assert_eq!(
        fixture.probe.read_pane(read_request()),
        Err(ReadonlyError::Incompatible)
    );
    let fixture = harness(0, 0, |call, request| {
        if call == 1 {
            Ok(vec![b'x'; crate::MAX_HERDR_LINE_BYTES + 1])
        } else {
            Ok(standard(call, request))
        }
    });
    assert_eq!(
        fixture.probe.read_pane(read_request()),
        Err(ReadonlyError::ResponseTooLarge)
    );
    let fixture = harness(0, 0, |call, request| {
        if call != 1 {
            return Ok(standard(call, request));
        }
        Ok(result(
            request,
            json!({"type":"pane_read","read":{"pane_id":"w:p","workspace_id":"w","tab_id":"w:t","source":"recent_unwrapped","format":"text","text":"x".repeat(MAX_PANE_OUTPUT_BYTES+1),"truncated":false,"revision":1}}),
        ))
    });
    assert_eq!(
        fixture.probe.read_pane(read_request()),
        Err(ReadonlyError::ResponseTooLarge)
    );
}

#[test]
fn read_deadline_includes_resolver_and_all_three_requests() {
    let fixture = harness(250, 400, |call, request| Ok(standard(call, request)));
    assert!(fixture.probe.read_pane(read_request()).is_ok());
    let fixture = harness(301, 400, |call, request| Ok(standard(call, request)));
    assert_eq!(
        fixture.probe.read_pane(read_request()),
        Err(ReadonlyError::Timeout)
    );
    assert_eq!(
        fixture.transport.methods(),
        ["pane.get", "pane.read", "pane.get"]
    );
    let fixture = harness(1501, 0, |call, request| Ok(standard(call, request)));
    assert_eq!(
        fixture.probe.read_pane(read_request()),
        Err(ReadonlyError::Timeout)
    );
    assert!(fixture.transport.methods().is_empty());
}

#[test]
fn cached_targets_are_independent_and_re_resolved_after_connection_failure() {
    let fixture = harness(0, 0, |call, request| {
        if call == 6 {
            Err(ProbeError::NotFound)
        } else {
            Ok(standard(call, request))
        }
    });
    let cache = Arc::new(crate::EndpointCache::default());
    let resolver = Arc::new(crate::endpoint_cache::CachingResolver {
        cache: Arc::clone(&cache),
        inner: fixture.resolver.clone(),
    });
    let probe = fixture.probe.with_cached_endpoint_resolver(resolver, cache);
    let mut default = read_request();
    default.target = HerdrTarget::Default;
    let mut session = read_request();
    session.target = HerdrTarget::Session("selected".into());
    *fixture.resolver.default_endpoint.lock().unwrap() = "other-server".into();
    assert!(probe.read_pane(default.clone()).is_ok());
    assert!(probe.read_pane(session.clone()).is_ok());
    *fixture.resolver.default_endpoint.lock().unwrap() = "isolated-endpoint".into();
    assert_eq!(
        probe.read_pane(default.clone()),
        Err(ReadonlyError::Transport(ProbeError::NotFound))
    );
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 2);
    assert!(probe.read_pane(session).is_ok());
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 2);
    assert!(probe.read_pane(default).is_ok());
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 3);
    let endpoints = fixture.transport.endpoints();
    assert_eq!(endpoints[6], "other-server");
    assert!(
        endpoints[7..]
            .iter()
            .all(|endpoint| endpoint == "isolated-endpoint")
    );
}

#[test]
fn only_dedicated_panes_are_read_and_default_target_is_resolved() {
    let fixture = harness(0, 0, |call, request| Ok(standard(call, request)));
    let mut request = read_request();
    request.location.created_pane = false;
    assert_eq!(
        fixture.probe.read_pane(request),
        Err(ReadonlyError::NotDedicatedPane)
    );
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 0);
    let mut request = read_request();
    request.target = HerdrTarget::Default;
    assert_eq!(fixture.probe.read_pane(request).unwrap().text, "hello\n");
    let mut request = discovery_request();
    request.target = HerdrTarget::Default;
    assert_eq!(fixture.probe.discover_panes(request).unwrap().len(), 1);
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        fixture.transport.methods(),
        [
            "pane.get",
            "pane.read",
            "pane.get",
            "session.snapshot",
            "pane.process_info"
        ]
    );
}

#[test]
fn default_target_moved_to_another_server_rejects_same_pane_id_before_read() {
    let fixture = harness(0, 0, |call, request| {
        let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
        body["result"]["pane"]["terminal_id"] = json!("term-from-other-server");
        Ok(serde_json::to_vec(&body)
            .unwrap()
            .into_iter()
            .chain(Some(b'\n'))
            .collect())
    });
    *fixture.resolver.default_endpoint.lock().unwrap() = "other-server".into();
    let mut request = read_request();
    request.target = HerdrTarget::Default;
    assert_eq!(
        fixture.probe.read_pane(request),
        Err(ReadonlyError::TerminalMismatch)
    );
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.transport.endpoints(), ["other-server"]);
    assert_eq!(fixture.transport.methods(), ["pane.get"]);
}

#[test]
fn discovery_uses_selected_workspace_only_and_excludes_shell() {
    let fixture = harness(0, 0, |call, request| Ok(standard(call, request)));
    let candidates = fixture.probe.discover_panes(discovery_request()).unwrap();
    assert_eq!(
        candidates,
        vec![DiscoveryCandidate {
            pane_id: "w:p".into(),
            pid: 20,
            name: "node".into(),
            argv: Some(vec!["node".into(), "app.js".into()]),
            cwd: Some("c:/project".into())
        }]
    );
    assert_eq!(
        fixture.transport.methods(),
        ["session.snapshot", "pane.process_info"]
    );
    assert_eq!(
        fixture.transport.requests()[1]["params"],
        json!({"pane_id":"w:p"})
    );
    let fixture = harness(0, 0, |call, request| {
        let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
        if call == 1 {
            body["result"]["process_info"]["foreground_processes"]
                .as_array_mut()
                .unwrap()
                .truncate(1);
        }
        Ok(serde_json::to_vec(&body)
            .unwrap()
            .into_iter()
            .chain(Some(b'\n'))
            .collect())
    });
    assert_eq!(
        fixture.probe.discover_panes(discovery_request()),
        Ok(Vec::new())
    );
    let fixture = harness(0, 0, |call, request| {
        let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
        if call == 0 {
            body["result"]["snapshot"]["workspaces"][0]["label"] = json!("other");
        }
        if call == 1 {
            body["result"]["process_info"]["shell_pid"] = Value::Null;
        }
        Ok(serde_json::to_vec(&body)
            .unwrap()
            .into_iter()
            .chain(Some(b'\n'))
            .collect())
    });
    assert_eq!(
        fixture.probe.discover_panes(discovery_request()),
        Ok(Vec::new())
    );
    assert_eq!(
        fixture.transport.methods(),
        ["session.snapshot", "pane.process_info"]
    );
}

#[test]
fn discovery_rejects_ambiguous_workspace_and_invalid_process_info() {
    let fixture = harness(0, 0, |call, request| {
        let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
        if call == 0 {
            body["result"]["snapshot"]["workspaces"][1]["label"] =
                json!(workspace_label("c:/project"));
        }
        Ok(serde_json::to_vec(&body)
            .unwrap()
            .into_iter()
            .chain(Some(b'\n'))
            .collect())
    });
    assert_eq!(
        fixture.probe.discover_panes(discovery_request()),
        Err(ReadonlyError::Workspace(WorkspaceIssue::Ambiguous))
    );
    assert_eq!(fixture.transport.methods(), ["session.snapshot"]);
    for changed in ["pane_id", "foreground_processes"] {
        let fixture = harness(0, 0, move |call, request| {
            let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
            if call == 1 {
                body["result"]["process_info"]
                    .as_object_mut()
                    .unwrap()
                    .remove(changed);
            }
            Ok(serde_json::to_vec(&body)
                .unwrap()
                .into_iter()
                .chain(Some(b'\n'))
                .collect())
        });
        assert_eq!(
            fixture.probe.discover_panes(discovery_request()),
            Err(ReadonlyError::Incompatible)
        );
    }
    let fixture = harness(0, 0, |call, request| {
        let mut body: Value = serde_json::from_slice(&standard(call, request)).unwrap();
        if call == 1 {
            body["id"] = json!("wrong-id");
        }
        Ok(serde_json::to_vec(&body)
            .unwrap()
            .into_iter()
            .chain(Some(b'\n'))
            .collect())
    });
    assert_eq!(
        fixture.probe.discover_panes(discovery_request()),
        Err(ReadonlyError::Incompatible)
    );
}

#[test]
fn discovery_requests_share_one_deadline() {
    let fixture = harness(500, 1000, |call, request| Ok(standard(call, request)));
    assert_eq!(
        fixture.probe.discover_panes(discovery_request()),
        Err(ReadonlyError::Timeout)
    );
    assert_eq!(fixture.transport.methods(), ["session.snapshot"]);
}

#[test]
fn timed_out_reader_owns_shared_slot_until_cleanup() {
    let gate = Arc::new(AtomicBool::new(false));
    let blocking = gate.clone();
    let fixture = harness(0, 0, move |call, request| {
        if call == 0 {
            while !blocking.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(standard(call, request))
    });
    assert_eq!(
        fixture.probe.read_pane(read_request()),
        Err(ReadonlyError::Timeout)
    );
    assert_eq!(
        fixture.probe.discover_panes(discovery_request()),
        Err(ReadonlyError::Busy)
    );
    assert_eq!(fixture.transport.methods(), ["pane.get"]);
    gate.store(true, Ordering::Release);
    let limit = Instant::now() + Duration::from_secs(1);
    while !fixture
        .probe
        .pending
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .load(Ordering::Acquire)
    {
        assert!(Instant::now() < limit, "唯讀 worker 未完成清理");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(fixture.probe.discover_panes(discovery_request()).is_ok());
}
