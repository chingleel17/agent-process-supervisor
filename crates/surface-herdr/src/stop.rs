//! 在保存的 pane 上有界且最多各一次地送中斷與關閉；OS 身分由呼叫端驗證。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use agent_proc_core::protocol::HerdrTarget;
use agent_proc_core::surface::SurfaceReference;
use serde_json::json;

use crate::launch::ForegroundProcess;
use crate::readonly::{ReadonlyError, exchange, field};
use crate::reconnect::{parse_snapshot, read_processes};
use crate::{Clock, EndpointResolver, HerdrProbe, ShellChildSource, Transport};

pub const HERDR_STOP_TIMEOUT: Duration = Duration::from_secs(15);
pub const HERDR_STOP_GRACE: Duration = Duration::from_secs(5);
/// CLI 曾於隔離測試使用此拼法；raw socket 的 key 對應仍待 6.7 實測。
pub const HERDR_INTERRUPT_KEY: &str = "ctrl+c";
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct StopSurfaceRequest {
    pub target: HerdrTarget,
    pub surface: SurfaceReference,
    /// 從 daemon 解析 scope 起共用的絕對期限。
    pub deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCheck {
    BeforeInterrupt,
    AfterInterrupt,
    BeforeClose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopLiveness {
    Alive,
    Exited,
    Unknown,
    Mismatch,
}

pub type StopObserver = dyn Fn(StopCheck, &[ForegroundProcess]) -> StopLiveness + Send + Sync;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopFault {
    PolicyDenied,
    SurfaceUnreachable,
    IdentityUnverified,
    CleanupIncomplete,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopOperation {
    pub attempts: u32,
    pub fault: Option<StopFault>,
    pub transport_uncertain: bool,
    pub pane_id: Option<String>,
}

impl StopOperation {
    fn new(request: &StopSurfaceRequest) -> Self {
        Self {
            attempts: 0,
            fault: None,
            transport_uncertain: false,
            pane_id: request.surface.pane_id.clone(),
        }
    }
}

impl HerdrProbe {
    /// dry-run 只做 snapshot、pane.get、process_info 與呼叫端 OS 核身分，不送鍵或 close。
    pub fn preview_stop(
        &self,
        request: StopSurfaceRequest,
        observer: Arc<StopObserver>,
    ) -> StopOperation {
        self.stop_operation(request, observer, true)
    }

    pub fn stop_service(
        &self,
        request: StopSurfaceRequest,
        observer: Arc<StopObserver>,
    ) -> StopOperation {
        self.stop_operation(request, observer, false)
    }

    fn stop_operation(
        &self,
        request: StopSurfaceRequest,
        observer: Arc<StopObserver>,
        dry_run: bool,
    ) -> StopOperation {
        let mut pending = match self.pending.lock() {
            Ok(pending) => pending,
            Err(_) => {
                return StopOperation {
                    fault: Some(StopFault::SurfaceUnreachable),
                    ..StopOperation::new(&request)
                };
            }
        };
        if pending
            .as_ref()
            .is_some_and(|done| !done.load(Ordering::Acquire))
        {
            return StopOperation {
                fault: Some(StopFault::SurfaceUnreachable),
                ..StopOperation::new(&request)
            };
        }
        let initial = StopOperation::new(&request);
        if self.clock.now() >= request.deadline {
            return StopOperation {
                fault: Some(StopFault::Timeout),
                ..initial
            };
        }
        let (sender, receiver) = mpsc::channel();
        let resolver = Arc::clone(&self.resolver);
        let transport = Arc::clone(&self.transport);
        let clock = Arc::clone(&self.clock);
        let children = Arc::clone(&self.children);
        let attempts = Arc::new(AtomicU32::new(0));
        let worker_attempts = Arc::clone(&attempts);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let done = Arc::new(AtomicBool::new(false));
        let worker_done = Arc::clone(&done);
        let deadline = request.deadline;
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                stop_inner(
                    &request,
                    observer.as_ref(),
                    resolver.as_ref(),
                    transport.as_ref(),
                    clock.as_ref(),
                    children.as_ref(),
                    worker_attempts.as_ref(),
                    worker_cancelled.as_ref(),
                    dry_run,
                )
            }))
            .unwrap_or_else(|_| {
                let sent = worker_attempts.load(Ordering::Acquire);
                StopOperation {
                    attempts: sent,
                    fault: Some(StopFault::CleanupIncomplete),
                    transport_uncertain: sent > 0,
                    ..initial
                }
            });
            worker_done.store(true, Ordering::Release);
            let _ = sender.send(result);
        });
        *pending = Some(done);
        drop(pending);
        match receiver.recv_timeout(deadline.saturating_duration_since(self.clock.now())) {
            Ok(result) => result,
            Err(_) => {
                cancelled.store(true, Ordering::Release);
                StopOperation {
                    attempts: attempts.load(Ordering::Acquire),
                    fault: Some(StopFault::Timeout),
                    transport_uncertain: attempts.load(Ordering::Acquire) > 0,
                    pane_id: None,
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stop_inner(
    request: &StopSurfaceRequest,
    observer: &StopObserver,
    resolver: &dyn EndpointResolver,
    transport: &dyn Transport,
    clock: &dyn Clock,
    children: &dyn ShellChildSource,
    attempts: &AtomicU32,
    cancelled: &AtomicBool,
    dry_run: bool,
) -> StopOperation {
    let mut result = StopOperation::new(request);
    let saved = &request.surface;
    if !saved.created_pane
        || saved.stop_authority_lost
        || saved.terminal_id.is_none()
        || saved.workspace_id.is_none()
        || saved.tab_id.is_none()
        || saved.pane_id.is_none()
    {
        result.fault = Some(StopFault::PolicyDenied);
        return result;
    }
    let endpoint = match resolver.resolve(&request.target, request.deadline, clock) {
        Ok(endpoint) => endpoint,
        Err(_) => {
            result.fault = Some(StopFault::SurfaceUnreachable);
            return result;
        }
    };
    let before = match validate_pane(
        saved,
        &endpoint,
        transport,
        clock,
        children,
        request.deadline,
    ) {
        Ok(before) => before,
        Err(error) => {
            result.fault = Some(classify(error));
            return result;
        }
    };
    if observer(StopCheck::BeforeInterrupt, &before) != StopLiveness::Alive {
        result.fault = Some(StopFault::IdentityUnverified);
        return result;
    }
    if dry_run {
        return result;
    }
    if cancelled.load(Ordering::Acquire) || clock.now() >= request.deadline {
        result.fault = Some(StopFault::Timeout);
        return result;
    }
    // 回應遺失也可能已送達；計數在 exchange 前，任何情況都不重送。
    attempts.store(1, Ordering::Release);
    result.attempts = 1;
    match exchange(
        transport,
        clock,
        &endpoint,
        "stop:interrupt",
        "pane.send_keys",
        json!({"pane_id":saved.pane_id,"keys":[HERDR_INTERRUPT_KEY]}),
        request.deadline,
    ) {
        Ok(value) if value["type"] == "ok" => {}
        _ => result.transport_uncertain = true,
    }
    let grace =
        clock.now() + HERDR_STOP_GRACE.min(request.deadline.saturating_duration_since(clock.now()));
    loop {
        if cancelled.load(Ordering::Acquire) || clock.now() >= request.deadline {
            result.fault = Some(StopFault::Timeout);
            return result;
        }
        match observer(StopCheck::AfterInterrupt, &[]) {
            StopLiveness::Exited => return result,
            StopLiveness::Unknown | StopLiveness::Mismatch => {
                result.fault = Some(StopFault::CleanupIncomplete);
                return result;
            }
            StopLiveness::Alive => {}
        }
        if clock.now() >= grace {
            break;
        }
        clock.wait(STOP_POLL_INTERVAL.min(grace.saturating_duration_since(clock.now())));
    }
    if cancelled.load(Ordering::Acquire) || clock.now() >= request.deadline {
        result.fault = Some(StopFault::Timeout);
        return result;
    }
    let before_close = match validate_pane(
        saved,
        &endpoint,
        transport,
        clock,
        children,
        request.deadline,
    ) {
        Ok(before) => before,
        Err(error) => {
            result.fault = Some(classify(error));
            return result;
        }
    };
    if observer(StopCheck::BeforeClose, &before_close) != StopLiveness::Alive {
        result.fault = Some(StopFault::IdentityUnverified);
        return result;
    }
    if cancelled.load(Ordering::Acquire) || clock.now() >= request.deadline {
        result.fault = Some(StopFault::Timeout);
        return result;
    }
    attempts.store(2, Ordering::Release);
    result.attempts = 2;
    match exchange(
        transport,
        clock,
        &endpoint,
        "stop:close",
        "pane.close",
        json!({"pane_id":saved.pane_id}),
        request.deadline,
    ) {
        Ok(value) if value["type"] == "ok" => {}
        _ => result.transport_uncertain = true,
    }
    result
}

fn classify(error: ReadonlyError) -> StopFault {
    match error {
        ReadonlyError::PermissionDenied
        | ReadonlyError::Timeout
        | ReadonlyError::Transport(_)
        | ReadonlyError::Busy
        | ReadonlyError::ResponseTooLarge => StopFault::SurfaceUnreachable,
        ReadonlyError::PaneNotFound | ReadonlyError::TerminalMismatch => {
            StopFault::IdentityUnverified
        }
        _ => StopFault::IdentityUnverified,
    }
}

fn validate_pane(
    saved: &SurfaceReference,
    endpoint: &str,
    transport: &dyn Transport,
    clock: &dyn Clock,
    children: &dyn ShellChildSource,
    deadline: Instant,
) -> Result<Vec<ForegroundProcess>, ReadonlyError> {
    let snapshot = exchange(
        transport,
        clock,
        endpoint,
        "stop:snapshot",
        "session.snapshot",
        json!({}),
        deadline,
    )?;
    if snapshot["type"] != "session_snapshot" {
        return Err(ReadonlyError::Incompatible);
    }
    let (_, panes) = parse_snapshot(&snapshot["snapshot"])?;
    let pane = panes
        .iter()
        .find(|pane| Some(pane.pane_id.as_str()) == saved.pane_id.as_deref())
        .ok_or(ReadonlyError::PaneNotFound)?;
    if Some(pane.workspace_id.as_str()) != saved.workspace_id.as_deref()
        || Some(pane.tab_id.as_str()) != saved.tab_id.as_deref()
        || Some(pane.terminal_id.as_str()) != saved.terminal_id.as_deref()
    {
        return Err(ReadonlyError::TerminalMismatch);
    }
    let get = exchange(
        transport,
        clock,
        endpoint,
        "stop:get",
        "pane.get",
        json!({"pane_id":pane.pane_id}),
        deadline,
    )?;
    if get["type"] != "pane_info" {
        return Err(ReadonlyError::Incompatible);
    }
    let actual = &get["pane"];
    if field(actual, "pane_id")? != pane.pane_id
        || field(actual, "workspace_id")? != pane.workspace_id
        || field(actual, "tab_id")? != pane.tab_id
        || field(actual, "terminal_id")? != pane.terminal_id
        || actual["focused"].as_bool().is_none()
        || actual["revision"].as_u64().is_none()
        || actual["agent_status"].as_str().is_none()
    {
        return Err(ReadonlyError::TerminalMismatch);
    }
    let process = exchange(
        transport,
        clock,
        endpoint,
        "stop:process",
        "pane.process_info",
        json!({"pane_id":pane.pane_id}),
        deadline,
    )?;
    if process["type"] != "pane_process_info"
        || field(&process["process_info"], "pane_id")? != pane.pane_id
    {
        return Err(ReadonlyError::Incompatible);
    }
    let mut candidates = read_processes(&process["process_info"])?;
    if candidates.is_empty()
        && let Some(shell) = process["process_info"]["shell_pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
    {
        candidates = children
            .direct_children(shell)
            .map_err(ReadonlyError::Transport)?;
    }
    Ok(candidates)
}
