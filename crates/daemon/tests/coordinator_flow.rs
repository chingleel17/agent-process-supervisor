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
    CallerSource, EnsureRequest, HerdrTarget, InspectRequest, LaunchMode, ListRequest, LogsRequest,
    Request, RequestHandler, ResolvePendingRequest, Response, ScopeTarget, StopRequest,
    StopResponse, SurfacePreference,
};
use agent_proc_core::readiness::{ReadinessBasis, ReadinessResult};
use agent_proc_core::surface::{
    HostSurfaceProvider, OutputLimits, OutputSnapshot, SurfaceAvailability, SurfaceKind,
    SurfaceReference, SurfaceSpawn,
};
use agent_proc_core::traits::{
    ProcessBackend, ProcessObserver, Registry, SpawnRequest, SpawnedProcess,
};
use agent_proc_core::types::{
    BoundaryQuality, BoundaryReference, EnsureResult, ExecutionDomain, HerdrPending,
    HerdrPendingPhase, Ownership, ProcessIdentity, ProcessStatus, ProjectId, Readiness, ScopeEvent,
    ScopeId, ScopeLaunch, ScopeRecord, ScopeSummary, ServiceKey,
};
use agent_proc_daemon::coordinator::{
    Clock, Coordinator, HealthProbe, PortProbe, ScopeIdGenerator,
};
use agent_proc_daemon::placement::{HerdrLaunchContext, HerdrPlacementProvider, PlacementEngine};
use agent_proc_daemon::stub_backend::StubBackend;
use agent_proc_registry_sqlite::SqliteRegistry;
use agent_proc_surface_herdr::{
    ForegroundProcess, LaunchError, LaunchLocation, LaunchOutcome, LaunchProgress, PendingResource,
    ProbeError, ReadonlyError, ReconcileOutcome, ReconcileRequest, StopCheck, StopFault,
    StopLiveness, StopObserver, StopOperation, StopSurfaceRequest, WorkspaceIssue,
};

#[derive(Default)]
struct MemoryRegistry {
    records: Mutex<HashMap<ScopeId, ScopeRecord>>,
    launches: Mutex<HashMap<ScopeId, ScopeLaunch>>,
    events: Mutex<Vec<ScopeEvent>>,
    pending: Mutex<HashMap<ScopeId, HerdrPending>>,
    fail_launch: AtomicBool,
    fail_event: AtomicBool,
    fail_save: AtomicBool,
    fail_create: AtomicBool,
}

impl Registry for MemoryRegistry {
    fn get(&self, key: &ServiceKey) -> Result<Option<ScopeSummary>, CoreError> {
        Ok(self.get_record(key)?.map(|record| record.summary))
    }

    fn save(&self, summary: &ScopeSummary) -> Result<(), CoreError> {
        if self.fail_save.swap(false, Ordering::SeqCst) {
            return Err(CoreError {
                code: ErrorCode::StartFailed,
                message: "狀態寫入失敗".into(),
            });
        }
        self.records
            .lock()
            .unwrap()
            .get_mut(&summary.scope_id)
            .unwrap()
            .summary = summary.clone();
        Ok(())
    }

    fn create(&self, record: &ScopeRecord) -> Result<(), CoreError> {
        if self.fail_create.swap(false, Ordering::SeqCst) {
            return Err(CoreError {
                code: ErrorCode::StartFailed,
                message: "模擬登錄失敗".into(),
            });
        }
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
                        ProcessStatus::Created
                            | ProcessStatus::Running
                            | ProcessStatus::Starting
                            | ProcessStatus::Stopping
                            | ProcessStatus::Unknown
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
        if self.fail_event.swap(false, Ordering::SeqCst) {
            return Err(CoreError {
                code: ErrorCode::StartFailed,
                message: "稽核寫入失敗".into(),
            });
        }
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }

    fn reserve_herdr(
        &self,
        record: &ScopeRecord,
        launch: &ScopeLaunch,
        pending: &HerdrPending,
    ) -> Result<(), CoreError> {
        if self.fail_create.swap(false, Ordering::SeqCst)
            || self.fail_launch.swap(false, Ordering::SeqCst)
        {
            return Err(CoreError {
                code: ErrorCode::StartFailed,
                message: "模擬寫前交易失敗".into(),
            });
        }
        let mut rows = self.pending.lock().unwrap();
        if rows
            .values()
            .any(|row| row.service_key == pending.service_key && row.scope_id != pending.scope_id)
        {
            return Err(CoreError {
                code: ErrorCode::ServiceConflict,
                message: "reservation 衝突".into(),
            });
        }
        rows.insert(pending.scope_id.clone(), pending.clone());
        self.records
            .lock()
            .unwrap()
            .insert(record.summary.scope_id.clone(), record.clone());
        self.launches
            .lock()
            .unwrap()
            .insert(launch.scope_id.clone(), launch.clone());
        Ok(())
    }

    fn pending_for_key(&self, key: &ServiceKey) -> Result<Option<HerdrPending>, CoreError> {
        Ok(self
            .pending
            .lock()
            .unwrap()
            .values()
            .find(|row| row.service_key == *key)
            .cloned())
    }

    fn pending_for_scope(&self, id: &ScopeId) -> Result<Option<HerdrPending>, CoreError> {
        Ok(self.pending.lock().unwrap().get(id).cloned())
    }

    fn complete_herdr(&self, record: &ScopeRecord, launch: &ScopeLaunch) -> Result<(), CoreError> {
        if self.fail_launch.swap(false, Ordering::SeqCst)
            || self.fail_create.swap(false, Ordering::SeqCst)
        {
            return Err(CoreError {
                code: ErrorCode::StartFailed,
                message: "模擬寫入失敗".into(),
            });
        }
        self.pending
            .lock()
            .unwrap()
            .remove(&record.summary.scope_id)
            .ok_or_else(|| CoreError {
                code: ErrorCode::InvalidRequest,
                message: "沒有 reservation".into(),
            })?;
        self.records
            .lock()
            .unwrap()
            .insert(record.summary.scope_id.clone(), record.clone());
        self.launches
            .lock()
            .unwrap()
            .insert(launch.scope_id.clone(), launch.clone());
        Ok(())
    }

    fn resolve_herdr(
        &self,
        id: &ScopeId,
        phase: HerdrPendingPhase,
        status: ProcessStatus,
        event: &ScopeEvent,
    ) -> Result<(), CoreError> {
        if self.fail_event.swap(false, Ordering::SeqCst) {
            return Err(CoreError {
                code: ErrorCode::StartFailed,
                message: "稽核失敗".into(),
            });
        }
        let mut rows = self.pending.lock().unwrap();
        if rows.get(id).is_none_or(|row| row.phase != phase) {
            return Err(CoreError {
                code: ErrorCode::InvalidRequest,
                message: "找不到 pending".into(),
            });
        }
        rows.remove(id);
        self.records
            .lock()
            .unwrap()
            .get_mut(id)
            .unwrap()
            .summary
            .process_status = status;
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
    terminations: AtomicUsize,
    leave_remaining: AtomicBool,
    stop_blocked: AtomicBool,
    stop_entered: AtomicBool,
    change_on_stop: AtomicBool,
    unreadable_after_stop: AtomicBool,
    unreadable_identity: AtomicBool,
    /// 模擬邊界存在性無法確認（例如 Job 名稱消失但沒有結束證明）。
    boundary_unknown: AtomicBool,
    /// 模擬邊界已確認清空（群組無成員或持有程序已證明結束）後 root PID 才被重用。
    emptied_before_reuse: AtomicBool,
    /// 停止後第二次盤點才出現的邊界成員。
    late_member: AtomicBool,
    post_stop_member_calls: AtomicUsize,
    herdr_evidence: Mutex<HashMap<u32, (Vec<String>, String)>>,
    herdr_missing_reads: AtomicUsize,
}

impl ProcessBackend for FakeBackend {
    fn validate_stop(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        if self.boundary_unknown.load(Ordering::SeqCst) {
            return Err(CoreError {
                code: ErrorCode::IdentityUnverified,
                message: "邊界身分無法即時確認".into(),
            });
        }
        self.inspect(boundary, identity)?;
        if self.verified.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(CoreError {
                code: ErrorCode::PolicyDenied,
                message: "已失去停止控制權".into(),
            })
        }
    }

    fn members(
        &self,
        _: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<Vec<ProcessIdentity>, CoreError> {
        let mut result = Vec::new();
        if self.late_member.load(Ordering::SeqCst)
            && self.terminations.load(Ordering::SeqCst) > 0
            && self.post_stop_member_calls.fetch_add(1, Ordering::SeqCst) >= 1
        {
            result.push(ProcessIdentity {
                domain: identity.domain.clone(),
                pid: identity.pid + 20000,
                start_time: u64::from(identity.pid + 20000),
            });
        }
        if self.processes.lock().unwrap().get(&identity.pid) == Some(identity) {
            result.push(identity.clone());
        }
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
            log_file_id: None,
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
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        if self.boundary_unknown.load(Ordering::SeqCst) {
            return Ok(ProcessStatus::Unknown);
        }
        if let BoundaryReference::WindowsJob { name } = boundary {
            if name != &format!("test-{}", identity.pid)
                || identity.start_time != u64::from(identity.pid)
            {
                return Err(CoreError {
                    code: ErrorCode::IdentityUnverified,
                    message: "boundary 身分不符".into(),
                });
            }
            if !self.members(boundary, identity)?.is_empty() {
                return Ok(ProcessStatus::Running);
            }
            if self.emptied_before_reuse.load(Ordering::SeqCst) {
                return Ok(ProcessStatus::Stopped);
            }
            if self.processes.lock().unwrap().contains_key(&identity.pid) {
                return Err(CoreError {
                    code: ErrorCode::IdentityUnverified,
                    message: "PID 已重用".into(),
                });
            }
        }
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
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        self.terminations.fetch_add(1, Ordering::SeqCst);
        self.stop_entered.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.stop_blocked.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if self.change_on_stop.swap(false, Ordering::SeqCst) {
            let mut changed = identity.clone();
            changed.start_time += 1;
            self.processes.lock().unwrap().insert(changed.pid, changed);
            return Err(CoreError {
                code: ErrorCode::IdentityUnverified,
                message: "停止前 PID 已重用 token=secret".into(),
            });
        }
        self.inspect(boundary, identity)?;
        if self.leave_remaining.load(Ordering::SeqCst) {
            return Ok(());
        }
        for member in self.members(boundary, identity)? {
            let mut processes = self.processes.lock().unwrap();
            if processes.get(&member.pid) == Some(&member) {
                processes.remove(&member.pid);
            }
        }
        self.descendants.lock().unwrap().remove(&identity.pid);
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
        let herdr = self.0.herdr_evidence.lock().unwrap().get(&pid).cloned();
        let missing = herdr.is_some()
            && self
                .0
                .herdr_missing_reads
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok();
        ProcessEvidence {
            pid: Evidence::Present(pid),
            start_time: if self.0.unreadable_identity.load(Ordering::SeqCst)
                || self.0.unreadable_after_stop.load(Ordering::SeqCst)
                    && self.0.terminations.load(Ordering::SeqCst) > 0
            {
                Evidence::Missing(MissingReason::AccessDenied)
            } else {
                identity.map_or(
                    Evidence::Missing(MissingReason::ProcessExited),
                    |identity| Evidence::Present(identity.start_time),
                )
            },
            argv: if missing {
                Evidence::Missing(MissingReason::AccessDenied)
            } else {
                Evidence::Present(herdr.as_ref().map_or_else(
                    || vec!["vite".into(), "--token=private".into()],
                    |(argv, _)| argv.clone(),
                ))
            },
            cwd: if missing {
                Evidence::Missing(MissingReason::AccessDenied)
            } else {
                Evidence::Present(herdr.map_or_else(|| "/project".into(), |(_, cwd)| cwd))
            },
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
        #[cfg(windows)]
        if let Some(rest) = path.to_string_lossy().strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(rest.trim_end_matches(['\\', '/'])));
        }
        Ok(path.to_path_buf())
    }
    fn project_marker(&self, _: &Path) -> Evidence<bool> {
        Evidence::Present(false)
    }
    #[cfg(windows)]
    fn resolve_executable(&self, program: &str) -> Option<PathBuf> {
        (program == "node").then(|| PathBuf::from(r"C:\nvm4w\nodejs\node.exe"))
    }
}

#[derive(Default)]
struct Ports(Mutex<HashMap<u16, u32>>, AtomicBool, AtomicBool);
impl PortProbe for Ports {
    fn owner(&self, _: &ExecutionDomain, port: u16) -> Result<Evidence<Option<u32>>, CoreError> {
        if self.2.load(Ordering::SeqCst) {
            return Err(CoreError {
                code: ErrorCode::SurfaceUnreachable,
                message: "listener 暫時不可讀".into(),
            });
        }
        if self.1.load(Ordering::SeqCst) {
            return Ok(Evidence::Missing(MissingReason::Unsupported));
        }
        Ok(Evidence::Present(
            self.0.lock().unwrap().get(&port).copied(),
        ))
    }
}

struct Health(AtomicBool, Mutex<Option<Box<dyn Fn() + Send + Sync>>>);
impl HealthProbe for Health {
    fn probe(&self, _: SocketAddr, _: Duration) -> ReadinessResult {
        if let Some(callback) = self.1.lock().unwrap().as_ref() {
            callback();
        }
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

type LaunchContextSnapshot = (HerdrTarget, ProjectId, bool, Vec<String>, String);

struct TestHerdr {
    backend: Arc<FakeBackend>,
    available: bool,
    probes: AtomicUsize,
    spawns: AtomicUsize,
    targets: Mutex<Vec<HerdrTarget>>,
    error: Mutex<Option<ProbeError>>,
    outcome: Mutex<Option<LaunchOutcome>>,
    contexts: Mutex<Vec<LaunchContextSnapshot>>,
    log_text: Mutex<String>,
    log_error: AtomicBool,
    read_calls: AtomicUsize,
    candidates: Mutex<Vec<ProcessCandidate>>,
    discovery_error: AtomicBool,
    discovery_calls: AtomicUsize,
    discovery_targets: Mutex<Vec<HerdrTarget>>,
    reconcile_outcome: Mutex<Option<ReconcileOutcome>>,
    reconcile_calls: AtomicUsize,
    stop_identity: Mutex<Option<ProcessIdentity>>,
    stop_scenario: Mutex<StopScenario>,
    stop_writes: AtomicUsize,
    stop_reads: AtomicUsize,
}

#[derive(Clone, Copy, Default)]
enum StopScenario {
    #[default]
    Graceful,
    Close,
    ChangedPane,
    ForeignForeground,
    ReusedPid,
    LostInput,
    LostClose,
    Remaining,
    Unreachable,
    Unreadable,
}

impl TestHerdr {
    fn new(backend: Arc<FakeBackend>, available: bool) -> Self {
        Self {
            backend,
            available,
            probes: AtomicUsize::new(0),
            spawns: AtomicUsize::new(0),
            targets: Mutex::new(Vec::new()),
            error: Mutex::new(None),
            outcome: Mutex::new(None),
            contexts: Mutex::new(Vec::new()),
            log_text: Mutex::new("Herdr pane 內容\n".into()),
            log_error: AtomicBool::new(false),
            read_calls: AtomicUsize::new(0),
            candidates: Mutex::new(Vec::new()),
            discovery_error: AtomicBool::new(false),
            discovery_calls: AtomicUsize::new(0),
            discovery_targets: Mutex::new(Vec::new()),
            reconcile_outcome: Mutex::new(None),
            reconcile_calls: AtomicUsize::new(0),
            stop_identity: Mutex::new(None),
            stop_scenario: Mutex::new(StopScenario::default()),
            stop_writes: AtomicUsize::new(0),
            stop_reads: AtomicUsize::new(0),
        }
    }
}

impl HerdrPlacementProvider for TestHerdr {
    fn stop_service(
        &self,
        request: StopSurfaceRequest,
        observer: Arc<StopObserver>,
        dry_run: bool,
    ) -> StopOperation {
        self.stop_reads.fetch_add(1, Ordering::SeqCst);
        let mut result = StopOperation {
            attempts: 0,
            fault: None,
            transport_uncertain: false,
            pane_id: request.surface.pane_id.clone(),
        };
        let scenario = *self.stop_scenario.lock().unwrap();
        if matches!(scenario, StopScenario::Unreachable) {
            result.fault = Some(StopFault::SurfaceUnreachable);
            return result;
        }
        let Some(identity) = self.stop_identity.lock().unwrap().clone() else {
            result.fault = Some(StopFault::IdentityUnverified);
            return result;
        };
        let (argv, cwd) = self
            .backend
            .herdr_evidence
            .lock()
            .unwrap()
            .get(&identity.pid)
            .cloned()
            .unwrap();
        let foreground = [ForegroundProcess {
            pid: if matches!(scenario, StopScenario::ForeignForeground) {
                identity.pid + 10000
            } else {
                identity.pid
            },
            name: "vite".into(),
            argv: Some(argv),
            argv0: None,
            cmdline: None,
            cwd: Some(cwd),
        }];
        if observer(StopCheck::BeforeInterrupt, &foreground) != StopLiveness::Alive {
            result.fault = Some(StopFault::IdentityUnverified);
            return result;
        }
        if dry_run {
            return result;
        }
        self.stop_writes.fetch_add(1, Ordering::SeqCst);
        result.attempts = 1;
        if matches!(scenario, StopScenario::LostInput) {
            result.transport_uncertain = true;
        }
        if matches!(scenario, StopScenario::Graceful) {
            self.backend.processes.lock().unwrap().remove(&identity.pid);
            if observer(StopCheck::AfterInterrupt, &[]) == StopLiveness::Exited {
                return result;
            }
        }
        if matches!(scenario, StopScenario::ChangedPane) {
            result.fault = Some(StopFault::IdentityUnverified);
            return result;
        }
        if matches!(scenario, StopScenario::ReusedPid) {
            let mut changed = identity.clone();
            changed.start_time += 1;
            self.backend
                .processes
                .lock()
                .unwrap()
                .insert(identity.pid, changed);
        }
        if matches!(scenario, StopScenario::Unreadable) {
            self.backend
                .unreadable_identity
                .store(true, Ordering::SeqCst);
        }
        if observer(StopCheck::BeforeClose, &foreground) != StopLiveness::Alive {
            result.fault = Some(StopFault::IdentityUnverified);
            return result;
        }
        self.stop_writes.fetch_add(1, Ordering::SeqCst);
        result.attempts = 2;
        if matches!(scenario, StopScenario::LostClose) {
            result.transport_uncertain = true;
        }
        if !matches!(scenario, StopScenario::Remaining) {
            self.backend.processes.lock().unwrap().remove(&identity.pid);
        }
        result
    }
    fn reconcile(&self, input: ReconcileRequest) -> ReconcileOutcome {
        assert_eq!(input.target, input.surface.herdr_target.clone().unwrap());
        self.reconcile_calls.fetch_add(1, Ordering::SeqCst);
        self.reconcile_outcome
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(ReconcileOutcome::Unreachable(ReadonlyError::Incompatible))
    }
    fn read_pane(
        &self,
        reference: &SurfaceReference,
        max_lines: u32,
    ) -> Result<OutputSnapshot, CoreError> {
        self.read_calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(reference.pane_id.as_deref(), Some("pane-test"));
        assert!(max_lines <= 256);
        if self.log_error.load(Ordering::SeqCst) {
            return Err(CoreError {
                code: ErrorCode::SurfaceUnreachable,
                message: "pane 不可讀 token=private".into(),
            });
        }
        Ok(OutputSnapshot {
            text: self.log_text.lock().unwrap().clone(),
            truncated: false,
        })
    }

    fn discover(
        &self,
        request: &EnsureRequest,
        _: &ServiceKey,
    ) -> Result<Vec<ProcessCandidate>, CoreError> {
        self.discovery_calls.fetch_add(1, Ordering::SeqCst);
        self.discovery_targets
            .lock()
            .unwrap()
            .push(request.herdr_target.clone());
        if self.discovery_error.load(Ordering::SeqCst) {
            return Err(CoreError {
                code: ErrorCode::SurfaceUnreachable,
                message: "Herdr 查詢逾時".into(),
            });
        }
        Ok(self.candidates.lock().unwrap().clone())
    }

    fn availability_for(&self, target: &HerdrTarget) -> Result<bool, ProbeError> {
        self.targets.lock().unwrap().push(target.clone());
        self.probes.fetch_add(1, Ordering::SeqCst);
        match *self.error.lock().unwrap() {
            Some(error) => Err(error),
            None => Ok(self.available),
        }
    }

    fn launch(&self, context: &HerdrLaunchContext, progress: Arc<LaunchProgress>) -> LaunchOutcome {
        self.contexts.lock().unwrap().push((
            context.target.clone(),
            context.project.clone(),
            context.create_workspace,
            context.argv.clone(),
            context.cwd.clone(),
        ));
        self.spawns.fetch_add(1, Ordering::SeqCst);
        if let Some(outcome) = self.outcome.lock().unwrap().clone() {
            let stage = match &outcome {
                LaunchOutcome::SafeFallback(_) => None,
                LaunchOutcome::CreatedUnsubmitted { resource, .. } => {
                    Some((HerdrPendingPhase::CreateMaybeSubmitted, resource.clone()))
                }
                LaunchOutcome::SubmittedUnconfirmed { location, .. }
                | LaunchOutcome::Candidate { location, .. }
                | LaunchOutcome::Confirmed { location, .. } => Some((
                    HerdrPendingPhase::InputMaybeSubmitted,
                    PendingResource::from(location),
                )),
            };
            if let Some((phase, resource)) = stage
                && progress(phase, resource).is_err()
            {
                return LaunchOutcome::SafeFallback(LaunchError::Persistence);
            }
            return outcome;
        }
        if progress(
            HerdrPendingPhase::InputMaybeSubmitted,
            PendingResource {
                workspace_id: Some("workspace-test".into()),
                tab_id: Some("tab-test".into()),
                pane_id: Some("pane-test".into()),
                terminal_id: Some("term-test".into()),
                created_workspace: context.create_workspace,
                pane_creation_attempted: true,
            },
        )
        .is_err()
        {
            return LaunchOutcome::SafeFallback(LaunchError::Persistence);
        }
        let request = SpawnRequest {
            service_key: ServiceKey {
                project: context.project.clone(),
                domain: ExecutionDomain("local".into()),
                service_name: "test".into(),
            },
            argv: context.argv.clone(),
            cwd: context.cwd.clone(),
            log_path: "test.log".into(),
        };
        let process = self.backend.spawn(&request).unwrap();
        self.backend.herdr_evidence.lock().unwrap().insert(
            process.identity.pid,
            (context.argv.clone(), context.cwd.clone()),
        );
        LaunchOutcome::Candidate {
            location: LaunchLocation {
                workspace_id: "workspace-test".into(),
                tab_id: "tab-test".into(),
                pane_id: "pane-test".into(),
                terminal_id: "term-test".into(),
                created_workspace: context.create_workspace,
                created_pane: true,
            },
            shell_pid: Some(42),
            foreground: vec![ForegroundProcess {
                pid: process.identity.pid,
                name: "vite".into(),
                argv: Some(context.argv.clone()),
                argv0: None,
                cmdline: None,
                cwd: Some(context.cwd.clone()),
            }],
        }
    }
}

impl HostSurfaceProvider for TestHerdr {
    fn availability(&self) -> Result<SurfaceAvailability, CoreError> {
        Ok(SurfaceAvailability {
            available: self.available,
            reason: (!self.available).then(|| "provider_not_ready".into()),
        })
    }

    fn spawn(&self, request: &SpawnRequest) -> Result<SurfaceSpawn, CoreError> {
        self.spawns.fetch_add(1, Ordering::SeqCst);
        let process = self.backend.spawn(request)?;
        Ok(SurfaceSpawn {
            surface: SurfaceReference {
                kind: SurfaceKind::Herdr,
                workspace_id: Some("workspace-test".into()),
                pane_id: Some("pane-test".into()),
                boundary_quality: process.boundary_quality,
                ..SurfaceReference::default()
            },
            process,
        })
    }

    fn read_output(&self, _: &SpawnRequest, _: OutputLimits) -> Result<OutputSnapshot, CoreError> {
        unreachable!()
    }

    fn liveness(
        &self,
        _: &BoundaryReference,
        _: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        unreachable!()
    }

    fn terminate(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        self.backend.terminate(boundary, identity)
    }
}

static TEST_SEQUENCE: AtomicUsize = AtomicUsize::new(0);
struct Fixture {
    coordinator: Arc<Coordinator>,
    herdr: Option<Arc<TestHerdr>>,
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
        Self::with_test_herdr(wait, None)
    }

    fn with_test_herdr(wait: Duration, available: Option<bool>) -> Self {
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
        let health = Arc::new(Health(AtomicBool::new(false), Mutex::new(None)));
        let herdr = available.map(|available| Arc::new(TestHerdr::new(backend.clone(), available)));
        let coordinator = Coordinator::new(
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
        .with_lock_wait(wait);
        let coordinator = Arc::new(match &herdr {
            Some(provider) => coordinator.with_placement(PlacementEngine::new(provider.clone())),
            None => coordinator,
        });
        Self {
            coordinator,
            herdr,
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
            ci: false,
            herdr_target: HerdrTarget::default(),
            mode: LaunchMode::Ensure,
            readiness_timeout_ms: 70,
        }
    }

    fn ensure(&self, request: EnsureRequest) -> Response {
        self.coordinator.handle(Request::Ensure(Box::new(request)))
    }

    fn managed(&self, name: &str) -> ScopeId {
        self.backend.verified.store(true, Ordering::SeqCst);
        let mut request = self.request(name);
        request.session_id = None;
        result(self.ensure(request)).scope.scope_id
    }

    fn stop(&self, id: &ScopeId, dry_run: bool) -> StopResponse {
        stopped(self.coordinator.handle(Request::Stop(StopRequest {
            target: ScopeTarget::Id {
                scope_id: id.clone(),
            },
            dry_run,
            source: CallerSource::Cli,
        })))
    }

    fn root(&self, id: &ScopeId) -> ProcessIdentity {
        let record = self.registry.find(id).unwrap().unwrap();
        ProcessIdentity {
            domain: record.summary.service_key.domain,
            pid: self
                .registry
                .get_launch(id)
                .unwrap()
                .unwrap()
                .root_pid
                .unwrap(),
            start_time: record.pid_start_time.unwrap(),
        }
    }

    fn add_descendant(&self, root: &ProcessIdentity) -> ProcessIdentity {
        let child = ProcessIdentity {
            domain: root.domain.clone(),
            pid: root.pid + 10000,
            start_time: u64::from(root.pid + 10000),
        };
        self.backend
            .processes
            .lock()
            .unwrap()
            .insert(child.pid, child.clone());
        self.backend
            .descendants
            .lock()
            .unwrap()
            .entry(root.pid)
            .or_default()
            .push(child.clone());
        child
    }
}

#[test]
fn managed_and_auto_ci_skip_provider_even_with_opposite_daemon_environment() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let provider = fixture.herdr.as_ref().unwrap();
    let mut managed = fixture.request("managed-policy");
    managed.surface = SurfacePreference::Managed;
    managed.ci = false;
    let response = result(fixture.ensure(managed));
    assert_eq!(response.scope.host_surface, "managed");
    assert_eq!(response.surface_fallback_reason, None);

    let mut ci = fixture.request("ci-policy");
    ci.surface = SurfacePreference::Auto;
    ci.ci = true;
    let response = result(fixture.ensure(ci));
    assert_eq!(response.scope.host_surface, "managed");
    assert!(
        response
            .surface_fallback_reason
            .unwrap()
            .starts_with("ci_policy")
    );
    assert_eq!(provider.probes.load(Ordering::SeqCst), 0);
    assert_eq!(provider.spawns.load(Ordering::SeqCst), 0);
    assert!(provider.targets.lock().unwrap().is_empty());
}

#[test]
fn auto_non_ci_queries_provider_without_tty_policy() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(false));
    let mut request = fixture.request("auto-no-tty");
    request.surface = SurfacePreference::Auto;
    request.ci = false;
    request.herdr_target = HerdrTarget::Session("client-only".into());
    let response = result(fixture.ensure(request));
    assert_eq!(response.scope.host_surface, "managed");
    assert!(
        response
            .surface_fallback_reason
            .unwrap()
            .starts_with("provider_not_ready")
    );
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .probes
            .load(Ordering::SeqCst),
        1
    );
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);
    let launch = fixture
        .registry
        .get_launch(&response.scope.scope_id)
        .unwrap()
        .unwrap();
    assert_eq!(launch.surface.kind, SurfaceKind::Managed);
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .targets
            .lock()
            .unwrap()
            .as_slice(),
        &[HerdrTarget::Session("client-only".into())]
    );
}

#[test]
fn probe_errors_have_distinct_redacted_fallback_and_explicit_failure() {
    for error in [
        ProbeError::NotFound,
        ProbeError::PermissionDenied,
        ProbeError::Timeout,
        ProbeError::Incompatible,
        ProbeError::CliNotFound,
        ProbeError::Busy,
        ProbeError::Discovery,
        ProbeError::InvalidResponse,
        ProbeError::Io,
    ] {
        let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(false));
        let provider = fixture.herdr.as_ref().unwrap();
        *provider.error.lock().unwrap() = Some(error);
        let mut request = fixture.request("error-auto");
        request.surface = SurfacePreference::Auto;
        request.herdr_target = HerdrTarget::Endpoint("private-endpoint".into());
        let response = result(fixture.ensure(request.clone()));
        assert_eq!(response.scope.host_surface, "managed");
        assert_eq!(
            response.surface_fallback_reason.as_deref(),
            Some(error.reason())
        );
        assert!(!error.reason().contains("private-endpoint"));

        request.service_name = "error-explicit".into();
        request.surface = SurfacePreference::Herdr;
        let response = fixture.ensure(request);
        assert!(
            matches!(response, Response::Error { code: ErrorCode::SurfaceUnavailable, message, .. } if message == error.reason())
        );
        assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);
        assert_eq!(
            provider.targets.lock().unwrap().as_slice(),
            &[
                HerdrTarget::Endpoint("private-endpoint".into()),
                HerdrTarget::Endpoint("private-endpoint".into())
            ]
        );
    }
}

#[test]
fn explicit_herdr_unavailable_rejects_before_backend_spawn_and_reuse() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(false));
    let mut request = fixture.request("unavailable");
    request.surface = SurfacePreference::Herdr;
    let response = fixture.ensure(request);
    assert!(matches!(
        response,
        Response::Error {
            code: ErrorCode::SurfaceUnavailable,
            ..
        }
    ));
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .probes
            .load(Ordering::SeqCst),
        1
    );

    fixture.managed("existing");
    let mut request = fixture.request("existing");
    request.surface = SurfacePreference::Herdr;
    assert!(matches!(
        fixture.ensure(request),
        Response::Error {
            code: ErrorCode::SurfaceUnavailable,
            ..
        }
    ));
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);
}

#[test]
fn ready_test_provider_spawns_herdr_with_matching_launch_and_summary() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let mut request = fixture.request("ready-herdr");
    request.surface = SurfacePreference::Auto;
    let response = result(fixture.ensure(request));
    assert_eq!(response.scope.host_surface, "herdr");
    assert_eq!(response.surface_fallback_reason, None);
    let launch = fixture
        .registry
        .get_launch(&response.scope.scope_id)
        .unwrap()
        .unwrap();
    assert_eq!(launch.surface.kind, SurfaceKind::Herdr);
    assert_eq!(launch.surface.pane_id.as_deref(), Some("pane-test"));
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .spawns
            .load(Ordering::SeqCst),
        1
    );

    let mut explicit = fixture.request("explicit-herdr-in-ci");
    explicit.surface = SurfacePreference::Herdr;
    explicit.ci = true;
    assert_eq!(result(fixture.ensure(explicit)).scope.host_surface, "herdr");

    let mut reuse = fixture.request("ready-herdr");
    reuse.surface = SurfacePreference::Auto;
    reuse.ci = true;
    let reused = result(fixture.ensure(reuse));
    assert_eq!(reused.scope.scope_id, response.scope.scope_id);
    assert_eq!(reused.scope.host_surface, "herdr");
    assert_eq!(reused.surface_fallback_reason, None);
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .spawns
            .load(Ordering::SeqCst),
        2
    );
}

fn herdr_location() -> LaunchLocation {
    LaunchLocation {
        workspace_id: "workspace-test".into(),
        tab_id: "tab-test".into(),
        pane_id: "pane-test".into(),
        terminal_id: "term-test".into(),
        created_workspace: true,
        created_pane: true,
    }
}

#[test]
fn herdr_safe_fallback_respects_surface_and_client_context() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.outcome.lock().unwrap() = Some(LaunchOutcome::SafeFallback(LaunchError::Workspace(
        WorkspaceIssue::NoMatch,
    )));
    let mut request = fixture.request("fallback-auto");
    request.surface = SurfacePreference::Auto;
    request.create_workspace = false;
    request.herdr_target = HerdrTarget::Session("client-herdr".into());
    request.session_id = Some("agent-label".into());
    let response = result(fixture.ensure(request));
    assert_eq!(response.scope.host_surface, "managed");
    assert!(
        response
            .surface_fallback_reason
            .unwrap()
            .starts_with("workspace_not_found")
    );
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);
    let contexts = provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].0, HerdrTarget::Session("client-herdr".into()));
    assert_eq!(contexts[0].1, ProjectId("/project".into()));
    assert!(!contexts[0].2);
    assert_eq!(contexts[0].3, vec!["vite", "--token=private"]);
    assert_eq!(contexts[0].4, fixture.directory.to_string_lossy());
    drop(contexts);
    let mut explicit = fixture.request("fallback-explicit");
    explicit.surface = SurfacePreference::Herdr;
    assert!(
        matches!(fixture.ensure(explicit), Response::Error {code:ErrorCode::SurfaceUnavailable, message, ..} if message.starts_with("workspace_not_found"))
    );
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);
}

#[test]
fn herdr_partial_and_submitted_outcomes_persist_opaque_reference_without_retry() {
    for submitted in [false, true] {
        let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
        let provider = fixture.herdr.as_ref().unwrap();
        let location = herdr_location();
        *provider.outcome.lock().unwrap() = Some(if submitted {
            LaunchOutcome::SubmittedUnconfirmed {
                location: location.clone(),
                error: LaunchError::IdentityUnverified,
            }
        } else {
            LaunchOutcome::CreatedUnsubmitted {
                resource: PendingResource::from(&location),
                error: LaunchError::ShellUnverified,
            }
        });
        let mut request = fixture.request("partial-herdr");
        request.surface = SurfacePreference::Auto;
        request.herdr_target = HerdrTarget::Endpoint("private-endpoint".into());
        request.argv.push("private-argv".into());
        let expected = if submitted {
            "identity_unverified"
        } else {
            "shell_unverified"
        };
        assert!(
            matches!(fixture.ensure(request.clone()), Response::Error {code:ErrorCode::IdentityUnverified, message, ..}
                if message.contains(expected) && message.contains("不可自動重試")
                    && !message.contains("private-endpoint") && !message.contains("private-argv")
                    && !message.contains(&request.cwd))
        );
        let stored = fixture
            .registry
            .get_record(&ServiceKey {
                project: request.project.clone(),
                domain: request.domain.clone(),
                service_name: request.service_name.clone(),
            })
            .unwrap()
            .unwrap();
        assert_eq!(stored.summary.process_status, ProcessStatus::Unknown);
        let surface = fixture
            .registry
            .get_launch(&stored.summary.scope_id)
            .unwrap()
            .unwrap()
            .surface;
        assert_eq!(surface.herdr_target, Some(request.herdr_target.clone()));
        assert_eq!(surface.pane_id.as_deref(), Some("pane-test"));
        assert!(!stored.summary.stoppable());
        assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 0);
        assert!(matches!(
            fixture.ensure(request),
            Response::Error {
                code: ErrorCode::IdentityUnverified,
                ..
            }
        ));
        assert_eq!(
            provider.spawns.load(Ordering::SeqCst),
            if submitted { 1 } else { 2 }
        );
    }
}

#[test]
fn sqlite_pending_survives_daemon_restart_and_resolve_is_single_winner() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    fs::create_dir_all("target").unwrap();
    let path = PathBuf::from("target").join(format!(
        "herdr-restart-{}-{}.sqlite",
        std::process::id(),
        TEST_SEQUENCE.fetch_add(1, Ordering::SeqCst)
    ));
    let registry = Arc::new(SqliteRegistry::open(&path, "test-boot").unwrap());
    let provider = fixture.herdr.as_ref().unwrap().clone();
    *provider.outcome.lock().unwrap() = Some(LaunchOutcome::SubmittedUnconfirmed {
        location: herdr_location(),
        error: LaunchError::IdentityUnverified,
    });
    let make_coordinator = |registry: Arc<SqliteRegistry>| {
        Coordinator::new(
            registry,
            fixture.backend.clone(),
            Arc::new(Observer(fixture.backend.clone())),
            fixture.enumerator.clone(),
            Arc::new(Paths),
            fixture.health.clone(),
            fixture.ports.clone(),
            fixture.directory.clone(),
            Arc::new(TestClock),
            Arc::new(Ids(AtomicUsize::new(0))),
        )
        .with_placement(PlacementEngine::new(provider.clone()))
    };
    let mut request = fixture.request("restart-gate");
    request.surface = SurfacePreference::Herdr;
    let first = make_coordinator(registry.clone());
    assert!(matches!(
        first.handle(Request::Ensure(Box::new(request.clone()))),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    let key = ServiceKey {
        project: request.project.clone(),
        domain: request.domain.clone(),
        service_name: request.service_name.clone(),
    };
    let scope_id = registry.pending_for_key(&key).unwrap().unwrap().scope_id;
    drop(first);
    drop(registry);
    let reopened = Arc::new(SqliteRegistry::open(&path, "test-boot").unwrap());
    let coordinator = Arc::new(make_coordinator(reopened.clone()));
    request.mode = LaunchMode::Start;
    assert!(matches!(
        coordinator.handle(Request::Ensure(Box::new(request))),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    assert_eq!(provider.spawns.load(Ordering::SeqCst), 1);
    let resolve = |id: ScopeId, ack| {
        Request::ResolvePending(ResolvePendingRequest {
            scope_id: id,
            acknowledge_duplicate_risk: ack,
            source: CallerSource::Cli,
        })
    };
    assert!(matches!(
        coordinator.handle(resolve(scope_id.clone(), false)),
        Response::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    assert!(matches!(
        coordinator.handle(resolve(ScopeId("wrong".into()), true)),
        Response::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    let c1 = coordinator.clone();
    let second_connection = Arc::new(SqliteRegistry::open(&path, "test-boot").unwrap());
    let c2 = Arc::new(make_coordinator(second_connection.clone()));
    let id1 = scope_id.clone();
    let id2 = scope_id.clone();
    let a = thread::spawn(move || c1.handle(resolve(id1, true)));
    let b = thread::spawn(move || c2.handle(resolve(id2, true)));
    let outcomes = [a.join().unwrap(), b.join().unwrap()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|response| matches!(response, Response::ResolvePending(_)))
            .count(),
        1
    );
    assert!(outcomes.iter().any(|response| matches!(
        response,
        Response::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    )));
    assert!(reopened.pending_for_key(&key).unwrap().is_none());
    assert_eq!(
        reopened
            .find(&scope_id)
            .unwrap()
            .unwrap()
            .summary
            .process_status,
        ProcessStatus::ReleasedUnverified
    );
    drop(coordinator);
    drop(reopened);
    drop(second_connection);
    fs::remove_file(path).unwrap();
}

#[test]
fn herdr_candidate_requires_unique_os_identity_and_registry_failure_never_closes_pane() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let mut request = fixture.request("candidate-herdr");
    request.surface = SurfacePreference::Herdr;
    request.herdr_target = HerdrTarget::Endpoint("private-endpoint".into());
    let response = result(fixture.ensure(request.clone()));
    assert_eq!(response.scope.host_surface, "herdr");
    assert_eq!(response.scope.boundary_quality, BoundaryQuality::Degraded);
    assert!(!response.scope.stoppable());
    let launch = fixture
        .registry
        .get_launch(&response.scope.scope_id)
        .unwrap()
        .unwrap();
    assert_eq!(launch.surface.tab_id.as_deref(), Some("tab-test"));
    assert_eq!(launch.surface.terminal_id.as_deref(), Some("term-test"));
    assert_eq!(
        launch.surface.herdr_target,
        Some(request.herdr_target.clone())
    );
    let wire = serde_json::to_string(&response).unwrap();
    assert!(!wire.contains("private-endpoint"));
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.outcome.lock().unwrap() = Some(LaunchOutcome::Candidate {
        location: herdr_location(),
        shell_pid: Some(42),
        foreground: vec![ForegroundProcess {
            pid: 12345,
            name: "vite".into(),
            argv: Some(vec!["vite".into()]),
            argv0: None,
            cmdline: None,
            cwd: Some("/wrong".into()),
        }],
    });
    let mut request = fixture.request("unverified-herdr");
    request.surface = SurfacePreference::Auto;
    assert!(matches!(
        fixture.ensure(request),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 0);
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    fixture.registry.fail_launch.store(true, Ordering::SeqCst);
    let mut request = fixture.request("registry-failure-herdr");
    request.surface = SurfacePreference::Auto;
    assert!(matches!(
        fixture.ensure(request),
        Response::Error {
            code: ErrorCode::StartFailed,
            ..
        }
    ));
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
}

#[test]
fn herdr_candidate_has_a_separate_os_identity_budget() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    fixture
        .backend
        .herdr_missing_reads
        .store(132, Ordering::SeqCst);
    let mut request = fixture.request("delayed-os-evidence");
    request.surface = SurfacePreference::Herdr;
    let started = Instant::now();
    assert_eq!(
        result(fixture.ensure(request)).result,
        EnsureResult::Started
    );
    assert!(started.elapsed() > agent_proc_surface_herdr::HERDR_LAUNCH_TIMEOUT);
    assert!(started.elapsed() < agent_proc_surface_herdr::HERDR_IDENTITY_CONFIRM_TIMEOUT);
    assert_eq!(
        fixture.backend.herdr_missing_reads.load(Ordering::SeqCst),
        0
    );
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .spawns
            .load(Ordering::SeqCst),
        1
    );

    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    fixture
        .backend
        .herdr_missing_reads
        .store(1000, Ordering::SeqCst);
    let mut request = fixture.request("never-readable-os-evidence");
    request.surface = SurfacePreference::Herdr;
    let started = Instant::now();
    assert!(matches!(
        fixture.ensure(request),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    assert!(started.elapsed() >= agent_proc_surface_herdr::HERDR_IDENTITY_CONFIRM_TIMEOUT);
    assert!(
        started.elapsed()
            < agent_proc_surface_herdr::HERDR_LAUNCH_TIMEOUT
                + agent_proc_surface_herdr::HERDR_IDENTITY_CONFIRM_TIMEOUT
                + Duration::from_millis(250)
    );
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .spawns
            .load(Ordering::SeqCst),
        1
    );
}

#[cfg(windows)]
#[test]
fn herdr_direct_child_identity_requires_same_resolved_executable_cwd_and_unique_pid() {
    for (program, argument, duplicate, expected) in [
        (r"C:\nvm4w\nodejs\node.exe", "service.cjs", false, true),
        (r"C:\other\node.exe", "service.cjs", false, false),
        (r"C:\nvm4w\nodejs\node.exe", "other.cjs", false, false),
        (r"C:\nvm4w\nodejs\node.exe", "service.cjs", true, false),
    ] {
        let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
        let mut request = fixture.request("os-child");
        request.argv = vec!["node".into(), "service.cjs".into()];
        request.surface = SurfacePreference::Herdr;
        let observed_cwd = format!("\\\\?\\{}\\", request.cwd);
        let spawn_request = SpawnRequest {
            service_key: ServiceKey {
                project: request.project.clone(),
                domain: request.domain.clone(),
                service_name: request.service_name.clone(),
            },
            argv: request.argv.clone(),
            cwd: request.cwd.clone(),
            log_path: String::new(),
        };
        let first = fixture.backend.spawn(&spawn_request).unwrap().identity;
        let mut candidates = vec![first.pid];
        if duplicate {
            candidates.push(fixture.backend.spawn(&spawn_request).unwrap().identity.pid);
        }
        let full_argv = vec![program.into(), argument.into()];
        let foreground = candidates
            .into_iter()
            .map(|pid| {
                fixture
                    .backend
                    .herdr_evidence
                    .lock()
                    .unwrap()
                    .insert(pid, (full_argv.clone(), observed_cwd.clone()));
                ForegroundProcess {
                    pid,
                    name: "node.exe".into(),
                    argv: Some(full_argv.clone()),
                    argv0: Some(program.into()),
                    cmdline: None,
                    cwd: Some(observed_cwd.clone()),
                }
            })
            .collect();
        *fixture.herdr.as_ref().unwrap().outcome.lock().unwrap() = Some(LaunchOutcome::Candidate {
            location: herdr_location(),
            shell_pid: Some(10),
            foreground,
        });
        let response = fixture.ensure(request);
        if expected {
            assert_eq!(result(response).scope.host_surface, "herdr");
        } else {
            assert!(matches!(
                response,
                Response::Error {
                    code: ErrorCode::IdentityUnverified,
                    ..
                }
            ));
        }
    }
}

#[cfg(windows)]
#[test]
fn herdr_reconcile_and_stop_accept_os_full_executable_without_losing_original_fingerprint() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let mut request = fixture.request("os-reconcile");
    request.argv = vec!["node".into(), "service.cjs".into()];
    request.surface = SurfacePreference::Herdr;
    let id = result(fixture.ensure(request.clone())).scope.scope_id;
    let root = fixture.root(&id);
    let full = vec![r"C:\nvm4w\nodejs\node.exe".into(), "service.cjs".into()];
    let cwd = format!("\\\\?\\{}\\", request.cwd);
    fixture
        .backend
        .herdr_evidence
        .lock()
        .unwrap()
        .insert(root.pid, (full.clone(), cwd.clone()));
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.stop_identity.lock().unwrap() = Some(root.clone());
    *provider.reconcile_outcome.lock().unwrap() = Some(ReconcileOutcome::Matched {
        location: herdr_location(),
        foreground: vec![ForegroundProcess {
            pid: root.pid,
            name: "node.exe".into(),
            argv: Some(full),
            argv0: None,
            cmdline: None,
            cwd: Some(cwd),
        }],
    });
    let refreshed = refresh_scope(&fixture, &id);
    assert_eq!(
        refreshed.surface_status,
        agent_proc_core::types::SurfaceStatus::Active
    );
    assert_eq!(refreshed.process_status, ProcessStatus::Running);
    assert!(fixture.stop(&id, true).scope.stoppable());
    assert!(fixture.stop(&id, false).cleanup.complete);
    assert_eq!(provider.stop_writes.load(Ordering::SeqCst), 1);
}

#[test]
fn reused_scope_retains_surface_without_auto_placement_reason_or_probe() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(false));
    let id = fixture.managed("reuse-surface");
    let mut request = fixture.request("reuse-surface");
    request.surface = SurfacePreference::Auto;
    request.ci = true;
    let response = result(fixture.ensure(request));
    assert_eq!(response.scope.scope_id, id);
    assert_eq!(response.scope.host_surface, "managed");
    assert_eq!(response.surface_fallback_reason, None);
    assert_eq!(
        fixture
            .registry
            .get_launch(&id)
            .unwrap()
            .unwrap()
            .surface
            .kind,
        SurfaceKind::Managed
    );
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .probes
            .load(Ordering::SeqCst),
        0
    );
    assert!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .targets
            .lock()
            .unwrap()
            .is_empty()
    );
}

fn stopped(response: Response) -> StopResponse {
    match response {
        Response::Stop(report) => *report,
        other => panic!("預期 stop response：{other:?}"),
    }
}

#[test]
fn managed_stop_previews_without_writes_then_cleans_and_is_idempotent() {
    let fixture = Fixture::new();
    let id = fixture.managed("web");
    let root = fixture.root(&id);
    fixture.add_descendant(&root);
    let before = fixture.registry.find(&id).unwrap().unwrap();
    let events = fixture.registry.events.lock().unwrap().len();
    let preview = fixture.stop(&id, true);
    assert!(preview.error.is_none());
    assert!(preview.dry_run);
    assert_eq!(preview.members.len(), 2);
    assert_eq!(preview.cleanup.attempts, 0);
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.registry.find(&id).unwrap().unwrap(), before);
    assert_eq!(fixture.registry.events.lock().unwrap().len(), events);
    assert!(!preview.argv.join(" ").contains("private"));
    let report = fixture.stop(&id, false);
    assert!(report.error.is_none(), "{report:?}");
    assert!(report.cleanup.complete);
    assert_eq!(report.cleanup.attempts, 1);
    assert_eq!(report.scope.process_status, ProcessStatus::Stopped);
    assert!(report.scope.boundary_reference.is_none());
    assert!(fixture.backend.processes.lock().unwrap().is_empty());
    let again = fixture.stop(&id, false);
    assert!(again.error.is_none() && again.cleanup.complete);
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 1);
    let events = fixture.registry.events.lock().unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.kind == "stop_requested" && event.source == "cli")
    );
    assert!(
        events
            .iter()
            .any(|event| event.kind == "stopped" && event.details.contains("timestamp"))
    );
}

#[test]
fn stop_rejects_external_stub_unreachable_and_changed_identity() {
    use agent_proc_core::types::{Ownership, SurfaceStatus};
    for case in [
        "observed",
        "suspected",
        "stub",
        "surface",
        "pid",
        "wrong-start",
        "missing-boundary",
        "lost-control",
    ] {
        let fixture = Fixture::new();
        let id = fixture.managed(case);
        let root = fixture.root(&id);
        let mut record = fixture.registry.find(&id).unwrap().unwrap();
        let expected = match case {
            "observed" => {
                record.summary.ownership = Ownership::Observed;
                ErrorCode::PolicyDenied
            }
            "suspected" => {
                record.summary.ownership = Ownership::Suspected;
                ErrorCode::PolicyDenied
            }
            "stub" => {
                record.summary.boundary_reference = Some(BoundaryReference::Stub {
                    root_start_time: root.start_time,
                });
                ErrorCode::PolicyDenied
            }
            "surface" => {
                record.summary.surface_status = SurfaceStatus::Unreachable;
                ErrorCode::SurfaceUnreachable
            }
            "pid" => {
                let mut changed = root.clone();
                changed.start_time += 1;
                fixture
                    .backend
                    .processes
                    .lock()
                    .unwrap()
                    .insert(changed.pid, changed);
                ErrorCode::IdentityUnverified
            }
            "wrong-start" => {
                record.pid_start_time = Some(root.start_time + 1);
                ErrorCode::IdentityUnverified
            }
            "lost-control" => {
                fixture.backend.verified.store(false, Ordering::SeqCst);
                ErrorCode::PolicyDenied
            }
            _ => {
                record.summary.boundary_reference = None;
                ErrorCode::PolicyDenied
            }
        };
        fixture
            .registry
            .records
            .lock()
            .unwrap()
            .insert(id.clone(), record);
        let report = fixture.stop(&id, false);
        assert_eq!(report.error.unwrap().code, expected, "{case}");
        assert_eq!(report.root_pid, Some(root.pid));
        assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.backend.processes.lock().unwrap().len(), 1);
        assert!(
            fixture
                .registry
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.kind == "stop_failed")
        );
    }
}

#[test]
fn validated_descendants_can_stop_without_touching_reused_root_pid() {
    let fixture = Fixture::new();
    let id = fixture.managed("web");
    let root = fixture.root(&id);
    let child = fixture.add_descendant(&root);
    let mut replacement = root.clone();
    replacement.start_time += 1;
    fixture
        .backend
        .processes
        .lock()
        .unwrap()
        .insert(root.pid, replacement.clone());
    let report = fixture.stop(&id, false);
    assert!(report.error.is_none(), "{report:?}");
    assert_eq!(report.members.len(), 1);
    assert_eq!(report.members[0].pid, child.pid);
    assert!(report.cleanup.complete);
    assert_eq!(
        fixture.backend.processes.lock().unwrap().get(&root.pid),
        Some(&replacement)
    );
    assert!(
        !fixture
            .backend
            .processes
            .lock()
            .unwrap()
            .contains_key(&child.pid)
    );
}

#[test]
fn scope_name_prefers_non_stopped_then_newest_inserted_history() {
    let fixture = Fixture::new();
    let id = fixture.managed("web-history");
    let path = fixture.directory.join("name-history.sqlite");
    let registry = Arc::new(SqliteRegistry::open(&path, "test-boot").unwrap());
    let mut oldest = fixture.registry.find(&id).unwrap().unwrap();
    let live = oldest.clone();
    oldest.summary.scope_id = ScopeId("scope-z-old".into());
    oldest.summary.process_status = ProcessStatus::Stopped;
    oldest.summary.last_verified = Some("2099-01-01T00:00:00Z".into());
    registry.create(&oldest).unwrap();
    registry.create(&live).unwrap();
    let mut latest = oldest;
    latest.summary.scope_id = ScopeId("scope-a-latest".into());
    latest.summary.last_verified = None;
    registry.create(&latest).unwrap();
    let coordinator = Coordinator::new(
        registry.clone(),
        fixture.backend.clone(),
        Arc::new(Observer(fixture.backend.clone())),
        fixture.enumerator.clone(),
        Arc::new(Paths),
        fixture.health.clone(),
        fixture.ports.clone(),
        fixture.directory.clone(),
        Arc::new(TestClock),
        Arc::new(Ids(AtomicUsize::new(0))),
    );
    let inspect = || {
        let key = &live.summary.service_key;
        let response = coordinator.handle(Request::Inspect(InspectRequest {
            target: ScopeTarget::Name {
                project: key.project.clone(),
                domain: key.domain.clone(),
                service_name: key.service_name.clone(),
            },
            refresh: false,
            skip_readiness: false,
        }));
        let Response::Inspect(detail) = response else {
            panic!("預期唯一查詢結果：{response:?}")
        };
        detail.summary.scope_id
    };
    assert_eq!(inspect(), live.summary.scope_id);
    let mut stopped = live.summary.clone();
    stopped.process_status = ProcessStatus::Stopped;
    registry.save(&stopped).unwrap();
    assert_eq!(inspect(), latest.summary.scope_id);
}

#[test]
fn stop_is_project_scoped_and_ambiguous_names_list_candidate_ids() {
    let fixture = Fixture::new();
    let id = fixture.managed("web");
    let mut other = fixture.request("web");
    other.project = ProjectId("/other".into());
    other.project_root = "/other".into();
    let other = result(fixture.ensure(other)).scope.scope_id;
    let target = ScopeTarget::Name {
        project: ProjectId("/project".into()),
        domain: ExecutionDomain("local".into()),
        service_name: "web".into(),
    };
    let mut duplicate = fixture.registry.find(&id).unwrap().unwrap();
    duplicate.summary.scope_id = ScopeId("scope-duplicate".into());
    fixture.registry.create(&duplicate).unwrap();
    let response = fixture.coordinator.handle(Request::Stop(StopRequest {
        target: target.clone(),
        dry_run: false,
        source: CallerSource::Cli,
    }));
    let Response::Error { code, message, .. } = response else {
        panic!("名稱歧義必須拒絕");
    };
    assert_eq!(code, ErrorCode::InvalidRequest);
    assert!(message.contains(&id.0) && message.contains("scope-duplicate"));
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
    fixture
        .registry
        .records
        .lock()
        .unwrap()
        .remove(&duplicate.summary.scope_id);
    let report = stopped(fixture.coordinator.handle(Request::Stop(StopRequest {
        target,
        dry_run: false,
        source: CallerSource::Tui,
    })));
    assert!(report.cleanup.complete);
    assert_eq!(
        fixture
            .registry
            .find(&other)
            .unwrap()
            .unwrap()
            .summary
            .process_status,
        ProcessStatus::Running
    );
    assert!(
        fixture
            .registry
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.kind == "stopped" && event.source == "tui")
    );
}

#[test]
fn cleanup_incomplete_and_identity_races_are_reported_without_retry() {
    for change in [false, true] {
        let fixture = Fixture::new();
        let id = fixture.managed("web");
        if change {
            fixture.backend.change_on_stop.store(true, Ordering::SeqCst);
        } else {
            fixture
                .backend
                .leave_remaining
                .store(true, Ordering::SeqCst);
        }
        let report = fixture.stop(&id, false);
        assert_eq!(report.scope.process_status, ProcessStatus::Unknown);
        assert!(!report.cleanup.complete);
        assert_eq!(
            report.error.as_ref().unwrap().code,
            if change {
                ErrorCode::IdentityUnverified
            } else {
                ErrorCode::CleanupIncomplete
            }
        );
        assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.backend.processes.lock().unwrap().len(), 1);
        if change {
            assert_eq!(
                error_code(fixture.ensure(fixture.request("web"))),
                ErrorCode::IdentityUnverified
            );
        } else {
            assert_eq!(
                result(fixture.ensure(fixture.request("web"))).result,
                EnsureResult::ReusedExisting
            );
        }
        assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);
        if change {
            assert!(!format!("{report:?}").contains("secret"));
        } else {
            assert_eq!(report.cleanup.remaining.len(), 1);
        }
    }
}

#[test]
fn persistence_quality_is_not_stop_authority_and_missing_post_evidence_is_not_exit() {
    let fixture = Fixture::new();
    let id = fixture.managed("web");
    let mut record = fixture.registry.find(&id).unwrap().unwrap();
    record.summary.boundary_quality = BoundaryQuality::Unverified;
    record.summary.boundary_verified = false;
    fixture
        .registry
        .records
        .lock()
        .unwrap()
        .insert(id.clone(), record);
    assert!(
        fixture.stop(&id, true).scope.stoppable(),
        "停止權由 backend 即時驗證，而非保留品質標記"
    );
    fixture
        .backend
        .unreadable_after_stop
        .store(true, Ordering::SeqCst);
    let report = fixture.stop(&id, false);
    assert_eq!(report.error.unwrap().code, ErrorCode::CleanupIncomplete);
    assert!(!report.cleanup.complete);
    assert!(!report.cleanup.errors.is_empty());
    assert_eq!(report.scope.process_status, ProcessStatus::Unknown);
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 1);
}

#[test]
fn audit_or_state_write_failure_prevents_destructive_operation() {
    for audit in [true, false] {
        let fixture = Fixture::new();
        let id = fixture.managed("web");
        if audit {
            fixture.registry.fail_event.store(true, Ordering::SeqCst);
        } else {
            fixture.registry.fail_save.store(true, Ordering::SeqCst);
        }
        assert_eq!(
            error_code(fixture.coordinator.handle(Request::Stop(StopRequest {
                target: ScopeTarget::Id { scope_id: id },
                dry_run: false,
                source: CallerSource::Cli
            }))),
            ErrorCode::StartFailed
        );
        assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.backend.processes.lock().unwrap().len(), 1);
    }
}

#[test]
fn stop_and_ensure_share_service_key_lock() {
    let fixture = Fixture::new();
    let id = fixture.managed("web");
    fixture.backend.stop_blocked.store(true, Ordering::SeqCst);
    let coordinator = fixture.coordinator.clone();
    let stop = thread::spawn(move || {
        coordinator.handle(Request::Stop(StopRequest {
            target: ScopeTarget::Id { scope_id: id },
            dry_run: false,
            source: CallerSource::Cli,
        }))
    });
    let deadline = Instant::now() + Duration::from_secs(1);
    while !fixture.backend.stop_entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    let coordinator = fixture.coordinator.clone();
    let request = fixture.request("web");
    let (sender, receiver) = std::sync::mpsc::channel();
    let ensure = thread::spawn(move || {
        sender
            .send(coordinator.handle(Request::Ensure(Box::new(request))))
            .unwrap();
    });
    assert!(receiver.recv_timeout(Duration::from_millis(40)).is_err());
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 1);
    fixture.backend.stop_blocked.store(false, Ordering::SeqCst);
    assert!(stopped(stop.join().unwrap()).cleanup.complete);
    assert_eq!(
        result(receiver.recv_timeout(Duration::from_secs(2)).unwrap()).result,
        EnsureResult::Started
    );
    ensure.join().unwrap();
}

#[test]
fn unknown_boundary_blocks_duplicate_start_without_breaking_refresh() {
    let fixture = Fixture::new();
    let web = fixture.managed("web");
    let api = fixture.managed("api");
    fixture
        .backend
        .boundary_unknown
        .store(true, Ordering::SeqCst);
    // 狀態不明不是已退出：不得另開同鍵程序。
    assert_eq!(
        error_code(fixture.ensure(fixture.request("web"))),
        ErrorCode::IdentityUnverified
    );
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 2);
    let Response::List { scopes } = fixture.coordinator.handle(Request::List(ListRequest {
        project: None,
        refresh: true,
    })) else {
        panic!("list --refresh 不應因單一 scope 狀態不明而整體失敗");
    };
    assert!(
        scopes
            .iter()
            .filter(|scope| scope.scope_id == web || scope.scope_id == api)
            .all(|scope| scope.process_status == ProcessStatus::Unknown && !scope.stoppable())
    );
    // 停止以 backend 即時驗證的錯誤碼回報，且不執行任何終止。
    let report = fixture.stop(&web, false);
    assert_eq!(report.error.unwrap().code, ErrorCode::IdentityUnverified);
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.backend.processes.lock().unwrap().len(), 2);
}

#[test]
fn emptied_boundary_allows_restart_but_stop_never_touches_reused_root_pid() {
    let fixture = Fixture::new();
    let id = fixture.managed("web");
    let root = fixture.root(&id);
    fixture
        .backend
        .emptied_before_reuse
        .store(true, Ordering::SeqCst);
    let mut reused = root.clone();
    reused.start_time += 1;
    fixture
        .backend
        .processes
        .lock()
        .unwrap()
        .insert(root.pid, reused.clone());
    let report = fixture.stop(&id, false);
    assert_eq!(report.error.unwrap().code, ErrorCode::IdentityUnverified);
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture.backend.processes.lock().unwrap().get(&root.pid),
        Some(&reused)
    );
    // 邊界已確認清空：同鍵 ensure 可重新啟動，不被舊 reference 永久阻擋。
    let restarted = result(fixture.ensure(fixture.request("web")));
    assert_eq!(restarted.result, EnsureResult::Started);
    assert_ne!(restarted.scope.scope_id, id);
    assert_eq!(
        fixture.backend.processes.lock().unwrap().get(&root.pid),
        Some(&reused)
    );
}

#[test]
fn late_boundary_member_is_listed_in_remaining() {
    let fixture = Fixture::new();
    let id = fixture.managed("web");
    let root = fixture.root(&id);
    fixture.backend.late_member.store(true, Ordering::SeqCst);
    let report = fixture.stop(&id, false);
    assert!(!report.cleanup.complete);
    assert_eq!(
        report.error.as_ref().unwrap().code,
        ErrorCode::CleanupIncomplete
    );
    assert!(
        report
            .cleanup
            .remaining
            .iter()
            .any(|member| member.pid == root.pid + 20000),
        "{report:?}"
    );
    assert_eq!(report.scope.process_status, ProcessStatus::Unknown);
}

#[test]
fn stop_lock_timeout_reports_stop_timeout() {
    let fixture = Fixture::with_lock_wait(Duration::from_millis(50));
    let id = fixture.managed("web");
    fixture.backend.stop_blocked.store(true, Ordering::SeqCst);
    let coordinator = fixture.coordinator.clone();
    let first = id.clone();
    let worker = thread::spawn(move || {
        coordinator.handle(Request::Stop(StopRequest {
            target: ScopeTarget::Id { scope_id: first },
            dry_run: false,
            source: CallerSource::Cli,
        }))
    });
    let deadline = Instant::now() + Duration::from_secs(1);
    while !fixture.backend.stop_entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        error_code(fixture.coordinator.handle(Request::Stop(StopRequest {
            target: ScopeTarget::Id { scope_id: id },
            dry_run: true,
            source: CallerSource::Cli,
        }))),
        ErrorCode::StopTimeout
    );
    fixture.backend.stop_blocked.store(false, Ordering::SeqCst);
    assert!(stopped(worker.join().unwrap()).cleanup.complete);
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
    let blocked = result(fixture.ensure(request.clone()));
    assert_eq!(blocked.result, EnsureResult::PortConflict);
    let evidence = blocked.port_conflict.unwrap();
    assert_eq!(evidence.listener_pid, 99);
    assert_eq!(evidence.port, port);
    assert_eq!(evidence.execution_domain, request.domain);
    assert!(!blocked.started_new_process);
    assert_eq!(fixture.backend.spawns.load(Ordering::SeqCst), 0);
    assert!(fixture.registry.list(None).unwrap().is_empty());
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
    assert!(reused.port_conflict.is_none());
    fixture.ports.0.lock().unwrap().insert(port, 100);
    let blocked = result(fixture.ensure(request));
    assert_eq!(blocked.result, EnsureResult::PortConflict);
    assert_eq!(blocked.scope.scope_id, first.scope.scope_id);
    assert_eq!(blocked.port_conflict.unwrap().listener_pid, 100);
    assert!(!blocked.started_new_process);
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
fn inspect_liveness_refresh_skips_readiness_but_still_detects_exit() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut request = fixture.request("inspect-liveness");
    request.declared_port = Some(listener.local_addr().unwrap().port());
    fixture.ports.1.store(true, Ordering::SeqCst);
    fixture.backend.verified.store(true, Ordering::SeqCst);
    let started = result(fixture.ensure(request));
    assert_eq!(started.scope.readiness, Readiness::Ready);
    let id = started.scope.scope_id;
    let root = fixture.root(&id);
    let probes = Arc::new(AtomicUsize::new(0));
    let count = probes.clone();
    *fixture.health.1.lock().unwrap() = Some(Box::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
    }));
    fixture.health.0.store(true, Ordering::SeqCst);

    let legacy = serde_json::json!({"operation":"inspect","target":{"by":"id","scope_id":id},"refresh":true});
    let inspect = |wire| {
        let Response::Inspect(detail) = fixture
            .coordinator
            .handle(serde_json::from_value(wire).unwrap())
        else {
            panic!("預期 inspect 回應");
        };
        detail.summary
    };
    let mut liveness = legacy.clone();
    liveness["skip_readiness"] = serde_json::json!(true);
    let scope = inspect(liveness.clone());
    assert_eq!(scope.process_status, ProcessStatus::Running);
    assert_eq!(scope.readiness, Readiness::Ready);
    assert_eq!(probes.load(Ordering::SeqCst), 0);

    assert_eq!(inspect(legacy).readiness, Readiness::Unhealthy);
    assert_eq!(probes.load(Ordering::SeqCst), 1);

    fixture.backend.processes.lock().unwrap().remove(&root.pid);
    let ended = inspect(liveness);
    assert_eq!(ended.process_status, ProcessStatus::Stopped);
    assert_eq!(
        fixture
            .registry
            .find(&id)
            .unwrap()
            .unwrap()
            .summary
            .process_status,
        ended.process_status
    );
    assert_eq!(probes.load(Ordering::SeqCst), 1);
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
        skip_readiness: false,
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
        after_offset: None,
        follow: false,
    }));
    match logs {
        Response::Logs {
            text, truncated, ..
        } => {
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
        after_offset: None,
        follow: false,
    }));
    match partial {
        Response::Logs {
            text, truncated, ..
        } => {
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
            skip_readiness: false,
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

#[test]
fn herdr_duplicate_os_candidates_and_missing_launch_metadata_never_restart() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let seed = fixture.managed("seed-identity");
    let pid = fixture.root(&seed).pid;
    let provider = fixture.herdr.as_ref().unwrap();
    let mut request = fixture.request("ambiguous-herdr");
    request.surface = SurfacePreference::Auto;
    fixture
        .backend
        .herdr_evidence
        .lock()
        .unwrap()
        .insert(pid, (request.argv.clone(), request.cwd.clone()));
    let candidate = ForegroundProcess {
        pid,
        name: "vite".into(),
        argv: Some(request.argv.clone()),
        argv0: None,
        cmdline: None,
        cwd: Some(request.cwd.clone()),
    };
    *provider.outcome.lock().unwrap() = Some(LaunchOutcome::Candidate {
        location: herdr_location(),
        shell_pid: Some(42),
        foreground: vec![candidate.clone(), candidate],
    });
    assert!(matches!(
        fixture.ensure(request),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    assert_eq!(provider.spawns.load(Ordering::SeqCst), 1);

    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    fixture.registry.fail_launch.store(true, Ordering::SeqCst);
    let mut request = fixture.request("missing-launch-herdr");
    request.surface = SurfacePreference::Auto;
    assert!(matches!(
        fixture.ensure(request.clone()),
        Response::Error {
            code: ErrorCode::StartFailed,
            ..
        }
    ));
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
    assert!(matches!(fixture.ensure(request), Response::Ensure(_)));
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .spawns
            .load(Ordering::SeqCst),
        2
    );
}

#[test]
fn herdr_uncertain_registry_failure_blocks_retry_and_unknown_pane_is_not_claimed_created() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.outcome.lock().unwrap() = Some(LaunchOutcome::CreatedUnsubmitted {
        resource: PendingResource {
            created_workspace: true,
            pane_creation_attempted: true,
            ..Default::default()
        },
        error: LaunchError::Probe(ProbeError::Timeout),
    });
    let mut request = fixture.request("unknown-pane-herdr");
    request.surface = SurfacePreference::Auto;
    assert!(matches!(
        fixture.ensure(request.clone()),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    let record = fixture
        .registry
        .get_record(&ServiceKey {
            project: request.project.clone(),
            domain: request.domain.clone(),
            service_name: request.service_name.clone(),
        })
        .unwrap()
        .unwrap();
    let surface = fixture
        .registry
        .get_launch(&record.summary.scope_id)
        .unwrap()
        .unwrap()
        .surface;
    assert!(!surface.created_pane && !surface.created_workspace);
    assert!(matches!(
        fixture.ensure(request),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    assert_eq!(provider.spawns.load(Ordering::SeqCst), 2);

    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    fixture.registry.fail_create.store(true, Ordering::SeqCst);
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.outcome.lock().unwrap() = Some(LaunchOutcome::SubmittedUnconfirmed {
        location: herdr_location(),
        error: LaunchError::IdentityUnverified,
    });
    let mut request = fixture.request("failed-create-herdr");
    request.surface = SurfacePreference::Auto;
    assert!(matches!(
        fixture.ensure(request.clone()),
        Response::Error {
            code: ErrorCode::StartFailed,
            ..
        }
    ));
    assert!(matches!(
        fixture.ensure(request),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    assert_eq!(provider.spawns.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
}

fn test_herdr_scope(fixture: &Fixture, name: &str) -> ScopeId {
    let mut request = fixture.request(name);
    request.surface = SurfacePreference::Auto;
    result(fixture.ensure(request)).scope.scope_id
}

fn stoppable_herdr_fixture(name: &str) -> (Fixture, ScopeId) {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let id = test_herdr_scope(&fixture, name);
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.stop_identity.lock().unwrap() = Some(fixture.root(&id));
    *provider.reconcile_outcome.lock().unwrap() = Some(matched_herdr(&fixture, &id));
    (fixture, id)
}

fn herdr_fixture_with_foreign_foreground() -> (Fixture, ScopeId) {
    let (fixture, id) = stoppable_herdr_fixture("herdr-foreign-foreground");
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.stop_scenario.lock().unwrap() = StopScenario::ForeignForeground;
    let mut outcome = matched_herdr(&fixture, &id);
    let ReconcileOutcome::Matched { foreground, .. } = &mut outcome else {
        panic!("預期 mock pane 可核對");
    };
    foreground[0].pid += 10000;
    *provider.reconcile_outcome.lock().unwrap() = Some(outcome);
    (fixture, id)
}

fn assert_herdr_stop_records_external_exit(fixture: &Fixture, id: &ScopeId) {
    let report = fixture.stop(id, false);
    assert_eq!(report.error, None);
    assert_eq!(report.scope.process_status, ProcessStatus::Stopped);
    assert!(report.cleanup.complete);
    assert_eq!(report.cleanup.attempts, 0);
    assert!(report.members.is_empty());
    let provider = fixture.herdr.as_ref().unwrap();
    assert_eq!(provider.stop_reads.load(Ordering::SeqCst), 0);
    assert_eq!(provider.stop_writes.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture
            .registry
            .find(id)
            .unwrap()
            .unwrap()
            .summary
            .process_status,
        ProcessStatus::Stopped
    );
    assert_eq!(
        fixture
            .registry
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.scope_id == *id && event.kind == "exited_external")
            .count(),
        1
    );
}

#[test]
fn herdr_stop_external_exit_leaves_foreign_pane_untouched() {
    let (fixture, id) = herdr_fixture_with_foreign_foreground();
    let root = fixture.root(&id);
    fixture.backend.processes.lock().unwrap().remove(&root.pid);
    assert_herdr_stop_records_external_exit(&fixture, &id);
}

#[test]
fn herdr_stop_reused_root_pid_records_external_exit() {
    let (fixture, id) = herdr_fixture_with_foreign_foreground();
    let mut replacement = fixture.root(&id);
    replacement.start_time += 1;
    fixture
        .backend
        .processes
        .lock()
        .unwrap()
        .insert(replacement.pid, replacement.clone());
    assert_herdr_stop_records_external_exit(&fixture, &id);
    assert_eq!(
        fixture
            .backend
            .processes
            .lock()
            .unwrap()
            .get(&replacement.pid),
        Some(&replacement)
    );
}

#[test]
fn herdr_stop_dry_run_external_exit_leaves_registry_unchanged() {
    let (fixture, id) = herdr_fixture_with_foreign_foreground();
    let root = fixture.root(&id);
    fixture.backend.processes.lock().unwrap().remove(&root.pid);
    let before = fixture.registry.find(&id).unwrap().unwrap().summary;
    assert_eq!(before.process_status, ProcessStatus::Running);
    let events = fixture.registry.events.lock().unwrap().len();
    let report = fixture.stop(&id, true);
    assert_eq!(report.error, None);
    assert_eq!(report.scope.process_status, ProcessStatus::Stopped);
    assert_eq!(report.cleanup.attempts, 0);
    assert!(!report.scope.stoppable());
    assert_eq!(
        report.unstoppable_reason.as_deref(),
        Some("原服務已由 OS 證實結束")
    );
    assert_eq!(fixture.registry.find(&id).unwrap().unwrap().summary, before);
    assert_eq!(fixture.registry.events.lock().unwrap().len(), events);
    let provider = fixture.herdr.as_ref().unwrap();
    assert_eq!(provider.stop_reads.load(Ordering::SeqCst), 0);
    assert_eq!(provider.stop_writes.load(Ordering::SeqCst), 0);
}

#[test]
fn herdr_stop_live_root_with_foreign_foreground_still_rejects() {
    let (fixture, id) = herdr_fixture_with_foreign_foreground();
    let report = fixture.stop(&id, false);
    assert_eq!(report.error.unwrap().code, ErrorCode::IdentityUnverified);
    assert_eq!(report.cleanup.attempts, 0);
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .stop_writes
            .load(Ordering::SeqCst),
        0
    );
    assert_eq!(
        fixture
            .registry
            .find(&id)
            .unwrap()
            .unwrap()
            .summary
            .process_status,
        ProcessStatus::Running
    );
}

#[test]
fn herdr_stop_preview_is_readonly_and_stoppable_is_transient() {
    use agent_proc_core::types::SurfaceStatus;
    let (fixture, id) = stoppable_herdr_fixture("herdr-preview");
    let provider = fixture.herdr.as_ref().unwrap();
    let mut scope = fixture.registry.find(&id).unwrap().unwrap().summary;
    scope.surface_status = SurfaceStatus::Unreachable;
    fixture.registry.save(&scope).unwrap();
    let events = fixture.registry.events.lock().unwrap().len();
    let preview = fixture.stop(&id, true);
    assert_eq!(preview.cleanup.attempts, 0);
    assert_eq!(preview.error, None);
    assert_eq!(preview.pane_candidate.as_deref(), Some("pane-test"));
    assert!(preview.scope.stoppable());
    assert_eq!(preview.scope.surface_status, SurfaceStatus::Active);
    assert_eq!(serde_json::to_value(&preview).unwrap()["stoppable"], true);
    assert_eq!(provider.stop_writes.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.registry.events.lock().unwrap().len(), events);
    let named = stopped(fixture.coordinator.handle(Request::Stop(StopRequest {
        target: ScopeTarget::Name {
            project: ProjectId("/project".into()),
            domain: ExecutionDomain("local".into()),
            service_name: "herdr-preview".into(),
        },
        dry_run: true,
        source: CallerSource::Cli,
    })));
    assert_eq!(named.scope.scope_id, id);
    assert_eq!(provider.stop_writes.load(Ordering::SeqCst), 0);
    assert!(
        !fixture
            .registry
            .find(&id)
            .unwrap()
            .unwrap()
            .summary
            .stoppable()
    );
    let detail = fixture.coordinator.handle(Request::Inspect(InspectRequest {
        target: ScopeTarget::Id {
            scope_id: id.clone(),
        },
        refresh: true,
        skip_readiness: false,
    }));
    let Response::Inspect(detail) = detail else {
        panic!("預期 inspect");
    };
    assert!(detail.summary.stoppable());
    assert!(
        !fixture
            .registry
            .find(&id)
            .unwrap()
            .unwrap()
            .summary
            .stoppable()
    );
    assert_eq!(fixture.stop(&id, false).cleanup.attempts, 1);
    let again = fixture.stop(&id, false);
    assert_eq!(again.cleanup.attempts, 0);
    assert!(again.cleanup.complete);
    assert_eq!(provider.stop_writes.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
}

#[test]
fn herdr_stop_close_lost_responses_and_remaining_are_distinct() {
    for (scenario, attempts, complete) in [
        (StopScenario::Close, 2, true),
        (StopScenario::LostInput, 2, true),
        (StopScenario::LostClose, 2, true),
        (StopScenario::Remaining, 2, false),
    ] {
        let (fixture, id) = stoppable_herdr_fixture("herdr-close");
        let provider = fixture.herdr.as_ref().unwrap();
        *provider.stop_scenario.lock().unwrap() = scenario;
        let report = fixture.stop(&id, false);
        assert_eq!(report.cleanup.attempts, attempts);
        assert_eq!(report.cleanup.complete, complete);
        assert_eq!(
            provider.stop_writes.load(Ordering::SeqCst),
            attempts as usize
        );
        assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
        if complete {
            assert_eq!(report.scope.process_status, ProcessStatus::Stopped);
            assert!(report.cleanup.remaining.is_empty());
        } else {
            assert_eq!(report.error.unwrap().code, ErrorCode::CleanupIncomplete);
            assert!(!report.cleanup.remaining.is_empty());
        }
    }
}

#[test]
fn herdr_stop_identity_races_and_policy_reject_without_close_or_backend_kill() {
    for (scenario, expected) in [
        (StopScenario::ChangedPane, ErrorCode::IdentityUnverified),
        (StopScenario::ReusedPid, ErrorCode::IdentityUnverified),
    ] {
        let (fixture, id) = stoppable_herdr_fixture("herdr-race");
        let provider = fixture.herdr.as_ref().unwrap();
        *provider.stop_scenario.lock().unwrap() = scenario;
        let report = fixture.stop(&id, false);
        assert_eq!(report.error.unwrap().code, expected);
        assert_eq!(report.cleanup.attempts, 1);
        assert_eq!(provider.stop_writes.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
    }
    let (fixture, id) = stoppable_herdr_fixture("herdr-unreadable");
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.stop_scenario.lock().unwrap() = StopScenario::Unreadable;
    let unreadable = fixture.stop(&id, false);
    assert_eq!(unreadable.error.unwrap().code, ErrorCode::CleanupIncomplete);
    assert_eq!(unreadable.cleanup.attempts, 1);
    assert_eq!(provider.stop_writes.load(Ordering::SeqCst), 1);
    for mode in [
        "observed",
        "not-dedicated",
        "lost-authority",
        "missing-terminal",
        "unreachable",
        "provider-down",
    ] {
        let (fixture, id) = stoppable_herdr_fixture(mode);
        let provider = fixture.herdr.as_ref().unwrap();
        if mode == "observed" {
            let mut record = fixture.registry.find(&id).unwrap().unwrap().summary;
            record.ownership = Ownership::Observed;
            fixture.registry.save(&record).unwrap();
        } else if matches!(
            mode,
            "not-dedicated" | "lost-authority" | "missing-terminal"
        ) {
            let mut launch = fixture.registry.get_launch(&id).unwrap().unwrap();
            match mode {
                "not-dedicated" => launch.surface.created_pane = false,
                "lost-authority" => launch.surface.stop_authority_lost = true,
                _ => launch.surface.terminal_id = None,
            }
            fixture.registry.save_launch(&launch).unwrap();
        } else if mode == "unreachable" {
            let mut scope = fixture.registry.find(&id).unwrap().unwrap().summary;
            scope.surface_status = agent_proc_core::types::SurfaceStatus::Unreachable;
            fixture.registry.save(&scope).unwrap();
            *provider.stop_scenario.lock().unwrap() = StopScenario::Unreachable;
        } else {
            *provider.stop_scenario.lock().unwrap() = StopScenario::Unreachable;
        }
        let report = fixture.stop(&id, false);
        assert_eq!(report.cleanup.attempts, 0);
        assert_eq!(provider.stop_writes.load(Ordering::SeqCst), 0);
        assert_eq!(
            report.error.unwrap().code,
            if matches!(mode, "unreachable" | "provider-down") {
                ErrorCode::SurfaceUnreachable
            } else {
                ErrorCode::PolicyDenied
            }
        );
    }
}

#[test]
fn pending_herdr_scope_cannot_be_stopped_to_clear_gate() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.outcome.lock().unwrap() = Some(LaunchOutcome::SubmittedUnconfirmed {
        location: herdr_location(),
        error: LaunchError::IdentityUnverified,
    });
    let mut request = fixture.request("herdr-pending-stop");
    request.surface = SurfacePreference::Herdr;
    assert!(matches!(
        fixture.ensure(request.clone()),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    let key = ServiceKey {
        project: request.project,
        domain: request.domain,
        service_name: request.service_name,
    };
    let id = fixture
        .registry
        .pending_for_key(&key)
        .unwrap()
        .unwrap()
        .scope_id;
    assert!(matches!(
        fixture.coordinator.handle(Request::Stop(StopRequest {
            target: ScopeTarget::Id { scope_id: id },
            dry_run: false,
            source: CallerSource::Cli,
        })),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    assert!(fixture.registry.pending_for_key(&key).unwrap().is_some());
    assert_eq!(provider.stop_writes.load(Ordering::SeqCst), 0);
}

#[test]
fn herdr_stop_prewrite_registry_failure_never_sends_keys() {
    let (fixture, id) = stoppable_herdr_fixture("herdr-save-failed");
    fixture.registry.fail_save.store(true, Ordering::SeqCst);
    let report = fixture.stop(&id, false);
    assert_eq!(report.cleanup.attempts, 0);
    assert_eq!(report.error.unwrap().code, ErrorCode::IdentityUnverified);
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .stop_writes
            .load(Ordering::SeqCst),
        0
    );
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
}

fn refresh_scope(fixture: &Fixture, id: &ScopeId) -> ScopeSummary {
    let Response::Inspect(detail) = fixture.coordinator.handle(Request::Inspect(InspectRequest {
        target: ScopeTarget::Id {
            scope_id: id.clone(),
        },
        refresh: true,
        skip_readiness: false,
    })) else {
        panic!("預期 inspect 回應");
    };
    detail.summary.clone()
}

fn matched_herdr(fixture: &Fixture, id: &ScopeId) -> ReconcileOutcome {
    let identity = fixture.root(id);
    ReconcileOutcome::Matched {
        location: herdr_location(),
        foreground: vec![ForegroundProcess {
            pid: identity.pid,
            name: "vite".into(),
            argv: Some(vec!["vite".into(), "--token=private".into()]),
            argv0: None,
            cmdline: None,
            cwd: Some(fixture.directory.to_string_lossy().into_owned()),
        }],
    }
}

#[test]
fn background_reconcile_and_inspect_only_audit_surface_transitions() {
    use agent_proc_core::types::SurfaceStatus;
    use agent_proc_surface_herdr::ReadonlyError;

    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let id = test_herdr_scope(&fixture, "periodic");
    let provider = fixture.herdr.as_ref().unwrap();
    let details = || {
        fixture
            .registry
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.scope_id == id && event.kind == "herdr_surface_changed")
            .map(|event| event.details.clone())
            .collect::<Vec<_>>()
    };
    for failure in [
        ReadonlyError::InvalidReconcilePane,
        ReadonlyError::InvalidReconcileProcessInfo,
    ] {
        *provider.reconcile_outcome.lock().unwrap() = Some(ReconcileOutcome::Unreachable(failure));
        fixture.coordinator.reconcile_known().unwrap();
        assert_eq!(
            refresh_scope(&fixture, &id).surface_status,
            SurfaceStatus::Unreachable
        );
    }
    assert_eq!(details(), ["pane_get_invalid"]);

    *provider.reconcile_outcome.lock().unwrap() = Some(matched_herdr(&fixture, &id));
    assert_eq!(
        refresh_scope(&fixture, &id).surface_status,
        SurfaceStatus::Active
    );
    fixture.coordinator.reconcile_known().unwrap();

    *provider.reconcile_outcome.lock().unwrap() =
        Some(ReconcileOutcome::Unreachable(ReadonlyError::Incompatible));
    fixture.coordinator.reconcile_known().unwrap();
    fixture.coordinator.reconcile_known().unwrap();
    assert_eq!(
        details(),
        ["pane_get_invalid", "surface_recovered", "snapshot_invalid"]
    );
    assert_eq!(
        fixture
            .registry
            .find(&id)
            .unwrap()
            .unwrap()
            .summary
            .process_status,
        ProcessStatus::Running
    );
}

#[test]
fn herdr_disconnect_reconnect_terminal_change_and_external_exit_keep_independent_evidence() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let id = test_herdr_scope(&fixture, "reconnect");
    let provider = fixture.herdr.as_ref().unwrap();
    let disconnected = refresh_scope(&fixture, &id);
    assert_eq!(disconnected.process_status, ProcessStatus::Running);
    assert_eq!(
        disconnected.surface_status,
        agent_proc_core::types::SurfaceStatus::Unreachable
    );
    assert_eq!(disconnected.readiness, Readiness::Unknown);
    *provider.reconcile_outcome.lock().unwrap() = Some(ReconcileOutcome::Gone);
    let gone = refresh_scope(&fixture, &id);
    assert_eq!(gone.process_status, ProcessStatus::Running);
    assert_eq!(
        gone.surface_status,
        agent_proc_core::types::SurfaceStatus::Gone
    );
    *provider.reconcile_outcome.lock().unwrap() = Some(ReconcileOutcome::Ambiguous);
    let unverified = refresh_scope(&fixture, &id);
    assert_eq!(unverified.process_status, ProcessStatus::Running);
    assert_eq!(
        unverified.surface_status,
        agent_proc_core::types::SurfaceStatus::Unreachable
    );
    assert!(!unverified.stoppable());
    *provider.reconcile_outcome.lock().unwrap() = Some(matched_herdr(&fixture, &id));
    let restored = refresh_scope(&fixture, &id);
    assert_eq!(
        restored.surface_status,
        agent_proc_core::types::SurfaceStatus::Active
    );
    assert_eq!(restored.process_status, ProcessStatus::Running);
    *provider.reconcile_outcome.lock().unwrap() = Some(ReconcileOutcome::TerminalChanged);
    fixture
        .backend
        .unreadable_identity
        .store(true, Ordering::SeqCst);
    let unknown = refresh_scope(&fixture, &id);
    assert_eq!(unknown.process_status, ProcessStatus::Unknown);
    assert_eq!(
        unknown.surface_status,
        agent_proc_core::types::SurfaceStatus::Gone
    );
    assert!(
        fixture
            .registry
            .get_launch(&id)
            .unwrap()
            .unwrap()
            .surface
            .stop_authority_lost
    );
    fixture
        .backend
        .unreadable_identity
        .store(false, Ordering::SeqCst);
    *provider.reconcile_outcome.lock().unwrap() = Some(matched_herdr(&fixture, &id));
    assert_eq!(
        refresh_scope(&fixture, &id).surface_status,
        agent_proc_core::types::SurfaceStatus::Active
    );
    assert!(
        fixture
            .registry
            .get_launch(&id)
            .unwrap()
            .unwrap()
            .surface
            .stop_authority_lost
    );
    *provider.reconcile_outcome.lock().unwrap() = Some(ReconcileOutcome::TerminalChanged);
    fixture
        .backend
        .processes
        .lock()
        .unwrap()
        .remove(&fixture.root(&id).pid);
    let stopped = refresh_scope(&fixture, &id);
    assert_eq!(stopped.process_status, ProcessStatus::Stopped);
    assert_eq!(stopped.readiness, Readiness::Unknown);
    assert!(stopped.actual_port.is_none());
    assert_eq!(
        fixture
            .registry
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.kind == "exited_external")
            .count(),
        1
    );
    *provider.reconcile_outcome.lock().unwrap() = Some(matched_herdr(&fixture, &id));
    assert!(
        fixture
            .registry
            .get_launch(&id)
            .unwrap()
            .unwrap()
            .surface
            .stop_authority_lost
    );
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
}

#[test]
fn pending_unique_verified_original_is_recovered_without_resubmission() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.outcome.lock().unwrap() = Some(LaunchOutcome::SubmittedUnconfirmed {
        location: herdr_location(),
        error: LaunchError::IdentityUnverified,
    });
    let mut request = fixture.request("pending-verified");
    request.surface = SurfacePreference::Herdr;
    assert!(matches!(
        fixture.ensure(request.clone()),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    let key = ServiceKey {
        project: request.project.clone(),
        domain: request.domain.clone(),
        service_name: request.service_name.clone(),
    };
    let pending = fixture.registry.pending_for_key(&key).unwrap().unwrap();
    let process = fixture
        .backend
        .spawn(&SpawnRequest {
            service_key: key.clone(),
            argv: request.argv.clone(),
            cwd: request.cwd.clone(),
            log_path: "fake".into(),
        })
        .unwrap();
    fixture.backend.herdr_evidence.lock().unwrap().insert(
        process.identity.pid,
        (request.argv.clone(), request.cwd.clone()),
    );
    let candidate = ForegroundProcess {
        pid: process.identity.pid,
        name: "vite".into(),
        argv: Some(request.argv.clone()),
        cwd: Some(request.cwd.clone()),
        argv0: None,
        cmdline: None,
    };
    *provider.reconcile_outcome.lock().unwrap() = Some(ReconcileOutcome::Matched {
        location: herdr_location(),
        foreground: vec![candidate.clone(), candidate],
    });
    assert!(matches!(
        fixture.ensure(request.clone()),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    assert!(fixture.registry.pending_for_key(&key).unwrap().is_some());
    *provider.reconcile_outcome.lock().unwrap() = Some(ReconcileOutcome::Matched {
        location: herdr_location(),
        foreground: vec![ForegroundProcess {
            pid: process.identity.pid,
            name: "vite".into(),
            argv: Some(request.argv.clone()),
            cwd: Some(request.cwd.clone()),
            argv0: None,
            cmdline: None,
        }],
    });
    assert!(matches!(fixture.ensure(request), Response::Ensure(_)));
    assert!(fixture.registry.pending_for_key(&key).unwrap().is_none());
    assert_eq!(
        fixture
            .registry
            .get_launch(&pending.scope_id)
            .unwrap()
            .unwrap()
            .root_pid,
        Some(process.identity.pid)
    );
    assert_eq!(provider.spawns.load(Ordering::SeqCst), 1);
}

#[test]
fn periodic_reconcile_can_be_disabled_and_shutdown_wakes_worker() {
    use agent_proc_daemon::coordinator::reconcile_interval;
    assert_eq!(reconcile_interval(None).unwrap(), 15);
    assert_eq!(reconcile_interval(Some("0")).unwrap(), 0);
    assert_eq!(reconcile_interval(Some("3600")).unwrap(), 3600);
    for invalid in ["", "-1", "+1", "1.5", "3601", " 15", "１２"] {
        assert!(reconcile_interval(Some(invalid)).is_err());
    }
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let id = test_herdr_scope(&fixture, "periodic");
    let provider = fixture.herdr.as_ref().unwrap().clone();
    let build = |interval| {
        Arc::new(
            Coordinator::new(
                fixture.registry.clone(),
                fixture.backend.clone(),
                Arc::new(Observer(fixture.backend.clone())),
                fixture.enumerator.clone(),
                Arc::new(Paths),
                fixture.health.clone(),
                fixture.ports.clone(),
                fixture.directory.clone(),
                Arc::new(TestClock),
                Arc::new(Ids(AtomicUsize::new(100))),
            )
            .with_placement(PlacementEngine::new(provider.clone()))
            .with_reconcile_interval(interval),
        )
    };
    let disabled = build(0);
    disabled.clone().start_background();
    thread::sleep(Duration::from_millis(30));
    assert_eq!(provider.reconcile_calls.load(Ordering::SeqCst), 0);
    let Response::Inspect(_) = disabled.handle(Request::Inspect(InspectRequest {
        target: ScopeTarget::Id { scope_id: id },
        refresh: true,
        skip_readiness: false,
    })) else {
        panic!("預期 inspect");
    };
    assert!(provider.reconcile_calls.load(Ordering::SeqCst) > 0);
    disabled.stop_background();
    let active = build(1);
    let previous = provider.reconcile_calls.load(Ordering::SeqCst);
    active.clone().start_background();
    thread::sleep(Duration::from_millis(1050));
    assert!(provider.reconcile_calls.load(Ordering::SeqCst) > previous);
    let start = Instant::now();
    active.stop_background();
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(fixture.backend.terminations.load(Ordering::SeqCst), 0);
}

#[test]
fn herdr_shell_only_exit_pid_reuse_and_missing_evidence_are_distinct() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let id = test_herdr_scope(&fixture, "shell-only");
    let root = fixture.root(&id);
    assert_eq!(
        refresh_scope(&fixture, &id).process_status,
        ProcessStatus::Running
    );
    fixture
        .backend
        .unreadable_identity
        .store(true, Ordering::SeqCst);
    let unknown = refresh_scope(&fixture, &id);
    assert_eq!(unknown.process_status, ProcessStatus::Unknown);
    assert_eq!(unknown.readiness, Readiness::Unknown);
    fixture
        .backend
        .unreadable_identity
        .store(false, Ordering::SeqCst);
    fixture.backend.processes.lock().unwrap().remove(&root.pid);
    let stopped = refresh_scope(&fixture, &id);
    assert_eq!(stopped.process_status, ProcessStatus::Stopped);
    assert_eq!(stopped.readiness, Readiness::Unknown);
    assert_eq!(stopped.actual_port, None);
    assert!(!stopped.stoppable());
    assert_eq!(
        fixture
            .herdr
            .as_ref()
            .unwrap()
            .spawns
            .load(Ordering::SeqCst),
        1
    );

    let other = test_herdr_scope(&fixture, "pid-reused");
    let root = fixture.root(&other);
    let mut changed = root.clone();
    changed.start_time += 1;
    fixture
        .backend
        .processes
        .lock()
        .unwrap()
        .insert(root.pid, changed);
    assert_eq!(
        refresh_scope(&fixture, &other).process_status,
        ProcessStatus::Stopped
    );
}

#[test]
fn herdr_owner_must_be_verified_and_rechecked_after_health() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let id = test_herdr_scope(&fixture, "owner-check");
    *fixture
        .herdr
        .as_ref()
        .unwrap()
        .reconcile_outcome
        .lock()
        .unwrap() = Some(matched_herdr(&fixture, &id));
    let root = fixture.root(&id);
    let mut summary = fixture.registry.find(&id).unwrap().unwrap().summary;
    summary.declared_port = Some(5173);
    fixture.registry.save(&summary).unwrap();
    fixture.ports.1.store(true, Ordering::SeqCst);
    let pending = refresh_scope(&fixture, &id);
    assert_eq!(pending.readiness, Readiness::Pending);
    assert_eq!(pending.actual_port, None);
    assert_eq!(
        pending.readiness_reason.as_deref(),
        Some("port_ownership_unverified")
    );
    assert!(
        fixture
            .registry
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.kind == "port_ownership_unverified")
    );
    fixture.ports.1.store(false, Ordering::SeqCst);
    fixture.ports.2.store(true, Ordering::SeqCst);
    let unavailable = refresh_scope(&fixture, &id);
    assert_eq!(
        unavailable.readiness_reason.as_deref(),
        Some("port_ownership_unverified")
    );
    fixture.ports.2.store(false, Ordering::SeqCst);
    fixture.ports.0.lock().unwrap().insert(5173, root.pid + 99);
    let conflict = refresh_scope(&fixture, &id);
    assert_eq!(conflict.actual_port, None);
    assert_eq!(conflict.readiness, Readiness::Pending);
    fixture.ports.0.lock().unwrap().insert(5173, root.pid);
    let owner = fixture.ports.clone();
    *fixture.health.1.lock().unwrap() = Some(Box::new(move || {
        owner.0.lock().unwrap().insert(5173, 9999);
    }));
    let taken = refresh_scope(&fixture, &id);
    assert_ne!(taken.readiness, Readiness::Ready);
    assert_eq!(taken.actual_port, None);
    *fixture.health.1.lock().unwrap() = None;
    fixture.ports.0.lock().unwrap().insert(5173, root.pid);
    let ready = refresh_scope(&fixture, &id);
    assert_eq!(ready.readiness, Readiness::Ready);
    assert_eq!(ready.readiness_reason, None);
    assert_eq!(ready.actual_port, Some(5173));
    assert!(!ready.stoppable());
    let mut reused = fixture.request("owner-check");
    reused.surface = SurfacePreference::Auto;
    reused.declared_port = Some(5173);
    assert_eq!(
        result(fixture.ensure(reused)).scope.readiness,
        Readiness::Ready
    );
    let Response::List { scopes } = fixture.coordinator.handle(Request::List(ListRequest {
        project: None,
        refresh: true,
    })) else {
        panic!("預期 list");
    };
    assert_eq!(
        scopes
            .iter()
            .find(|scope| scope.scope_id == id)
            .unwrap()
            .readiness,
        Readiness::Ready
    );
}

#[test]
fn herdr_logs_require_live_dedicated_pane_and_bound_redacted_output() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let id = test_herdr_scope(&fixture, "pane-logs");
    let provider = fixture.herdr.as_ref().unwrap();
    *provider.log_text.lock().unwrap() = "prefix\n--token=private\n最後一行\n".into();
    let request = LogsRequest {
        target: ScopeTarget::Id {
            scope_id: id.clone(),
        },
        max_lines: 2,
        max_bytes: 64,
        after_offset: None,
        follow: false,
    };
    let Response::Logs { text, source, .. } =
        fixture.coordinator.handle(Request::Logs(request.clone()))
    else {
        panic!("預期 pane 日誌");
    };
    assert_eq!(source, Some(agent_proc_core::protocol::LogSource::Herdr));
    assert!(!text.contains("private"));
    assert!(!text.contains("prefix"));
    provider.log_error.store(true, Ordering::SeqCst);
    assert!(
        matches!(fixture.coordinator.handle(Request::Logs(request.clone())), Response::Error { code: ErrorCode::SurfaceUnreachable, message, .. } if !message.contains("private"))
    );
    assert_eq!(
        fixture
            .registry
            .find(&id)
            .unwrap()
            .unwrap()
            .summary
            .process_status,
        ProcessStatus::Running
    );
    provider.log_error.store(false, Ordering::SeqCst);
    let mut launch = fixture.registry.get_launch(&id).unwrap().unwrap();
    launch.surface.created_pane = false;
    fixture.registry.save_launch(&launch).unwrap();
    let calls = provider.read_calls.load(Ordering::SeqCst);
    assert!(matches!(
        fixture.coordinator.handle(Request::Logs(request.clone())),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    assert_eq!(provider.read_calls.load(Ordering::SeqCst), calls);
    launch.surface.created_pane = true;
    fixture.registry.save_launch(&launch).unwrap();
    fixture
        .backend
        .processes
        .lock()
        .unwrap()
        .remove(&fixture.root(&id).pid);
    assert!(matches!(
        fixture.coordinator.handle(Request::Logs(request)),
        Response::Error {
            code: ErrorCode::IdentityUnverified,
            ..
        }
    ));
    assert_eq!(provider.read_calls.load(Ordering::SeqCst), calls);
}

#[test]
fn herdr_discovery_uses_client_target_and_timeout_does_not_hide_os_candidates() {
    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let provider = fixture.herdr.as_ref().unwrap();
    let seed = fixture.managed("seed-discovery");
    let root = fixture.root(&seed);
    let mut request = fixture.request("external-candidate");
    request.project = ProjectId(fixture.directory.to_string_lossy().into_owned());
    request.project_root = request.project.0.clone();
    request.surface = SurfacePreference::Auto;
    request.herdr_target = HerdrTarget::Session("selected".into());
    fixture
        .backend
        .herdr_evidence
        .lock()
        .unwrap()
        .insert(root.pid, (request.argv.clone(), request.cwd.clone()));
    fixture.enumerator.0.lock().unwrap().push(ProcessCandidate {
        domain: request.domain.clone(),
        pid: root.pid,
        source: CandidateSource::Process,
        name: Some(request.service_name.clone()),
        port: None,
    });
    provider.candidates.lock().unwrap().push(ProcessCandidate {
        domain: request.domain.clone(),
        pid: root.pid,
        source: CandidateSource::Herdr,
        name: Some(request.service_name.clone()),
        port: None,
    });
    let response = result(fixture.ensure(request.clone()));
    assert_eq!(
        response.scope.ownership,
        agent_proc_core::types::Ownership::Observed
    );
    assert!(!response.scope.stoppable());
    assert_eq!(
        provider.discovery_targets.lock().unwrap().as_slice(),
        &[request.herdr_target]
    );
    assert_eq!(provider.spawns.load(Ordering::SeqCst), 0);

    let fixture = Fixture::with_test_herdr(Duration::from_secs(2), Some(true));
    let provider = fixture.herdr.as_ref().unwrap();
    let seed = fixture.managed("seed-timeout");
    let root = fixture.root(&seed);
    let mut request = fixture.request("external-timeout");
    request.project = ProjectId(fixture.directory.to_string_lossy().into_owned());
    request.project_root = request.project.0.clone();
    request.surface = SurfacePreference::Auto;
    fixture
        .backend
        .herdr_evidence
        .lock()
        .unwrap()
        .insert(root.pid, (request.argv.clone(), request.cwd.clone()));
    fixture.enumerator.0.lock().unwrap().push(ProcessCandidate {
        domain: request.domain.clone(),
        pid: root.pid,
        source: CandidateSource::Process,
        name: Some(request.service_name.clone()),
        port: None,
    });
    provider.discovery_error.store(true, Ordering::SeqCst);
    assert_eq!(
        result(fixture.ensure(request)).scope.ownership,
        agent_proc_core::types::Ownership::Observed
    );
    assert_eq!(provider.discovery_calls.load(Ordering::SeqCst), 1);
}
