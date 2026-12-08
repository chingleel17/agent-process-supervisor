//! ServiceKey 為單位的啟動協調與唯讀查詢。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use agent_proc_core::discovery::{
    CandidateEnumerator, ClassifiedCandidate, Discovery, DiscoveryResult, MatchCriterion,
    ProjectPaths, exact_argv_with_resolved_executable, observed_argv_fingerprint,
};
use agent_proc_core::error::{CoreError, ErrorCode};
use agent_proc_core::evidence::{Evidence, MissingReason};
use agent_proc_core::fingerprint::fingerprint_argv;
use agent_proc_core::project::{OsProjectFileSystem, ProjectResolver};
use agent_proc_core::protocol::{
    DiscoverRequest, DiscoveredProcess, EnsureRequest, InspectRequest, LaunchMode,
    LaunchRequestSummary, ListRequest, LogSource, LogsRequest, ProcessMember, Request,
    RequestHandler, ResolvePendingRequest, ResolvePendingResponse, Response, ScopeDetail,
    ScopeTarget, SurfacePreference, SurfaceReport, SurfacesRequest,
};
use agent_proc_core::readiness::{ReadinessBasis, ReadinessResult};
use agent_proc_core::redact::{redact_argv, redact_text};
use agent_proc_core::surface::{HostSurfaceProvider, SurfaceKind, SurfaceReference, SurfaceSpawn};
use agent_proc_core::traits::{ProcessBackend, ProcessObserver, Registry, SpawnRequest};
use agent_proc_core::types::{
    BoundaryQuality, BoundaryReference, EnsureResponse, EnsureResult, ExecutionDomain,
    HerdrPending, HerdrPendingPhase, OwnerStatus, Ownership, PortConflictEvidence, ProcessIdentity,
    ProcessStatus, ProjectId, Readiness, ScopeEvent, ScopeId, ScopeLaunch, ScopeRecord,
    ScopeSummary, ServiceKey, SurfaceStatus,
};

use crate::managed_surface::{MAX_OUTPUT_BYTES, MAX_OUTPUT_LINES, ManagedSurface};
use crate::placement::{HerdrLaunchContext, Placement, PlacementEngine};
use agent_proc_surface_herdr::{
    ForegroundProcess, HERDR_IDENTITY_CONFIRM_TIMEOUT, HERDR_LAUNCH_TIMEOUT, LaunchError,
    LaunchLocation, LaunchOutcome, PendingResource, ReconcileOutcome, ReconcileRequest,
    WorkspaceIssue,
};

#[path = "log_retention.rs"]
pub(crate) mod log_retention;
#[path = "stop.rs"]
mod stop;

const LOCK_WAIT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const PROBE_INTERVAL: Duration = Duration::from_millis(100);

/// 探測器不可將 TCP 回應當作程序身分證據。
pub trait HealthProbe: Send + Sync {
    fn probe(&self, address: SocketAddr, timeout: Duration) -> ReadinessResult;
}

impl<C: agent_proc_core::readiness::ReadinessConnector + Send + Sync> HealthProbe
    for agent_proc_core::readiness::ReadinessProbe<C>
{
    fn probe(&self, address: SocketAddr, timeout: Duration) -> ReadinessResult {
        self.probe(address, timeout)
    }
}

/// 已盤點的 port 回傳監聽者 PID（無監聽者為 None）；缺失時不可推斷為空。
pub trait PortProbe: Send + Sync {
    fn owner(
        &self,
        domain: &ExecutionDomain,
        port: u16,
    ) -> Result<Evidence<Option<u32>>, CoreError>;
}

pub trait Clock: Send + Sync {
    fn now(&self) -> String;
}

pub trait ScopeIdGenerator: Send + Sync {
    fn next(&self) -> ScopeId;
}

pub struct Coordinator {
    registry: Arc<dyn Registry + Send + Sync>,
    backend: Arc<dyn ProcessBackend + Send + Sync>,
    observer: Arc<dyn ProcessObserver + Send + Sync>,
    enumerator: Arc<dyn CandidateEnumerator + Send + Sync>,
    paths: Arc<dyn ProjectPaths + Send + Sync>,
    health: Arc<dyn HealthProbe>,
    ports: Arc<dyn PortProbe>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn ScopeIdGenerator>,
    placement: PlacementEngine,
    log_root: PathBuf,
    log_retention: Option<log_retention::LogRetention>,
    locks: Mutex<HashMap<ServiceKey, Weak<Mutex<()>>>>,
    readiness: Mutex<HashMap<ScopeId, ReadinessResult>>,
    matched: Mutex<HashMap<ScopeId, Vec<MatchCriterion>>>,
    lock_wait: Duration,
    reconcile_interval: u64,
    health_interval: u64,
    background: Mutex<Option<BackgroundWorker>>,
}

struct BackgroundWorker {
    cancel: Arc<AtomicBool>,
    wake: mpsc::Sender<()>,
    handle: thread::JoinHandle<()>,
}

enum ReuseOutcome {
    Existing,
    Unhealthy,
    PortConflict { port: u16, listener_pid: u32 },
}

impl ReuseOutcome {
    fn response(self, scope: ScopeSummary) -> Response {
        let (result, port_conflict) = match self {
            Self::Existing => (EnsureResult::ReusedExisting, None),
            Self::Unhealthy => (EnsureResult::ReusedUnhealthy, None),
            Self::PortConflict { port, listener_pid } => (
                EnsureResult::PortConflict,
                Some(PortConflictEvidence {
                    execution_domain: scope.service_key.domain.clone(),
                    port,
                    listener_pid,
                }),
            ),
        };
        Response::Ensure(Box::new(EnsureResponse {
            result,
            scope,
            started_new_process: false,
            readiness_pending: false,
            surface_fallback_reason: None,
            port_conflict,
        }))
    }
}

/// 僅接受十進位 0..=3600；無效設定不啟動 daemon。
pub fn reconcile_interval(value: Option<&str>) -> Result<u64, CoreError> {
    let Some(value) = value else {
        return Ok(15);
    };
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(error(
            ErrorCode::InvalidRequest,
            "Herdr 校正週期須為 0..=3600 的十進位秒數",
        ));
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|value| *value <= 3600)
        .ok_or_else(|| {
            error(
                ErrorCode::InvalidRequest,
                "Herdr 校正週期須為 0..=3600 的十進位秒數",
            )
        })
}

pub fn reconcile_interval_from_env() -> Result<u64, CoreError> {
    interval_from_env("AGENT_PROC_HERDR_RECONCILE_INTERVAL_SECONDS")
}

pub fn health_interval_from_env() -> Result<u64, CoreError> {
    interval_from_env("AGENT_PROC_HEALTH_INTERVAL_SECONDS")
}

fn interval_from_env(name: &str) -> Result<u64, CoreError> {
    match std::env::var(name) {
        Ok(value) => reconcile_interval(Some(&value)),
        Err(std::env::VarError::NotPresent) => reconcile_interval(None),
        Err(std::env::VarError::NotUnicode(_)) => reconcile_interval(Some("invalid")),
    }
    .map_err(|_| {
        error(
            ErrorCode::InvalidRequest,
            format!("{name} 須為 0..=3600 的十進位秒數"),
        )
    })
}

impl Coordinator {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        registry: Arc<dyn Registry + Send + Sync>,
        backend: Arc<dyn ProcessBackend + Send + Sync>,
        observer: Arc<dyn ProcessObserver + Send + Sync>,
        enumerator: Arc<dyn CandidateEnumerator + Send + Sync>,
        paths: Arc<dyn ProjectPaths + Send + Sync>,
        health: Arc<dyn HealthProbe>,
        ports: Arc<dyn PortProbe>,
        log_root: PathBuf,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn ScopeIdGenerator>,
    ) -> Self {
        Self {
            registry,
            backend,
            observer,
            enumerator,
            paths,
            health,
            ports,
            clock,
            ids,
            placement: PlacementEngine::default(),
            log_root,
            log_retention: None,
            locks: Mutex::new(HashMap::new()),
            readiness: Mutex::new(HashMap::new()),
            matched: Mutex::new(HashMap::new()),
            lock_wait: LOCK_WAIT,
            reconcile_interval: 0,
            health_interval: 0,
            background: Mutex::new(None),
        }
    }

    /// 供嵌入端依整體 IPC 期限調整同鍵等待上限。
    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    pub fn with_placement(mut self, placement: PlacementEngine) -> Self {
        self.placement = placement;
        self
    }

    pub fn with_reconcile_interval(mut self, seconds: u64) -> Self {
        self.reconcile_interval = seconds;
        self
    }

    pub fn with_health_interval(mut self, seconds: u64) -> Self {
        self.health_interval = seconds;
        self
    }

    pub(crate) fn with_log_retention(mut self, policy: log_retention::LogRetention) -> Self {
        self.log_retention = Some(policy);
        self
    }

    /// 校正已登錄的 Herdr scope；單鍵繁忙時略過，不阻塞其他鍵。
    pub fn reconcile_known(&self) -> Result<(), CoreError> {
        self.reconcile_known_while(true, false, false, || false)
    }

    fn reconcile_known_while(
        &self,
        herdr: bool,
        managed: bool,
        startup: bool,
        cancelled: impl Fn() -> bool,
    ) -> Result<(), CoreError> {
        let mut first_error = None;
        for scope in self.registry.list(None)? {
            if cancelled() {
                break;
            }
            let is_herdr = scope.host_surface == "herdr";
            if scope.service_key.domain.0 != "local"
                || (startup && scope.process_status != ProcessStatus::Unknown)
                || !(is_herdr && herdr || scope.host_surface == "managed" && managed)
                || matches!(
                    scope.process_status,
                    ProcessStatus::ReleasedUnverified
                        | ProcessStatus::Failed
                        | ProcessStatus::Stopped
                )
            {
                continue;
            }
            if let Err(cause) = self.reconcile_one(&scope, startup) {
                first_error.get_or_insert(cause);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn reconcile_one(&self, scope: &ScopeSummary, startup: bool) -> Result<(), CoreError> {
        let mutex = self.service_mutex(&scope.service_key)?;
        let Ok(_guard) = mutex.try_lock() else {
            return Ok(());
        };
        let Some(mut record) = self.registry.find(&scope.scope_id)? else {
            return Ok(());
        };
        // 列舉後、取得同鍵鎖前，scope 可能已被停止或結案。
        let status = record.summary.process_status;
        if matches!(
            status,
            ProcessStatus::ReleasedUnverified | ProcessStatus::Failed | ProcessStatus::Stopped
        ) || (startup && status != ProcessStatus::Unknown)
        {
            return Ok(());
        }
        if record.summary.host_surface != "herdr" {
            return self.check_known_process(&mut record);
        }
        if let Some(pending) = self.registry.pending_for_scope(&scope.scope_id)?
            && (pending.phase.no_input_proven() || self.reconcile_pending(&pending)?)
        {
            return Ok(());
        }
        self.verify(&mut record)?;
        Ok(())
    }

    fn check_known_process(&self, record: &mut ScopeRecord) -> Result<(), CoreError> {
        let scope = &record.summary;
        let launch = self.registry.get_launch(&scope.scope_id)?;
        let Some((pid, start)) = launch
            .and_then(|entry| entry.root_pid)
            .zip(record.pid_start_time)
        else {
            return Ok(());
        };
        let domain = &scope.service_key.domain;
        if scope.process_status == ProcessStatus::Running
            && self
                .observer
                .inspect(domain, pid)
                .ok()
                .flatten()
                .is_some_and(|identity| {
                    identity.pid == pid
                        && identity.domain == *domain
                        && identity.start_time == start
                })
        {
            record.summary.last_verified = Some(self.clock.now());
        } else if self.verify_os(record).is_err() {
            record.summary.process_status = ProcessStatus::Unknown;
            record.summary.boundary_verified = false;
            record.summary.readiness = Readiness::Unknown;
            record.summary.last_verified = Some(self.clock.now());
        }
        self.registry.save(&record.summary)
    }

    fn ensure(&self, request: &EnsureRequest) -> Result<Response, CoreError> {
        if request.argv.is_empty() {
            return Err(error(ErrorCode::InvalidRequest, "啟動命令不得為空"));
        }
        // ProjectId 是正規化後的識別（Windows 會轉小寫與正斜線），與 project_root 的
        // 原始路徑表示不同；兩者皆須存在，比對由 discovery 以 canonical 路徑進行。
        if request.service_name.is_empty()
            || request.project.0.is_empty()
            || request.project_root.is_empty()
        {
            return Err(error(ErrorCode::InvalidRequest, "服務名稱或專案識別不正確"));
        }
        let key = ServiceKey {
            project: request.project.clone(),
            domain: request.domain.clone(),
            service_name: request.service_name.clone(),
        };
        let mutex = self.service_mutex(&key)?;
        let _guard = self.operation_guard(&mutex, ErrorCode::StartFailed)?;
        self.ensure_locked(request, &key)
    }

    fn service_mutex(&self, key: &ServiceKey) -> Result<Arc<Mutex<()>>, CoreError> {
        Ok({
            let mut locks = self.locks.lock().map_err(lock_error)?;
            locks.retain(|_, lock| lock.strong_count() > 0);
            locks
                .entry(key.clone())
                .or_default()
                .upgrade()
                .unwrap_or_else(|| {
                    let mutex = Arc::new(Mutex::new(()));
                    locks.insert(key.clone(), Arc::downgrade(&mutex));
                    mutex
                })
        })
    }

    /// `timeout` 依呼叫情境決定逾時錯誤碼：啟動為 START_FAILED、停止為 STOP_TIMEOUT、
    /// 重新驗證為 IDENTITY_UNVERIFIED，避免把非啟動操作回報成啟動失敗。
    fn operation_guard<'a>(
        &self,
        mutex: &'a Mutex<()>,
        timeout: ErrorCode,
    ) -> Result<std::sync::MutexGuard<'a, ()>, CoreError> {
        let deadline = Instant::now() + self.lock_wait;
        loop {
            match mutex.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::Poisoned(_)) => return Err(lock_error(())),
                Err(std::sync::TryLockError::WouldBlock) if Instant::now() >= deadline => {
                    return Err(error(timeout, "等待同鍵服務操作逾時"));
                }
                Err(std::sync::TryLockError::WouldBlock) => thread::sleep(POLL_INTERVAL),
            }
        }
    }

    fn ensure_locked(
        &self,
        request: &EnsureRequest,
        key: &ServiceKey,
    ) -> Result<Response, CoreError> {
        if let Some(pending) = self.registry.pending_for_key(key)? {
            if pending.phase.no_input_proven() {
                self.registry.resolve_herdr(
                    &pending.scope_id,
                    pending.phase,
                    ProcessStatus::Failed,
                    &ScopeEvent {
                        scope_id: pending.scope_id.clone(),
                        kind: "herdr_pending_no_input".into(),
                        source: "daemon".into(),
                        details: "持久階段證明尚未提交 input".into(),
                    },
                )?;
            } else if !self.reconcile_pending(&pending)? {
                return Err(error(
                    ErrorCode::IdentityUnverified,
                    "Herdr 上次啟動狀態未驗證，不得重複啟動",
                ));
            }
        }
        // 明確要求 Herdr 必須先驗證 provider；auto 則在重用流程之後才決定落點。
        let explicit_herdr = if request.surface == SurfacePreference::Herdr {
            Some(self.placement.select(request)?)
        } else {
            None
        };
        let fingerprint = fingerprint_argv(&request.argv, windows_domain(key));
        if let Some(mut record) = self.registry.get_record(key)? {
            if record.summary.host_surface == "herdr"
                && matches!(
                    record.summary.process_status,
                    ProcessStatus::ReleasedUnverified | ProcessStatus::Failed
                )
            {
                // 人工解除不證明原服務已停止；後續仍走 discovery 去重。
            } else {
                let (alive, _) = self.verify(&mut record)?;
                if alive {
                    if request.mode == LaunchMode::Start || record.argv_fingerprint != fingerprint {
                        return Ok(conflict(record.summary, request));
                    }
                    let mut scope = record.summary;
                    let result = self.check_readiness(&mut scope, false, Duration::ZERO)?;
                    self.registry.save(&scope)?;
                    self.event(&scope.scope_id, "reused", "身分已重新驗證")?;
                    return Ok(result.response(scope));
                }
                self.registry.save(&record.summary)?;
                if record.summary.process_status == ProcessStatus::Unknown {
                    return Err(error(
                        ErrorCode::IdentityUnverified,
                        "既有服務邊界狀態不明，不另開同鍵程序",
                    ));
                }
            }
        }

        if request.mode == LaunchMode::Ensure {
            let discovery = Discovery::new(
                &EmptyRegistry,
                self.observer.as_ref(),
                self.enumerator.as_ref(),
                self.paths.as_ref(),
            );
            if let DiscoveryResult::Candidates { candidates } = discovery.discover_with_candidates(
                key,
                &request.argv,
                windows_domain(key),
                self.placement.discover(request, key),
            )? {
                if let Some(candidate) = candidates.iter().find(|candidate| candidate.reusable()) {
                    return self.observe_candidate(request, key, &fingerprint, candidate);
                }
                if candidates
                    .iter()
                    .any(|candidate| suspected_target(candidate, request))
                {
                    return Err(error(
                        ErrorCode::IdentityUnverified,
                        "疑似相同服務的程序缺少完整身分證據",
                    ));
                }
            }
        }

        if let Some(port) = request.declared_port
            && let Evidence::Present(Some(listener_pid)) = self.ports.owner(&key.domain, port)?
        {
            let mut scope = self.new_summary(key, request, Ownership::Suspected);
            scope.process_status = ProcessStatus::Unknown;
            scope.declared_port = Some(port);
            return Ok(ReuseOutcome::PortConflict { port, listener_pid }.response(scope));
        }

        let placement = match explicit_herdr {
            Some(placement) => placement,
            None => self.placement.select(request)?,
        };
        self.spawn(request, key, fingerprint, placement)
    }

    fn observe_candidate(
        &self,
        request: &EnsureRequest,
        key: &ServiceKey,
        fingerprint: &str,
        candidate: &ClassifiedCandidate,
    ) -> Result<Response, CoreError> {
        let mut scope = self.new_summary(key, request, Ownership::Observed);
        scope.process_status = ProcessStatus::Running;
        scope.actual_port = candidate.candidate.port;
        scope.port_drifted = scope.actual_port != scope.declared_port;
        scope.last_verified = Some(self.clock.now());
        let identity = match &candidate.evidence.identity {
            Evidence::Present(identity) => identity,
            Evidence::Missing(_) => {
                return Err(error(ErrorCode::IdentityUnverified, "程序身分缺失"));
            }
        };
        let record = ScopeRecord {
            summary: scope.clone(),
            argv_fingerprint: fingerprint.into(),
            pid_start_time: Some(identity.start_time),
        };
        self.registry.create(&record)?;
        let launch = ScopeLaunch {
            scope_id: scope.scope_id.clone(),
            argv_redacted: redact_argv(&request.argv),
            cwd: request.cwd.clone(),
            log_path: None,
            log_file_id: None,
            root_pid: Some(identity.pid),
            surface: surface(BoundaryQuality::Unverified),
        };
        if let Err(cause) = self
            .registry
            .save_launch(&launch)
            .and_then(|()| self.event(&scope.scope_id, "reused", "外部程序：唯讀重用"))
        {
            scope.process_status = ProcessStatus::Failed;
            let _ = self.registry.save(&scope);
            return Err(cause);
        }
        let result = self.check_readiness(&mut scope, false, Duration::ZERO)?;
        self.registry.save(&scope)?;
        self.matched
            .lock()
            .map_err(lock_error)?
            .insert(scope.scope_id.clone(), candidate.matched_by.clone());
        Ok(result.response(scope))
    }

    fn spawn(
        &self,
        request: &EnsureRequest,
        key: &ServiceKey,
        fingerprint: String,
        mut placement: Placement,
    ) -> Result<Response, CoreError> {
        let mut scope = self.new_summary(key, request, Ownership::Managed);
        let herdr = if placement.kind == SurfaceKind::Herdr {
            let launch_deadline = Instant::now() + HERDR_LAUNCH_TIMEOUT;
            let observer = Arc::clone(&self.observer);
            let paths = Arc::clone(&self.paths);
            let verification_request = request.clone();
            let context = HerdrLaunchContext {
                confirmation: Some((
                    launch_deadline,
                    Arc::new(move |foreground| {
                        Self::verify_herdr_candidate(
                            observer.as_ref(),
                            paths.as_ref(),
                            &verification_request,
                            foreground,
                        )
                    }),
                )),
                target: request.herdr_target.clone(),
                project: request.project.clone(),
                create_workspace: request.create_workspace,
                argv: request.argv.clone(),
                cwd: request.cwd.clone(),
            };
            let registry = Arc::clone(&self.registry);
            let pending_scope = scope.clone();
            let pending_request = request.clone();
            let pending_fingerprint = fingerprint.clone();
            let persistence_error = Arc::new(Mutex::new(None));
            let error_slot = Arc::clone(&persistence_error);
            let progress = Arc::new(move |phase, resource| {
                let result = reserve_herdr_stage(
                    registry.as_ref(),
                    &pending_scope,
                    &pending_request,
                    &pending_fingerprint,
                    phase,
                    &resource,
                );
                if let Err(cause) = result {
                    *error_slot.lock().map_err(|_| ())? = Some(cause);
                    return Err(());
                }
                Ok(())
            });
            let outcome = self.placement.launch_herdr(&context, progress);
            if let Some(cause) = persistence_error.lock().map_err(lock_error)?.take() {
                // 保留既有錯誤碼；資料庫原始訊息可能包含路徑，不向呼叫端回傳。
                return Err(error(cause.code, herdr_reason(LaunchError::Persistence)));
            }
            match outcome {
                LaunchOutcome::SafeFallback(reason)
                    if request.surface == SurfacePreference::Auto =>
                {
                    if self.registry.pending_for_key(key)?.is_some() {
                        return Err(error(
                            ErrorCode::IdentityUnverified,
                            "Herdr 操作已保留，不得改走 managed",
                        ));
                    }
                    placement.kind = SurfaceKind::Managed;
                    placement.fallback_reason = Some(herdr_reason(reason).into());
                    None
                }
                LaunchOutcome::SafeFallback(reason) => {
                    return Err(error(ErrorCode::SurfaceUnavailable, herdr_reason(reason)));
                }
                LaunchOutcome::CreatedUnsubmitted { error: reason, .. } => {
                    let message = if self.registry.pending_for_key(key)?.is_some() {
                        "Herdr pane 可能已建立，命令未確認提交；不可自動重試"
                    } else {
                        "Herdr 建立狀態未持久化；不可自動重試"
                    };
                    return Err(error(
                        ErrorCode::IdentityUnverified,
                        format!("{message}（{}）", herdr_reason(reason)),
                    ));
                }
                LaunchOutcome::SubmittedUnconfirmed { error: reason, .. } => {
                    return Err(error(
                        ErrorCode::IdentityUnverified,
                        format!(
                            "Herdr 命令可能已排入佇列，身分未驗證；不可自動重試（{}）",
                            herdr_reason(reason)
                        ),
                    ));
                }
                LaunchOutcome::Confirmed { location, identity } => Some((location, identity)),
                LaunchOutcome::Candidate {
                    location,
                    foreground,
                    ..
                } => {
                    // 僅提供候選的測試介接仍須重驗 OS，不將候選視為已確認身分。
                    let confirm_until =
                        Instant::now().min(launch_deadline) + HERDR_IDENTITY_CONFIRM_TIMEOUT;
                    let identity = loop {
                        if Instant::now() >= confirm_until {
                            break None;
                        }
                        if let Some(identity) = Self::verify_herdr_candidate(
                            self.observer.as_ref(),
                            self.paths.as_ref(),
                            request,
                            &foreground,
                        ) && Instant::now() < confirm_until
                        {
                            break Some(identity);
                        }
                        thread::sleep(
                            POLL_INTERVAL
                                .min(confirm_until.saturating_duration_since(Instant::now())),
                        );
                    };
                    let Some(identity) = identity else {
                        return Err(error(
                            ErrorCode::IdentityUnverified,
                            "Herdr 前景程序身分不足或不唯一；不可自動重試",
                        ));
                    };
                    Some((location, identity))
                }
            }
        } else {
            None
        };
        scope.host_surface = match placement.kind {
            SurfaceKind::Managed => "managed",
            SurfaceKind::Herdr => "herdr",
        }
        .into();
        let log_path = if placement.kind == SurfaceKind::Managed {
            let path = if self.log_retention.is_some() {
                log_retention::allocate(&self.log_root, &scope.scope_id.0).map_err(io_error)?
            } else {
                let directory = self.log_root.join(&scope.scope_id.0);
                fs::create_dir_all(&directory).map_err(io_error)?;
                directory.join(format!(
                    "{}.log",
                    self.clock.now().replace(['/', ':', '\\'], "-")
                ))
            };
            path.to_str()
                .ok_or_else(|| error(ErrorCode::StartFailed, "日誌路徑不是 UTF-8"))?
                .to_owned()
        } else {
            String::new()
        };
        let spawn_request = SpawnRequest {
            service_key: key.clone(),
            argv: request.argv.clone(),
            cwd: request.cwd.clone(),
            log_path: log_path.clone(),
        };
        let spawned = match placement.kind {
            SurfaceKind::Managed => {
                self.backend
                    .spawn(&spawn_request)
                    .map(|process| SurfaceSpawn {
                        surface: surface(process.boundary_quality),
                        process,
                    })
            }
            SurfaceKind::Herdr => {
                let (location, identity) = herdr.expect("已驗證 Herdr 候選");
                Ok(SurfaceSpawn {
                    process: agent_proc_core::traits::SpawnedProcess {
                        identity,
                        boundary: BoundaryReference::HerdrPane {
                            scope_id: scope.scope_id.0.clone(),
                        },
                        boundary_quality: BoundaryQuality::Degraded,
                        log_file_id: None,
                    },
                    surface: self.herdr_reference(request, &location),
                })
            }
        };
        let SurfaceSpawn {
            process,
            surface: reference,
        } = match spawned {
            Ok(spawned) => spawned,
            Err(cause) => {
                scope.process_status = ProcessStatus::Failed;
                self.registry.create(&ScopeRecord {
                    summary: scope,
                    argv_fingerprint: fingerprint,
                    pid_start_time: None,
                })?;
                return Err(cause);
            }
        };
        scope.process_status = ProcessStatus::Starting;
        scope.boundary_reference = Some(process.boundary.clone());
        scope.boundary_quality = process.boundary_quality;
        scope.boundary_verified = verified_boundary(&process.boundary, process.boundary_quality);
        scope.last_verified = Some(self.clock.now());
        let record = ScopeRecord {
            summary: scope.clone(),
            argv_fingerprint: fingerprint,
            pid_start_time: Some(process.identity.start_time),
        };
        let launch = ScopeLaunch {
            scope_id: scope.scope_id.clone(),
            argv_redacted: redact_argv(&request.argv),
            cwd: request.cwd.clone(),
            log_file_id: process.log_file_id,
            log_path: (placement.kind == SurfaceKind::Managed).then_some(log_path),
            root_pid: Some(process.identity.pid),
            surface: reference,
        };
        let registered = if placement.kind == SurfaceKind::Herdr {
            self.registry.complete_herdr(&record, &launch)
        } else {
            self.registry
                .create(&record)
                .and_then(|()| self.registry.save_launch(&launch))
                .and_then(|()| {
                    self.event(
                        &scope.scope_id,
                        "started",
                        if scope.boundary_verified {
                            "程序已啟動"
                        } else {
                            "程序已啟動；PERSISTENCE_UNVERIFIED：停止邊界未經驗證"
                        },
                    )
                })
        };
        if let Err(cause) = registered {
            if scope.boundary_verified {
                match placement.kind {
                    SurfaceKind::Managed => {
                        let _ = self.backend.terminate(&process.boundary, &process.identity);
                    }
                    SurfaceKind::Herdr => {
                        let _ = self
                            .placement
                            .terminate_herdr(&process.boundary, &process.identity);
                    }
                }
            }
            scope.process_status = if placement.kind == SurfaceKind::Herdr {
                ProcessStatus::Unknown
            } else {
                ProcessStatus::Failed
            };
            scope.boundary_verified = false;
            let _ = self.registry.save(&scope);
            return Err(if placement.kind == SurfaceKind::Herdr {
                error(
                    ErrorCode::IdentityUnverified,
                    "Herdr 服務可能已啟動但登錄未完成；不可自動重試",
                )
            } else {
                cause
            });
        }
        if placement.kind == SurfaceKind::Herdr {
            self.event(&scope.scope_id, "started", "程序已啟動；停止邊界未經驗證")?;
        }
        scope.process_status = ProcessStatus::Running;
        let readiness = self.check_readiness(
            &mut scope,
            true,
            Duration::from_millis(request.readiness_timeout_ms),
        );
        if let Err(cause) = self.registry.save(&scope) {
            return Err(if placement.kind == SurfaceKind::Herdr {
                error(
                    ErrorCode::IdentityUnverified,
                    "Herdr 服務可能已啟動但登錄未完成；不可自動重試",
                )
            } else {
                cause
            });
        }
        readiness?;
        Ok(Response::Ensure(Box::new(EnsureResponse {
            result: EnsureResult::Started,
            readiness_pending: scope.readiness == Readiness::Pending,
            scope,
            started_new_process: true,
            surface_fallback_reason: placement.fallback_reason,
            port_conflict: None,
        })))
    }

    fn herdr_reference(
        &self,
        request: &EnsureRequest,
        location: &LaunchLocation,
    ) -> SurfaceReference {
        SurfaceReference {
            kind: SurfaceKind::Herdr,
            workspace_id: Some(location.workspace_id.clone()),
            pane_id: Some(location.pane_id.clone()),
            boundary_quality: BoundaryQuality::Degraded,
            tab_id: Some(location.tab_id.clone()),
            terminal_id: Some(location.terminal_id.clone()),
            herdr_target: Some(request.herdr_target.clone()),
            created_workspace: location.created_workspace,
            created_pane: location.created_pane,
            stop_authority_lost: false,
        }
    }

    fn resolve_pending(&self, request: &ResolvePendingRequest) -> Result<Response, CoreError> {
        if !request.acknowledge_duplicate_risk {
            return Err(error(
                ErrorCode::InvalidRequest,
                "必須明確承認可能重複啟動的風險",
            ));
        }
        let pending = self
            .registry
            .pending_for_scope(&request.scope_id)?
            .ok_or_else(|| error(ErrorCode::InvalidRequest, "找不到指定 scope 的 pending"))?;
        let mutex = self.service_mutex(&pending.service_key)?;
        let _guard = self.operation_guard(&mutex, ErrorCode::IdentityUnverified)?;
        let pending = self
            .registry
            .pending_for_scope(&request.scope_id)?
            .ok_or_else(|| error(ErrorCode::InvalidRequest, "pending 已解除"))?;
        self.registry.resolve_herdr(
            &request.scope_id,
            pending.phase,
            ProcessStatus::ReleasedUnverified,
            &ScopeEvent {
                scope_id: request.scope_id.clone(),
                kind: "herdr_pending_manually_released".into(),
                source: match request.source {
                    agent_proc_core::protocol::CallerSource::Cli => "cli",
                    agent_proc_core::protocol::CallerSource::Tui => "tui",
                }
                .into(),
                details: "已承認可能重複啟動的風險；原服務未經驗證".into(),
            },
        )?;
        Ok(Response::ResolvePending(ResolvePendingResponse {
            scope_id: request.scope_id.clone(),
            resolution: "released_unverified".into(),
            previous_phase: pending.phase,
            process_status: ProcessStatus::ReleasedUnverified,
            stoppable: false,
            risk: "may_duplicate_launch".into(),
        }))
    }

    fn verify_herdr_candidate(
        observer: &dyn ProcessObserver,
        paths: &dyn ProjectPaths,
        request: &EnsureRequest,
        foreground: &[ForegroundProcess],
    ) -> Option<ProcessIdentity> {
        let cwd = paths.canonicalize(Path::new(&request.cwd)).ok()?;
        let windows = cfg!(windows) && request.domain.0 == "local";
        let mut matches = foreground.iter().filter_map(|candidate| {
            if candidate.argv.as_ref().is_some_and(|argv| {
                !exact_argv_with_resolved_executable(paths, &request.argv, argv, windows)
            }) || candidate.cwd.as_deref().is_some_and(|path| {
                paths.canonicalize(Path::new(path)).ok().as_deref() != Some(cwd.as_path())
            }) {
                return None;
            }
            let evidence = observer.observe(&request.domain, candidate.pid);
            let (
                Evidence::Present(pid),
                Evidence::Present(start_time),
                Evidence::Present(argv),
                Evidence::Present(path),
            ) = (
                evidence.pid,
                evidence.start_time,
                evidence.argv,
                evidence.cwd,
            )
            else {
                return None;
            };
            if pid != candidate.pid
                || !exact_argv_with_resolved_executable(paths, &request.argv, &argv, windows)
                || paths.canonicalize(Path::new(&path)).ok()? != cwd
            {
                return None;
            }
            let identity = ProcessIdentity {
                domain: request.domain.clone(),
                pid,
                start_time,
            };
            (observer.inspect(&request.domain, pid).ok()? == Some(identity.clone()))
                .then_some(identity)
        });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    /// 身分與邊界確認先於 readiness；不明狀態不得視為存活。
    pub(super) fn verify(
        &self,
        record: &mut ScopeRecord,
    ) -> Result<(bool, Option<ProcessIdentity>), CoreError> {
        let previous = record.summary.process_status;
        if record.summary.needs_remote_verification() {
            return Ok((false, None));
        }
        let previous_surface = record.summary.surface_status;
        let (alive, identity) = self.verify_os(record)?;
        if record.summary.host_surface != "herdr" {
            return Ok((alive, identity));
        }
        let Some(mut launch) = self.registry.get_launch(&record.summary.scope_id)? else {
            record.summary.surface_status = SurfaceStatus::Unreachable;
            return Ok((alive, identity));
        };
        let outcome = self.surface_reconcile(record, &launch);
        let reason = match outcome {
            ReconcileOutcome::Matched {
                location,
                foreground,
            } => {
                let matched_identity = self.unique_herdr_identity(record, &launch, &foreground);
                if alive && matched_identity == identity {
                    record.summary.surface_status = SurfaceStatus::Active;
                    launch.surface.workspace_id = Some(location.workspace_id);
                    launch.surface.tab_id = Some(location.tab_id);
                    launch.surface.pane_id = Some(location.pane_id);
                    None
                } else {
                    record.summary.surface_status = SurfaceStatus::Unreachable;
                    Some("service_identity_unverified")
                }
            }
            ReconcileOutcome::TerminalChanged => {
                launch.surface.stop_authority_lost = true;
                record.summary.surface_status = SurfaceStatus::Gone;
                Some("terminal_changed")
            }
            ReconcileOutcome::Gone => {
                record.summary.surface_status = SurfaceStatus::Gone;
                Some("pane_missing")
            }
            ReconcileOutcome::Ambiguous => {
                record.summary.surface_status = SurfaceStatus::Unreachable;
                Some("snapshot_ambiguous")
            }
            ReconcileOutcome::Unreachable(error) => {
                record.summary.surface_status = SurfaceStatus::Unreachable;
                Some(match error {
                    agent_proc_surface_herdr::ReadonlyError::PermissionDenied => {
                        "permission_denied"
                    }
                    agent_proc_surface_herdr::ReadonlyError::Timeout => "snapshot_timeout",
                    agent_proc_surface_herdr::ReadonlyError::Incompatible => "snapshot_invalid",
                    agent_proc_surface_herdr::ReadonlyError::InvalidReconcileTarget => {
                        "target_invalid"
                    }
                    agent_proc_surface_herdr::ReadonlyError::InvalidReconcilePane => {
                        "pane_get_invalid"
                    }
                    agent_proc_surface_herdr::ReadonlyError::InvalidReconcileProcessInfo => {
                        "process_info_invalid"
                    }
                    _ => "surface_unreachable",
                })
            }
        };
        let event = (previous != ProcessStatus::Stopped
            && record.summary.process_status == ProcessStatus::Stopped
            && identity.is_some())
        .then(|| ScopeEvent {
            scope_id: record.summary.scope_id.clone(),
            kind: "exited_external".into(),
            source: "daemon".into(),
            details: "OS 已證實原服務結束".into(),
        })
        .or_else(|| {
            (previous_surface != record.summary.surface_status).then(|| ScopeEvent {
                scope_id: record.summary.scope_id.clone(),
                kind: "herdr_surface_changed".into(),
                source: "daemon".into(),
                details: reason.unwrap_or("surface_recovered").into(),
            })
        });
        if record.summary.surface_status != SurfaceStatus::Active {
            record.summary.readiness = Readiness::Unknown;
            record.summary.readiness_reason = Some(reason.unwrap_or("surface_unverified").into());
            self.readiness
                .lock()
                .map_err(lock_error)?
                .remove(&record.summary.scope_id);
        }
        self.registry
            .save_reconciled(record, &launch, event.as_ref())?;
        Ok((alive, identity))
    }

    fn surface_reconcile(&self, record: &ScopeRecord, launch: &ScopeLaunch) -> ReconcileOutcome {
        let Some(target) = launch.surface.herdr_target.clone() else {
            return ReconcileOutcome::Unreachable(
                agent_proc_surface_herdr::ReadonlyError::InvalidReconcileTarget,
            );
        };
        self.placement.reconcile(ReconcileRequest {
            target,
            project_id: record.summary.service_key.project.0.clone(),
            cwd: launch.cwd.clone(),
            windows: windows_domain(&record.summary.service_key),
            surface: launch.surface.clone(),
        })
    }

    fn unique_herdr_identity(
        &self,
        record: &ScopeRecord,
        launch: &ScopeLaunch,
        foreground: &[ForegroundProcess],
    ) -> Option<ProcessIdentity> {
        let cwd = self.paths.canonicalize(Path::new(&launch.cwd)).ok()?;
        let mut matches = foreground.iter().filter_map(|candidate| {
            let evidence = self
                .observer
                .observe(&record.summary.service_key.domain, candidate.pid);
            let (
                Evidence::Present(pid),
                Evidence::Present(start_time),
                Evidence::Present(argv),
                Evidence::Present(path),
            ) = (
                evidence.pid,
                evidence.start_time,
                evidence.argv,
                evidence.cwd,
            )
            else {
                return None;
            };
            if pid != candidate.pid
                || launch.argv_redacted.first().is_none_or(|program| {
                    observed_argv_fingerprint(
                        self.paths.as_ref(),
                        program,
                        &argv,
                        windows_domain(&record.summary.service_key),
                    ) != record.argv_fingerprint
                })
                || candidate.argv.as_ref().is_some_and(|known| {
                    !exact_argv_with_resolved_executable(
                        self.paths.as_ref(),
                        known,
                        &argv,
                        windows_domain(&record.summary.service_key),
                    )
                })
                || self.paths.canonicalize(Path::new(&path)).ok()? != cwd
                || candidate.cwd.as_deref().is_some_and(|known| {
                    self.paths.canonicalize(Path::new(known)).ok().as_deref() != Some(cwd.as_path())
                })
            {
                return None;
            }
            let identity = ProcessIdentity {
                domain: record.summary.service_key.domain.clone(),
                pid,
                start_time,
            };
            (self.observer.inspect(&identity.domain, pid).ok()? == Some(identity.clone()))
                .then_some(identity)
        });
        let one = matches.next()?;
        matches.next().is_none().then_some(one)
    }

    fn reconcile_pending(&self, pending: &HerdrPending) -> Result<bool, CoreError> {
        if pending.phase.no_input_proven() || pending.phase == HerdrPendingPhase::LegacyUnverified {
            return Ok(false);
        }
        let Some(mut record) = self.registry.find(&pending.scope_id)? else {
            return Ok(false);
        };
        let Some(mut launch) = self.registry.get_launch(&pending.scope_id)? else {
            return Ok(false);
        };
        match self.surface_reconcile(&record, &launch) {
            ReconcileOutcome::Matched {
                location,
                foreground,
            } => {
                if let Some(identity) = self.unique_herdr_identity(&record, &launch, &foreground) {
                    launch.surface.workspace_id = Some(location.workspace_id);
                    launch.surface.tab_id = Some(location.tab_id);
                    launch.surface.pane_id = Some(location.pane_id);
                    launch.root_pid = Some(identity.pid);
                    record.pid_start_time = Some(identity.start_time);
                    record.summary.process_status = ProcessStatus::Running;
                    record.summary.surface_status = SurfaceStatus::Active;
                    record.summary.last_verified = Some(self.clock.now());
                    self.registry.complete_herdr(&record, &launch)?;
                    return Ok(true);
                }
            }
            ReconcileOutcome::TerminalChanged => {
                launch.surface.stop_authority_lost = true;
                record.summary.surface_status = SurfaceStatus::Gone;
                self.registry.save_reconciled(&record, &launch, None)?;
            }
            _ => {}
        }
        Ok(false)
    }

    /// OS 身分核對獨立於 Herdr surface 可達性。
    fn verify_os(
        &self,
        record: &mut ScopeRecord,
    ) -> Result<(bool, Option<ProcessIdentity>), CoreError> {
        let scope = &mut record.summary;
        let launch = self.registry.get_launch(&scope.scope_id)?;
        let herdr_launch_missing = scope.host_surface == "herdr" && launch.is_none();
        let identity = match (
            launch.as_ref().and_then(|launch| launch.root_pid),
            record.pid_start_time,
        ) {
            (Some(pid), Some(start_time)) => Some(ProcessIdentity {
                domain: scope.service_key.domain.clone(),
                pid,
                start_time,
            }),
            _ => None,
        };
        let mut alive = false;
        let mut unknown =
            scope.host_surface == "herdr" && identity.is_none() || herdr_launch_missing;
        if let Some(identity) = &identity {
            if scope.ownership == Ownership::Observed {
                alive = self
                    .observer
                    .inspect(&scope.service_key.domain, identity.pid)?
                    .as_ref()
                    == Some(identity)
                    && self.verify_observed(
                        &scope.service_key,
                        &record.argv_fingerprint,
                        identity,
                        launch
                            .as_ref()
                            .and_then(|launch| launch.argv_redacted.first())
                            .map(String::as_str),
                    );
            } else if herdr_launch_missing {
                unknown = true;
            } else if matches!(
                scope.boundary_reference,
                Some(BoundaryReference::HerdrPane { .. })
            ) {
                // Herdr pane 只定位，服務身分由 OS 證據與保存的 cwd 核對。
                let evidence = self
                    .observer
                    .observe(&scope.service_key.domain, identity.pid);
                match evidence.start_time {
                    Evidence::Missing(MissingReason::ProcessExited) => {}
                    Evidence::Present(start) if start != identity.start_time => {}
                    Evidence::Present(_) => {
                        let cwd_matches = matches!(
                            (&evidence.cwd, launch.as_ref()),
                            (Evidence::Present(cwd), Some(launch))
                                if matches!(
                                    (self.paths.canonicalize(Path::new(cwd)), self.paths.canonicalize(Path::new(&launch.cwd))),
                                    (Ok(actual), Ok(expected)) if actual == expected
                                )
                        );
                        alive = evidence.pid == Evidence::Present(identity.pid)
                            && matches!(&evidence.argv, Evidence::Present(argv)
                                if launch.as_ref().and_then(|launch| launch.argv_redacted.first()).is_some_and(|program|
                                    observed_argv_fingerprint(self.paths.as_ref(), program, argv,
                                        windows_domain(&scope.service_key)) == record.argv_fingerprint))
                            && cwd_matches
                            && self
                                .observer
                                .inspect(&identity.domain, identity.pid)
                                .ok()
                                .flatten()
                                .as_ref()
                                == Some(identity);
                        unknown = !alive;
                    }
                    Evidence::Missing(_) => unknown = true,
                }
            } else if let Some(boundary) = &scope.boundary_reference {
                // root 可先退出；由 backend 的完整邊界證據判斷後代，不只查 root PID。
                // 狀態不明時不可視為已退出，交由呼叫端決定拒絕或僅更新顯示。
                match self.backend.inspect(boundary, identity)? {
                    ProcessStatus::Running | ProcessStatus::Starting => {
                        // Registry 重開後為 UNKNOWN。即使 boundary 還在，若原 root 仍活著，
                        // 也要核對其命令；root 已退出則依 backend 的原邊界與後代證據。
                        alive = true;
                        if scope.process_status == ProcessStatus::Unknown {
                            let evidence = self
                                .observer
                                .observe_process(&identity.domain, identity.pid);
                            alive = match evidence.start_time {
                                Evidence::Present(start) if start == identity.start_time => {
                                    matches!(evidence.argv, Evidence::Present(argv)
                                        if launch.as_ref().is_some_and(|entry| self.recovered_argv_matches(
                                            &scope.service_key, &record.argv_fingerprint, &entry.argv_redacted, &argv)))
                                }
                                Evidence::Missing(MissingReason::ProcessExited)
                                | Evidence::Present(_) => true,
                                Evidence::Missing(_) => false,
                            };
                            unknown = !alive;
                        }
                    }
                    ProcessStatus::Unknown => unknown = true,
                    _ => {}
                }
            }
        }
        scope.last_verified = Some(self.clock.now());
        scope.boundary_verified = alive
            && scope
                .boundary_reference
                .as_ref()
                .is_some_and(|boundary| verified_boundary(boundary, scope.boundary_quality))
            && scope.ownership != Ownership::Observed;
        scope.process_status = if alive {
            ProcessStatus::Running
        } else if unknown {
            ProcessStatus::Unknown
        } else {
            ProcessStatus::Stopped
        };
        if !alive {
            scope.readiness = Readiness::Unknown;
            scope.readiness_reason = None;
            scope.actual_port = None;
            scope.port_drifted = false;
            self.readiness
                .lock()
                .map_err(lock_error)?
                .remove(&scope.scope_id);
        }
        Ok((alive, identity))
    }

    fn recovered_argv_matches(
        &self,
        key: &ServiceKey,
        fingerprint: &str,
        saved: &[String],
        observed: &[String],
    ) -> bool {
        let Some(program) = saved.first() else {
            return false;
        };
        let windows = windows_domain(key);
        if observed_argv_fingerprint(self.paths.as_ref(), program, observed, windows) == fingerprint
        {
            return true;
        }
        #[cfg(windows)]
        if fingerprint_argv(saved, windows) == fingerprint {
            return agent_proc_platform_windows::command_resolution::batch_root_matches(
                program,
                &saved[1..],
                observed,
            );
        }
        false
    }

    fn verify_observed(
        &self,
        key: &ServiceKey,
        fingerprint: &str,
        identity: &ProcessIdentity,
        original_program: Option<&str>,
    ) -> bool {
        let evidence = self.observer.observe(&identity.domain, identity.pid);
        let (Evidence::Present(argv), Evidence::Present(cwd), Evidence::Present(start_time)) =
            (evidence.argv, evidence.cwd, evidence.start_time)
        else {
            return false;
        };
        if start_time != identity.start_time
            || original_program.map_or_else(
                || fingerprint_argv(&argv, windows_domain(key)),
                |program| {
                    observed_argv_fingerprint(
                        self.paths.as_ref(),
                        program,
                        &argv,
                        windows_domain(key),
                    )
                },
            ) != fingerprint
        {
            return false;
        }
        let Ok(project) = self.paths.canonicalize(Path::new(&key.project.0)) else {
            return false;
        };
        let Ok(cwd) = self.paths.canonicalize(Path::new(&cwd)) else {
            return false;
        };
        if !cwd.starts_with(&project) {
            return false;
        }
        let mut directory = cwd.as_path();
        while directory != project {
            if !matches!(
                self.paths.project_marker(directory),
                Evidence::Present(false)
            ) {
                return false;
            }
            let Some(parent) = directory.parent() else {
                return false;
            };
            directory = parent;
        }
        true
    }

    fn check_readiness(
        &self,
        scope: &mut ScopeSummary,
        wait: bool,
        timeout: Duration,
    ) -> Result<ReuseOutcome, CoreError> {
        if scope.host_surface == "herdr" {
            return self.check_herdr_readiness(scope, wait, timeout);
        }
        let Some(declared) = scope.declared_port else {
            scope.readiness = Readiness::Unknown;
            self.readiness
                .lock()
                .map_err(lock_error)?
                .insert(scope.scope_id.clone(), ReadinessResult::unknown());
            return Ok(ReuseOutcome::Existing);
        };
        let started = Instant::now();
        let record = self.registry.find(&scope.scope_id)?;
        let launch = self.registry.get_launch(&scope.scope_id)?;
        let identity = launch
            .as_ref()
            .and_then(|launch| launch.root_pid)
            .zip(record.as_ref().and_then(|record| record.pid_start_time))
            .map(|(pid, start_time)| ProcessIdentity {
                domain: scope.service_key.domain.clone(),
                pid,
                start_time,
            });
        let verified_members = |scope: &ScopeSummary| {
            if scope.ownership == Ownership::Observed {
                if let (Some(identity), Some(record), Some(launch)) = (&identity, &record, &launch)
                    && self.verify_observed(
                        &scope.service_key,
                        &record.argv_fingerprint,
                        identity,
                        launch.argv_redacted.first().map(String::as_str),
                    )
                    && self
                        .observer
                        .inspect(&identity.domain, identity.pid)?
                        .as_ref()
                        == Some(identity)
                {
                    return Ok(vec![identity.clone()]);
                }
                return Err(error(
                    ErrorCode::IdentityUnverified,
                    "外部服務程序身分無法重新確認",
                ));
            }
            if let (Some(boundary), Some(identity)) = (&scope.boundary_reference, &identity) {
                return self.backend.members(boundary, identity);
            }
            Ok(Vec::new())
        };
        loop {
            let members = verified_members(scope)?;
            let mut found = None;
            let mut unknown_declared = false;
            let mut foreign_declared = None;
            for port in declared..=declared.saturating_add(10) {
                match self.ports.owner(&scope.service_key.domain, port)? {
                    Evidence::Present(Some(pid)) => {
                        if let Some(member) = members.iter().find(|member| member.pid == pid) {
                            found = Some((port, member));
                            break;
                        }
                        if port == declared {
                            foreign_declared = Some(pid);
                        }
                    }
                    Evidence::Missing(_) if port == declared => unknown_declared = true,
                    _ => {}
                }
            }
            // 缺少歸屬時，只有身分已驗證的受管理服務可退回宣告埠探測。
            let can_probe_declared =
                unknown_declared && scope.ownership == Ownership::Managed && !members.is_empty();
            let selected = found
                .map(|(port, member)| (port, Some(member)))
                .or(can_probe_declared.then_some((declared, None)));
            let mut readiness = ReadinessResult {
                readiness: Readiness::Pending,
                basis: ReadinessBasis::None,
                http_status: None,
            };
            scope.actual_port = None;
            scope.port_drifted = false;
            if let Some((port, member)) = selected {
                if member.is_none() {
                    self.event(
                        &scope.scope_id,
                        "port_ownership_unverified",
                        "port 歸屬未驗證；依 readiness 探測判定",
                    )?;
                }
                let budget = timeout.saturating_sub(started.elapsed());
                let result = self.health.probe(
                    SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                    if wait {
                        budget.min(PROBE_INTERVAL).max(Duration::from_millis(1))
                    } else {
                        PROBE_INTERVAL
                    },
                );
                // 健康探測期間可能換 PID 或被接手；重新確認 listener 與完整身分。
                let owner = self.ports.owner(&scope.service_key.domain, port)?;
                let current_members = verified_members(scope)?;
                let still_matches = match (&owner, member) {
                    (Evidence::Present(Some(pid)), Some(member)) => {
                        *pid == member.pid && current_members.contains(member)
                    }
                    (Evidence::Missing(_), None) => members
                        .iter()
                        .any(|member| current_members.contains(member)),
                    _ => false,
                };
                if still_matches {
                    scope.actual_port = Some(port);
                    scope.port_drifted = port != declared;
                    readiness = result;
                } else if port == declared {
                    foreign_declared = match owner {
                        Evidence::Present(Some(pid))
                            if !current_members.iter().any(|member| member.pid == pid) =>
                        {
                            Some(pid)
                        }
                        _ => None,
                    };
                }
            }
            scope.readiness = readiness.readiness;
            self.readiness
                .lock()
                .map_err(lock_error)?
                .insert(scope.scope_id.clone(), readiness);
            if scope.actual_port.is_none()
                && let Some(listener_pid) = foreign_declared
            {
                return Ok(ReuseOutcome::PortConflict {
                    port: declared,
                    listener_pid,
                });
            }
            match readiness.readiness {
                Readiness::Unhealthy => return Ok(ReuseOutcome::Unhealthy),
                Readiness::Pending => {}
                _ => return Ok(ReuseOutcome::Existing),
            }
            if !wait || started.elapsed() >= timeout {
                return Ok(ReuseOutcome::Unhealthy);
            }
            thread::sleep(POLL_INTERVAL.min(timeout.saturating_sub(started.elapsed())));
        }
    }

    /// Herdr 沒有受管理的程序邊界；只接受重新核身分後的原服務 listener。
    fn check_herdr_readiness(
        &self,
        scope: &mut ScopeSummary,
        wait: bool,
        timeout: Duration,
    ) -> Result<ReuseOutcome, CoreError> {
        if scope.surface_status != SurfaceStatus::Active {
            scope.readiness = Readiness::Unknown;
            scope.readiness_reason = Some("surface_unverified".into());
            return Ok(ReuseOutcome::Unhealthy);
        }
        let Some(declared) = scope.declared_port else {
            scope.readiness = Readiness::Unknown;
            scope.readiness_reason = None;
            self.readiness
                .lock()
                .map_err(lock_error)?
                .insert(scope.scope_id.clone(), ReadinessResult::unknown());
            return Ok(ReuseOutcome::Existing);
        };
        let started = Instant::now();
        loop {
            let Some(mut record) = self.registry.find(&scope.scope_id)? else {
                scope.readiness = Readiness::Unknown;
                scope.readiness_reason = None;
                return Ok(ReuseOutcome::Unhealthy);
            };
            record.summary = scope.clone();
            let (alive, identity) = self.verify(&mut record)?;
            if !alive || record.summary.surface_status != SurfaceStatus::Active {
                *scope = record.summary;
                return Ok(ReuseOutcome::Unhealthy);
            }
            scope.last_verified = record.summary.last_verified.clone();
            scope.process_status = ProcessStatus::Running;
            let identity = identity.expect("已驗證 Herdr 程序身分");
            let mut found = None;
            let mut foreign_declared = None;
            let mut owner_unverified = false;
            for port in declared..=declared.saturating_add(10) {
                match self.ports.owner(&identity.domain, port) {
                    Err(_) => owner_unverified = true,
                    Ok(Evidence::Present(Some(pid))) if pid == identity.pid => {
                        if self
                            .observer
                            .inspect(&identity.domain, pid)
                            .ok()
                            .flatten()
                            .as_ref()
                            == Some(&identity)
                        {
                            found = Some(port);
                            break;
                        }
                        owner_unverified = true;
                    }
                    Ok(Evidence::Present(Some(pid))) if port == declared => {
                        foreign_declared = Some(pid);
                    }
                    Ok(Evidence::Missing(_)) => owner_unverified = true,
                    _ => {}
                }
            }
            if found.is_none() && (foreign_declared.is_some() || owner_unverified) {
                if owner_unverified && foreign_declared.is_none() {
                    self.event(
                        &scope.scope_id,
                        "port_ownership_unverified",
                        "port 歸屬未驗證；不宣稱 Herdr readiness",
                    )?;
                }
                self.herdr_pending_readiness(scope)?;
                if owner_unverified && foreign_declared.is_none() {
                    scope.readiness_reason = Some("port_ownership_unverified".into());
                }
                return Ok(if let Some(listener_pid) = foreign_declared {
                    ReuseOutcome::PortConflict {
                        port: declared,
                        listener_pid,
                    }
                } else {
                    ReuseOutcome::Unhealthy
                });
            }
            if let Some(port) = found {
                let budget = timeout.saturating_sub(started.elapsed());
                let result = self.health.probe(
                    SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                    if wait {
                        budget.min(PROBE_INTERVAL).max(Duration::from_millis(1))
                    } else {
                        PROBE_INTERVAL
                    },
                );
                // 探測期間可能換 PID 或接手埠；重新核對後才可發佈 READY。
                let (still_alive, _) = self.verify(&mut record)?;
                if !still_alive {
                    *scope = record.summary;
                    return Ok(ReuseOutcome::Unhealthy);
                }
                if !matches!(self.ports.owner(&identity.domain, port), Ok(Evidence::Present(Some(pid))) if pid == identity.pid)
                    || self
                        .observer
                        .inspect(&identity.domain, identity.pid)
                        .ok()
                        .flatten()
                        .as_ref()
                        != Some(&identity)
                {
                    self.event(
                        &scope.scope_id,
                        "port_ownership_unverified",
                        "port 在健康探測後無法重新確認歸屬",
                    )?;
                    self.herdr_pending_readiness(scope)?;
                    scope.readiness_reason = Some("port_ownership_unverified".into());
                    return Ok(ReuseOutcome::Unhealthy);
                }
                scope.actual_port = Some(port);
                scope.port_drifted = port != declared;
                scope.readiness = result.readiness;
                scope.readiness_reason = None;
                self.readiness
                    .lock()
                    .map_err(lock_error)?
                    .insert(scope.scope_id.clone(), result);
                if result.readiness != Readiness::Pending {
                    return Ok(if result.readiness == Readiness::Unhealthy {
                        ReuseOutcome::Unhealthy
                    } else {
                        ReuseOutcome::Existing
                    });
                }
            } else {
                self.herdr_pending_readiness(scope)?;
            }
            if !wait || started.elapsed() >= timeout {
                return Ok(ReuseOutcome::Unhealthy);
            }
            thread::sleep(POLL_INTERVAL.min(timeout.saturating_sub(started.elapsed())));
        }
    }

    fn herdr_pending_readiness(&self, scope: &mut ScopeSummary) -> Result<(), CoreError> {
        scope.readiness = Readiness::Pending;
        scope.readiness_reason = None;
        scope.actual_port = None;
        scope.port_drifted = false;
        self.readiness.lock().map_err(lock_error)?.insert(
            scope.scope_id.clone(),
            ReadinessResult {
                readiness: Readiness::Pending,
                basis: ReadinessBasis::None,
                http_status: None,
            },
        );
        Ok(())
    }

    fn new_summary(
        &self,
        key: &ServiceKey,
        request: &EnsureRequest,
        ownership: Ownership,
    ) -> ScopeSummary {
        ScopeSummary {
            scope_id: self.ids.next(),
            service_key: key.clone(),
            process_status: ProcessStatus::Created,
            // MVP 沒有可信的 session 事件來源；session ID 只是來源標籤，不能證明 owner 存活。
            owner_status: OwnerStatus::Unknown,
            surface_status: SurfaceStatus::Active,
            readiness: Readiness::Unknown,
            readiness_reason: None,
            host_surface: "managed".into(),
            ownership,
            boundary_quality: BoundaryQuality::Unverified,
            boundary_reference: None,
            boundary_verified: false,
            herdr_stop_verified: false,
            declared_port: request.declared_port,
            actual_port: None,
            port_drifted: false,
            started_by_session_id: if ownership == Ownership::Managed {
                request.session_id.clone()
            } else {
                None
            },
            last_verified: None,
            log_size_warning: None,
        }
    }

    fn event(&self, id: &ScopeId, kind: &str, details: &str) -> Result<(), CoreError> {
        self.registry.append_event(&ScopeEvent {
            scope_id: id.clone(),
            kind: kind.into(),
            source: "daemon".into(),
            details: redact_text(details),
        })
    }

    fn resolve(&self, target: &ScopeTarget) -> Result<ScopeRecord, CoreError> {
        match target {
            ScopeTarget::Id { scope_id } => self.registry.find(scope_id)?,
            ScopeTarget::Name {
                project,
                domain,
                service_name,
            } => {
                let matches: Vec<_> = self
                    .registry
                    .list(Some(project))?
                    .into_iter()
                    .filter(|scope| {
                        scope.service_key.domain == *domain
                            && scope.service_key.service_name == *service_name
                    })
                    .collect();
                let current: Vec<_> = matches
                    .iter()
                    .filter(|scope| scope.process_status != ProcessStatus::Stopped)
                    .collect();
                if current.len() > 1 {
                    return Err(error(
                        ErrorCode::InvalidRequest,
                        format!(
                            "服務名稱對應多個 scope，請指定 scope_id：{}",
                            current
                                .iter()
                                .map(|scope| scope.scope_id.0.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    ));
                }
                // SQLite 已依建立順序（rowid）列出同名 scope；last_verified 會隨查詢更新。
                match current.first().copied().or_else(|| matches.last()) {
                    Some(scope) => self.registry.find(&scope.scope_id)?,
                    None => None,
                }
            }
        }
        .ok_or_else(|| error(ErrorCode::InvalidRequest, "找不到指定 scope"))
    }

    fn discover_project(&self, request: &DiscoverRequest) -> Result<Response, CoreError> {
        let root = Path::new(&request.project_root);
        if !root.is_absolute() {
            return Err(error(ErrorCode::InvalidRequest, "探索須指定絕對專案路徑"));
        }
        let project = ProjectResolver::new(OsProjectFileSystem).resolve(Some(root), None)?;
        let key = ServiceKey {
            project: project.project_id,
            domain: ExecutionDomain("local".into()),
            service_name: String::new(),
        };
        let extra = self.placement.discover_project(
            &request.herdr_target,
            &key,
            &project.project_root.to_string_lossy(),
        );
        let discovery = Discovery::new(
            self.registry.as_ref(),
            self.observer.as_ref(),
            self.enumerator.as_ref(),
            self.paths.as_ref(),
        );
        let matches = discovery.project_candidates(&key, &project.project_root, extra)?;
        let managed = if matches.is_empty() {
            HashSet::new()
        } else {
            self.managed_identities(&key.domain)?
        };
        let project = ProjectId(redact_text(&key.project.0));
        // 預留 IPC 封套及專案欄位的空間；過大的候選略過並明示結果不完整。
        let mut remaining = (crate::ipc::MAX_FRAME / 2).saturating_sub(project.0.len());
        let mut candidates = Vec::new();
        let mut truncated = false;
        for item in matches {
            if matches!(item.evidence.process.start_time, Evidence::Present(time)
                if managed.contains(&(item.candidate.pid, time)))
            {
                continue;
            }
            let candidate = DiscoveredProcess {
                pid: item.candidate.pid,
                ownership: item.ownership,
                stoppable: item.stoppable(),
                cwd: redact_evidence(item.evidence.canonical_cwd, |cwd| redact_text(&cwd)),
                argv: redact_evidence(item.evidence.process.argv, |argv| redact_argv(&argv)),
                identity: redact_evidence(item.evidence.identity, |identity| identity),
                sources: item.sources,
                matched_by: item.matched_by,
            };
            let size = serde_json::to_vec(&candidate).expect("候選可序列化").len() + 1;
            if let Some(left) = remaining.checked_sub(size) {
                remaining = left;
                candidates.push(candidate);
            } else {
                truncated = true;
            }
        }
        Ok(Response::Discover {
            project,
            candidates,
            truncated,
        })
    }

    fn managed_identities(
        &self,
        domain: &ExecutionDomain,
    ) -> Result<HashSet<(u32, u64)>, CoreError> {
        let mut identities = HashSet::new();
        // 程序 cwd 可與登記的專案不同；以身分排除已受管的程序，不以 PID 單獨判斷。
        for summary in self.registry.list(None)? {
            if &summary.service_key.domain != domain
                || !matches!(
                    summary.ownership,
                    Ownership::Managed | Ownership::Descendant
                )
                || matches!(
                    summary.process_status,
                    ProcessStatus::Stopped | ProcessStatus::Failed
                )
            {
                continue;
            }
            let Some(record) = self.registry.find(&summary.scope_id)? else {
                continue;
            };
            let Some((pid, start_time)) = self
                .registry
                .get_launch(&summary.scope_id)?
                .and_then(|launch| launch.root_pid)
                .zip(record.pid_start_time)
            else {
                continue;
            };
            identities.insert((pid, start_time));
            if let Some(boundary) = &record.summary.boundary_reference {
                let root = ProcessIdentity {
                    domain: domain.clone(),
                    pid,
                    start_time,
                };
                if let Ok(members) = self.backend.members(boundary, &root) {
                    identities.extend(
                        members
                            .into_iter()
                            .filter(|member| &member.domain == domain)
                            .map(|member| (member.pid, member.start_time)),
                    );
                }
            }
        }
        Ok(identities)
    }

    fn surfaces(&self, request: &SurfacesRequest) -> Result<Response, CoreError> {
        let managed = ManagedSurface::new(self.backend.clone()).availability()?;
        let herdr = self.placement.herdr_availability(&request.herdr_target);
        Ok(Response::Surfaces {
            surfaces: [(SurfaceKind::Managed, managed), (SurfaceKind::Herdr, herdr)]
                .into_iter()
                .map(|(kind, availability)| SurfaceReport {
                    kind,
                    available: availability.available,
                    reason: availability.reason.map(|reason| redact_text(&reason)),
                })
                .collect(),
        })
    }

    fn list(&self, request: &ListRequest) -> Result<Response, CoreError> {
        let mut scopes = self.registry.list(request.project.as_ref())?;
        if request.refresh {
            for scope in &mut scopes {
                if matches!(
                    scope.process_status,
                    ProcessStatus::Stopped
                        | ProcessStatus::Failed
                        | ProcessStatus::ReleasedUnverified
                ) {
                    continue;
                }
                if let Some(record) = self.registry.find(&scope.scope_id)? {
                    let mutex = self.service_mutex(&record.summary.service_key)?;
                    // 同鍵 ensure／stop 進行中時保留 registry 現況（例如 STARTING），
                    // 不等待其完成，避免單一慢操作拖住整份清單。
                    let _guard = match mutex.try_lock() {
                        Ok(guard) => guard,
                        Err(std::sync::TryLockError::WouldBlock) => continue,
                        Err(std::sync::TryLockError::Poisoned(_)) => return Err(lock_error(())),
                    };
                    if scope.needs_remote_verification() {
                        continue;
                    }
                    if let Some(pending) = self.registry.pending_for_scope(&scope.scope_id)? {
                        let _ = self.reconcile_pending(&pending)?;
                    }
                    let Some(mut record) = self.registry.find(&scope.scope_id)? else {
                        continue;
                    };
                    // 單一 scope 身分不符只標示 UNKNOWN，不讓整份清單失敗。
                    match self.verify(&mut record) {
                        Ok((true, _)) => {
                            self.check_readiness(&mut record.summary, false, Duration::ZERO)?;
                            if record.summary.host_surface == "herdr" {
                                record.summary.herdr_stop_verified = self.herdr_stoppable_now(
                                    &record,
                                    Instant::now() + agent_proc_surface_herdr::HERDR_STOP_TIMEOUT,
                                );
                            }
                        }
                        Ok((false, _)) => {}
                        Err(_) => {
                            record.summary.process_status = ProcessStatus::Unknown;
                            record.summary.boundary_verified = false;
                            record.summary.last_verified = Some(self.clock.now());
                            if record.summary.host_surface == "herdr" {
                                record.summary.readiness = Readiness::Unknown;
                                record.summary.readiness_reason = None;
                                record.summary.actual_port = None;
                                record.summary.port_drifted = false;
                                self.readiness
                                    .lock()
                                    .map_err(lock_error)?
                                    .remove(&record.summary.scope_id);
                            }
                        }
                    }
                    self.registry.save(&record.summary)?;
                    *scope = record.summary;
                }
            }
        }
        for scope in &mut scopes {
            scope.log_size_warning = self.log_warning(scope);
        }
        Ok(Response::List { scopes })
    }

    fn inspect(&self, request: &InspectRequest) -> Result<Response, CoreError> {
        let mut record = self.resolve(&request.target)?;
        if request.refresh
            && !record.summary.needs_remote_verification()
            && !matches!(
                record.summary.process_status,
                ProcessStatus::Stopped | ProcessStatus::Failed | ProcessStatus::ReleasedUnverified
            )
        {
            let mutex = self.service_mutex(&record.summary.service_key)?;
            let _guard = self.operation_guard(&mutex, ErrorCode::IdentityUnverified)?;
            record = self
                .registry
                .find(&record.summary.scope_id)?
                .ok_or_else(|| error(ErrorCode::InvalidRequest, "找不到指定 scope"))?;
            if let Some(pending) = self.registry.pending_for_scope(&record.summary.scope_id)?
                && self.reconcile_pending(&pending)?
            {
                record = self
                    .registry
                    .find(&record.summary.scope_id)?
                    .ok_or_else(|| error(ErrorCode::InvalidRequest, "找不到指定 scope"))?;
            }
            let (alive, _) = self.verify(&mut record)?;
            if alive && !request.skip_readiness {
                self.check_readiness(&mut record.summary, false, Duration::ZERO)?;
            }
            self.registry.save(&record.summary)?;
            if alive && record.summary.host_surface == "herdr" {
                record.summary.herdr_stop_verified = self.herdr_stoppable_now(
                    &record,
                    Instant::now() + agent_proc_surface_herdr::HERDR_STOP_TIMEOUT,
                );
            }
        }
        let launch = self.registry.get_launch(&record.summary.scope_id)?;
        let root_identity = launch
            .as_ref()
            .and_then(|launch| launch.root_pid)
            .zip(record.pid_start_time)
            .map(|(pid, start_time)| ProcessIdentity {
                domain: record.summary.service_key.domain.clone(),
                pid,
                start_time,
            });
        let identities = match (record.summary.boundary_reference.as_ref(), root_identity) {
            _ if record.summary.needs_remote_verification() => Vec::new(),
            (Some(boundary), Some(identity))
                if record.summary.ownership == Ownership::Managed
                    && record.summary.host_surface == "managed" =>
            {
                self.backend.members(boundary, &identity)?
            }
            (_, Some(identity)) => vec![identity],
            _ => Vec::new(),
        };
        let members = identities
            .into_iter()
            .map(|identity| {
                let evidence = self.observer.observe(&identity.domain, identity.pid);
                let start_time = match evidence.start_time {
                    Evidence::Present(time) if time == identity.start_time => Some(time),
                    Evidence::Missing(_) => None,
                    _ => None,
                };
                let command = match evidence.argv {
                    Evidence::Present(argv) => Some(redact_argv(&argv).join(" ")),
                    Evidence::Missing(_) => None,
                };
                ProcessMember {
                    pid: identity.pid,
                    start_time,
                    command,
                }
            })
            .collect();
        let result = self
            .readiness
            .lock()
            .map_err(lock_error)?
            .get(&record.summary.scope_id)
            .copied()
            .unwrap_or_else(ReadinessResult::unknown);
        let reason = (!record.summary.stoppable()).then(|| {
            match record.summary.ownership {
                Ownership::Observed | Ownership::Suspected => "外部程序沒有受管理的停止邊界",
                _ => "程序邊界尚未驗證或品質不足",
            }
            .to_owned()
        });
        Ok(Response::Inspect(Box::new(ScopeDetail {
            summary: record.summary.clone(),
            argv: launch
                .as_ref()
                .map(|launch| redact_argv(&launch.argv_redacted))
                .unwrap_or_default(),
            cwd: launch.as_ref().map(|launch| redact_text(&launch.cwd)),
            log_path: launch
                .as_ref()
                .and_then(|launch| launch.log_path.as_ref().map(|path| redact_text(path))),
            root_pid: launch.as_ref().and_then(|launch| launch.root_pid),
            members,
            matched_by: self
                .matched
                .lock()
                .map_err(lock_error)?
                .get(&record.summary.scope_id)
                .cloned()
                .unwrap_or_else(|| vec![MatchCriterion::RegistryServiceKey]),
            unstoppable_reason: reason,
            readiness_basis: result.basis,
            http_status: result.http_status,
        })))
    }

    fn logs(&self, request: &LogsRequest) -> Result<Response, CoreError> {
        let mut record = self.resolve(&request.target)?;
        let launch = self
            .registry
            .get_launch(&record.summary.scope_id)?
            .ok_or_else(|| error(ErrorCode::InvalidRequest, "此 scope 沒有日誌"))?;
        if record.summary.host_surface == "herdr" {
            if launch.surface.kind != SurfaceKind::Herdr || !launch.surface.created_pane {
                return Err(error(
                    ErrorCode::IdentityUnverified,
                    "Herdr 專用 pane 證據不足，不可讀取日誌",
                ));
            }
            let (alive, _) = self.verify(&mut record)?;
            if !alive {
                return Err(error(
                    ErrorCode::IdentityUnverified,
                    "Herdr 原服務身分無法確認，不可讀取日誌",
                ));
            }
            let lines = request.max_lines.min(MAX_OUTPUT_LINES).min(256);
            let bytes = request.max_bytes.min(MAX_OUTPUT_BYTES);
            let snapshot = self.placement.read_pane(&launch.surface, lines as u32)?;
            let (alive, _) = self.verify(&mut record)?;
            if !alive {
                return Err(error(
                    ErrorCode::IdentityUnverified,
                    "Herdr 原服務已換工作或退出，不回傳日誌",
                ));
            }
            let snapshot = bounded_pane_output(&snapshot.text, snapshot.truncated, bytes, lines)?;
            return Ok(Response::Logs {
                text: redact_text(&snapshot.text),
                truncated: snapshot.truncated,
                source: Some(LogSource::Herdr),
                next_offset: None,
                reset: false,
            });
        }
        let path = launch
            .log_path
            .ok_or_else(|| error(ErrorCode::InvalidRequest, "此 scope 沒有日誌"))?;
        if !Path::new(&path).starts_with(&self.log_root) {
            return Err(error(ErrorCode::InvalidRequest, "日誌路徑不在指定根目錄"));
        }
        use std::io::{Read, Seek, SeekFrom};
        let mut file = fs::File::open(&path).map_err(io_error)?;
        let length = file.metadata().map_err(io_error)?.len();
        let bytes = request.max_bytes.min(MAX_OUTPUT_BYTES);
        let lines = request.max_lines.min(MAX_OUTPUT_LINES);
        if request.follow || request.after_offset.is_some() {
            return read_managed_log_cursor(file, length, request.after_offset, bytes, lines);
        }
        if bytes == 0 || lines == 0 {
            return Ok(Response::Logs {
                text: String::new(),
                truncated: length > 0,
                source: Some(LogSource::Managed),
                next_offset: None,
                reset: false,
            });
        }
        let start = length.saturating_sub(bytes as u64);
        file.seek(SeekFrom::Start(start)).map_err(io_error)?;
        let mut content = Vec::new();
        file.take(bytes as u64)
            .read_to_end(&mut content)
            .map_err(io_error)?;
        let text = String::from_utf8_lossy(&content);
        let skip = if text.ends_with('\n') {
            lines
        } else {
            lines - 1
        };
        let offset = text
            .rmatch_indices('\n')
            .nth(skip)
            .map_or(0, |(index, _)| index + 1);
        // 位元組截斷可能落在機密值中間；略過不完整的第一行，避免遮罩失效。
        let incomplete = if start > 0 {
            text.find('\n').map_or(text.len(), |index| index + 1)
        } else {
            0
        };
        let offset = offset.max(incomplete);
        Ok(Response::Logs {
            text: redact_text(&text[offset..]),
            truncated: start > 0 || offset > 0,
            source: Some(LogSource::Managed),
            next_offset: None,
            reset: false,
        })
    }
}

fn read_managed_log_cursor(
    mut file: impl std::io::Read + std::io::Seek,
    length: u64,
    after_offset: Option<u64>,
    bytes: usize,
    lines: usize,
) -> Result<Response, CoreError> {
    use std::io::{Read, SeekFrom};

    if bytes == 0 || lines == 0 {
        return Err(error(
            ErrorCode::InvalidRequest,
            "日誌追蹤的行數與位元組上限必須大於 0",
        ));
    }
    let reset = after_offset.is_some_and(|offset| offset > length);
    let start = match after_offset {
        None => length.saturating_sub(bytes as u64),
        Some(_) if reset => 0,
        Some(offset) => offset,
    };
    let mut starts_mid_line = false;
    if after_offset.is_none() && start > 0 {
        file.seek(SeekFrom::Start(start - 1)).map_err(io_error)?;
        let mut previous = [0];
        starts_mid_line = file.read(&mut previous).map_err(io_error)? != 0 && previous[0] != b'\n';
    }
    file.seek(SeekFrom::Start(start)).map_err(io_error)?;
    let mut content = Vec::new();
    (&mut file)
        .take((bytes as u64).min(length - start))
        .read_to_end(&mut content)
        .map_err(io_error)?;

    let last_newline = content.iter().rposition(|&byte| byte == b'\n');
    let (begin, end, truncated) = if after_offset.is_none() {
        // 略過歷史尾段開頭被切斷的行，並將未換行的尾端保留給下一輪。
        let incomplete = if starts_mid_line {
            content
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(content.len(), |index| index + 1)
        } else {
            0
        };
        let end = last_newline.map_or(incomplete, |index| index + 1);
        let begin = content[..end]
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(lines)
            .map_or(0, |(index, _)| index + 1)
            .max(incomplete);
        (begin, end, start > 0 || begin > 0)
    } else {
        // 續讀只受位元組上限約束；無換行但達上限時仍須推進位移。
        let full = content.len() == bytes;
        let end = if let Some(index) = last_newline {
            index + 1
        } else if full {
            let boundary = long_log_chunk_end(&content);
            if boundary == 0 {
                // 上限比單一 UTF-8 字元還小時，最多多讀三個位元組以免游標卡住。
                (&mut file)
                    .take(3_u64.min((length - start).saturating_sub(bytes as u64)))
                    .read_to_end(&mut content)
                    .map_err(io_error)?;
                let available = utf8_chunk_boundary(&content);
                content[..available]
                    .utf8_chunks()
                    .next()
                    .map_or(0, |chunk| {
                        chunk
                            .valid()
                            .chars()
                            .next()
                            .map_or(chunk.invalid().len(), char::len_utf8)
                    })
            } else {
                boundary
            }
        } else {
            0
        };
        (0, end, full && end != 0 && (end as u64) < length - start)
    };
    let text = String::from_utf8_lossy(&content[begin..end])
        .split_inclusive('\n')
        .map(redact_text)
        .collect();
    Ok(Response::Logs {
        text,
        truncated,
        source: Some(LogSource::Managed),
        next_offset: Some(start + end as u64),
        reset,
    })
}

fn utf8_chunk_boundary(content: &[u8]) -> usize {
    let mut tail = content;
    loop {
        match std::str::from_utf8(tail) {
            Ok(_) => break content.len(),
            Err(error) => match error.error_len() {
                Some(length) => tail = &tail[error.valid_up_to() + length..],
                None => break content.len() - tail.len() + error.valid_up_to(),
            },
        }
    }
}

fn long_log_chunk_end(content: &[u8]) -> usize {
    let boundary = utf8_chunk_boundary(content);
    // 空白比 query 標點保守：避免切開網址；引號內及欄位和值之間也不可切割。
    let mut quote = None;
    let mut last_separator = 0;
    let mut word_end = 0;
    for (index, &byte) in content[..boundary].iter().enumerate() {
        if matches!(byte, b'\'' | b'"') {
            if quote == Some(byte) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(byte);
            }
        }
        if !byte.is_ascii_whitespace() {
            word_end = index + 1;
        } else if quote.is_none()
            && !matches!(content[..word_end].last(), Some(b'=' | b':'))
            && !content[..word_end]
                .get(word_end.saturating_sub(6)..)
                .is_some_and(|word| word.eq_ignore_ascii_case(b"bearer"))
        {
            last_separator = index + 1;
        }
    }
    if last_separator == 0 {
        boundary
    } else {
        last_separator
    }
}

fn bounded_pane_output(
    text: &str,
    truncated: bool,
    bytes: usize,
    lines: usize,
) -> Result<agent_proc_core::surface::OutputSnapshot, CoreError> {
    if text.len() > MAX_OUTPUT_BYTES {
        return Err(error(
            ErrorCode::SurfaceUnreachable,
            "Herdr 日誌回應超過位元組上限",
        ));
    }
    if bytes == 0 || lines == 0 {
        return Ok(agent_proc_core::surface::OutputSnapshot {
            text: String::new(),
            truncated: truncated || !text.is_empty(),
        });
    }
    let mut start = text.len().saturating_sub(bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = &text[start..];
    let skip = if tail.ends_with('\n') {
        lines
    } else {
        lines - 1
    };
    let line_start = tail
        .rmatch_indices('\n')
        .nth(skip)
        .map_or(0, |(at, _)| at + 1);
    let incomplete = if start > 0 {
        tail.find('\n').map_or(tail.len(), |at| at + 1)
    } else {
        0
    };
    let offset = line_start.max(incomplete);
    Ok(agent_proc_core::surface::OutputSnapshot {
        text: tail[offset..].into(),
        truncated: truncated || start > 0 || offset > 0,
    })
}

fn reserve_herdr_stage(
    registry: &dyn Registry,
    scope: &ScopeSummary,
    request: &EnsureRequest,
    fingerprint: &str,
    phase: HerdrPendingPhase,
    resource: &PendingResource,
) -> Result<(), CoreError> {
    let mut summary = scope.clone();
    summary.host_surface = "herdr".into();
    summary.process_status = ProcessStatus::Unknown;
    summary.boundary_quality = BoundaryQuality::Degraded;
    summary.boundary_reference = Some(BoundaryReference::HerdrPane {
        scope_id: scope.scope_id.0.clone(),
    });
    let surface = SurfaceReference {
        kind: SurfaceKind::Herdr,
        workspace_id: resource.workspace_id.clone(),
        pane_id: resource.pane_id.clone(),
        tab_id: resource.tab_id.clone(),
        terminal_id: resource.terminal_id.clone(),
        herdr_target: Some(request.herdr_target.clone()),
        boundary_quality: BoundaryQuality::Degraded,
        created_workspace: resource.created_workspace && resource.workspace_id.is_some(),
        created_pane: resource.pane_creation_attempted && resource.pane_id.is_some(),
        stop_authority_lost: false,
    };
    registry.reserve_herdr(
        &ScopeRecord {
            summary: summary.clone(),
            argv_fingerprint: fingerprint.into(),
            pid_start_time: None,
        },
        &ScopeLaunch {
            scope_id: summary.scope_id.clone(),
            argv_redacted: redact_argv(&request.argv),
            cwd: request.cwd.clone(),
            log_path: None,
            log_file_id: None,
            root_pid: None,
            surface: surface.clone(),
        },
        &HerdrPending {
            service_key: scope.service_key.clone(),
            scope_id: summary.scope_id,
            phase,
            surface,
        },
    )
}

impl RequestHandler for Coordinator {
    fn start_background(self: Arc<Self>) {
        let cleanup = self
            .log_retention
            .as_ref()
            .is_some_and(log_retention::LogRetention::cleanup_enabled);
        let mut background = self
            .background
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if background.is_some() {
            return;
        }
        let (wake, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let reconcile =
            (self.reconcile_interval != 0).then(|| Duration::from_secs(self.reconcile_interval));
        let coordinator = Arc::clone(&self);
        let health = (self.health_interval != 0).then(|| Duration::from_secs(self.health_interval));
        let handle = thread::spawn(move || {
            let cancelled = || worker_cancel.load(Ordering::Acquire);
            // SQLite 開啟時已撤回舊停止權。即使關閉週期監看，也要做一次開機後校正。
            let _ = coordinator.reconcile_known_while(true, true, true, cancelled);
            let mut next_sweep = cleanup.then(Instant::now);
            let mut next_reconcile = reconcile.map(|interval| Instant::now() + interval);
            let mut next_health = health.map(|interval| Instant::now() + interval);
            while !cancelled() {
                let now = Instant::now();
                if next_sweep.is_some_and(|due| due <= now) {
                    coordinator.prune_logs(cancelled);
                    next_sweep = Some(Instant::now() + log_retention::SWEEP_INTERVAL);
                }
                let herdr_due = next_reconcile.is_some_and(|due| due <= now);
                let health_due = next_health.is_some_and(|due| due <= now);
                if (herdr_due || health_due) && !cancelled() {
                    let _ =
                        coordinator.reconcile_known_while(herdr_due, health_due, false, cancelled);
                    if herdr_due {
                        next_reconcile = reconcile.map(|interval| Instant::now() + interval);
                    }
                    if health_due {
                        next_health = health.map(|interval| Instant::now() + interval);
                    }
                }
                let Some(next) = next_sweep
                    .into_iter()
                    .chain(next_reconcile)
                    .chain(next_health)
                    .min()
                else {
                    break;
                };
                if receiver.recv_timeout(next.saturating_duration_since(Instant::now()))
                    != Err(mpsc::RecvTimeoutError::Timeout)
                {
                    break;
                }
            }
        });
        *background = Some(BackgroundWorker {
            cancel,
            wake,
            handle,
        });
    }

    fn stop_background(&self) {
        if let Some(worker) = self
            .background
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            worker.cancel.store(true, Ordering::Release);
            let _ = worker.wake.send(());
            let _ = worker.handle.join();
        }
    }

    fn herdr_reconcile_interval_seconds(&self) -> u64 {
        self.reconcile_interval
    }

    fn handle(&self, request: Request) -> Response {
        let result = match request {
            Request::Ensure(request) => self.ensure(&request),
            Request::List(request) => self.list(&request),
            Request::Discover(request) => self.discover_project(&request),
            Request::Surfaces(request) => self.surfaces(&request),
            Request::Inspect(request) => self.inspect(&request),
            Request::Logs(request) => self.logs(&request),
            Request::Stop(request) => self.stop(&request),
            Request::ResolvePending(request) => self.resolve_pending(&request),
            Request::Ping | Request::Status | Request::Shutdown => {
                Err(error(ErrorCode::InvalidRequest, "此請求由 IPC 層處理"))
            }
        };
        match result {
            Ok(response) => response,
            Err(cause) => Response::error(cause.code, redact_text(&cause.message)),
        }
    }
}

fn redact_evidence<T>(evidence: Evidence<T>, redact: impl FnOnce(T) -> T) -> Evidence<T> {
    match evidence {
        Evidence::Present(value) => Evidence::Present(redact(value)),
        Evidence::Missing(MissingReason::Unavailable(reason)) => {
            Evidence::Missing(MissingReason::Unavailable(redact_text(&reason)))
        }
        missing => missing,
    }
}

fn surface(quality: BoundaryQuality) -> SurfaceReference {
    SurfaceReference {
        kind: SurfaceKind::Managed,
        workspace_id: None,
        pane_id: None,
        boundary_quality: quality,
        ..SurfaceReference::default()
    }
}

fn verified_boundary(reference: &BoundaryReference, quality: BoundaryQuality) -> bool {
    quality != BoundaryQuality::Unverified
        && !matches!(
            reference,
            BoundaryReference::Stub { .. } | BoundaryReference::HerdrPane { .. }
        )
}

fn herdr_reason(reason: LaunchError) -> &'static str {
    match reason {
        LaunchError::Probe(error) => error.reason(),
        LaunchError::Workspace(WorkspaceIssue::NoMatch) => {
            "workspace_not_found：沒有相符的 Herdr 工作區"
        }
        LaunchError::Workspace(WorkspaceIssue::Ambiguous) => {
            "workspace_ambiguous：Herdr 工作區不唯一"
        }
        LaunchError::Workspace(WorkspaceIssue::MissingPane) => {
            "pane_unavailable：工作區沒有可明確分割的 pane"
        }
        LaunchError::Workspace(WorkspaceIssue::UnreadableCwd) => "cwd_unverified：無法確認工作目錄",
        LaunchError::UnsupportedCommand | LaunchError::ShellUnverified => {
            "shell_unverified：shell 或 argv 不在已驗證範圍"
        }
        LaunchError::IdentityUnverified => "identity_unverified：服務程序身分尚未驗證",
        LaunchError::Persistence => "persistence_failed：Herdr 寫前保留失敗",
    }
}

fn windows_domain(key: &ServiceKey) -> bool {
    cfg!(windows) && key.domain.0 == "local"
}

fn suspected_target(candidate: &ClassifiedCandidate, request: &EnsureRequest) -> bool {
    candidate
        .matched_by
        .contains(&MatchCriterion::ArgvFingerprint)
        || candidate.matched_by.contains(&MatchCriterion::ProjectCwd)
            && (request
                .declared_port
                .is_some_and(|port| candidate.candidate.port == Some(port))
                || candidate.candidate.name.as_deref() == Some(&request.service_name))
}

fn conflict(scope: ScopeSummary, request: &EnsureRequest) -> Response {
    Response::Error {
        code: ErrorCode::ServiceConflict,
        message: "同鍵服務已存活，啟動命令不相容或要求明確啟動".into(),
        existing: Some(Box::new(scope)),
        requested: Some(Box::new(LaunchRequestSummary {
            mode: request.mode,
            argv_redacted: redact_argv(&request.argv),
            cwd: redact_text(&request.cwd),
            declared_port: request.declared_port,
        })),
    }
}

fn error(code: ErrorCode, message: impl Into<String>) -> CoreError {
    CoreError {
        code,
        message: message.into(),
    }
}

fn io_error(cause: std::io::Error) -> CoreError {
    error(ErrorCode::StartFailed, cause.to_string())
}

fn lock_error<T>(_: T) -> CoreError {
    error(ErrorCode::StartFailed, "同鍵鎖狀態不可用")
}

/// 避免已確認無效的舊記錄遮蔽外部候選。
struct EmptyRegistry;

impl Registry for EmptyRegistry {
    fn get(&self, _: &ServiceKey) -> Result<Option<ScopeSummary>, CoreError> {
        Ok(None)
    }
    fn save(&self, _: &ScopeSummary) -> Result<(), CoreError> {
        unreachable!()
    }
    fn create(&self, _: &ScopeRecord) -> Result<(), CoreError> {
        unreachable!()
    }
}

#[cfg(test)]
mod managed_log_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn managed_log_chunks_keep_utf8_and_secret_tokens_intact() {
        for (input, limit, split, expected) in [
            ("甲乙\n", 5, 3, "甲乙\n"),
            ("前 token=sample\n", 14, 4, "前 token=***\n"),
            (
                "ok password: \"demo value\"\n",
                25,
                3,
                "ok password: \"***\"\n",
            ),
        ] {
            let read = |start| {
                read_managed_log_cursor(
                    Cursor::new(input),
                    input.len() as u64,
                    Some(start),
                    limit,
                    10,
                )
                .unwrap()
            };
            let Response::Logs {
                text: first,
                next_offset: Some(next),
                ..
            } = read(0)
            else {
                panic!("預期第一區塊");
            };
            assert_eq!(next, split);
            let Response::Logs {
                text: second,
                next_offset: Some(end),
                ..
            } = read(next)
            else {
                panic!("預期第二區塊");
            };
            assert_eq!(end, input.len() as u64);
            assert_eq!(first + &second, expected);
        }
    }

    #[test]
    fn managed_log_cursor_reads_raw_offsets_and_redacts_complete_lines() {
        let log = "舊\n新\npassword=測試值\n";
        assert_eq!(
            read_managed_log_cursor(Cursor::new(log), log.len() as u64, Some(4), 64, 1).unwrap(),
            Response::Logs {
                text: "新\npassword=***\n".into(),
                truncated: false,
                source: Some(LogSource::Managed),
                next_offset: Some(27),
                reset: false,
            }
        );
    }

    #[test]
    fn managed_log_cursor_waits_for_partial_line_and_advances_over_full_chunks() {
        for (log, offset, limit, expected, next) in [
            ("a\npart", 0, 8, "a\n", 2),
            ("a\npart", 2, 8, "", 2),
            ("a\npartial\n", 2, 8, "partial\n", 10),
            ("123456789", 0, 4, "1234", 4),
            ("123456789", 4, 4, "5678", 8),
        ] {
            let Response::Logs {
                text,
                next_offset,
                reset,
                ..
            } = read_managed_log_cursor(
                Cursor::new(log),
                log.len() as u64,
                Some(offset),
                limit,
                10,
            )
            .unwrap()
            else {
                panic!("預期續讀日誌");
            };
            assert_eq!(
                (text.as_str(), next_offset, reset),
                (expected, Some(next), false)
            );
        }
    }

    #[test]
    fn managed_log_cursor_resets_after_truncation() {
        assert_eq!(
            read_managed_log_cursor(Cursor::new("新\n"), 4, Some(128), 64, 10).unwrap(),
            Response::Logs {
                text: "新\n".into(),
                truncated: false,
                source: Some(LogSource::Managed),
                next_offset: Some(4),
                reset: true,
            }
        );
    }

    #[test]
    fn managed_log_cursor_initial_tail_keeps_partial_line_for_next_poll() {
        let log = "old\nkeep\npart";
        assert_eq!(
            read_managed_log_cursor(Cursor::new(log), 13, None, 10, 1).unwrap(),
            Response::Logs {
                text: "keep\n".into(),
                truncated: true,
                source: Some(LogSource::Managed),
                next_offset: Some(9),
                reset: false,
            }
        );
    }
}
