use std::collections::HashMap;
use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_proc_core::discovery::{
    CandidateEnumerator, CandidateSource, ProcessCandidate, ProjectPaths,
};
use agent_proc_core::error::{CoreError, ErrorCode};
use agent_proc_core::evidence::{Evidence, MissingReason, ProcessEvidence};
use agent_proc_core::protocol::{
    EnsureRequest, InspectRequest, LaunchMode, ListRequest, LogsRequest, Request, RequestHandler,
    Response, ScopeTarget, SurfacePreference,
};
use agent_proc_core::readiness::{ReadinessBasis, ReadinessResult};
use agent_proc_core::traits::{
    ProcessBackend, ProcessObserver, Registry, SpawnRequest, SpawnedProcess,
};
use agent_proc_core::types::{
    BoundaryQuality, BoundaryReference, EnsureResult, ExecutionDomain, ProcessIdentity,
    ProcessStatus, ProjectId, Readiness, ScopeEvent, ScopeId, ScopeLaunch, ScopeRecord,
    ScopeSummary, ServiceKey,
};
use agent_proc_daemon::coordinator::{
    Clock, Coordinator, HealthProbe, PortProbe, ScopeIdGenerator,
};
use agent_proc_daemon::stub_backend::StubBackend;

#[derive(Default)]
struct MemoryRegistry {
    records: Mutex<HashMap<ScopeId, ScopeRecord>>,
    launches: Mutex<HashMap<ScopeId, ScopeLaunch>>,
    events: Mutex<Vec<ScopeEvent>>,
    fail_launch: AtomicBool,
}

impl Registry for MemoryRegistry {
    fn get(&self, key: &ServiceKey) -> Result<Option<ScopeSummary>, CoreError> {
        Ok(self.get_record(key)?.map(|record| record.summary))
    }

    fn save(&self, summary: &ScopeSummary) -> Result<(), CoreError> {
        self.records
            .lock()
            .unwrap()
            .get_mut(&summary.scope_id)
            .unwrap()
            .summary = summary.clone();
        Ok(())
    }

    fn create(&self, record: &ScopeRecord) -> Result<(), CoreError> {
        self.records
            .lock()
            .unwrap()
            .insert(record.summary.scope_id.clone(), record.clone());
        Ok(())
    }

    fn get_record(&self, key: &ServiceKey) -> Result<Option<ScopeRecord>, CoreError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .values()
            .filter(|record| {
                record.summary.service_key == *key
                    && matches!(
                        record.summary.process_status,
                        ProcessStatus::Running | ProcessStatus::Starting
                    )
            })
            .max_by(|left, right| left.summary.scope_id.0.cmp(&right.summary.scope_id.0))
            .cloned())
    }

    fn find(&self, id: &ScopeId) -> Result<Option<ScopeRecord>, CoreError> {
        Ok(self.records.lock().unwrap().get(id).cloned())
    }

    fn list(&self, project: Option<&ProjectId>) -> Result<Vec<ScopeSummary>, CoreError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .values()
            .filter(|record| {
                project.is_none_or(|project| &record.summary.service_key.project == project)
            })
            .map(|record| record.summary.clone())
            .collect())
    }

    fn save_launch(&self, launch: &ScopeLaunch) -> Result<(), CoreError> {
        if self.fail_launch.swap(false, Ordering::SeqCst) {
            return Err(CoreError {
                code: ErrorCode::StartFailed,
                message: "寫入啟動資料失敗".into(),
            });
        }
        self.launches
            .lock()
            .unwrap()
            .insert(launch.scope_id.clone(), launch.clone());
        Ok(())
    }

    fn get_launch(&self, id: &ScopeId) -> Result<Option<ScopeLaunch>, CoreError> {
        Ok(self.launches.lock().unwrap().get(id).cloned())
    }

    fn append_event(&self, event: &ScopeEvent) -> Result<(), CoreError> {
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
}

#[derive(Default)]
struct FakeBackend {
    processes: Mutex<HashMap<u32, ProcessIdentity>>,
    descendants: Mutex<HashMap<u32, Vec<ProcessIdentity>>>,
    next_pid: AtomicU32,
    spawns: AtomicUsize,
    fail: AtomicBool,
    slow: AtomicBool,
    entered: AtomicBool,
    verified: AtomicBool,
}

impl ProcessBackend for FakeBackend {
    fn members(
        &self,
        _: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<Vec<ProcessIdentity>, CoreError> {
        let mut result = vec![identity.clone()];
        result.extend(
            self.descendants
                .lock()
                .unwrap()
                .get(&identity.pid)
                .cloned()
                .unwrap_or_default(),
        );
        Ok(result)
    }

    fn spawn(&self, request: &SpawnRequest) -> Result<SpawnedProcess, CoreError> {
        if self.slow.load(Ordering::SeqCst) && request.service_key.service_name == "slow" {
            self.entered.store(true, Ordering::SeqCst);
            let started = Instant::now();
            while self.slow.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(2) {
                thread::sleep(Duration::from_millis(5));
            }
        }
        if self.fail.swap(false, Ordering::SeqCst) {
            return Err(CoreError {
                code: ErrorCode::StartFailed,
                message: "失敗 token=secret".into(),
            });
        }
        self.spawns.fetch_add(1, Ordering::SeqCst);
        let pid = self.next_pid.fetch_add(1, Ordering::SeqCst) + 1000;
        let identity = ProcessIdentity {
            domain: request.service_key.domain.clone(),
            pid,
            start_time: u64::from(pid),
        };
        self.processes.lock().unwrap().insert(pid, identity.clone());
        let verified = self.verified.load(Ordering::SeqCst);
        Ok(SpawnedProcess {
            identity,
            boundary: if verified {
                BoundaryReference::WindowsJob {
                    name: format!("test-{pid}"),
                }
            } else {
                BoundaryReference::Stub {
                    root_start_time: u64::from(pid),
                }
            },
            boundary_quality: if verified {
                BoundaryQuality::Verified
            } else {
                BoundaryQuality::Unverified
            },
        })
    }

    fn inspect(
        &self,
        _: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        Ok(
            if self.processes.lock().unwrap().get(&identity.pid) == Some(identity) {
                ProcessStatus::Running
            } else {
                ProcessStatus::Stopped
            },
        )
    }

    fn terminate(
        &self,
        _: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        self.processes.lock().unwrap().remove(&identity.pid);
        Ok(())
    }
}

struct Observer(Arc<FakeBackend>);

impl ProcessObserver for Observer {
    fn inspect(&self, _: &ExecutionDomain, pid: u32) -> Result<Option<ProcessIdentity>, CoreError> {
        Ok(self.0.processes.lock().unwrap().get(&pid).cloned())
    }

    fn observe(&self, domain: &ExecutionDomain, pid: u32) -> ProcessEvidence {
        let identity = self.inspect(domain, pid).unwrap();
        ProcessEvidence {
            pid: Evidence::Present(pid),
            start_time: identity.map_or(
                Evidence::Missing(MissingReason::ProcessExited),
                |identity| Evidence::Present(identity.start_time),
            ),
            argv: Evidence::Present(vec!["vite".into(), "--token=private".into()]),
            cwd: Evidence::Present("/project".into()),
            listeners: Evidence::Present(Vec::new()),
        }
    }
}

#[derive(Default)]
struct Enumerator(Mutex<Vec<ProcessCandidate>>);
impl CandidateEnumerator for Enumerator {
    fn enumerate(&self, _: &ServiceKey) -> Result<Vec<ProcessCandidate>, CoreError> {
        Ok(self.0.lock().unwrap().clone())
    }
}

struct Paths;
impl ProjectPaths for Paths {
    fn canonicalize(&self, path: &Path) -> Result<PathBuf, MissingReason> {
        Ok(path.to_path_buf())
    }
    fn project_marker(&self, _: &Path) -> Evidence<bool> {
        Evidence::Present(false)
    }
}

#[derive(Default)]
struct Ports(Mutex<HashMap<u16, u32>>, AtomicBool);
impl PortProbe for Ports {
    fn owner(&self, _: &ExecutionDomain, port: u16) -> Result<Evidence<Option<u32>>, CoreError> {
        if self.1.load(Ordering::SeqCst) {
            return Ok(Evidence::Missing(MissingReason::Unsupported));
        }
        Ok(Evidence::Present(
            self.0.lock().unwrap().get(&port).copied(),
        ))
    }
}

struct Health(AtomicBool);
impl HealthProbe for Health {
    fn probe(&self, _: SocketAddr, _: Duration) -> ReadinessResult {
        if self.0.load(Ordering::SeqCst) {
            ReadinessResult {
                readiness: Readiness::Unhealthy,
                basis: ReadinessBasis::Http,
                http_status: Some(503),
            }
        } else {
            ReadinessResult {
                readiness: Readiness::Ready,
                basis: ReadinessBasis::Http,
                http_status: Some(200),
            }
        }
    }
}

struct TestClock;
impl Clock for TestClock {
    fn now(&self) -> String {
        "2026-11-13T00:00:00Z".into()
    }
}
struct Ids(AtomicUsize);
impl ScopeIdGenerator for Ids {
    fn next(&self) -> ScopeId {
        ScopeId(format!(
            "scope-{:06}",
            self.0.fetch_add(1, Ordering::SeqCst)
        ))
    }
}

static TEST_SEQUENCE: AtomicUsize = AtomicUsize::new(0);
struct Fixture {
    coordinator: Arc<Coordinator>,
    registry: Arc<MemoryRegistry>,
    backend: Arc<FakeBackend>,
    enumerator: Arc<Enumerator>,
    ports: Arc<Ports>,
    health: Arc<Health>,
    directory: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_lock_wait(Duration::from_secs(2))
    }

    fn with_lock_wait(wait: Duration) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "coordinator-{}-{}",
            std::process::id(),
            TEST_SEQUENCE.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&directory).unwrap();
        let registry = Arc::new(MemoryRegistry::default());
        let backend = Arc::new(FakeBackend::default());
        let enumerator = Arc::new(Enumerator::default());
        let ports = Arc::new(Ports::default());
        let health = Arc::new(Health(AtomicBool::new(false)));
        let coordinator = Arc::new(
            Coordinator::new(
                registry.clone(),
                backend.clone(),
                Arc::new(Observer(backend.clone())),
                enumerator.clone(),
                Arc::new(Paths),
                health.clone(),
                ports.clone(),
                directory.clone(),
                Arc::new(TestClock),
                Arc::new(Ids(AtomicUsize::new(0))),
            )
            .with_lock_wait(wait),
        );
        Self {
            coordinator,
            registry,
            backend,
            enumerator,
            ports,
            health,
            directory,
        }
    }

    fn request(&self, name: &str) -> EnsureRequest {
        EnsureRequest {
            project: ProjectId("/project".into()),
            project_root: "/project".into(),
            domain: ExecutionDomain("local".into()),
            service_name: name.into(),
            argv: vec!["vite".into(), "--token=private".into()],
            cwd: self.directory.to_string_lossy().into_owned(),
            declared_port: None,
            surface: SurfacePreference::Managed,
            create_workspace: false,
            session_id: Some("first".into()),
            mode: LaunchMode::Ensure,
            readiness_timeout_ms: 70,
        }
    }

    fn ensure(&self, request: EnsureRequest) -> Response {
        self.coordinator.handle(Request::Ensure(Box::new(request)))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.directory).unwrap();
    }
}

fn result(response: Response) -> agent_proc_core::types::EnsureResponse {
    match response {
        Response::Ensure(result) => *result,
        other => panic!("非預期回應：{other:?}"),
    }
}

fn error_code(response: Response) -> ErrorCode {
    match response {
        Response::Error { code, .. } => code,
        other => panic!("非預期回應：{other:?}"),
    }
}

#[test]
fn three_ensures_preserve_scope_and_session() {
    let fixture = Fixture::new();
    let request = fixture.request("web");
    let first = result(fixture.ensure(request.clone()));
    assert_eq!(first.result, EnsureResult::Started);
    assert!(!first.scope.stoppable());
    for _ in 0..2 {
        let mut next = request.clone();
        next.session_id = Some("other".into());
        let reused = result(fixture.ensure(next));
        assert_eq!(reused.result, EnsureResult::ReusedExisting);
        assert_eq!(reused.scope.scope_id, first.scope.scope_id);
        assert_eq!(reused.scope.started_by_session_id.as_deref(), Some("first"));
    }
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);
    let launch = fixture
        .registry
        .get_launch(&first.scope.scope_id)
        .unwrap()
        .unwrap();
    assert_eq!(launch.argv_redacted[1], "--token=***");
}

#[test]
fn ten_concurrent_ensures_and_distinct_keys() {
    let fixture = Fixture::new();
    let mut workers = Vec::new();
    for _ in 0..10 {
        let coordinator = fixture.coordinator.clone();
        let request = fixture.request("web");
        workers.push(thread::spawn(move || {
            result(coordinator.handle(Request::Ensure(Box::new(request)))).result
        }));
    }
    let results: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(
        results
            .iter()
            .filter(|result| **result == EnsureResult::Started)
            .count(),
        1
    );
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);

    fixture.backend.slow.store(true, Ordering::SeqCst);
    let coordinator = fixture.coordinator.clone();
    let slow = fixture.request("slow");
    let worker = thread::spawn(move || coordinator.handle(Request::Ensure(Box::new(slow))));
    while !fixture.backend.entered.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(1));
    }
    let start = Instant::now();
    assert_eq!(
        result(fixture.ensure(fixture.request("other"))).result,
        EnsureResult::Started
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    fixture.backend.slow.store(false, Ordering::SeqCst);
    assert_eq!(result(worker.join().unwrap()).result, EnsureResult::Started);
}

#[test]
fn same_key_wait_is_bounded_and_lock_releases() {
    let fixture = Fixture::with_lock_wait(Duration::from_millis(50));
    fixture.backend.slow.store(true, Ordering::SeqCst);
    let coordinator = fixture.coordinator.clone();
    let request = fixture.request("slow");
    let worker = thread::spawn(move || coordinator.handle(Request::Ensure(Box::new(request))));
    while !fixture.backend.entered.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        error_code(fixture.ensure(fixture.request("slow"))),
        ErrorCode::StartFailed
    );
    fixture.backend.slow.store(false, Ordering::SeqCst);
    assert_eq!(result(worker.join().unwrap()).result, EnsureResult::Started);
    assert_eq!(
        result(fixture.ensure(fixture.request("slow"))).result,
        EnsureResult::ReusedExisting
    );
}

#[test]
fn conflicts_start_and_failed_retry() {
    let fixture = Fixture::new();
    fixture.backend.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        error_code(fixture.ensure(fixture.request("web"))),
        ErrorCode::StartFailed
    );
    assert_eq!(
        result(fixture.ensure(fixture.request("web"))).result,
        EnsureResult::Started
    );
    let mut different = fixture.request("web");
    different.argv = vec!["npm".into(), "run".into(), "preview".into()];
    assert_eq!(
        error_code(fixture.ensure(different)),
        ErrorCode::ServiceConflict
    );
    let mut start = fixture.request("web");
    start.mode = LaunchMode::Start;
    assert_eq!(
        error_code(fixture.ensure(start)),
        ErrorCode::ServiceConflict
    );
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);
}

#[test]
fn failed_registration_reclaims_only_new_verified_process() {
    let fixture = Fixture::new();
    fixture.backend.verified.store(true, Ordering::SeqCst);
    let existing = result(fixture.ensure(fixture.request("existing")));
    let existing_pid = fixture
        .registry
        .get_launch(&existing.scope.scope_id)
        .unwrap()
        .unwrap()
        .root_pid
        .unwrap();
    fixture.registry.fail_launch.store(true, Ordering::SeqCst);
    assert_eq!(
        error_code(fixture.ensure(fixture.request("web"))),
        ErrorCode::StartFailed
    );
    assert_eq!(fixture.backend.processes.lock().unwrap().len(), 1);
    assert!(
        fixture
            .backend
            .processes
            .lock()
            .unwrap()
            .contains_key(&existing_pid)
    );
    let failed = fixture
        .registry
        .list(None)
        .unwrap()
        .into_iter()
        .find(|scope| scope.service_key.service_name == "web")
        .unwrap();
    assert_eq!(failed.process_status, ProcessStatus::Failed);
    assert_eq!(
        result(fixture.ensure(fixture.request("web"))).result,
        EnsureResult::Started
    );
}

#[test]
fn exited_or_reused_pid_is_not_reused() {
    let fixture = Fixture::new();
    let first = result(fixture.ensure(fixture.request("web")));
    let pid = fixture
        .registry
        .get_launch(&first.scope.scope_id)
        .unwrap()
        .unwrap()
        .root_pid
        .unwrap();
    fixture.backend.processes.lock().unwrap().remove(&pid);
    let second = result(fixture.ensure(fixture.request("web")));
    assert_eq!(second.result, EnsureResult::Started);
    assert_ne!(first.scope.scope_id, second.scope.scope_id);
    let second_pid = fixture
        .registry
        .get_launch(&second.scope.scope_id)
        .unwrap()
        .unwrap()
        .root_pid
        .unwrap();
    fixture.backend.processes.lock().unwrap().insert(
        second_pid,
        ProcessIdentity {
            domain: ExecutionDomain("local".into()),
            pid: second_pid,
            start_time: 1,
        },
    );
    assert_eq!(
        result(fixture.ensure(fixture.request("web"))).result,
        EnsureResult::Started
    );
}

#[test]
fn port_conflict_unhealthy_pending_and_identity_priority() {
    let fixture = Fixture::new();
    let mut request = fixture.request("web");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    request.declared_port = Some(port);
    fixture.ports.0.lock().unwrap().insert(port, 99);
    assert_eq!(
        result(fixture.ensure(request.clone())).result,
        EnsureResult::PortConflict
    );
    fixture.ports.0.lock().unwrap().remove(&port);
    std::mem::drop(listener);
    let first = result(fixture.ensure(request.clone()));
    assert!(first.readiness_pending);
    let pid = fixture
        .registry
        .get_launch(&first.scope.scope_id)
        .unwrap()
        .unwrap()
        .root_pid
        .unwrap();
    fixture.ports.0.lock().unwrap().insert(port, pid);
    fixture.health.0.store(true, Ordering::SeqCst);
    let reused = result(fixture.ensure(request.clone()));
    assert_eq!(reused.result, EnsureResult::ReusedUnhealthy);
    assert_eq!(reused.scope.readiness, Readiness::Unhealthy);
    fixture.ports.0.lock().unwrap().insert(port, 99);
    assert_eq!(
        result(fixture.ensure(request)).result,
        EnsureResult::PortConflict
    );
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);
}

#[test]
fn descendant_listener_is_reused_and_foreign_listener_conflicts() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut request = fixture.request("web");
    request.declared_port = Some(port);
    let first = result(fixture.ensure(request.clone()));
    let root = fixture
        .registry
        .get_launch(&first.scope.scope_id)
        .unwrap()
        .unwrap()
        .root_pid
        .unwrap();
    let descendant = root + 100;
    fixture.backend.descendants.lock().unwrap().insert(
        root,
        vec![ProcessIdentity {
            domain: request.domain.clone(),
            pid: descendant,
            start_time: u64::from(descendant),
        }],
    );
    fixture.ports.0.lock().unwrap().insert(port, descendant);
    let second = result(fixture.ensure(request.clone()));
    assert_eq!(second.result, EnsureResult::ReusedExisting);
    assert_eq!(second.scope.actual_port, Some(port));
    fixture.ports.0.lock().unwrap().insert(port, 99);
    assert_eq!(
        result(fixture.ensure(request)).result,
        EnsureResult::PortConflict
    );
}

#[test]
fn unknown_owner_uses_readiness_without_port_conflict() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut request = fixture.request("web");
    request.declared_port = Some(port);
    fixture.ports.1.store(true, Ordering::SeqCst);
    let first = result(fixture.ensure(request.clone()));
    assert_eq!(first.result, EnsureResult::Started);
    let second = result(fixture.ensure(request.clone()));
    assert_eq!(second.result, EnsureResult::ReusedExisting);
    assert_eq!(second.scope.actual_port, Some(port));
    fixture.health.0.store(true, Ordering::SeqCst);
    let unhealthy = result(fixture.ensure(request));
    assert_eq!(unhealthy.result, EnsureResult::ReusedUnhealthy);
    assert!(
        fixture
            .registry
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.kind == "port_ownership_unverified")
    );
}

#[test]
fn observed_and_suspected_are_distinct() {
    let fixture = Fixture::new();
    let identity = ProcessIdentity {
        domain: ExecutionDomain("local".into()),
        pid: 1234,
        start_time: 1234,
    };
    fixture
        .backend
        .processes
        .lock()
        .unwrap()
        .insert(1234, identity);
    fixture.enumerator.0.lock().unwrap().push(ProcessCandidate {
        domain: ExecutionDomain("local".into()),
        pid: 1234,
        source: CandidateSource::Process,
        name: Some("web".into()),
        port: None,
    });
    let observed = result(fixture.ensure(fixture.request("web")));
    assert_eq!(observed.result, EnsureResult::ReusedExisting);
    assert!(!observed.scope.stoppable());
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 0);
    let inspect = fixture.coordinator.handle(Request::Inspect(InspectRequest {
        target: ScopeTarget::Id {
            scope_id: observed.scope.scope_id,
        },
        refresh: true,
    }));
    match inspect {
        Response::Inspect(detail) => {
            assert_eq!(
                detail.members[0].command.as_deref(),
                Some("vite --token=***")
            );
            assert!(detail.unstoppable_reason.is_some());
            assert!(detail.matched_by.len() >= 3);
        }
        other => panic!("{other:?}"),
    }

    fixture.enumerator.0.lock().unwrap().clear();
    fixture.enumerator.0.lock().unwrap().push(ProcessCandidate {
        domain: ExecutionDomain("local".into()),
        pid: 9999,
        source: CandidateSource::Process,
        name: Some("suspect".into()),
        port: None,
    });
    assert_eq!(
        error_code(fixture.ensure(fixture.request("suspect"))),
        ErrorCode::IdentityUnverified
    );
}

#[test]
fn list_scope_logs_limits_and_name_ambiguity() {
    let fixture = Fixture::new();
    let first = result(fixture.ensure(fixture.request("web")));
    let mut another = fixture.request("web");
    another.project = ProjectId("/other".into());
    another.project_root = "/other".into();
    result(fixture.ensure(another));
    let listed = fixture.coordinator.handle(Request::List(ListRequest {
        project: Some(ProjectId("/project".into())),
        refresh: true,
    }));
    match listed {
        Response::List { scopes } => {
            assert_eq!(scopes.len(), 1);
            assert!(scopes[0].last_verified.is_some());
        }
        other => panic!("{other:?}"),
    }
    let launch = fixture
        .registry
        .get_launch(&first.scope.scope_id)
        .unwrap()
        .unwrap();
    fs::write(
        launch.log_path.unwrap(),
        "old\ntoken=private\npassword=private\n",
    )
    .unwrap();
    let logs = fixture.coordinator.handle(Request::Logs(LogsRequest {
        target: ScopeTarget::Id {
            scope_id: first.scope.scope_id.clone(),
        },
        max_lines: 2,
        max_bytes: 100,
    }));
    match logs {
        Response::Logs { text, truncated } => {
            assert_eq!(text, "token=***\npassword=***\n");
            assert!(truncated);
        }
        other => panic!("{other:?}"),
    }
    let launch = fixture
        .registry
        .get_launch(&first.scope.scope_id)
        .unwrap()
        .unwrap();
    fs::write(launch.log_path.unwrap(), "token=hidden-value\npublic\n").unwrap();
    let partial = fixture.coordinator.handle(Request::Logs(LogsRequest {
        target: ScopeTarget::Id {
            scope_id: first.scope.scope_id.clone(),
        },
        max_lines: 10,
        max_bytes: 15,
    }));
    match partial {
        Response::Logs { text, truncated } => {
            assert_eq!(text, "public\n");
            assert!(truncated);
        }
        other => panic!("{other:?}"),
    }
    let duplicate = fixture
        .registry
        .find(&first.scope.scope_id)
        .unwrap()
        .unwrap();
    let mut duplicate = duplicate;
    duplicate.summary.scope_id = ScopeId("duplicate".into());
    fixture.registry.create(&duplicate).unwrap();
    assert_eq!(
        error_code(fixture.coordinator.handle(Request::Inspect(InspectRequest {
            target: ScopeTarget::Name {
                project: ProjectId("/project".into()),
                domain: ExecutionDomain("local".into()),
                service_name: "web".into()
            },
            refresh: false,
        }))),
        ErrorCode::InvalidRequest
    );
}

#[test]
fn stub_backend_process_is_unverified_and_cleaned_up() {
    let fixture = Fixture::new();
    let backend = StubBackend::new();
    let log_path = fixture.directory.join("stub.log");
    let request = SpawnRequest {
        service_key: ServiceKey {
            project: ProjectId("/project".into()),
            domain: ExecutionDomain("local".into()),
            service_name: "stub".into(),
        },
        argv: vec![
            fixture_binary().to_string_lossy().into_owned(),
            "--exit-after-secs".into(),
            "10".into(),
        ],
        cwd: fixture.directory.to_string_lossy().into_owned(),
        log_path: log_path.to_string_lossy().into_owned(),
    };
    let spawned = backend.spawn(&request).unwrap();
    struct Cleanup<'a> {
        backend: &'a StubBackend,
        process: SpawnedProcess,
    }
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            self.backend
                .terminate(&self.process.boundary, &self.process.identity)
                .unwrap();
        }
    }
    let guard = Cleanup {
        backend: &backend,
        process: spawned,
    };
    assert_eq!(guard.process.boundary_quality, BoundaryQuality::Unverified);
    assert!(matches!(
        guard.process.boundary,
        BoundaryReference::Stub { .. }
    ));
    assert_eq!(
        backend
            .inspect(&guard.process.boundary, &guard.process.identity)
            .unwrap(),
        ProcessStatus::Running
    );
}

fn fixture_binary() -> PathBuf {
    let path = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(format!(
            "agent-proc-fixture{}",
            std::env::consts::EXE_SUFFIX
        ));
    if !path.exists() {
        assert!(
            Command::new("cargo")
                .args(["build", "-p", "agent-proc-fixture"])
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .status()
                .unwrap()
                .success()
        );
    }
    path
}
