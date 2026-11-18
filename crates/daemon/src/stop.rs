//! 明確停止單一 managed scope；不把快取、port 或 client 入口當作授權。

use std::thread;
use std::time::{Duration, Instant};

use agent_proc_core::evidence::{Evidence, MissingReason};
use agent_proc_core::protocol::{
    CleanupReport, ProcessMember, Response, StopFailure, StopRequest, StopResponse,
};
use agent_proc_core::redact::{redact_argv, redact_text};
use agent_proc_core::surface::{HostSurfaceProvider, SurfaceKind};
use agent_proc_core::types::{
    Ownership, ProcessIdentity, ProcessStatus, Readiness, ScopeEvent, ScopeRecord, SurfaceStatus,
};
use agent_proc_core::{CoreError, ErrorCode};

use super::{Coordinator, error, lock_error};
use crate::managed_surface::ManagedSurface;

impl Coordinator {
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
        let mut report = match self.stop_scope(record.clone(), request) {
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
    ) -> Result<StopResponse, CoreError> {
        let launch = self.registry.get_launch(&record.summary.scope_id)?;
        let mut report = StopResponse {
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
        if let Some(pid) = report.root_pid {
            report.members.push(ProcessMember {
                pid,
                start_time: record.pid_start_time,
                command: Some(report.argv.join(" ")),
            });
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
    report.error = Some(StopFailure {
        code,
        message: redact_text(message),
    });
    report
}
