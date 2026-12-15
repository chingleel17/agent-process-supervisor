//! 明確停止單一 managed scope；不把快取、port 或 client 入口當作授權。

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use agent_proc_core::discovery::observed_argv_fingerprint;
use agent_proc_core::evidence::{Evidence, MissingReason};
use agent_proc_core::protocol::{
    CleanupReport, ProcessMember, Response, StopFailure, StopRequest, StopResponse,
};
use agent_proc_core::redact::{redact_argv, redact_text};
use agent_proc_core::surface::{HostSurfaceProvider, SurfaceKind};
use agent_proc_core::types::{
    Ownership, ProcessIdentity, ProcessStatus, Readiness, ScopeEvent, ScopeLaunch, ScopeRecord,
    SurfaceStatus,
};
use agent_proc_core::{CoreError, ErrorCode};
use agent_proc_surface_herdr::{
    ForegroundProcess, HERDR_STOP_TIMEOUT, StopCheck, StopFault, StopLiveness, StopObserver,
    StopSurfaceRequest,
};

use super::{Coordinator, error, lock_error, windows_domain};
use crate::managed_surface::ManagedSurface;

impl Coordinator {
    /// 停止預覽與正式停止都只接受當下完整的 OS 與 pane 關聯，快取不可授權。
    fn herdr_stop_plan(
        &self,
        record: &ScopeRecord,
        launch: &ScopeLaunch,
        deadline: Instant,
        persist_stopping: bool,
    ) -> Result<
        (
            StopSurfaceRequest,
            Arc<StopObserver>,
            ProcessIdentity,
            Vec<ProcessIdentity>,
        ),
        StopFailure,
    > {
        let denied = |code, message: &str| StopFailure {
            code,
            message: message.into(),
        };
        let scope = &record.summary;
        if !matches!(scope.ownership, Ownership::Managed | Ownership::Descendant) {
            return Err(denied(
                ErrorCode::PolicyDenied,
                "外部服務沒有 Herdr 停止授權",
            ));
        }
        // 暫時失聯是快取狀態；停止仍以本次 15 秒期限內的即時核對為準。
        if !matches!(
            scope.surface_status,
            SurfaceStatus::Active | SurfaceStatus::Unreachable
        ) {
            return Err(denied(ErrorCode::IdentityUnverified, "原 pane 已失去對應"));
        }
        let surface = &launch.surface;
        if surface.kind != SurfaceKind::Herdr
            || !surface.created_pane
            || surface.stop_authority_lost
            || surface.terminal_id.is_none()
            || surface.workspace_id.is_none()
            || surface.tab_id.is_none()
            || surface.pane_id.is_none()
            || !matches!(
                scope.boundary_reference,
                Some(agent_proc_core::types::BoundaryReference::HerdrPane { .. })
            )
        {
            return Err(denied(
                ErrorCode::PolicyDenied,
                "缺少專用 pane 或原 terminal 停止授權",
            ));
        }
        let target = surface
            .herdr_target
            .clone()
            .ok_or_else(|| denied(ErrorCode::PolicyDenied, "缺少保存的 Herdr target"))?;
        let identity = launch
            .root_pid
            .zip(record.pid_start_time)
            .map(|(pid, start_time)| ProcessIdentity {
                domain: scope.service_key.domain.clone(),
                pid,
                start_time,
            })
            .ok_or_else(|| denied(ErrorCode::PolicyDenied, "缺少原服務 OS 身分"))?;
        let boundary = scope.boundary_reference.as_ref().expect("已核對 HerdrPane");
        let members = self
            .backend
            .members(boundary, &identity)
            .map_err(|_| denied(ErrorCode::IdentityUnverified, "無法盤點原服務程序樹"))?;
        if members.is_empty() || !members.contains(&identity) {
            return Err(denied(
                ErrorCode::IdentityUnverified,
                "原服務程序樹無法核對",
            ));
        }
        let cwd = self
            .paths
            .canonicalize(std::path::Path::new(&launch.cwd))
            .map_err(|_| denied(ErrorCode::IdentityUnverified, "原服務 cwd 無法核對"))?;
        let observer = Arc::clone(&self.observer);
        let paths = Arc::clone(&self.paths);
        let registry = Arc::clone(&self.registry);
        let fingerprint = record.argv_fingerprint.clone();
        let original_program = launch
            .argv_redacted
            .first()
            .cloned()
            .ok_or_else(|| denied(ErrorCode::IdentityUnverified, "缺少原服務 argv 識別"))?;
        let saved_scope = scope.clone();
        let known = members.clone();
        let root = identity.clone();
        let callback: Arc<StopObserver> = Arc::new(
            move |check, foreground: &[ForegroundProcess]| {
                let mut root_alive = false;
                let mut any_alive = false;
                for member in &known {
                    if member.domain != root.domain {
                        return StopLiveness::Mismatch;
                    }
                    let evidence = observer.observe(&member.domain, member.pid);
                    match evidence.start_time {
                        Evidence::Present(start) if start == member.start_time => {
                            any_alive = true;
                            if member == &root {
                                root_alive = true;
                                let valid = evidence.pid == Evidence::Present(root.pid)
                                    && matches!(evidence.argv, Evidence::Present(ref argv)
                                    if observed_argv_fingerprint(paths.as_ref(), &original_program, argv,
                                        windows_domain(&saved_scope.service_key)) == fingerprint)
                                    && matches!(evidence.cwd, Evidence::Present(ref path)
                                    if paths.canonicalize(std::path::Path::new(path)).ok().as_deref() == Some(cwd.as_path()))
                                    && observer
                                        .inspect(&root.domain, root.pid)
                                        .ok()
                                        .flatten()
                                        .as_ref()
                                        == Some(&root);
                                if !valid {
                                    return StopLiveness::Unknown;
                                }
                            }
                        }
                        Evidence::Present(_) => return StopLiveness::Mismatch,
                        Evidence::Missing(MissingReason::ProcessExited) => {}
                        Evidence::Missing(_) => return StopLiveness::Unknown,
                    }
                }
                if matches!(check, StopCheck::BeforeInterrupt | StopCheck::BeforeClose) {
                    if !root_alive
                        || foreground
                            .iter()
                            .filter(|candidate| candidate.pid == root.pid)
                            .count()
                            != 1
                        || foreground.iter().any(|candidate| {
                            !known.iter().any(|member| member.pid == candidate.pid)
                        })
                    {
                        return StopLiveness::Mismatch;
                    }
                    if check == StopCheck::BeforeInterrupt && persist_stopping {
                        let mut stopping = saved_scope.clone();
                        stopping.process_status = ProcessStatus::Stopping;
                        if registry.save(&stopping).is_err() {
                            return StopLiveness::Unknown;
                        }
                    }
                }
                if any_alive {
                    StopLiveness::Alive
                } else {
                    StopLiveness::Exited
                }
            },
        );
        Ok((
            StopSurfaceRequest {
                target,
                surface: surface.clone(),
                deadline,
            },
            callback,
            identity,
            members,
        ))
    }

    pub(super) fn herdr_stoppable_now(&self, record: &ScopeRecord, deadline: Instant) -> bool {
        if self
            .registry
            .pending_for_scope(&record.summary.scope_id)
            .ok()
            .flatten()
            .is_some()
        {
            return false;
        }
        let Ok(Some(launch)) = self.registry.get_launch(&record.summary.scope_id) else {
            return false;
        };
        let Ok((input, callback, _, _)) = self.herdr_stop_plan(record, &launch, deadline, false)
        else {
            return false;
        };
        self.placement
            .stop_herdr(input, callback, true)
            .fault
            .is_none()
    }

    fn stop_herdr_scope(
        &self,
        mut record: ScopeRecord,
        launch: Option<ScopeLaunch>,
        mut report: StopResponse,
        request: &StopRequest,
        deadline: Instant,
    ) -> Result<StopResponse, CoreError> {
        report.pane_candidate = launch
            .as_ref()
            .and_then(|launch| launch.surface.pane_id.clone());
        if record.summary.process_status == ProcessStatus::Stopped {
            report.cleanup.complete = true;
            report.members.clear();
            return Ok(report);
        }
        let Some(launch) = launch else {
            return Ok(herdr_denied(
                report,
                ErrorCode::PolicyDenied,
                "缺少 Herdr launch 紀錄",
            ));
        };
        let root_exited =
            launch
                .root_pid
                .zip(record.pid_start_time)
                .is_some_and(|(pid, start_time)| {
                    let root = ProcessIdentity {
                        domain: record.summary.service_key.domain.clone(),
                        pid,
                        start_time,
                    };
                    match self.observer.observe(&root.domain, root.pid).start_time {
                        Evidence::Missing(MissingReason::ProcessExited) => true,
                        Evidence::Present(start) => start != root.start_time,
                        Evidence::Missing(_) => false,
                    }
                });
        if root_exited {
            // 原服務已退出，不將目前 pane 內的程序當成停止目標。
            if request.dry_run {
                report.scope.process_status = ProcessStatus::Stopped;
                report.scope.readiness = Readiness::Unknown;
                report.scope.readiness_reason = None;
                report.scope.actual_port = None;
                report.scope.port_drifted = false;
                report.unstoppable_reason = Some("原服務已由 OS 證實結束".into());
            } else {
                // 沿用一般校正流程寫入外部退出事件、更新登錄並清除 readiness 快取。
                self.verify(&mut record)?;
                report.scope = record.summary;
                if report.scope.process_status != ProcessStatus::Stopped {
                    return Ok(herdr_denied(
                        report,
                        ErrorCode::IdentityUnverified,
                        "無法再次確認原服務已結束",
                    ));
                }
                report.cleanup.complete = true;
            }
            report.scope.herdr_stop_verified = false;
            report.members.clear();
            return Ok(report);
        }
        let (input, observer, identity, known) =
            match self.herdr_stop_plan(&record, &launch, deadline, !request.dry_run) {
                Ok(plan) => plan,
                Err(failure) => return Ok(herdr_denied(report, failure.code, &failure.message)),
            };
        report.members = known
            .iter()
            .map(|member| ProcessMember {
                pid: member.pid,
                start_time: Some(member.start_time),
                command: Some(report.argv.join(" ")),
            })
            .collect();
        let outcome = self.placement.stop_herdr(input, observer, request.dry_run);
        report.cleanup.attempts = outcome.attempts;
        if let Some(fault) = outcome.fault {
            report.unstoppable_reason = Some(stop_fault_message(fault).into());
        }
        if outcome.attempts == 0 || request.dry_run {
            report.scope.herdr_stop_verified =
                request.dry_run && outcome.attempts == 0 && outcome.fault.is_none();
            if report.scope.herdr_stop_verified {
                report.scope.surface_status = SurfaceStatus::Active;
            }
            if let Some(fault) = outcome.fault {
                return Ok(herdr_denied(
                    report,
                    stop_fault_code(fault),
                    stop_fault_message(fault),
                ));
            }
            return Ok(report);
        }
        // pane 回應只代表請求受理；退出須獨立盤點原身分與完整程序樹。
        let mut mismatched = false;
        let mut unknown = false;
        if Instant::now() >= deadline {
            report.cleanup.errors.push("Herdr 停止期限已耗盡".into());
            unknown = true;
        } else {
            for member in &known {
                match self.observer.observe(&member.domain, member.pid).start_time {
                    Evidence::Present(start) if start == member.start_time => {
                        report.cleanup.remaining.push(member.clone())
                    }
                    Evidence::Present(_) => {
                        mismatched = true;
                        report.cleanup.errors.push("原程序 PID 已變更".into());
                    }
                    Evidence::Missing(MissingReason::ProcessExited) => {}
                    Evidence::Missing(_) => {
                        unknown = true;
                        report.cleanup.errors.push("原程序身分無法讀取".into());
                    }
                }
            }
            match self.backend.members(
                record
                    .summary
                    .boundary_reference
                    .as_ref()
                    .expect("已核對 HerdrPane"),
                &identity,
            ) {
                Ok(members) => {
                    for member in members {
                        if !report.cleanup.remaining.contains(&member) {
                            report.cleanup.remaining.push(member);
                        }
                    }
                }
                Err(_) => {
                    unknown = true;
                    report.cleanup.errors.push("程序樹最終盤點失敗".into());
                }
            }
        }
        report.cleanup.complete = !unknown && !mismatched && report.cleanup.remaining.is_empty();
        report.scope.readiness = Readiness::Unknown;
        report.scope.readiness_reason = None;
        if report.cleanup.complete {
            report.scope.process_status = ProcessStatus::Stopped;
            report.scope.readiness = Readiness::Unknown;
            report.scope.actual_port = None;
            report.scope.port_drifted = false;
            report.scope.boundary_reference = None;
        } else {
            report.scope.process_status = ProcessStatus::Unknown;
            if let Some(fault) = outcome.fault {
                report.cleanup.errors.push(stop_fault_message(fault).into());
            }
            let code = if !unknown
                && (!report.cleanup.remaining.is_empty()
                    && outcome.fault == Some(StopFault::IdentityUnverified)
                    || mismatched)
            {
                ErrorCode::IdentityUnverified
            } else {
                ErrorCode::CleanupIncomplete
            };
            report.error = Some(StopFailure {
                code,
                message: "無法確認原服務及程序樹已完整退出".into(),
            });
            if outcome.transport_uncertain {
                report
                    .cleanup
                    .errors
                    .push("Herdr 寫入回應未確認；未重送".into());
            }
        }
        report.scope.herdr_stop_verified = false;
        report.scope.last_verified = Some(self.clock.now());
        if let Err(cause) = self.registry.save(&report.scope) {
            report.cleanup.errors.push(redact_text(&cause.message));
            report.error = Some(StopFailure {
                code: ErrorCode::CleanupIncomplete,
                message: "停止結果無法持久化".into(),
            });
        }
        self.readiness
            .lock()
            .map_err(lock_error)?
            .remove(&report.scope.scope_id);
        Ok(report)
    }
    fn stop_member_alive(&self, member: &ProcessIdentity) -> Result<bool, CoreError> {
        match self.observer.observe(&member.domain, member.pid).start_time {
            Evidence::Present(start) => Ok(start == member.start_time),
            Evidence::Missing(MissingReason::ProcessExited) => Ok(false),
            Evidence::Missing(reason) => Err(error(
                ErrorCode::IdentityUnverified,
                format!("PID {} 的存活狀態無法確認：{reason:?}", member.pid),
            )),
        }
    }

    pub(super) fn stop(&self, request: &StopRequest) -> Result<Response, CoreError> {
        let deadline = Instant::now() + HERDR_STOP_TIMEOUT;
        let record = self.resolve(&request.target)?;
        let mutex = self.service_mutex(&record.summary.service_key)?;
        let _guard = self.operation_guard(&mutex, ErrorCode::StopTimeout)?;
        // 只重新讀取最初解析出的 ID，不在等待後擴大名稱選取範圍。
        let record = self
            .registry
            .find(&record.summary.scope_id)?
            .ok_or_else(|| error(ErrorCode::InvalidRequest, "找不到指定 scope"))?;
        if self
            .registry
            .pending_for_scope(&record.summary.scope_id)?
            .is_some()
        {
            return Err(error(
                ErrorCode::IdentityUnverified,
                "Herdr pending 只能以精確 scope_id 人工解除",
            ));
        }
        if !request.dry_run {
            self.stop_event(&record, request, "stop_requested", "使用者明確要求停止")?;
        }
        let mut report = match self.stop_scope(record.clone(), request, deadline) {
            Ok(report) => report,
            Err(cause) => {
                if !request.dry_run {
                    self.stop_event(&record, request, "stop_failed", &cause.message)?;
                }
                return Err(cause);
            }
        };
        if !request.dry_run {
            let (kind, details) = match &report.error {
                Some(cause) => ("stop_failed", cause.message.as_str()),
                None => ("stopped", "已確認 scope 程序全部退出"),
            };
            if let Err(cause) = self.stop_event(&record, request, kind, details) {
                report.cleanup.errors.push(redact_text(&cause.message));
                report.error = Some(StopFailure {
                    code: ErrorCode::CleanupIncomplete,
                    message: "停止結果已確認，但無法保存完整稽核紀錄".into(),
                });
            }
        }
        Ok(Response::Stop(Box::new(report)))
    }

    fn stop_event(
        &self,
        record: &ScopeRecord,
        request: &StopRequest,
        kind: &str,
        message: &str,
    ) -> Result<(), CoreError> {
        self.registry.append_event(&ScopeEvent {
            scope_id: record.summary.scope_id.clone(),
            kind: kind.into(),
            source: match request.source {
                agent_proc_core::protocol::CallerSource::Cli => "cli",
                agent_proc_core::protocol::CallerSource::Tui => "tui",
            }
            .into(),
            details: redact_text(
                &serde_json::json!({"timestamp": self.clock.now(), "message": message}).to_string(),
            ),
        })
    }

    fn stop_scope(
        &self,
        mut record: ScopeRecord,
        request: &StopRequest,
        deadline: Instant,
    ) -> Result<StopResponse, CoreError> {
        let launch = self.registry.get_launch(&record.summary.scope_id)?;
        let mut report = StopResponse {
            pane_candidate: None,
            unstoppable_reason: None,
            scope: record.summary.clone(),
            dry_run: request.dry_run,
            source: request.source,
            argv: launch
                .as_ref()
                .map(|launch| redact_argv(&launch.argv_redacted))
                .unwrap_or_default(),
            cwd: launch.as_ref().map(|launch| redact_text(&launch.cwd)),
            root_pid: launch.as_ref().and_then(|launch| launch.root_pid),
            members: Vec::new(),
            cleanup: CleanupReport {
                attempts: 0,
                complete: false,
                remaining: Vec::new(),
                errors: Vec::new(),
            },
            error: None,
        };
        if record.summary.needs_remote_verification() {
            return Ok(denied(
                report,
                ErrorCode::IdentityUnverified,
                "無法以本機程序驗證其他執行域的身分",
            ));
        }
        if let Some(pid) = report.root_pid {
            report.members.push(ProcessMember {
                pid,
                start_time: record.pid_start_time,
                command: Some(report.argv.join(" ")),
            });
        }
        if record.summary.host_surface == "herdr" {
            return self.stop_herdr_scope(record, launch, report, request, deadline);
        }
        if !matches!(
            record.summary.ownership,
            Ownership::Managed | Ownership::Descendant
        ) {
            return Ok(denied(
                report,
                ErrorCode::PolicyDenied,
                "外部服務沒有停止授權；只能查詢或唯讀重用",
            ));
        }
        if record.summary.surface_status != SurfaceStatus::Active {
            return Ok(denied(
                report,
                ErrorCode::SurfaceUnreachable,
                "surface 不可達，不執行停止",
            ));
        }
        if record.summary.host_surface != "managed"
            || launch
                .as_ref()
                .is_some_and(|launch| launch.surface.kind != SurfaceKind::Managed)
        {
            return Ok(denied(
                report,
                ErrorCode::SurfaceUnavailable,
                "此 surface 的停止 provider 尚未提供；不使用 managed backend 代替",
            ));
        }
        // 只有已確認完整清理的 stop 流程才清除 reference；普通查詢快取不是成功證據。
        if record.summary.process_status == ProcessStatus::Stopped
            && record.summary.boundary_reference.is_none()
        {
            report.scope.boundary_verified = false;
            report.cleanup.complete = true;
            report.members.clear();
            return Ok(report);
        }
        // 保留能力可能因外層 Job 而降級；停止權必須另以即時 validate_stop 證明。
        let Some(boundary) = record
            .summary
            .boundary_reference
            .clone()
            .filter(|boundary| {
                !matches!(
                    boundary,
                    agent_proc_core::types::BoundaryReference::Stub { .. }
                )
            })
        else {
            return Ok(denied(
                report,
                ErrorCode::PolicyDenied,
                "沒有可驗證的停止邊界",
            ));
        };
        let Some(identity) = report
            .root_pid
            .zip(record.pid_start_time)
            .map(|(pid, start_time)| ProcessIdentity {
                domain: record.summary.service_key.domain.clone(),
                pid,
                start_time,
            })
        else {
            return Ok(denied(
                report,
                ErrorCode::PolicyDenied,
                "程序 PID 或建立時間缺失，不能停止",
            ));
        };
        let provider = ManagedSurface::new(self.backend.clone());
        let status = match provider.liveness(&boundary, &identity) {
            Ok(status) => status,
            Err(cause) => return Ok(denied(report, cause.code, &cause.message)),
        };
        let before = match self.backend.members(&boundary, &identity) {
            Ok(members) => members,
            Err(cause) => return Ok(denied(report, cause.code, &cause.message)),
        };
        if status == ProcessStatus::Stopped && before.is_empty() {
            // 邊界已無成員，但原 root PID 若已被其他程序占用，依規格回報身分不符且絕不碰觸該 PID。
            if let Evidence::Present(start) = self
                .observer
                .observe(&identity.domain, identity.pid)
                .start_time
                && start != identity.start_time
            {
                return Ok(denied(
                    report,
                    ErrorCode::IdentityUnverified,
                    "原 root PID 已被其他程序重用，且邊界內沒有可證明的成員",
                ));
            }
            report.scope.process_status = ProcessStatus::Stopped;
            report.scope.boundary_verified = false;
            report.scope.boundary_reference = None;
            report.scope.readiness = Readiness::Unknown;
            report.scope.actual_port = None;
            report.scope.port_drifted = false;
            report.scope.last_verified = Some(self.clock.now());
            report.cleanup.complete = true;
            report.members.clear();
            if !request.dry_run {
                self.registry.save(&report.scope)?;
            }
            return Ok(report);
        }
        // 狀態不明時以 backend 即時驗證的錯誤碼回報（例如 PID 重用為 IDENTITY_UNVERIFIED）。
        if status == ProcessStatus::Unknown
            && let Err(cause) = self.backend.validate_stop(&boundary, &identity)
        {
            return Ok(denied(report, cause.code, &cause.message));
        }
        if !matches!(status, ProcessStatus::Running | ProcessStatus::Starting) || before.is_empty()
        {
            return Ok(denied(
                report,
                ErrorCode::PolicyDenied,
                "無法確認邊界內的存活程序，拒絕停止",
            ));
        }
        if let Err(cause) = self.backend.validate_stop(&boundary, &identity) {
            return Ok(denied(report, cause.code, &cause.message));
        }
        for member in &before {
            let alive = match self.stop_member_alive(member) {
                Ok(alive) => alive,
                Err(cause) => return Ok(denied(report, ErrorCode::PolicyDenied, &cause.message)),
            };
            if member.domain != identity.domain || !alive {
                return Ok(denied(
                    report,
                    ErrorCode::IdentityUnverified,
                    "停止前程序身分已改變或無法驗證",
                ));
            }
        }
        report.members = before
            .iter()
            .map(|member| {
                let evidence = self.observer.observe(&member.domain, member.pid);
                let command = match evidence.argv {
                    agent_proc_core::evidence::Evidence::Present(argv) => {
                        Some(redact_argv(&argv).join(" "))
                    }
                    _ => None,
                };
                ProcessMember {
                    pid: member.pid,
                    start_time: Some(member.start_time),
                    command,
                }
            })
            .collect();
        report.scope.boundary_verified = true;
        report.scope.process_status = status;
        report.scope.last_verified = Some(self.clock.now());
        if request.dry_run {
            return Ok(report);
        }

        // 必須能保存 STOPPING 才執行破壞性操作；相同 ServiceKey 的 ensure 在此鎖外等待。
        record.summary = report.scope.clone();
        record.summary.process_status = ProcessStatus::Stopping;
        self.registry.save(&record.summary)?;
        report.cleanup.attempts = 1;
        let mut failure = None;
        let terminated = match provider.terminate(&boundary, &identity) {
            Ok(()) => true,
            Err(cause) => {
                report.cleanup.errors.push(redact_text(&cause.message));
                failure = Some(StopFailure {
                    code: cause.code,
                    message: redact_text(&cause.message),
                });
                false
            }
        };
        // 不重試破壞性操作；以 boundary 重新盤點並核對已知程序，不能依 port 判清理完成。
        let mut after = match self.backend.members(&boundary, &identity) {
            Ok(members) => Some(members),
            Err(cause) => {
                report.cleanup.errors.push(redact_text(&cause.message));
                None
            }
        };
        let mut known = before;
        if let Some(members) = &after {
            for member in members {
                if !known.contains(member) {
                    known.push(member.clone());
                }
            }
        }
        for member in known {
            match self.stop_member_alive(&member) {
                Ok(true) => report.cleanup.remaining.push(member),
                Ok(false) => {}
                Err(cause) => report.cleanup.errors.push(redact_text(&cause.message)),
            }
        }
        // Job 盤點可能先移除成員，程序物件才稍後進入 signaled；只重查，不重送停止。
        let deadline = Instant::now() + Duration::from_secs(2);
        while terminated
            && report.cleanup.errors.is_empty()
            && !report.cleanup.remaining.is_empty()
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
            let pending = std::mem::take(&mut report.cleanup.remaining);
            for member in pending {
                match self.stop_member_alive(&member) {
                    Ok(true) => report.cleanup.remaining.push(member),
                    Ok(false) => {}
                    Err(cause) => report.cleanup.errors.push(redact_text(&cause.message)),
                }
            }
        }
        if terminated && report.cleanup.remaining.is_empty() && report.cleanup.errors.is_empty() {
            after = match self.backend.members(&boundary, &identity) {
                Ok(members) => Some(members),
                Err(cause) => {
                    report.cleanup.errors.push(redact_text(&cause.message));
                    None
                }
            };
            // 最後盤點仍在邊界內的成員必須列入 remaining，不能只回報不完整。
            if let Some(members) = &after {
                for member in members {
                    if !report.cleanup.remaining.contains(member) {
                        report.cleanup.remaining.push(member.clone());
                    }
                }
            }
        }
        report.cleanup.complete = terminated
            && after.as_ref().is_some_and(Vec::is_empty)
            && report.cleanup.remaining.is_empty()
            && report.cleanup.errors.is_empty();
        report.scope.last_verified = Some(self.clock.now());
        report.scope.boundary_verified = false;
        report.scope.readiness = Readiness::Unknown;
        report.scope.actual_port = None;
        report.scope.port_drifted = false;
        report.scope.process_status = if report.cleanup.complete {
            ProcessStatus::Stopped
        } else {
            ProcessStatus::Unknown
        };
        if report.cleanup.complete {
            report.scope.boundary_reference = None;
        }
        if !report.cleanup.complete {
            report.error = failure.or_else(|| {
                Some(StopFailure {
                    code: ErrorCode::CleanupIncomplete,
                    message: "停止後仍有程序，或無法完整驗證清理結果；請檢查 remaining／errors"
                        .into(),
                })
            });
        }
        if let Err(cause) = self.registry.save(&report.scope) {
            report.cleanup.errors.push(redact_text(&cause.message));
            report.error = Some(StopFailure {
                code: ErrorCode::CleanupIncomplete,
                message: "停止已執行，但無法保存最終狀態".into(),
            });
        }
        self.readiness
            .lock()
            .map_err(lock_error)?
            .remove(&report.scope.scope_id);
        Ok(report)
    }
}

fn denied(mut report: StopResponse, code: ErrorCode, message: &str) -> StopResponse {
    report.scope.boundary_verified = false;
    report.scope.herdr_stop_verified = false;
    report.error = Some(StopFailure {
        code,
        message: redact_text(message),
    });
    report
}

fn herdr_denied(report: StopResponse, code: ErrorCode, message: &str) -> StopResponse {
    let mut report = denied(report, code, message);
    report.unstoppable_reason = Some(redact_text(message));
    report
}

fn stop_fault_code(fault: StopFault) -> ErrorCode {
    match fault {
        StopFault::PolicyDenied => ErrorCode::PolicyDenied,
        StopFault::SurfaceUnreachable => ErrorCode::SurfaceUnreachable,
        StopFault::IdentityUnverified => ErrorCode::IdentityUnverified,
        StopFault::CleanupIncomplete => ErrorCode::CleanupIncomplete,
        StopFault::Timeout => ErrorCode::StopTimeout,
    }
}

fn stop_fault_message(fault: StopFault) -> &'static str {
    match fault {
        StopFault::PolicyDenied => "專用 pane 停止資格不足",
        StopFault::SurfaceUnreachable => "Herdr surface 無法即時核對",
        StopFault::IdentityUnverified => "pane 或原服務身分已變更，拒絕後續寫入",
        StopFault::CleanupIncomplete => "OS 原服務狀態不明，不執行後續寫入",
        StopFault::Timeout => "Herdr 停止共用期限已耗盡",
    }
}
