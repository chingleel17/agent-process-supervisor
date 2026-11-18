//! 只在明確命名的隔離 session 啟用 Herdr 驗收路徑。

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use agent_proc_core::discovery::{CandidateSource, ProcessCandidate};
use agent_proc_core::protocol::{EnsureRequest, HerdrTarget};
use agent_proc_core::surface::{
    HostSurfaceProvider, OutputLimits, OutputSnapshot, SurfaceAvailability, SurfaceReference,
    SurfaceSpawn,
};
use agent_proc_core::traits::SpawnRequest;
use agent_proc_core::types::{BoundaryReference, ProcessIdentity, ProcessStatus, ServiceKey};
use agent_proc_core::{CoreError, ErrorCode};
use agent_proc_surface_herdr::{
    CliResolver, DiscoveryRequest, HERDR_PROBE_TIMEOUT, HerdrProbe, LaunchError, LaunchLocation,
    LaunchOutcome, LaunchProgress, LaunchRequest, PaneReadRequest, ProbeError, ReadonlyError,
    ReconcileOutcome, ReconcileRequest, StopFault, StopObserver, StopOperation, StopSurfaceRequest,
    SystemClock,
};

use crate::placement::{HerdrLaunchContext, HerdrPlacementProvider, UnavailableHerdr};

const ACCEPTANCE_SHELL: &str = "pwsh 7.6.9";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptanceConfig {
    session: String,
}

impl AcceptanceConfig {
    /// 未達閘門條件一律回固定原因，不記錄使用者的環境變數值。
    pub fn validate(
        session: Option<&str>,
        state: Option<&str>,
        ci: bool,
        state_root: &Path,
    ) -> Result<Self, &'static str> {
        if ci {
            return Err("CI 環境不啟用 Herdr 驗收 provider");
        }
        let name = session.ok_or("缺少驗收 session 名稱")?;
        if !name.starts_with("aps-accept-")
            || name.len() <= "aps-accept-".len()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err("驗收 session 名稱格式無效");
        }
        let state = state
            .filter(|state| !state.is_empty())
            .ok_or("缺少明確的驗收 state 目錄")?;
        if !Path::new(state).is_absolute() || Path::new(state) != state_root {
            return Err("驗收 state 目錄不符合本次 daemon 路徑");
        }
        Ok(Self {
            session: name.to_owned(),
        })
    }

    pub fn from_env(state_root: &Path) -> Result<Self, &'static str> {
        let session = std::env::var("AGENT_PROC_HERDR_ACCEPTANCE_SESSION").ok();
        let state = std::env::var("AGENT_PROC_STATE_DIR").ok();
        Self::validate(
            session.as_deref(),
            state.as_deref(),
            std::env::var_os("CI").is_some(),
            state_root,
        )
    }
}

/// 回傳唯一、執行中、非 default session 的 socket_path；正式實作只讀 session metadata。
pub trait AcceptanceSessionLookup: Send + Sync {
    fn endpoint(&self, session: &str) -> Result<String, ProbeError>;
}

pub struct NativeSessionLookup;
impl AcceptanceSessionLookup for NativeSessionLookup {
    fn endpoint(&self, session: &str) -> Result<String, ProbeError> {
        CliResolver.isolated_session_endpoint(
            session,
            Instant::now() + HERDR_PROBE_TIMEOUT,
            &SystemClock,
        )
    }
}

/// shell 證據只供測試 session；來源可由測試注入，不得用來開放正式 provider。
pub trait AcceptanceShellEvidence: Send + Sync {
    fn observed_shell(&self) -> Option<String>;
}

pub struct EnvironmentShellEvidence(Option<String>);
impl EnvironmentShellEvidence {
    pub fn from_env() -> Self {
        Self(std::env::var("AGENT_PROC_HERDR_ACCEPTANCE_SHELL").ok())
    }
}
impl AcceptanceShellEvidence for EnvironmentShellEvidence {
    fn observed_shell(&self) -> Option<String> {
        self.0.clone()
    }
}

pub struct AcceptanceHerdr {
    config: AcceptanceConfig,
    lookup: Arc<dyn AcceptanceSessionLookup>,
    shell: Arc<dyn AcceptanceShellEvidence>,
    probe: HerdrProbe,
}

impl AcceptanceHerdr {
    pub fn new(
        config: AcceptanceConfig,
        lookup: Arc<dyn AcceptanceSessionLookup>,
        shell: Arc<dyn AcceptanceShellEvidence>,
        probe: HerdrProbe,
    ) -> Self {
        Self {
            config,
            lookup,
            shell,
            probe,
        }
    }

    fn target(&self, target: &HerdrTarget) -> Result<HerdrTarget, ProbeError> {
        match target {
            HerdrTarget::Session(name) if name == &self.config.session => {}
            HerdrTarget::Endpoint(endpoint) if !endpoint.is_empty() => {}
            _ => return Err(ProbeError::NotFound),
        }
        let endpoint = self.lookup.endpoint(&self.config.session)?;
        if let HerdrTarget::Endpoint(requested) = target
            && requested != &endpoint
        {
            return Err(ProbeError::NotFound);
        }
        Ok(HerdrTarget::Endpoint(endpoint))
    }
}

/// 無效閘門連 probe 都不執行；預設建置仍沿用原本的正式 PendingAdapter。
pub fn gated_provider(
    config: Result<AcceptanceConfig, &'static str>,
    lookup: Arc<dyn AcceptanceSessionLookup>,
    shell: Arc<dyn AcceptanceShellEvidence>,
    probe: HerdrProbe,
) -> Arc<dyn HerdrPlacementProvider> {
    match config {
        Ok(config) => Arc::new(AcceptanceHerdr::new(config, lookup, shell, probe)),
        Err(_) => Arc::new(UnavailableHerdr),
    }
}

fn unavailable() -> CoreError {
    CoreError {
        code: ErrorCode::SurfaceUnavailable,
        message: "Herdr 驗收 target 或 session 不可用".into(),
    }
}

impl HerdrPlacementProvider for AcceptanceHerdr {
    fn availability_for(&self, target: &HerdrTarget) -> Result<bool, ProbeError> {
        let target = self.target(target)?;
        self.probe.probe(&target).result.map(|_| true)
    }

    fn launch(&self, context: &HerdrLaunchContext, progress: Arc<LaunchProgress>) -> LaunchOutcome {
        if self.shell.observed_shell().as_deref() != Some(ACCEPTANCE_SHELL) {
            return LaunchOutcome::SafeFallback(LaunchError::ShellUnverified);
        }
        let target = match self.target(&context.target) {
            Ok(target) => target,
            Err(error) => return LaunchOutcome::SafeFallback(LaunchError::Probe(error)),
        };
        self.probe.launch_with_progress(
            LaunchRequest {
                target,
                project_id: context.project.0.clone(),
                cwd: context.cwd.clone(),
                create_workspace: context.create_workspace,
                shell: ACCEPTANCE_SHELL.into(),
                argv: context.argv.clone(),
                windows: cfg!(windows),
            },
            progress,
        )
    }

    fn read_pane(
        &self,
        reference: &SurfaceReference,
        max_lines: u32,
    ) -> Result<OutputSnapshot, CoreError> {
        let target = self
            .target(reference.herdr_target.as_ref().ok_or_else(unavailable)?)
            .map_err(|_| unavailable())?;
        let location = LaunchLocation {
            workspace_id: reference.workspace_id.clone().ok_or_else(unavailable)?,
            tab_id: reference.tab_id.clone().ok_or_else(unavailable)?,
            pane_id: reference.pane_id.clone().ok_or_else(unavailable)?,
            terminal_id: reference.terminal_id.clone().ok_or_else(unavailable)?,
            created_workspace: reference.created_workspace,
            created_pane: reference.created_pane,
        };
        let result = self
            .probe
            .read_pane(PaneReadRequest {
                target,
                location,
                max_lines,
            })
            .map_err(|_| unavailable())?;
        Ok(OutputSnapshot {
            text: result.text,
            truncated: result.truncated,
        })
    }

    fn discover(
        &self,
        request: &EnsureRequest,
        _: &ServiceKey,
    ) -> Result<Vec<ProcessCandidate>, CoreError> {
        let target = self
            .target(&request.herdr_target)
            .map_err(|_| unavailable())?;
        let candidates = self
            .probe
            .discover_panes(DiscoveryRequest {
                target,
                project_id: request.project.0.clone(),
                cwd: request.cwd.clone(),
                windows: cfg!(windows) && request.domain.0 == "local",
            })
            .map_err(|_| unavailable())?;
        Ok(candidates
            .into_iter()
            .map(|candidate| ProcessCandidate {
                domain: request.domain.clone(),
                pid: candidate.pid,
                source: CandidateSource::Herdr,
                name: Some(candidate.name),
                port: None,
            })
            .collect())
    }

    fn reconcile(&self, mut request: ReconcileRequest) -> ReconcileOutcome {
        if request.surface.herdr_target.as_ref() != Some(&request.target) {
            return ReconcileOutcome::Unreachable(ReadonlyError::Incompatible);
        }
        match self.target(&request.target) {
            Ok(target) => request.target = target,
            Err(_) => return ReconcileOutcome::Unreachable(ReadonlyError::Incompatible),
        }
        self.probe.reconcile(request)
    }

    fn stop_service(
        &self,
        mut request: StopSurfaceRequest,
        observer: Arc<StopObserver>,
        dry_run: bool,
    ) -> StopOperation {
        let rejected = || StopOperation {
            attempts: 0,
            fault: Some(StopFault::PolicyDenied),
            transport_uncertain: false,
            pane_id: request.surface.pane_id.clone(),
        };
        if request.surface.herdr_target.as_ref() != Some(&request.target) {
            return rejected();
        }
        let Ok(target) = self.target(&request.target) else {
            return rejected();
        };
        request.target = target;
        if dry_run {
            self.probe.preview_stop(request, observer)
        } else {
            self.probe.stop_service(request, observer)
        }
    }
}

impl HostSurfaceProvider for AcceptanceHerdr {
    fn availability(&self) -> Result<SurfaceAvailability, CoreError> {
        Ok(SurfaceAvailability {
            available: false,
            reason: Some("驗收 provider 僅接受明確 target".into()),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use agent_proc_core::surface::SurfaceKind;
    use agent_proc_core::types::{BoundaryQuality, ExecutionDomain, ProjectId};
    use agent_proc_surface_herdr::{
        Clock, CwdResolver, EndpointResolver, PendingAdapter, StopCheck, StopLiveness, SystemClock,
        Transport, workspace_label,
    };
    use serde_json::{Value, json};

    const SESSION: &str = "aps-accept-fixture";
    const ENDPOINT: &str = "isolated-endpoint";

    struct Lookup(Arc<AtomicUsize>);
    impl AcceptanceSessionLookup for Lookup {
        fn endpoint(&self, name: &str) -> Result<String, ProbeError> {
            assert_eq!(name, SESSION);
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ENDPOINT.into())
        }
    }

    struct Shell(Option<String>);
    impl AcceptanceShellEvidence for Shell {
        fn observed_shell(&self) -> Option<String> {
            self.0.clone()
        }
    }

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
                HerdrTarget::Endpoint(value) if value == ENDPOINT => Ok(value.clone()),
                _ => panic!("不得解析其他 session 或 default"),
            }
        }
    }

    struct Paths;
    impl CwdResolver for Paths {
        fn canonicalize(&self, path: &str) -> Option<String> {
            Some(path.into())
        }
    }

    struct FakeTransport {
        methods: Mutex<Vec<String>>,
        created: AtomicBool,
        submitted: AtomicBool,
        shell_name: Mutex<String>,
    }
    impl FakeTransport {
        fn methods(&self) -> Vec<String> {
            self.methods.lock().unwrap().clone()
        }
    }
    impl Transport for FakeTransport {
        fn exchange(
            &self,
            endpoint: &str,
            request: &[u8],
            _: Instant,
            _: &dyn Clock,
        ) -> Result<Vec<u8>, ProbeError> {
            assert_eq!(endpoint, ENDPOINT);
            let input: Value = serde_json::from_slice(request).unwrap();
            let method = input["method"].as_str().unwrap();
            self.methods.lock().unwrap().push(method.into());
            let created = self.created.load(Ordering::SeqCst);
            let pane = json!({"pane_id":"w1:p1","workspace_id":"w1","tab_id":"w1:t1",
                "terminal_id":"term-1","cwd":"c:/work/app","focused":false,"agent_status":"unknown","revision":1});
            let workspace = json!({"workspace_id":"w1","label":workspace_label("c:/work/app")});
            let result = match method {
                "ping" => json!({"type":"pong"}),
                "session.snapshot" => {
                    json!({"type":"session_snapshot","snapshot":{"version":"fixture","protocol":22,
                    "workspaces": if created { vec![workspace.clone()] } else { vec![] },
                    "tabs": if created { vec![json!({"tab_id":"w1:t1","workspace_id":"w1"})] } else { vec![] },
                    "panes": if created { vec![pane.clone()] } else { vec![] },"layouts":[],"agents":[]}})
                }
                "workspace.list" => {
                    json!({"type":"workspace_list","workspaces": if created { vec![workspace] } else { vec![] }})
                }
                "pane.list" => {
                    json!({"type":"pane_list","panes": if created { vec![pane.clone()] } else { vec![] }})
                }
                "workspace.create" => {
                    self.created.store(true, Ordering::SeqCst);
                    json!({"type":"workspace_created","workspace":{"workspace_id":"w1"},
                        "tab":{"tab_id":"w1:t1","workspace_id":"w1"},"root_pane":pane})
                }
                "pane.get" => json!({"type":"pane_info","pane":pane}),
                "pane.process_info" => {
                    let shell = self.shell_name.lock().unwrap().clone();
                    let mut rows = vec![json!({"pid":10,"name":shell})];
                    if self.submitted.load(Ordering::SeqCst) {
                        rows.push(json!({"pid":20,"name":"node","argv":["node","app.js"],"cwd":"c:/work/app"}));
                    }
                    json!({"type":"pane_process_info","process_info":{"pane_id":"w1:p1","shell_pid":10,"foreground_processes":rows}})
                }
                "pane.send_input" => {
                    self.submitted.store(true, Ordering::SeqCst);
                    json!({"type":"ok"})
                }
                "pane.read" => {
                    json!({"type":"pane_read","read":{"pane_id":"w1:p1","workspace_id":"w1","tab_id":"w1:t1",
                    "source":"recent_unwrapped","format":"text","text":"fixture log\n","truncated":false,"revision":1}})
                }
                "pane.send_keys" | "pane.close" => json!({"type":"ok"}),
                _ => panic!("不允許未預期的 Herdr 方法：{method}"),
            };
            let mut bytes = serde_json::to_vec(&json!({"id":input["id"],"result":result})).unwrap();
            bytes.push(b'\n');
            Ok(bytes)
        }
    }

    struct Fixture {
        lookup: Arc<AtomicUsize>,
        resolver: Arc<AtomicUsize>,
        transport: Arc<FakeTransport>,
        probe: HerdrProbe,
    }
    impl Fixture {
        fn new() -> Self {
            let lookup = Arc::new(AtomicUsize::new(0));
            let resolver = Arc::new(AtomicUsize::new(0));
            let transport = Arc::new(FakeTransport {
                methods: Mutex::new(Vec::new()),
                created: AtomicBool::new(false),
                submitted: AtomicBool::new(false),
                shell_name: Mutex::new("pwsh.exe".into()),
            });
            let probe = HerdrProbe::new(
                Arc::new(Resolver(resolver.clone())),
                transport.clone(),
                Arc::new(SystemClock),
                Arc::new(PendingAdapter),
            )
            .with_cwd_resolver(Arc::new(Paths));
            Self {
                lookup,
                resolver,
                transport,
                probe,
            }
        }
        fn provider(
            self,
            config: Result<AcceptanceConfig, &'static str>,
            shell: Option<&str>,
        ) -> Arc<dyn HerdrPlacementProvider> {
            gated_provider(
                config,
                Arc::new(Lookup(self.lookup)),
                Arc::new(Shell(shell.map(str::to_owned))),
                self.probe,
            )
        }
    }

    fn valid() -> (AcceptanceConfig, String) {
        let state = std::env::current_dir()
            .unwrap()
            .join("target/acceptance/state");
        let name = state.to_string_lossy().into_owned();
        (
            AcceptanceConfig::validate(Some(SESSION), Some(&name), false, &state).unwrap(),
            name,
        )
    }

    fn context(target: HerdrTarget) -> HerdrLaunchContext {
        HerdrLaunchContext {
            target,
            project: ProjectId("c:/work/app".into()),
            create_workspace: true,
            argv: vec!["node".into(), "app.js".into()],
            cwd: "c:/work/app".into(),
        }
    }

    #[test]
    fn gate_rejects_missing_invalid_default_ci_and_state_without_any_probe_or_write() {
        let (config, state) = valid();
        assert_eq!(config.session, SESSION);
        for (session, state, ci) in [
            (None, Some(state.as_str()), false),
            (Some("default"), Some(state.as_str()), false),
            (Some("aps-accept-"), Some(state.as_str()), false),
            (Some("aps-accept-不合法"), Some(state.as_str()), false),
            (Some(SESSION), None, false),
            (Some(SESSION), Some(state.as_str()), true),
        ] {
            let fixture = Fixture::new();
            let lookup = fixture.lookup.clone();
            let resolver = fixture.resolver.clone();
            let transport = fixture.transport.clone();
            let config = AcceptanceConfig::validate(
                session,
                state,
                ci,
                Path::new(&state.unwrap_or_default()),
            );
            assert!(config.is_err());
            let provider = fixture.provider(config, Some(ACCEPTANCE_SHELL));
            assert!(
                !provider
                    .availability_for(&HerdrTarget::Session(SESSION.into()))
                    .unwrap()
            );
            assert!(matches!(
                provider.launch(
                    &context(HerdrTarget::Session(SESSION.into())),
                    Arc::new(|_, _| Ok(()))
                ),
                LaunchOutcome::SafeFallback(_)
            ));
            let result = provider.stop_service(
                StopSurfaceRequest {
                    target: HerdrTarget::Session(SESSION.into()),
                    surface: SurfaceReference::default(),
                    deadline: Instant::now() + Duration::from_secs(1),
                },
                Arc::new(|_, _| panic!("不可進入 OS 核對")),
                false,
            );
            assert_eq!(result.attempts, 0);
            assert_eq!(lookup.load(Ordering::SeqCst), 0);
            assert_eq!(resolver.load(Ordering::SeqCst), 0);
            assert!(transport.methods().is_empty());
        }
        let other = std::env::current_dir().unwrap().join("target/other-state");
        assert!(AcceptanceConfig::validate(Some(SESSION), Some(&state), false, &other).is_err());
    }

    #[test]
    fn mismatched_targets_and_absent_shell_evidence_fail_closed() {
        let fixture = Fixture::new();
        let lookup = fixture.lookup.clone();
        let resolver = fixture.resolver.clone();
        let transport = fixture.transport.clone();
        let provider = fixture.provider(Ok(valid().0), Some(ACCEPTANCE_SHELL));
        for target in [HerdrTarget::Default, HerdrTarget::Session("other".into())] {
            assert_eq!(
                provider.availability_for(&target),
                Err(ProbeError::NotFound)
            );
            assert!(matches!(
                provider.launch(&context(target.clone()), Arc::new(|_, _| Ok(()))),
                LaunchOutcome::SafeFallback(_)
            ));
            let reference = SurfaceReference {
                herdr_target: Some(target.clone()),
                ..Default::default()
            };
            assert!(provider.read_pane(&reference, 5).is_err());
            assert!(matches!(
                provider.reconcile(ReconcileRequest {
                    target: target.clone(),
                    project_id: "c:/work/app".into(),
                    cwd: "c:/work/app".into(),
                    windows: true,
                    surface: reference.clone(),
                }),
                ReconcileOutcome::Unreachable(_)
            ));
            let stop = provider.stop_service(
                StopSurfaceRequest {
                    target,
                    surface: reference,
                    deadline: Instant::now() + Duration::from_secs(1),
                },
                Arc::new(|_, _| panic!("其他 session 不得進入停止回呼")),
                false,
            );
            assert_eq!(stop.attempts, 0);
            assert_eq!(stop.fault, Some(StopFault::PolicyDenied));
        }
        assert_eq!(lookup.load(Ordering::SeqCst), 0);
        assert_eq!(
            provider.availability_for(&HerdrTarget::Endpoint("other-endpoint".into())),
            Err(ProbeError::NotFound)
        );
        assert!(lookup.load(Ordering::SeqCst) > 0);
        assert_eq!(resolver.load(Ordering::SeqCst), 0);
        assert!(transport.methods().is_empty());
        let fixture = Fixture::new();
        let lookup = fixture.lookup.clone();
        let provider = fixture.provider(Ok(valid().0), Some("pwsh 7.5"));
        assert!(matches!(
            provider.launch(
                &context(HerdrTarget::Session(SESSION.into())),
                Arc::new(|_, _| Ok(()))
            ),
            LaunchOutcome::SafeFallback(LaunchError::ShellUnverified)
        ));
        assert_eq!(lookup.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn valid_gate_routes_launch_read_discovery_reconcile_and_stop_to_isolated_endpoint() {
        let fixture = Fixture::new();
        let lookup = fixture.lookup.clone();
        let resolver = fixture.resolver.clone();
        let transport = fixture.transport.clone();
        let provider = fixture.provider(Ok(valid().0), Some(ACCEPTANCE_SHELL));
        let target = HerdrTarget::Session(SESSION.into());
        assert_eq!(provider.availability_for(&target), Ok(true));
        assert_eq!(
            provider.availability_for(&HerdrTarget::Endpoint(ENDPOINT.into())),
            Ok(true)
        );
        let phases = Arc::new(Mutex::new(Vec::new()));
        let captured = phases.clone();
        let launch = provider.launch(
            &context(target.clone()),
            Arc::new(move |phase, _| {
                captured.lock().unwrap().push(phase);
                Ok(())
            }),
        );
        let LaunchOutcome::Candidate { location, .. } = launch else {
            panic!("預期測試 pane 候選");
        };
        assert_eq!(phases.lock().unwrap().len(), 3);
        let reference = SurfaceReference {
            kind: SurfaceKind::Herdr,
            workspace_id: Some(location.workspace_id),
            tab_id: Some(location.tab_id),
            pane_id: Some(location.pane_id),
            terminal_id: Some(location.terminal_id),
            created_workspace: true,
            created_pane: true,
            herdr_target: Some(target.clone()),
            boundary_quality: BoundaryQuality::Degraded,
            stop_authority_lost: false,
        };
        assert_eq!(
            provider.read_pane(&reference, 20).unwrap().text,
            "fixture log\n"
        );
        let request = EnsureRequest {
            project: ProjectId("c:/work/app".into()),
            project_root: "c:/work/app".into(),
            domain: ExecutionDomain("local".into()),
            service_name: "web".into(),
            argv: vec!["node".into(), "app.js".into()],
            cwd: "c:/work/app".into(),
            declared_port: None,
            surface: agent_proc_core::protocol::SurfacePreference::Herdr,
            create_workspace: true,
            session_id: None,
            ci: false,
            herdr_target: target.clone(),
            mode: agent_proc_core::protocol::LaunchMode::Ensure,
            readiness_timeout_ms: 0,
        };
        let key = ServiceKey {
            project: request.project.clone(),
            domain: request.domain.clone(),
            service_name: request.service_name.clone(),
        };
        assert_eq!(provider.discover(&request, &key).unwrap().len(), 1);
        assert!(matches!(
            provider.reconcile(ReconcileRequest {
                target: target.clone(),
                project_id: key.project.0,
                cwd: request.cwd,
                windows: true,
                surface: reference.clone()
            }),
            ReconcileOutcome::Matched { .. }
        ));
        let input = StopSurfaceRequest {
            target,
            surface: reference,
            deadline: Instant::now() + Duration::from_secs(15),
        };
        let observer: Arc<StopObserver> = Arc::new(|check, foreground| {
            if check == StopCheck::AfterInterrupt {
                StopLiveness::Exited
            } else if foreground.len() == 1 {
                StopLiveness::Alive
            } else {
                StopLiveness::Unknown
            }
        });
        assert_eq!(provider.stop_service(input, observer, false).attempts, 1);
        assert!(lookup.load(Ordering::SeqCst) >= 6);
        assert!(resolver.load(Ordering::SeqCst) >= 6);
        let methods = transport.methods();
        assert_eq!(
            methods
                .iter()
                .filter(|method| method.as_str() == "workspace.create")
                .count(),
            1
        );
        assert_eq!(
            methods
                .iter()
                .filter(|method| method.as_str() == "pane.send_input")
                .count(),
            1
        );
        assert_eq!(
            methods
                .iter()
                .filter(|method| method.as_str() == "pane.send_keys")
                .count(),
            1
        );
        assert!(!methods.iter().any(|method| method == "pane.close"));
    }

    #[test]
    fn observed_shell_name_mismatch_keeps_created_resource_and_never_sends_input() {
        let fixture = Fixture::new();
        *fixture.transport.shell_name.lock().unwrap() = "cmd.exe".into();
        let transport = fixture.transport.clone();
        let provider = fixture.provider(Ok(valid().0), Some(ACCEPTANCE_SHELL));
        let outcome = provider.launch(
            &context(HerdrTarget::Session(SESSION.into())),
            Arc::new(|_, _| Ok(())),
        );
        assert!(matches!(
            outcome,
            LaunchOutcome::CreatedUnsubmitted {
                resource: agent_proc_surface_herdr::PendingResource {
                    pane_id: Some(_),
                    ..
                },
                error: LaunchError::ShellUnverified
            }
        ));
        assert_eq!(
            transport
                .methods()
                .iter()
                .filter(|method| method.as_str() == "workspace.create")
                .count(),
            1
        );
        assert!(
            !transport
                .methods()
                .iter()
                .any(|method| method == "pane.send_input")
        );
    }
}
