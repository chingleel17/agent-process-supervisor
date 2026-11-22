//! 以保存的端點與 pane 識別執行有界唯讀查詢，不賦予程序身分或停止權。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use agent_proc_core::protocol::HerdrTarget;
use serde_json::{Value, json};

use crate::launch::LaunchLocation;
use crate::selection::{
    CwdResolver, PaneInfo, WorkspaceDecision, WorkspaceIssue, WorkspaceSnapshot,
};
use crate::{
    Clock, EndpointResolver, HerdrProbe, ProbeError, Transport, request_envelope, select_workspace,
    workspace_label,
};

pub const HERDR_READ_TIMEOUT: Duration = Duration::from_millis(1500);
pub const MAX_PANE_READ_LINES: u32 = 256;
const MAX_PANE_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadonlyError {
    Busy,
    Timeout,
    PaneNotFound,
    PermissionDenied,
    TerminalMismatch,
    Incompatible,
    InvalidReconcileTarget,
    InvalidReconcilePane,
    InvalidReconcileProcessInfo,
    ResponseTooLarge,
    NotDedicatedPane,
    Workspace(WorkspaceIssue),
    Transport(ProbeError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneReadRequest {
    pub target: HerdrTarget,
    pub location: LaunchLocation,
    pub max_lines: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneReadSnapshot {
    pub text: String,
    pub truncated: bool,
    /// 僅供比較相鄰快照，並非持久的日誌游標。
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryRequest {
    pub target: HerdrTarget,
    pub project_id: String,
    pub cwd: String,
    pub windows: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryCandidate {
    pub pane_id: String,
    pub pid: u32,
    pub name: String,
    pub argv: Option<Vec<String>>,
    pub cwd: Option<String>,
}

impl HerdrProbe {
    /// 只讀 6.4 自建的專用 pane；OS 服務身分須由階段二的呼叫端另行複驗。
    pub fn read_pane(&self, input: PaneReadRequest) -> Result<PaneReadSnapshot, ReadonlyError> {
        if !input.location.created_pane {
            return Err(ReadonlyError::NotDedicatedPane);
        }
        self.run_readonly(move |resolver, transport, clock, _, deadline| {
            let endpoint = resolver
                .resolve(&input.target, deadline, clock)
                .map_err(map_probe_error)?;
            validate_pane(transport, clock, &endpoint, &input.location, "read:before", deadline)?;
            let result = exchange(
                transport,
                clock,
                &endpoint,
                "read:output",
                "pane.read",
                json!({"pane_id":input.location.pane_id,"source":"recent_unwrapped","format":"text","strip_ansi":true,"lines":input.max_lines.clamp(1, MAX_PANE_READ_LINES)}),
                deadline,
            )?;
            if result["type"] != "pane_read" {
                return Err(ReadonlyError::Incompatible);
            }
            let read = &result["read"];
            if field(read, "pane_id")? != input.location.pane_id
                || field(read, "workspace_id")? != input.location.workspace_id
                || field(read, "tab_id")? != input.location.tab_id
                || field(read, "source")? != "recent_unwrapped"
                || field(read, "format")? != "text"
            {
                return Err(ReadonlyError::Incompatible);
            }
            let text = read["text"]
                .as_str()
                .ok_or(ReadonlyError::Incompatible)?
                .to_owned();
            let truncated = read["truncated"].as_bool().ok_or(ReadonlyError::Incompatible)?;
            let revision = read["revision"].as_u64().ok_or(ReadonlyError::Incompatible)?;
            if text.len() > MAX_PANE_OUTPUT_BYTES {
                return Err(ReadonlyError::ResponseTooLarge);
            }
            validate_pane(transport, clock, &endpoint, &input.location, "read:after", deadline)?;
            Ok(PaneReadSnapshot { text, truncated, revision })
        })
    }

    /// 只列舉標籤／cwd 唯一選定的 workspace，shell PID 不作服務候選。
    pub fn discover_panes(
        &self,
        input: DiscoveryRequest,
    ) -> Result<Vec<DiscoveryCandidate>, ReadonlyError> {
        let children = Arc::clone(&self.children);
        self.run_readonly(move |resolver, transport, clock, cwd_resolver, deadline| {
            let endpoint = resolver
                .resolve(&input.target, deadline, clock)
                .map_err(map_probe_error)?;
            let result = exchange(
                transport,
                clock,
                &endpoint,
                "discovery:snapshot",
                "session.snapshot",
                json!({}),
                deadline,
            )?;
            if result["type"] != "session_snapshot" {
                return Err(ReadonlyError::Incompatible);
            }
            let snapshot = snapshot(&result["snapshot"])?;
            let decision = select_workspace(
                &snapshot,
                &workspace_label(&input.project_id),
                &input.cwd,
                false,
                cwd_resolver,
                input.windows,
            );
            let workspace_id = match decision {
                WorkspaceDecision::Existing { workspace_id, .. } => workspace_id,
                WorkspaceDecision::Unavailable(issue) => {
                    return Err(ReadonlyError::Workspace(issue));
                }
                WorkspaceDecision::Create => return Err(ReadonlyError::Incompatible),
            };
            let mut candidates = Vec::new();
            for pane in snapshot
                .panes
                .iter()
                .filter(|pane| pane.workspace_id == workspace_id)
            {
                let result = exchange(
                    transport,
                    clock,
                    &endpoint,
                    "discovery:process_info",
                    "pane.process_info",
                    json!({"pane_id":pane.pane_id}),
                    deadline,
                )?;
                if result["type"] != "pane_process_info"
                    || field(&result["process_info"], "pane_id")? != pane.pane_id
                {
                    return Err(ReadonlyError::Incompatible);
                }
                let info = &result["process_info"];
                let shell_pid = optional_pid(info, "shell_pid")?;
                let processes = info["foreground_processes"]
                    .as_array()
                    .ok_or(ReadonlyError::Incompatible)?;
                let initial = candidates.len();
                for process in processes {
                    let pid = pid(process, "pid")?;
                    let name = field(process, "name")?.to_owned();
                    let argv = optional_argv(process)?;
                    let cwd = optional_string(process, "cwd")?;
                    // 沒有 shell PID 時無法排除 shell，寧可不產生任何候選。
                    if shell_pid.is_some_and(|shell| pid != shell) {
                        candidates.push(DiscoveryCandidate {
                            pane_id: pane.pane_id.clone(),
                            pid,
                            name,
                            argv,
                            cwd,
                        });
                    }
                }
                if candidates.len() == initial
                    && let Some(shell) = shell_pid
                {
                    for process in children
                        .direct_children(shell)
                        .map_err(ReadonlyError::Transport)?
                    {
                        candidates.push(DiscoveryCandidate {
                            pane_id: pane.pane_id.clone(),
                            pid: process.pid,
                            name: process.name,
                            argv: process.argv,
                            cwd: process.cwd,
                        });
                    }
                }
            }
            Ok(candidates)
        })
    }

    pub(super) fn run_readonly<T, F>(&self, operation: F) -> Result<T, ReadonlyError>
    where
        T: Send + 'static,
        F: FnOnce(
                &dyn EndpointResolver,
                &dyn Transport,
                &dyn Clock,
                &dyn CwdResolver,
                Instant,
            ) -> Result<T, ReadonlyError>
            + Send
            + 'static,
    {
        self.run_readonly_with_timeout(HERDR_READ_TIMEOUT, operation)
    }

    pub(super) fn run_readonly_with_timeout<T, F>(
        &self,
        timeout: Duration,
        operation: F,
    ) -> Result<T, ReadonlyError>
    where
        T: Send + 'static,
        F: FnOnce(
                &dyn EndpointResolver,
                &dyn Transport,
                &dyn Clock,
                &dyn CwdResolver,
                Instant,
            ) -> Result<T, ReadonlyError>
            + Send
            + 'static,
    {
        let mut pending = self.pending.lock().map_err(|_| ReadonlyError::Busy)?;
        if pending
            .as_ref()
            .is_some_and(|done| !done.load(Ordering::Acquire))
        {
            return Err(ReadonlyError::Busy);
        }
        let deadline = self.clock.now() + timeout;
        let (sender, receiver) = mpsc::channel();
        let resolver = Arc::clone(&self.resolver);
        let transport = Arc::clone(&self.transport);
        let clock = Arc::clone(&self.clock);
        let cwd_resolver = Arc::clone(&self.cwd_resolver);
        let done = Arc::new(AtomicBool::new(false));
        let worker_done = Arc::clone(&done);
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                operation(
                    resolver.as_ref(),
                    transport.as_ref(),
                    clock.as_ref(),
                    cwd_resolver.as_ref(),
                    deadline,
                )
            }))
            .unwrap_or(Err(ReadonlyError::Transport(ProbeError::Io)));
            worker_done.store(true, Ordering::Release);
            let _ = sender.send(result);
        });
        *pending = Some(done);
        drop(pending);
        receiver
            .recv_timeout(deadline.saturating_duration_since(self.clock.now()))
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => ReadonlyError::Timeout,
                mpsc::RecvTimeoutError::Disconnected => ReadonlyError::Transport(ProbeError::Io),
            })?
    }
}

pub(super) fn map_probe_error(error: ProbeError) -> ReadonlyError {
    match error {
        ProbeError::Busy => ReadonlyError::Busy,
        ProbeError::Timeout => ReadonlyError::Timeout,
        ProbeError::PermissionDenied => ReadonlyError::PermissionDenied,
        ProbeError::InvalidResponse | ProbeError::Incompatible => ReadonlyError::Incompatible,
        ProbeError::ResponseTooLarge => ReadonlyError::ResponseTooLarge,
        other => ReadonlyError::Transport(other),
    }
}

pub(super) fn exchange(
    transport: &dyn Transport,
    clock: &dyn Clock,
    endpoint: &str,
    id: &str,
    method: &str,
    params: Value,
    deadline: Instant,
) -> Result<Value, ReadonlyError> {
    let envelope = request_envelope(transport, endpoint, id, method, params, deadline, clock)
        .map_err(map_probe_error)?;
    if let Some(error) = envelope.get("error") {
        let code = error["code"].as_str().ok_or(ReadonlyError::Incompatible)?;
        return Err(match code {
            "pane_not_found" => ReadonlyError::PaneNotFound,
            "permission_denied" | "unauthorized" => ReadonlyError::PermissionDenied,
            _ => ReadonlyError::Incompatible,
        });
    }
    envelope
        .get("result")
        .filter(|result| result.is_object())
        .cloned()
        .ok_or(ReadonlyError::Incompatible)
}

pub(super) fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, ReadonlyError> {
    value[name]
        .as_str()
        .filter(|field| !field.is_empty())
        .ok_or(ReadonlyError::Incompatible)
}

fn optional_string(value: &Value, name: &str) -> Result<Option<String>, ReadonlyError> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        _ => Err(ReadonlyError::Incompatible),
    }
}

fn pid(value: &Value, name: &str) -> Result<u32, ReadonlyError> {
    value[name]
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
        .filter(|id| *id != 0)
        .ok_or(ReadonlyError::Incompatible)
}

fn optional_pid(value: &Value, name: &str) -> Result<Option<u32>, ReadonlyError> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => pid(value, name).map(Some),
    }
}

fn optional_argv(value: &Value) -> Result<Option<Vec<String>>, ReadonlyError> {
    match value.get("argv") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or(ReadonlyError::Incompatible)
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        _ => Err(ReadonlyError::Incompatible),
    }
}

fn validate_pane(
    transport: &dyn Transport,
    clock: &dyn Clock,
    endpoint: &str,
    location: &LaunchLocation,
    id: &str,
    deadline: Instant,
) -> Result<(), ReadonlyError> {
    let result = exchange(
        transport,
        clock,
        endpoint,
        id,
        "pane.get",
        json!({"pane_id":location.pane_id}),
        deadline,
    )?;
    if result["type"] != "pane_info" {
        return Err(ReadonlyError::Incompatible);
    }
    let pane = &result["pane"];
    let pane_id = field(pane, "pane_id")?;
    let workspace_id = field(pane, "workspace_id")?;
    let tab_id = field(pane, "tab_id")?;
    let terminal_id = field(pane, "terminal_id")?;
    if pane["focused"].as_bool().is_none()
        || pane["agent_status"].as_str().is_none()
        || pane["revision"].as_u64().is_none()
    {
        return Err(ReadonlyError::Incompatible);
    }
    if terminal_id != location.terminal_id {
        return Err(ReadonlyError::TerminalMismatch);
    }
    if pane_id != location.pane_id
        || workspace_id != location.workspace_id
        || tab_id != location.tab_id
    {
        return Err(ReadonlyError::Incompatible);
    }
    Ok(())
}

fn snapshot(body: &Value) -> Result<WorkspaceSnapshot, ReadonlyError> {
    if field(body, "version").is_err() || body["protocol"].as_u64().is_none() {
        return Err(ReadonlyError::Incompatible);
    }
    for name in ["tabs", "layouts", "agents"] {
        if !body[name].is_array() {
            return Err(ReadonlyError::Incompatible);
        }
    }
    let workspaces = body["workspaces"]
        .as_array()
        .ok_or(ReadonlyError::Incompatible)?;
    let panes = body["panes"]
        .as_array()
        .ok_or(ReadonlyError::Incompatible)?;
    let mut workspace_ids = std::collections::HashSet::new();
    let workspaces = workspaces
        .iter()
        .map(|item| {
            let workspace_id = field(item, "workspace_id")?.to_owned();
            if !workspace_ids.insert(workspace_id.clone()) {
                return Err(ReadonlyError::Incompatible);
            }
            Ok(crate::selection::WorkspaceInfo {
                workspace_id,
                active_tab_id: optional_string(item, "active_tab_id")?,
                label: item["label"]
                    .as_str()
                    .ok_or(ReadonlyError::Incompatible)?
                    .to_owned(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut pane_ids = std::collections::HashSet::new();
    let panes = panes
        .iter()
        .map(|item| {
            let pane_id = field(item, "pane_id")?.to_owned();
            if !pane_ids.insert(pane_id.clone()) {
                return Err(ReadonlyError::Incompatible);
            }
            let workspace_id = field(item, "workspace_id")?.to_owned();
            if !workspace_ids.contains(&workspace_id) {
                return Err(ReadonlyError::Incompatible);
            }
            Ok(PaneInfo {
                pane_id,
                workspace_id,
                tab_id: field(item, "tab_id")?.to_owned(),
                terminal_id: field(item, "terminal_id")?.to_owned(),
                cwd: optional_string(item, "cwd")?,
                focused: item["focused"]
                    .as_bool()
                    .ok_or(ReadonlyError::Incompatible)?,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(WorkspaceSnapshot { workspaces, panes })
}

#[cfg(test)]
mod tests;
