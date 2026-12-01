//! 啟動落點決策；正式 Herdr provider 尚未具備服務生命週期能力。

use std::sync::Arc;

use agent_proc_core::discovery::ProcessCandidate;
use agent_proc_core::protocol::{EnsureRequest, HerdrTarget, SurfacePreference};
use agent_proc_core::surface::{
    HostSurfaceProvider, OutputLimits, OutputSnapshot, SurfaceAvailability, SurfaceKind,
    SurfaceReference, SurfaceSpawn,
};
use agent_proc_core::traits::SpawnRequest;
use agent_proc_core::types::ServiceKey;
use agent_proc_core::types::{BoundaryReference, ProcessIdentity, ProcessStatus};
use agent_proc_core::{CoreError, ErrorCode, ProjectId};
use agent_proc_surface_herdr::{
    HerdrProbe, LaunchError, LaunchOutcome, LaunchProgress, ProbeError, ReadonlyError,
    ReconcileOutcome, ReconcileRequest, StopFault, StopObserver, StopOperation, StopSurfaceRequest,
};
use std::sync::Arc as Shared;

const CI_FALLBACK: &str = "ci_policy：CI 環境預設使用 managed surface";
const PROVIDER_NOT_READY: &str = "provider_not_ready：Herdr adapter 尚未具備完整服務管理能力";

/// 探測結果與 adapter 能力分離；測試可注入可用的 provider。
pub trait HerdrPlacementProvider: HostSurfaceProvider + Send + Sync {
    fn availability_for(&self, target: &HerdrTarget) -> Result<bool, ProbeError>;

    fn launch(&self, _: &HerdrLaunchContext, _: Shared<LaunchProgress>) -> LaunchOutcome {
        LaunchOutcome::SafeFallback(LaunchError::UnsupportedCommand)
    }

    /// 只讀保存的專用 pane；正式 provider 開放前預設拒絕。
    fn read_pane(&self, _: &SurfaceReference, _: u32) -> Result<OutputSnapshot, CoreError> {
        Err(unavailable())
    }

    /// 候選由本次 client 的 target 決定，絕不以 daemon 環境補足。
    fn discover(
        &self,
        request: &EnsureRequest,
        key: &ServiceKey,
    ) -> Result<Vec<ProcessCandidate>, CoreError> {
        self.discover_project(&request.herdr_target, key, &request.cwd)
    }

    fn discover_project(
        &self,
        _: &HerdrTarget,
        _: &ServiceKey,
        _: &str,
    ) -> Result<Vec<ProcessCandidate>, CoreError> {
        Ok(Vec::new())
    }

    fn reconcile(&self, _: ReconcileRequest) -> ReconcileOutcome {
        ReconcileOutcome::Unreachable(ReadonlyError::Incompatible)
    }

    fn stop_service(
        &self,
        request: StopSurfaceRequest,
        _: Arc<StopObserver>,
        _: bool,
    ) -> StopOperation {
        StopOperation {
            attempts: 0,
            fault: Some(StopFault::SurfaceUnreachable),
            transport_uncertain: false,
            pane_id: request.surface.pane_id,
        }
    }
}

/// daemon 內部上下文，絕不以 Agent 來源標籤取代 HerdrTarget。
pub struct HerdrLaunchContext {
    pub target: HerdrTarget,
    pub project: ProjectId,
    pub create_workspace: bool,
    pub argv: Vec<String>,
    pub cwd: String,
    pub confirmation: Option<(
        std::time::Instant,
        Shared<agent_proc_surface_herdr::LaunchVerifier>,
    )>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub kind: SurfaceKind,
    pub fallback_reason: Option<String>,
}

pub struct PlacementEngine {
    herdr: Arc<dyn HerdrPlacementProvider>,
}

impl Default for PlacementEngine {
    fn default() -> Self {
        Self::new(Arc::new(UnavailableHerdr))
    }
}

impl PlacementEngine {
    pub fn new(herdr: Arc<dyn HerdrPlacementProvider>) -> Self {
        Self { herdr }
    }

    pub fn select(&self, request: &EnsureRequest) -> Result<Placement, CoreError> {
        match request.surface {
            SurfacePreference::Managed => Ok(Placement {
                kind: SurfaceKind::Managed,
                fallback_reason: None,
            }),
            SurfacePreference::Auto if request.ci => Ok(Placement {
                kind: SurfaceKind::Managed,
                fallback_reason: Some(CI_FALLBACK.into()),
            }),
            preference => {
                let availability = self.herdr_availability(&request.herdr_target);
                if availability.available {
                    return Ok(Placement {
                        kind: SurfaceKind::Herdr,
                        fallback_reason: None,
                    });
                }
                if preference == SurfacePreference::Herdr {
                    Err(CoreError {
                        code: ErrorCode::SurfaceUnavailable,
                        message: availability
                            .reason
                            .unwrap_or_else(|| PROVIDER_NOT_READY.into()),
                    })
                } else {
                    Ok(Placement {
                        kind: SurfaceKind::Managed,
                        fallback_reason: availability.reason,
                    })
                }
            }
        }
    }

    pub fn herdr_availability(&self, target: &HerdrTarget) -> SurfaceAvailability {
        let reason = match self.herdr.availability_for(target) {
            Ok(true) => None,
            Ok(false) => Some(PROVIDER_NOT_READY.into()),
            Err(error) => Some(error.reason().into()),
        };
        SurfaceAvailability {
            available: reason.is_none(),
            reason,
        }
    }

    pub fn discover_project(
        &self,
        target: &HerdrTarget,
        key: &ServiceKey,
        root: &str,
    ) -> Vec<ProcessCandidate> {
        self.herdr
            .discover_project(target, key, root)
            .unwrap_or_default()
    }

    pub fn spawn_herdr(&self, request: &SpawnRequest) -> Result<SurfaceSpawn, CoreError> {
        let spawned = self.herdr.spawn(request)?;
        if spawned.surface.kind != SurfaceKind::Herdr {
            return Err(CoreError {
                code: ErrorCode::SurfaceUnavailable,
                message: "Herdr provider 回傳不相符的 surface".into(),
            });
        }
        Ok(spawned)
    }

    pub fn launch_herdr(
        &self,
        context: &HerdrLaunchContext,
        progress: Shared<LaunchProgress>,
    ) -> LaunchOutcome {
        self.herdr.launch(context, progress)
    }

    pub fn read_pane(
        &self,
        reference: &SurfaceReference,
        max_lines: u32,
    ) -> Result<OutputSnapshot, CoreError> {
        self.herdr.read_pane(reference, max_lines)
    }

    pub fn discover(&self, request: &EnsureRequest, key: &ServiceKey) -> Vec<ProcessCandidate> {
        if request.surface == SurfacePreference::Managed || request.ci {
            return Vec::new();
        }
        // 正式 PendingAdapter 預設不列舉；查詢失敗不能遮蔽 OS 候選。
        self.herdr.discover(request, key).unwrap_or_default()
    }

    pub fn reconcile(&self, request: ReconcileRequest) -> ReconcileOutcome {
        self.herdr.reconcile(request)
    }

    pub fn stop_herdr(
        &self,
        request: StopSurfaceRequest,
        observer: Arc<StopObserver>,
        dry_run: bool,
    ) -> StopOperation {
        self.herdr.stop_service(request, observer, dry_run)
    }

    pub fn terminate_herdr(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        self.herdr.terminate(boundary, identity)
    }
}

/// 正式探測使用 client 的目標；PendingAdapter 仍不提供服務管理能力。
pub struct ProbedHerdr {
    probe: HerdrProbe,
}

impl ProbedHerdr {
    pub fn new(probe: HerdrProbe) -> Self {
        Self { probe }
    }

    pub fn native() -> Self {
        Self::new(HerdrProbe::native())
    }
}

impl HerdrPlacementProvider for ProbedHerdr {
    fn availability_for(&self, target: &HerdrTarget) -> Result<bool, ProbeError> {
        let report = self.probe.probe(target);
        report.result.map(|_| report.availability.available)
    }

    // pane.process_info 不含可信 pwsh 版本；正式 adapter 在 6.7 前不可寫入。
    fn launch(&self, _: &HerdrLaunchContext, _: Shared<LaunchProgress>) -> LaunchOutcome {
        LaunchOutcome::SafeFallback(LaunchError::UnsupportedCommand)
    }
}

impl HostSurfaceProvider for ProbedHerdr {
    fn availability(&self) -> Result<SurfaceAvailability, CoreError> {
        UnavailableHerdr.availability()
    }

    fn spawn(&self, request: &SpawnRequest) -> Result<SurfaceSpawn, CoreError> {
        UnavailableHerdr.spawn(request)
    }

    fn read_output(
        &self,
        request: &SpawnRequest,
        limits: OutputLimits,
    ) -> Result<OutputSnapshot, CoreError> {
        UnavailableHerdr.read_output(request, limits)
    }

    fn liveness(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        UnavailableHerdr.liveness(boundary, identity)
    }

    fn terminate(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError> {
        UnavailableHerdr.terminate(boundary, identity)
    }
}

/// 6.4–6.7 整合驗收前，正式 provider 不得宣稱 available。
pub struct UnavailableHerdr;

impl HerdrPlacementProvider for UnavailableHerdr {
    fn availability_for(&self, _: &HerdrTarget) -> Result<bool, ProbeError> {
        Ok(false)
    }
}

impl HostSurfaceProvider for UnavailableHerdr {
    fn availability(&self) -> Result<SurfaceAvailability, CoreError> {
        Ok(SurfaceAvailability {
            available: false,
            reason: Some(PROVIDER_NOT_READY.into()),
        })
    }

    fn spawn(&self, _: &SpawnRequest) -> Result<SurfaceSpawn, CoreError> {
        Err(unavailable())
    }

    fn read_output(&self, _: &SpawnRequest, _: OutputLimits) -> Result<OutputSnapshot, CoreError> {
        Err(unavailable())
    }

    fn liveness(
        &self,
        _: &BoundaryReference,
        _: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError> {
        Err(unavailable())
    }

    fn terminate(&self, _: &BoundaryReference, _: &ProcessIdentity) -> Result<(), CoreError> {
        Err(unavailable())
    }
}

fn unavailable() -> CoreError {
    CoreError {
        code: ErrorCode::SurfaceUnavailable,
        message: PROVIDER_NOT_READY.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use agent_proc_core::protocol::LaunchMode;
    use agent_proc_core::types::{ExecutionDomain, ProjectId};
    use agent_proc_surface_herdr::{
        Clock, EndpointResolver, PendingAdapter, SystemClock, Transport,
    };

    struct Resolver(Arc<AtomicUsize>);

    impl EndpointResolver for Resolver {
        fn resolve(
            &self,
            target: &HerdrTarget,
            _: Instant,
            _: &dyn Clock,
        ) -> Result<String, ProbeError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            match target {
                HerdrTarget::Endpoint(endpoint) => Ok(endpoint.clone()),
                _ => panic!("只接受測試指定的端點"),
            }
        }
    }

    struct TransportFixture {
        calls: Arc<AtomicUsize>,
        delay: Duration,
    }

    impl Transport for TransportFixture {
        fn exchange(
            &self,
            endpoint: &str,
            request: &[u8],
            _: Instant,
            _: &dyn Clock,
        ) -> Result<Vec<u8>, ProbeError> {
            assert_eq!(endpoint, "isolated-endpoint");
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.delay);
            let value: serde_json::Value = serde_json::from_slice(request).unwrap();
            match value["method"].as_str() {
                Some("ping") => Ok(b"{\"id\":\"probe:ping\",\"result\":{\"type\":\"pong\"}}\n".to_vec()),
                Some("session.snapshot") => Ok(b"{\"id\":\"probe:snapshot\",\"result\":{\"type\":\"session_snapshot\",\"snapshot\":{\"version\":\"test\",\"protocol\":22}}}\n".to_vec()),
                _ => panic!("不可呼叫非唯讀探測方法"),
            }
        }
    }

    fn fixture(delay: Duration) -> (PlacementEngine, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let resolves = Arc::new(AtomicUsize::new(0));
        let exchanges = Arc::new(AtomicUsize::new(0));
        let probe = HerdrProbe::new(
            Arc::new(Resolver(resolves.clone())),
            Arc::new(TransportFixture {
                calls: exchanges.clone(),
                delay,
            }),
            Arc::new(SystemClock),
            Arc::new(PendingAdapter),
        );
        (
            PlacementEngine::new(Arc::new(ProbedHerdr::new(probe))),
            resolves,
            exchanges,
        )
    }

    fn request(surface: SurfacePreference, ci: bool) -> EnsureRequest {
        EnsureRequest {
            project: ProjectId("project".into()),
            project_root: "project".into(),
            domain: ExecutionDomain("local".into()),
            service_name: "test".into(),
            argv: vec!["test".into()],
            cwd: "project".into(),
            declared_port: None,
            surface,
            create_workspace: false,
            session_id: None,
            ci,
            herdr_target: HerdrTarget::Endpoint("isolated-endpoint".into()),
            mode: LaunchMode::Ensure,
            readiness_timeout_ms: 0,
        }
    }

    #[test]
    fn managed_and_ci_do_not_resolve_or_exchange() {
        let (engine, resolves, exchanges) = fixture(Duration::ZERO);
        let managed = engine
            .select(&request(SurfacePreference::Managed, false))
            .unwrap();
        let ci = engine
            .select(&request(SurfacePreference::Auto, true))
            .unwrap();
        assert_eq!(managed.fallback_reason, None);
        assert!(ci.fallback_reason.unwrap().starts_with("ci_policy"));
        assert_eq!(resolves.load(Ordering::SeqCst), 0);
        assert_eq!(exchanges.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn production_stop_adapter_never_resolves_or_writes_a_pane() {
        let (engine, resolves, exchanges) = fixture(Duration::ZERO);
        let result = engine.stop_herdr(
            StopSurfaceRequest {
                target: HerdrTarget::Endpoint("isolated-endpoint".into()),
                surface: SurfaceReference {
                    kind: SurfaceKind::Herdr,
                    pane_id: Some("pane-test".into()),
                    created_pane: true,
                    ..SurfaceReference::default()
                },
                deadline: Instant::now() + agent_proc_surface_herdr::HERDR_STOP_TIMEOUT,
            },
            Arc::new(|_, _| panic!("正式 provider 不得執行停止核對")),
            false,
        );
        assert_eq!(result.attempts, 0);
        assert_eq!(result.fault, Some(StopFault::SurfaceUnreachable));
        assert_eq!(resolves.load(Ordering::SeqCst), 0);
        assert_eq!(exchanges.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn successful_read_only_probe_still_falls_back_to_managed() {
        let (engine, resolves, exchanges) = fixture(Duration::ZERO);
        let placement = engine
            .select(&request(SurfacePreference::Auto, false))
            .unwrap();
        assert_eq!(placement.kind, SurfaceKind::Managed);
        assert!(
            placement
                .fallback_reason
                .unwrap()
                .starts_with("provider_not_ready")
        );
        assert_eq!(resolves.load(Ordering::SeqCst), 1);
        assert_eq!(exchanges.load(Ordering::SeqCst), 2);
        let error = engine
            .select(&request(SurfacePreference::Herdr, false))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::SurfaceUnavailable);
        assert!(error.message.starts_with("provider_not_ready"));
    }

    #[test]
    fn probe_timeout_and_busy_are_bounded_for_placement() {
        let (engine, _, exchanges) = fixture(Duration::from_millis(750));
        let started = Instant::now();
        let placement = engine
            .select(&request(SurfacePreference::Auto, false))
            .unwrap();
        assert!(started.elapsed() < Duration::from_millis(650));
        assert!(
            placement
                .fallback_reason
                .unwrap()
                .starts_with("probe_timeout")
        );
        assert_eq!(exchanges.load(Ordering::SeqCst), 1);
        let next = engine
            .select(&request(SurfacePreference::Auto, false))
            .unwrap();
        assert!(next.fallback_reason.unwrap().starts_with("probe_busy"));
    }

    #[test]
    fn production_provider_is_unavailable_even_without_probe() {
        let availability = UnavailableHerdr.availability().unwrap();
        assert!(!availability.available);
        assert!(
            availability
                .reason
                .unwrap()
                .starts_with("provider_not_ready")
        );
    }
}

#[cfg(test)]
#[test]
fn native_provider_refuses_launch_without_trusted_shell_version() {
    let context = HerdrLaunchContext {
        target: HerdrTarget::Endpoint("isolated-endpoint".into()),
        project: ProjectId("project".into()),
        create_workspace: true,
        argv: vec!["node".into(), "app.js".into()],
        cwd: "project".into(),
        confirmation: None,
    };
    assert!(matches!(
        ProbedHerdr::native().launch(&context, Arc::new(|_, _| Ok(()))),
        LaunchOutcome::SafeFallback(LaunchError::UnsupportedCommand)
    ));
}
