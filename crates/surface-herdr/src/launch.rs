//! 在同一端點與期限內完成 Herdr 拓樸建立、原子提交及前景候選擷取。

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use agent_proc_core::protocol::HerdrTarget;
use agent_proc_core::types::{HerdrPendingPhase, ProcessIdentity};
use serde_json::{Value, json};

use crate::selection::{
    CwdResolver, PaneInfo, WorkspaceDecision, WorkspaceInfo, WorkspaceIssue, WorkspaceSnapshot,
};
use crate::{
    Clock, EndpointResolver, HERDR_PROBE_TIMEOUT, HerdrProbe, ProbeError, ShellChildSource,
    Transport, encode_pwsh_argv, probe_at_endpoint, request_params, select_workspace,
    workspace_label,
};

pub const HERDR_LAUNCH_TIMEOUT: Duration = Duration::from_secs(3);
pub const HERDR_IDENTITY_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(25);

pub struct LaunchRequest {
    pub target: HerdrTarget,
    pub project_id: String,
    pub cwd: String,
    pub create_workspace: bool,
    /// 呼叫端必須先確認目標 shell 版本；新 pane 建立後再核對實際 shell。
    pub shell: String,
    pub argv: Vec<String>,
    pub windows: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchError {
    Probe(ProbeError),
    Workspace(WorkspaceIssue),
    UnsupportedCommand,
    ShellUnverified,
    IdentityUnverified,
    Persistence,
}

/// 每個可能產生副作用的請求前，呼叫端先完成持久交易。
pub type LaunchProgress =
    dyn Fn(HerdrPendingPhase, PendingResource) -> Result<(), ()> + Send + Sync;

/// 只讀取 OS 證據，回傳唯一符合啟動請求的程序身分。
pub type LaunchVerifier = dyn Fn(&[ForegroundProcess]) -> Option<ProcessIdentity> + Send + Sync;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PendingResource {
    pub workspace_id: Option<String>,
    pub tab_id: Option<String>,
    pub pane_id: Option<String>,
    pub terminal_id: Option<String>,
    pub created_workspace: bool,
    /// split 或 root pane 建立已嘗試；無 pane_id 時仍不可假定未建立。
    pub pane_creation_attempted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchLocation {
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
    pub terminal_id: String,
    pub created_workspace: bool,
    /// 此 pane 是本次新建的 root pane 或 split pane，不是原有 pane。
    pub created_pane: bool,
}

impl From<&LaunchLocation> for PendingResource {
    fn from(location: &LaunchLocation) -> Self {
        Self {
            workspace_id: Some(location.workspace_id.clone()),
            tab_id: Some(location.tab_id.clone()),
            pane_id: Some(location.pane_id.clone()),
            terminal_id: Some(location.terminal_id.clone()),
            created_workspace: location.created_workspace,
            pane_creation_attempted: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundProcess {
    pub pid: u32,
    pub name: String,
    pub argv: Option<Vec<String>>,
    pub argv0: Option<String>,
    pub cmdline: Option<String>,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOutcome {
    SafeFallback(LaunchError),
    CreatedUnsubmitted {
        resource: PendingResource,
        error: LaunchError,
    },
    SubmittedUnconfirmed {
        location: LaunchLocation,
        error: LaunchError,
    },
    Candidate {
        location: LaunchLocation,
        shell_pid: Option<u32>,
        foreground: Vec<ForegroundProcess>,
    },
    Confirmed {
        location: LaunchLocation,
        identity: ProcessIdentity,
    },
}

#[derive(Clone)]
enum Phase {
    Preflight,
    Creating(PendingResource),
    Created(LaunchLocation),
    WaitingForShell(LaunchLocation),
    Submitting(LaunchLocation),
    Submitted(LaunchLocation),
    Confirming(LaunchLocation, Instant),
}

fn set_phase(progress: &Mutex<Phase>, next: Phase) {
    *progress
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
}

fn failed(progress: &Mutex<Phase>, error: LaunchError) -> LaunchOutcome {
    match progress
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        Phase::Preflight => LaunchOutcome::SafeFallback(error),
        Phase::Creating(resource) => LaunchOutcome::CreatedUnsubmitted { resource, error },
        Phase::Created(location) => LaunchOutcome::CreatedUnsubmitted {
            resource: (&location).into(),
            error,
        },
        Phase::WaitingForShell(location) => LaunchOutcome::CreatedUnsubmitted {
            resource: (&location).into(),
            error: if error == LaunchError::Probe(ProbeError::Timeout) {
                LaunchError::ShellUnverified
            } else {
                error
            },
        },
        Phase::Submitting(location) | Phase::Submitted(location) => {
            LaunchOutcome::SubmittedUnconfirmed { location, error }
        }
        Phase::Confirming(location, _) => LaunchOutcome::SubmittedUnconfirmed { location, error },
    }
}

impl HerdrProbe {
    /// 與 probe 共用單一未完成操作額度；佇列受理絕不作為程序身分證據。
    pub fn launch(&self, request: LaunchRequest) -> LaunchOutcome {
        self.launch_with_progress(request, Arc::new(|_, _| Ok(())))
    }

    pub fn launch_with_progress(
        &self,
        request: LaunchRequest,
        on_progress: Arc<LaunchProgress>,
    ) -> LaunchOutcome {
        self.launch_impl(request, on_progress, None)
    }

    pub fn launch_confirmed(
        &self,
        request: LaunchRequest,
        on_progress: Arc<LaunchProgress>,
        launch_deadline: Instant,
        verify: Arc<LaunchVerifier>,
    ) -> LaunchOutcome {
        self.launch_impl(request, on_progress, Some((launch_deadline, verify)))
    }

    fn launch_impl(
        &self,
        request: LaunchRequest,
        on_progress: Arc<LaunchProgress>,
        confirmation: Option<(Instant, Arc<LaunchVerifier>)>,
    ) -> LaunchOutcome {
        let mut pending = match self.pending.lock() {
            Ok(pending) => pending,
            Err(_) => return LaunchOutcome::SafeFallback(LaunchError::Probe(ProbeError::Busy)),
        };
        if pending
            .as_ref()
            .is_some_and(|done| !done.load(Ordering::Acquire))
        {
            return LaunchOutcome::SafeFallback(LaunchError::Probe(ProbeError::Busy));
        }
        let started = self.clock.now();
        let deadline = confirmation
            .as_ref()
            .map_or(started + HERDR_LAUNCH_TIMEOUT, |(limit, _)| {
                (*limit).min(started + HERDR_LAUNCH_TIMEOUT)
            });
        let probe_deadline = (started + HERDR_PROBE_TIMEOUT).min(deadline);
        let confirms_identity = confirmation.is_some();
        let (sender, receiver) = mpsc::channel();
        let resolver = Arc::clone(&self.resolver);
        let transport = Arc::clone(&self.transport);
        let clock = Arc::clone(&self.clock);
        let cwd_resolver = Arc::clone(&self.cwd_resolver);
        let children = Arc::clone(&self.children);
        let progress = Arc::new(Mutex::new(Phase::Preflight));
        let worker_progress = Arc::clone(&progress);
        let worker_callback = Arc::clone(&on_progress);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let done = Arc::new(AtomicBool::new(false));
        let worker_done = Arc::clone(&done);
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                launch_inner(
                    &request,
                    resolver.as_ref(),
                    transport.as_ref(),
                    clock.as_ref(),
                    cwd_resolver.as_ref(),
                    children.as_ref(),
                    deadline,
                    probe_deadline,
                    &worker_progress,
                    &worker_callback,
                    &worker_cancelled,
                    confirmation.as_ref().map(|(_, verify)| verify.as_ref()),
                )
            }))
            .unwrap_or(Err(LaunchError::Probe(ProbeError::Io)));
            let result = result.unwrap_or_else(|error| failed(&worker_progress, error));
            worker_done.store(true, Ordering::Release);
            let _ = sender.send(result);
        });
        *pending = Some(done);
        drop(pending);
        loop {
            let (wait_until, timeout_error) = match &*progress
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
            {
                Phase::Confirming(_, until) => (*until, LaunchError::IdentityUnverified),
                Phase::Submitting(_) if confirms_identity => (
                    deadline + HERDR_IDENTITY_CONFIRM_TIMEOUT,
                    LaunchError::IdentityUnverified,
                ),
                _ => (deadline, LaunchError::Probe(ProbeError::Timeout)),
            };
            let remaining = wait_until.saturating_duration_since(self.clock.now());
            if remaining.is_zero() {
                cancelled.store(true, Ordering::Release);
                return receiver
                    .try_recv()
                    .unwrap_or_else(|_| failed(&progress, timeout_error));
            }
            match receiver.recv_timeout(remaining.min(Duration::from_millis(5))) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return failed(&progress, LaunchError::Probe(ProbeError::Io));
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn launch_inner(
    input: &LaunchRequest,
    resolver: &dyn EndpointResolver,
    transport: &dyn Transport,
    clock: &dyn Clock,
    cwd_resolver: &dyn CwdResolver,
    children: &dyn ShellChildSource,
    deadline: Instant,
    probe_deadline: Instant,
    progress: &Mutex<Phase>,
    on_progress: &Arc<LaunchProgress>,
    cancelled: &AtomicBool,
    verify: Option<&LaunchVerifier>,
) -> Result<LaunchOutcome, LaunchError> {
    if !input.windows {
        return Err(LaunchError::UnsupportedCommand);
    }
    let command =
        encode_pwsh_argv(&input.shell, &input.argv).map_err(|_| LaunchError::UnsupportedCommand)?;
    let cwd = cwd_resolver
        .canonicalize(&input.cwd)
        .ok_or(LaunchError::Workspace(WorkspaceIssue::UnreadableCwd))?;
    let endpoint = resolver
        .resolve(&input.target, probe_deadline, clock)
        .map_err(LaunchError::Probe)?;
    probe_at_endpoint(&endpoint, transport, clock, probe_deadline).map_err(|error| {
        LaunchError::Probe(if error == ProbeError::InvalidResponse {
            ProbeError::Incompatible
        } else {
            error
        })
    })?;

    let snapshot = exchange(
        transport,
        clock,
        &endpoint,
        "launch:snapshot",
        "session.snapshot",
        json!({}),
        deadline,
    )?;
    expect_type(&snapshot, "session_snapshot")?;
    let body = snapshot.get("snapshot").ok_or(incompatible())?;
    if body["version"].as_str().is_none() || body["protocol"].as_u64().is_none() {
        return Err(incompatible());
    }
    let snapshot_workspaces = read_workspaces(&body["workspaces"])?;
    let _ = read_panes(&body["panes"])?;
    for key in ["tabs", "layouts", "agents"] {
        if !body[key].is_array() {
            return Err(incompatible());
        }
    }

    let workspaces = exchange(
        transport,
        clock,
        &endpoint,
        "launch:workspaces",
        "workspace.list",
        json!({}),
        deadline,
    )?;
    expect_type(&workspaces, "workspace_list")?;
    let mut workspaces = read_workspaces(&workspaces["workspaces"])?;
    for workspace in &mut workspaces {
        workspace.active_tab_id = snapshot_workspaces
            .iter()
            .find(|known| known.workspace_id == workspace.workspace_id)
            .and_then(|known| known.active_tab_id.clone());
    }
    let panes = exchange(
        transport,
        clock,
        &endpoint,
        "launch:panes",
        "pane.list",
        json!({}),
        deadline,
    )?;
    expect_type(&panes, "pane_list")?;
    let panes = read_panes(&panes["panes"])?;
    if panes.iter().any(|pane| {
        !workspaces
            .iter()
            .any(|workspace| workspace.workspace_id == pane.workspace_id)
    }) {
        return Err(incompatible());
    }
    let snapshot = WorkspaceSnapshot { workspaces, panes };
    let label = workspace_label(&input.project_id);
    let decision = select_workspace(
        &snapshot,
        &label,
        &cwd,
        input.create_workspace,
        cwd_resolver,
        input.windows,
    );
    if cancelled.load(Ordering::Acquire) {
        return Err(LaunchError::Probe(ProbeError::Timeout));
    }
    let location = match decision {
        WorkspaceDecision::Unavailable(reason) => return Err(LaunchError::Workspace(reason)),
        WorkspaceDecision::Create => {
            let resource = PendingResource {
                created_workspace: true,
                pane_creation_attempted: true,
                ..Default::default()
            };
            set_phase(progress, Phase::Creating(resource.clone()));
            on_progress(HerdrPendingPhase::CreateMaybeSubmitted, resource)
                .map_err(|_| LaunchError::Persistence)?;
            if cancelled.load(Ordering::Acquire) {
                return Err(LaunchError::Probe(ProbeError::Timeout));
            }
            let result = exchange(
                transport,
                clock,
                &endpoint,
                "launch:create",
                "workspace.create",
                json!({"cwd": cwd, "label": label, "focus": false}),
                deadline,
            )?;
            set_phase(
                progress,
                Phase::Creating(PendingResource {
                    workspace_id: result["workspace"]["workspace_id"]
                        .as_str()
                        .map(str::to_owned),
                    tab_id: result["tab"]["tab_id"].as_str().map(str::to_owned),
                    pane_id: result["root_pane"]["pane_id"].as_str().map(str::to_owned),
                    terminal_id: result["root_pane"]["terminal_id"]
                        .as_str()
                        .map(str::to_owned),
                    created_workspace: true,
                    pane_creation_attempted: true,
                }),
            );
            expect_type(&result, "workspace_created")?;
            let workspace_id = required_string(&result["workspace"], "workspace_id")?;
            if snapshot
                .workspaces
                .iter()
                .any(|workspace| workspace.workspace_id == workspace_id)
            {
                return Err(incompatible());
            }
            let tab_id = required_string(&result["tab"], "tab_id")?;
            let tab_workspace_id = required_string(&result["tab"], "workspace_id")?;
            let pane = &result["root_pane"];
            if tab_workspace_id != workspace_id
                || required_string(pane, "workspace_id")? != workspace_id
                || required_string(pane, "tab_id")? != tab_id
                || snapshot
                    .panes
                    .iter()
                    .any(|known| known.pane_id == pane["pane_id"])
            {
                return Err(incompatible());
            }
            LaunchLocation {
                workspace_id,
                tab_id,
                pane_id: required_string(pane, "pane_id")?,
                terminal_id: required_string(pane, "terminal_id")?,
                created_workspace: true,
                created_pane: true,
            }
        }
        WorkspaceDecision::Existing {
            workspace_id,
            target_pane_id,
        } => {
            let resource = PendingResource {
                workspace_id: Some(workspace_id.clone()),
                pane_creation_attempted: true,
                ..Default::default()
            };
            set_phase(progress, Phase::Creating(resource.clone()));
            on_progress(HerdrPendingPhase::SplitMaybeSubmitted, resource)
                .map_err(|_| LaunchError::Persistence)?;
            if cancelled.load(Ordering::Acquire) {
                return Err(LaunchError::Probe(ProbeError::Timeout));
            }
            let result = exchange(
                transport,
                clock,
                &endpoint,
                "launch:split",
                "pane.split",
                json!({"workspace_id": workspace_id, "target_pane_id": target_pane_id, "direction": "right", "cwd": cwd, "focus": false}),
                deadline,
            )?;
            set_phase(
                progress,
                Phase::Creating(PendingResource {
                    workspace_id: Some(workspace_id.clone()),
                    tab_id: result["pane"]["tab_id"].as_str().map(str::to_owned),
                    pane_id: result["pane"]["pane_id"].as_str().map(str::to_owned),
                    terminal_id: result["pane"]["terminal_id"].as_str().map(str::to_owned),
                    created_workspace: false,
                    pane_creation_attempted: true,
                }),
            );
            expect_type(&result, "pane_info")?;
            let pane = &result["pane"];
            let target_tab = snapshot
                .panes
                .iter()
                .find(|known| known.pane_id == target_pane_id && known.workspace_id == workspace_id)
                .ok_or_else(incompatible)?;
            if required_string(pane, "workspace_id")? != workspace_id
                || required_string(pane, "pane_id")? == target_pane_id
                || required_string(pane, "tab_id")? != target_tab.tab_id
                || snapshot
                    .panes
                    .iter()
                    .any(|known| known.pane_id == pane["pane_id"])
            {
                return Err(incompatible());
            }
            LaunchLocation {
                workspace_id,
                tab_id: required_string(pane, "tab_id")?,
                pane_id: required_string(pane, "pane_id")?,
                terminal_id: required_string(pane, "terminal_id")?,
                created_workspace: false,
                created_pane: true,
            }
        }
    };
    set_phase(progress, Phase::Created(location.clone()));
    on_progress(HerdrPendingPhase::CreatedNoInput, (&location).into())
        .map_err(|_| LaunchError::Persistence)?;
    // 拓樸建立成功時 shell 可能尚未啟動；同一期限內只重查新 pane，不重做任何寫入。
    let shell_pid = loop {
        if cancelled.load(Ordering::Acquire) || clock.now() >= deadline {
            return Err(LaunchError::ShellUnverified);
        }
        let before = process_info(
            transport,
            clock,
            &endpoint,
            &location.pane_id,
            "launch:preprocess",
            deadline,
        )?;
        if let Some(pid) = before.shell_pid
            && before.foreground.iter().any(|process| {
                process.pid == pid
                    && (process.name.eq_ignore_ascii_case("pwsh.exe")
                        || process.name.eq_ignore_ascii_case("pwsh"))
            })
        {
            break pid;
        }
        // 呼叫端若先碰到期限，仍能辨識是已收到回應但尚未驗證 shell。
        set_phase(progress, Phase::WaitingForShell(location.clone()));
        clock.wait(
            deadline
                .saturating_duration_since(clock.now())
                .min(PROCESS_POLL_INTERVAL),
        );
    };
    if cancelled.load(Ordering::Acquire) || clock.now() >= deadline {
        return Err(LaunchError::ShellUnverified);
    }
    set_phase(progress, Phase::Created(location.clone()));
    on_progress(HerdrPendingPhase::InputMaybeSubmitted, (&location).into())
        .map_err(|_| LaunchError::Persistence)?;
    if cancelled.load(Ordering::Acquire) || clock.now() >= deadline {
        return Err(LaunchError::Probe(ProbeError::Timeout));
    }
    set_phase(progress, Phase::Submitting(location.clone()));
    let submitted = exchange(
        transport,
        clock,
        &endpoint,
        "launch:input",
        "pane.send_input",
        json!({"pane_id": location.pane_id, "text": command, "keys": ["enter"]}),
        deadline,
    )
    .and_then(|result| expect_type(&result, "ok"));
    if let Some(verify) = verify {
        // 即使提交回應遺失，命令仍可能已執行；從此只做唯讀身分核對。
        let confirm_until = clock.now().min(deadline) + HERDR_IDENTITY_CONFIRM_TIMEOUT;
        set_phase(progress, Phase::Confirming(location.clone(), confirm_until));
        while !cancelled.load(Ordering::Acquire) && clock.now() < confirm_until {
            let read_until = (clock.now() + HERDR_PROBE_TIMEOUT).min(confirm_until);
            if let Ok(info) = process_info(
                transport,
                clock,
                &endpoint,
                &location.pane_id,
                "launch:confirm",
                read_until,
            ) {
                if info.shell_pid.is_some_and(|pid| pid != shell_pid) {
                    return Err(LaunchError::IdentityUnverified);
                }
                if info.shell_pid == Some(shell_pid) {
                    let mut foreground: Vec<_> = info
                        .foreground
                        .into_iter()
                        .filter(|p| p.pid != shell_pid)
                        .collect();
                    if foreground.is_empty() {
                        foreground = children.direct_children(shell_pid).unwrap_or_default();
                    }
                    if !foreground.is_empty()
                        && clock.now() < confirm_until
                        && let Some(identity) = verify(&foreground)
                        && clock.now() < confirm_until
                    {
                        return Ok(LaunchOutcome::Confirmed { location, identity });
                    }
                }
            }
            clock.wait(
                confirm_until
                    .saturating_duration_since(clock.now())
                    .min(PROCESS_POLL_INTERVAL),
            );
        }
        return Err(LaunchError::IdentityUnverified);
    }
    submitted?;
    set_phase(progress, Phase::Submitted(location.clone()));
    loop {
        if clock.now() >= deadline {
            return Err(LaunchError::IdentityUnverified);
        }
        let after = process_info(
            transport,
            clock,
            &endpoint,
            &location.pane_id,
            "launch:postprocess",
            deadline,
        )?;
        if after.shell_pid != Some(shell_pid) {
            return Err(LaunchError::IdentityUnverified);
        }
        let mut foreground: Vec<_> = after
            .foreground
            .into_iter()
            .filter(|process| process.pid != shell_pid)
            .collect();
        if foreground.is_empty() {
            foreground = children
                .direct_children(shell_pid)
                .map_err(LaunchError::Probe)?;
        }
        if !foreground.is_empty() {
            return Ok(LaunchOutcome::Candidate {
                location,
                shell_pid: Some(shell_pid),
                foreground,
            });
        }
        let remaining = deadline.saturating_duration_since(clock.now());
        if remaining.is_zero() {
            return Err(LaunchError::IdentityUnverified);
        }
        clock.wait(remaining.min(PROCESS_POLL_INTERVAL));
    }
}

fn incompatible() -> LaunchError {
    LaunchError::Probe(ProbeError::Incompatible)
}

fn exchange(
    transport: &dyn Transport,
    clock: &dyn Clock,
    endpoint: &str,
    id: &str,
    method: &str,
    params: Value,
    deadline: Instant,
) -> Result<Value, LaunchError> {
    request_params(transport, endpoint, id, method, params, deadline, clock).map_err(|error| {
        LaunchError::Probe(if error == ProbeError::InvalidResponse {
            ProbeError::Incompatible
        } else {
            error
        })
    })
}

fn expect_type(value: &Value, expected: &str) -> Result<(), LaunchError> {
    if value["type"].as_str() == Some(expected) {
        Ok(())
    } else {
        Err(incompatible())
    }
}

fn required_string(value: &Value, name: &str) -> Result<String, LaunchError> {
    value[name]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(incompatible)
}

fn read_workspaces(value: &Value) -> Result<Vec<WorkspaceInfo>, LaunchError> {
    let rows = value.as_array().ok_or_else(incompatible)?;
    let mut seen = HashSet::new();
    rows.iter()
        .map(|row| {
            let workspace_id = required_string(row, "workspace_id")?;
            let label = row["label"].as_str().ok_or_else(incompatible)?.to_owned();
            if !seen.insert(workspace_id.clone()) {
                return Err(incompatible());
            }
            Ok(WorkspaceInfo {
                workspace_id,
                label,
                active_tab_id: optional_string(row, "active_tab_id")?,
            })
        })
        .collect()
}

fn read_panes(value: &Value) -> Result<Vec<PaneInfo>, LaunchError> {
    let rows = value.as_array().ok_or_else(incompatible)?;
    let mut seen = HashSet::new();
    rows.iter()
        .map(|row| {
            let pane_id = required_string(row, "pane_id")?;
            if !seen.insert(pane_id.clone()) {
                return Err(incompatible());
            }
            let cwd = optional_string(row, "cwd")?;
            let _ = optional_string(row, "foreground_cwd")?;
            Ok(PaneInfo {
                pane_id,
                workspace_id: required_string(row, "workspace_id")?,
                tab_id: required_string(row, "tab_id")?,
                terminal_id: required_string(row, "terminal_id")?,
                cwd,
                focused: row["focused"].as_bool().ok_or_else(incompatible)?,
            })
        })
        .collect()
}

fn optional_string(row: &Value, key: &str) -> Result<Option<String>, LaunchError> {
    match row.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        _ => Err(incompatible()),
    }
}

struct ProcessInfo {
    shell_pid: Option<u32>,
    foreground: Vec<ForegroundProcess>,
}

fn process_info(
    transport: &dyn Transport,
    clock: &dyn Clock,
    endpoint: &str,
    pane_id: &str,
    id: &str,
    deadline: Instant,
) -> Result<ProcessInfo, LaunchError> {
    let result = exchange(
        transport,
        clock,
        endpoint,
        id,
        "pane.process_info",
        json!({"pane_id": pane_id}),
        deadline,
    )?;
    expect_type(&result, "pane_process_info")?;
    let info = &result["process_info"];
    if required_string(info, "pane_id")? != pane_id {
        return Err(incompatible());
    }
    let _ = optional_string(info, "tty")?;
    if let Some(group) = info.get("foreground_process_group_id")
        && !group.is_null()
        && group.as_u64().is_none()
    {
        return Err(incompatible());
    }
    let shell_pid = match info.get("shell_pid") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => Some(
            number
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 0)
                .ok_or_else(incompatible)?,
        ),
        _ => return Err(incompatible()),
    };
    // Herdr 省略空的前景清單；欄位若有出現，仍必須是陣列。
    let rows = match info.get("foreground_processes") {
        None => &[][..],
        Some(value) => value.as_array().ok_or_else(incompatible)?.as_slice(),
    };
    let foreground = rows
        .iter()
        .map(|row| {
            let pid = row["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 0)
                .ok_or_else(incompatible)?;
            let argv = match row.get("argv") {
                None | Some(Value::Null) => None,
                Some(Value::Array(items)) => Some(
                    items
                        .iter()
                        .map(|item| item.as_str().map(str::to_owned).ok_or_else(incompatible))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                _ => return Err(incompatible()),
            };
            Ok(ForegroundProcess {
                pid,
                name: required_string(row, "name")?,
                argv,
                argv0: optional_string(row, "argv0")?,
                cmdline: optional_string(row, "cmdline")?,
                cwd: optional_string(row, "cwd")?,
            })
        })
        .collect::<Result<_, LaunchError>>()?;
    Ok(ProcessInfo {
        shell_pid,
        foreground,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use crate::AdapterReadiness;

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

    struct TestPaths;
    impl CwdResolver for TestPaths {
        fn canonicalize(&self, path: &str) -> Option<String> {
            (!path.contains("unreadable")).then(|| path.to_owned())
        }
    }

    struct TestResolver(AtomicUsize);
    impl EndpointResolver for TestResolver {
        fn resolve(
            &self,
            target: &HerdrTarget,
            _: Instant,
            _: &dyn Clock,
        ) -> Result<String, ProbeError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            match target {
                HerdrTarget::Endpoint(value) => Ok(value.clone()),
                _ => Err(ProbeError::NotFound),
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Failure {
        Transport(ProbeError),
        WrongId,
        WrongType,
        WrongOwnership,
    }

    struct Scene {
        workspaces: Vec<Value>,
        panes: Vec<Value>,
        fail: Option<(&'static str, Failure)>,
        delays: Vec<(&'static str, u64)>,
        stall: Option<(&'static str, Arc<AtomicBool>)>,
        shell: bool,
        shell_after: usize,
        process_replies: Vec<Value>,
        candidate: bool,
        candidate_after: usize,
    }
    impl Default for Scene {
        fn default() -> Self {
            Self {
                workspaces: Vec::new(),
                panes: Vec::new(),
                fail: None,
                delays: Vec::new(),
                stall: None,
                shell: true,
                shell_after: 1,
                process_replies: Vec::new(),
                candidate: true,
                candidate_after: 2,
            }
        }
    }

    struct TestTransport {
        scene: Mutex<Scene>,
        requests: Mutex<Vec<Value>>,
        clock: Arc<TestClock>,
    }
    impl TestTransport {
        fn methods(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|value| value["method"].as_str().unwrap().into())
                .collect()
        }
        fn requests_for(&self, method: &str) -> Vec<Value> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|value| value["method"] == method)
                .cloned()
                .collect()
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
            assert_eq!(endpoint, "isolated-endpoint");
            let request: Value = serde_json::from_slice(request).unwrap();
            assert!(request.get("params").unwrap().is_object());
            let method = request["method"].as_str().unwrap();
            let process_calls = self.requests_for("pane.process_info").len();
            self.requests.lock().unwrap().push(request.clone());
            let scene = self.scene.lock().unwrap();
            for (name, millis) in &scene.delays {
                if *name == method {
                    self.clock.advance(*millis);
                }
            }
            if let Some((name, flag)) = &scene.stall
                && *name == method
            {
                while !flag.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            if let Some((name, Failure::Transport(error))) = scene.fail
                && name == method
            {
                return Err(error);
            }
            let mut result = match method {
                "ping" => json!({"type":"pong"}),
                "session.snapshot" => {
                    json!({"type":"session_snapshot", "snapshot":{"version":"test", "protocol":22, "workspaces":scene.workspaces, "panes":scene.panes, "tabs":[], "layouts":[], "agents":[]}})
                }
                "workspace.list" => json!({"type":"workspace_list", "workspaces":scene.workspaces}),
                "pane.list" => json!({"type":"pane_list", "panes":scene.panes}),
                "workspace.create" => {
                    json!({"type":"workspace_created", "workspace":{"workspace_id":"new"}, "tab":{"tab_id":"new:t1","workspace_id":"new"}, "root_pane":{"pane_id":"new:p1","workspace_id":"new","tab_id":"new:t1","terminal_id":"term-new"}})
                }
                "pane.split" => {
                    let workspace = request["params"]["workspace_id"].as_str().unwrap();
                    json!({"type":"pane_info", "pane":{"pane_id":format!("{workspace}:p2"),"workspace_id":workspace,"tab_id":format!("{workspace}:t1"),"terminal_id":"term-split"}})
                }
                "pane.send_input" => json!({"type":"ok"}),
                "pane.process_info" if process_calls < scene.process_replies.len() => {
                    scene.process_replies[process_calls].clone()
                }
                "pane.process_info" => {
                    let pane_id = request["params"]["pane_id"].clone();
                    if process_calls + 1 < scene.shell_after {
                        let shell_pid = (process_calls != 0).then_some(10);
                        let body = json!({"type":"pane_process_info", "process_info":{"pane_id":pane_id,"shell_pid":shell_pid,"foreground_processes":[]}});
                        return Ok(
                            format!("{}\n", json!({"id": request["id"], "result": body}))
                                .into_bytes(),
                        );
                    }
                    let mut foreground = if scene.shell {
                        vec![json!({"pid":10,"name":"pwsh.exe"})]
                    } else {
                        vec![json!({"pid":10,"name":"cmd.exe"})]
                    };
                    if process_calls + 1 >= scene.candidate_after && scene.candidate {
                        foreground.push(json!({"pid":20,"name":"node","argv":["node","app.js"],"cwd":"c:/work/app"}));
                    }
                    json!({"type":"pane_process_info", "process_info":{"pane_id":pane_id,"shell_pid":10,"foreground_processes":foreground}})
                }
                _ => panic!("不允許未預期的 Herdr 方法：{method}"),
            };
            if let Some((name, Failure::WrongType)) = scene.fail
                && name == method
            {
                result["type"] = json!("unexpected");
            }
            if let Some((name, Failure::WrongOwnership)) = scene.fail
                && name == method
            {
                match method {
                    "workspace.create" => result["root_pane"]["workspace_id"] = json!("other"),
                    "pane.split" => result["pane"]["workspace_id"] = json!("other"),
                    _ => panic!("僅可測試建立回應的歸屬"),
                }
            }
            let id = if let Some((name, Failure::WrongId)) = scene.fail
                && name == method
            {
                "wrong"
            } else {
                request["id"].as_str().unwrap()
            };
            let mut bytes = serde_json::to_vec(&json!({"id":id, "result":result})).unwrap();
            bytes.push(b'\n');
            Ok(bytes)
        }
    }

    struct Harness {
        probe: HerdrProbe,
        transport: Arc<TestTransport>,
        resolver: Arc<TestResolver>,
    }
    fn make_harness(scene: Scene) -> Harness {
        let clock = Arc::new(TestClock::new());
        let transport = Arc::new(TestTransport {
            scene: Mutex::new(scene),
            requests: Mutex::new(Vec::new()),
            clock: clock.clone(),
        });
        let resolver = Arc::new(TestResolver(AtomicUsize::new(0)));
        struct Pending;
        impl AdapterReadiness for Pending {
            fn ready(&self) -> bool {
                false
            }
        }
        let probe = HerdrProbe::new(
            resolver.clone(),
            transport.clone(),
            clock,
            Arc::new(Pending),
        )
        .with_cwd_resolver(Arc::new(TestPaths));
        Harness {
            probe,
            transport,
            resolver,
        }
    }
    fn input(create_workspace: bool) -> LaunchRequest {
        LaunchRequest {
            target: HerdrTarget::Endpoint("isolated-endpoint".into()),
            project_id: "c:/work/app".into(),
            cwd: "c:/work/app".into(),
            create_workspace,
            shell: "pwsh 7.6.9".into(),
            argv: vec!["node".into(), "app.js".into()],
            windows: true,
        }
    }

    #[test]
    fn shell_only_process_info_polls_direct_os_children_without_resending_input() {
        struct Children(AtomicUsize);
        impl ShellChildSource for Children {
            fn direct_children(
                &self,
                shell_pid: u32,
            ) -> Result<Vec<ForegroundProcess>, ProbeError> {
                assert_eq!(shell_pid, 10);
                Ok((self.0.fetch_add(1, Ordering::SeqCst) > 0)
                    .then(|| ForegroundProcess {
                        pid: 20,
                        name: "node.exe".into(),
                        argv: Some(vec![r"C:\nvm4w\nodejs\node.exe".into(), "app.js".into()]),
                        argv0: None,
                        cmdline: None,
                        cwd: Some(r"\\?\C:\work\app\".into()),
                    })
                    .into_iter()
                    .collect())
            }
        }
        let harness = make_harness(Scene {
            candidate: false,
            ..Default::default()
        });
        let children = Arc::new(Children(AtomicUsize::new(0)));
        let probe = harness.probe.with_shell_children(children.clone());
        assert!(
            matches!(probe.launch(input(true)), LaunchOutcome::Candidate { foreground, .. }
            if foreground.len() == 1 && foreground[0].pid == 20)
        );
        assert_eq!(children.0.load(Ordering::SeqCst), 2);
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 1);
    }

    #[test]
    fn persistence_callback_precedes_create_split_and_input_without_fallback() {
        for (workspace, blocked_phase, method) in [
            (
                false,
                HerdrPendingPhase::CreateMaybeSubmitted,
                "workspace.create",
            ),
            (true, HerdrPendingPhase::SplitMaybeSubmitted, "pane.split"),
            (
                false,
                HerdrPendingPhase::InputMaybeSubmitted,
                "pane.send_input",
            ),
        ] {
            let scene = if workspace {
                Scene {
                    workspaces: vec![
                        json!({"workspace_id":"old", "label": workspace_label("c:/work/app")}),
                    ],
                    panes: vec![
                        json!({"pane_id":"old:p1", "workspace_id":"old", "tab_id":"old:t1", "terminal_id":"old-term", "cwd":"c:/work/app", "focused":false}),
                    ],
                    ..Default::default()
                }
            } else {
                Scene::default()
            };
            let harness = make_harness(scene);
            let phases = Arc::new(Mutex::new(Vec::new()));
            let captured = Arc::clone(&phases);
            let callback: Arc<LaunchProgress> = Arc::new(move |phase, resource| {
                captured.lock().unwrap().push((phase, resource));
                if phase == blocked_phase {
                    Err(())
                } else {
                    Ok(())
                }
            });
            let outcome = harness.probe.launch_with_progress(input(true), callback);
            assert!(matches!(
                outcome,
                LaunchOutcome::SafeFallback(LaunchError::Persistence)
                    | LaunchOutcome::CreatedUnsubmitted {
                        error: LaunchError::Persistence,
                        ..
                    }
            ));
            assert!(
                !harness
                    .transport
                    .methods()
                    .iter()
                    .any(|sent| sent == method)
            );
            assert!(
                phases
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(phase, _)| *phase == blocked_phase)
            );
        }
        let harness = make_harness(Scene {
            fail: Some(("pane.send_input", Failure::Transport(ProbeError::Timeout))),
            ..Default::default()
        });
        let phases = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&phases);
        let outcome = harness.probe.launch_with_progress(
            input(true),
            Arc::new(move |phase, _| {
                captured.lock().unwrap().push(phase);
                Ok(())
            }),
        );
        assert!(matches!(
            outcome,
            LaunchOutcome::SubmittedUnconfirmed { .. }
        ));
        assert_eq!(
            *phases.lock().unwrap(),
            vec![
                HerdrPendingPhase::CreateMaybeSubmitted,
                HerdrPendingPhase::CreatedNoInput,
                HerdrPendingPhase::InputMaybeSubmitted
            ]
        );
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 1);
    }
    fn pane(id: &str, workspace: &str, cwd: &str, focused: bool) -> Value {
        json!({"pane_id":id,"workspace_id":workspace,"tab_id":format!("{workspace}:t1"),"terminal_id":format!("term-{id}"),"cwd":cwd,"focused":focused})
    }

    #[test]
    fn launch_creates_labeled_workspace_without_focus_and_submits_once() {
        let harness = make_harness(Scene::default());
        let outcome = harness.probe.launch(input(true));
        let LaunchOutcome::Candidate {
            location,
            shell_pid,
            foreground,
        } = outcome
        else {
            panic!("預期前景候選");
        };
        assert_eq!(
            (
                location.workspace_id.as_str(),
                location.tab_id.as_str(),
                location.pane_id.as_str(),
                location.terminal_id.as_str()
            ),
            ("new", "new:t1", "new:p1", "term-new")
        );
        assert!(location.created_workspace && location.created_pane);
        assert_eq!(shell_pid, Some(10));
        assert_eq!(foreground[0].pid, 20);
        let create = harness.transport.requests_for("workspace.create");
        assert_eq!(create.len(), 1);
        assert_eq!(
            create[0]["params"],
            json!({"cwd":"c:/work/app","label":workspace_label("c:/work/app"),"focus":false})
        );
        assert!(create[0]["params"].get("source_workspace_id").is_none());
        assert!(harness.transport.requests_for("pane.split").is_empty());
        let input = harness.transport.requests_for("pane.send_input");
        assert_eq!(input.len(), 1);
        assert_eq!(
            input[0]["params"],
            json!({"pane_id":"new:p1","text":"node 'app.js'","keys":["enter"]})
        );
        assert_eq!(harness.transport.requests_for("pane.process_info").len(), 2);
        assert_eq!(harness.resolver.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            harness.transport.methods(),
            [
                "ping",
                "session.snapshot",
                "session.snapshot",
                "workspace.list",
                "pane.list",
                "workspace.create",
                "pane.process_info",
                "pane.send_input",
                "pane.process_info"
            ]
        );
    }

    #[test]
    fn launch_uses_explicit_pane_in_labelled_workspace_not_callers_focus() {
        let label = workspace_label("c:/work/app");
        let scene = Scene {
            workspaces: vec![
                json!({"workspace_id":"x","label":"other"}),
                json!({"workspace_id":"y","label":label,"active_tab_id":"y:t1"}),
            ],
            panes: vec![
                pane("x:p1", "x", "c:/work/app", true),
                pane("y:p3", "y", "c:/different", false),
                {
                    let mut other_tab = pane("y:p0", "y", "c:/different", false);
                    other_tab["tab_id"] = json!("y:t2");
                    other_tab
                },
                pane("y:p1", "y", "c:/different", false),
            ],
            ..Default::default()
        };
        let harness = make_harness(scene);
        let LaunchOutcome::Candidate { location, .. } = harness.probe.launch(input(false)) else {
            panic!("預期前景候選");
        };
        assert_eq!(location.pane_id, "y:p2");
        assert!(!location.created_workspace);
        assert!(location.created_pane);
        let split = harness.transport.requests_for("pane.split");
        assert_eq!(split.len(), 1);
        assert_eq!(
            split[0]["params"],
            json!({"workspace_id":"y","target_pane_id":"y:p1","direction":"right","cwd":"c:/work/app","focus":false})
        );
        assert!(
            harness
                .transport
                .requests_for("workspace.create")
                .is_empty()
        );
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 1);
    }

    #[test]
    fn launch_replays_protocol_22_after_split_with_omitted_foreground() {
        struct Children;
        impl ShellChildSource for Children {
            fn direct_children(
                &self,
                shell_pid: u32,
            ) -> Result<Vec<ForegroundProcess>, ProbeError> {
                assert_eq!(shell_pid, 75052);
                Ok(vec![ForegroundProcess {
                    pid: 20,
                    name: "node.exe".into(),
                    argv: None,
                    argv0: None,
                    cmdline: None,
                    cwd: None,
                }])
            }
        }

        // 102 ms 的實機回應只遮罩路徑；前兩筆依鎖定版的序列化規則重建。
        let capture: Value = serde_json::from_str(include_str!(
            "fixtures/protocol-22-process-info-after-split.json"
        ))
        .unwrap();
        let ready = &capture["result"];
        let scene = |replies| Scene {
            workspaces: vec![json!({"workspace_id":"w1","label":workspace_label("c:/work/app")})],
            panes: vec![pane("w1:p1", "w1", "c:/work/app", false)],
            process_replies: replies,
            ..Default::default()
        };
        let harness = make_harness(scene(vec![
            json!({"type":"pane_process_info","process_info":{"pane_id":"w1:p2"}}),
            json!({"type":"pane_process_info","process_info":{"pane_id":"w1:p2","shell_pid":75052}}),
            ready.clone(),
            ready.clone(),
        ]));
        let probe = harness.probe.with_shell_children(Arc::new(Children));
        let outcome = probe.launch(input(false));
        assert!(
            matches!(outcome, LaunchOutcome::Candidate { ref location, shell_pid: Some(75052), ref foreground }
            if location.pane_id == "w1:p2" && foreground.len() == 1 && foreground[0].pid == 20),
            "{outcome:?}"
        );
        assert_eq!(
            &harness.transport.methods()[5..],
            [
                "pane.split",
                "pane.process_info",
                "pane.process_info",
                "pane.process_info",
                "pane.send_input",
                "pane.process_info"
            ]
        );
        assert_eq!(
            harness.transport.requests_for("pane.send_input")[0]["params"]["pane_id"],
            "w1:p2"
        );

        for invalid in [Value::Null, json!({})] {
            let mut reply = ready.clone();
            reply["process_info"]["foreground_processes"] = invalid;
            let harness = make_harness(scene(vec![reply, ready.clone()]));
            assert!(matches!(
                harness.probe.launch(input(false)),
                LaunchOutcome::CreatedUnsubmitted {
                    error: LaunchError::Probe(ProbeError::Incompatible),
                    ..
                }
            ));
            assert!(harness.transport.requests_for("pane.send_input").is_empty());
        }
    }

    #[test]
    fn confirmed_launch_only_reads_after_input_and_caps_the_two_deadlines() {
        use agent_proc_core::types::ExecutionDomain;
        for (lost_ack, ready_after) in [(false, 4_000), (true, 4_000), (false, 10_001)] {
            let harness = make_harness(Scene {
                delays: vec![("pane.send_input", 2_990)],
                fail: lost_ack
                    .then_some(("pane.send_input", Failure::Transport(ProbeError::Timeout))),
                ..Default::default()
            });
            let clock = Arc::clone(&harness.transport.clock);
            let started = clock.now();
            let verify = Arc::new(move |candidates: &[ForegroundProcess]| {
                assert_eq!(candidates.len(), 1);
                assert_eq!(candidates[0].pid, 20);
                (clock.now() >= started + Duration::from_millis(2_990 + ready_after)).then(|| {
                    ProcessIdentity {
                        domain: ExecutionDomain("local".into()),
                        pid: 20,
                        start_time: 1,
                    }
                })
            });
            let outcome = harness.probe.launch_confirmed(
                input(true),
                Arc::new(|_, _| Ok(())),
                started + HERDR_LAUNCH_TIMEOUT,
                verify,
            );
            let elapsed = harness.transport.clock.now() - started;
            if ready_after < 10_000 {
                assert!(
                    matches!(outcome, LaunchOutcome::Confirmed { identity, .. } if identity.pid == 20)
                );
                assert!(elapsed >= Duration::from_millis(2_990 + ready_after));
            } else {
                assert!(matches!(
                    outcome,
                    LaunchOutcome::SubmittedUnconfirmed {
                        error: LaunchError::IdentityUnverified,
                        ..
                    }
                ));
                assert_eq!(
                    elapsed,
                    Duration::from_millis(2_990) + HERDR_IDENTITY_CONFIRM_TIMEOUT
                );
            }
            assert!(elapsed <= HERDR_LAUNCH_TIMEOUT + HERDR_IDENTITY_CONFIRM_TIMEOUT);
            let methods = harness.transport.methods();
            let index = methods
                .iter()
                .position(|method| method == "pane.send_input")
                .unwrap();
            assert!(!methods[index + 1..].is_empty());
            assert!(
                methods[index + 1..]
                    .iter()
                    .all(|method| method == "pane.process_info")
            );
        }
    }

    #[test]
    fn launch_waits_for_shell_pid_and_foreground_before_single_input() {
        for existing in [false, true] {
            let mut scene = Scene {
                shell_after: 3,
                candidate_after: 4,
                ..Default::default()
            };
            let new_pane = if existing {
                scene
                    .workspaces
                    .push(json!({"workspace_id":"w","label":workspace_label("c:/work/app")}));
                scene.panes.push(pane("w:p1", "w", "c:/work/app", false));
                "w:p2"
            } else {
                "new:p1"
            };
            let harness = make_harness(scene);
            assert!(
                matches!(harness.probe.launch(input(!existing)), LaunchOutcome::Candidate { location, .. } if location.pane_id == new_pane)
            );
            assert_eq!(
                &harness.transport.methods()[6..],
                [
                    "pane.process_info",
                    "pane.process_info",
                    "pane.process_info",
                    "pane.send_input",
                    "pane.process_info"
                ]
            );
            assert!(
                harness
                    .transport
                    .requests_for("pane.process_info")
                    .iter()
                    .all(|request| request["params"]["pane_id"] == new_pane)
            );
        }
    }

    #[test]
    fn launch_matches_one_workspace_by_pane_cwd_with_windows_case_and_separators() {
        let scene = Scene {
            workspaces: vec![
                json!({"workspace_id":"x","label":"other"}),
                json!({"workspace_id":"y","label":"unrelated"}),
            ],
            panes: vec![
                pane("x:p1", "x", r"C:\WORK\APP", false),
                pane("y:p1", "y", "c:/elsewhere", true),
            ],
            ..Default::default()
        };
        let harness = make_harness(scene);
        let LaunchOutcome::Candidate { location, .. } = harness.probe.launch(input(false)) else {
            panic!("預期唯一 pane cwd 的工作區");
        };
        assert_eq!(location.workspace_id, "x");
        assert_eq!(
            harness.transport.requests_for("pane.split")[0]["params"]["target_pane_id"],
            "x:p1"
        );
        assert!(
            harness
                .transport
                .requests_for("workspace.create")
                .is_empty()
        );
    }

    #[test]
    fn launch_ambiguous_labels_create_instead_of_guessing_a_matching_pane() {
        let label = workspace_label("c:/work/app");
        let scene = Scene {
            workspaces: vec![
                json!({"workspace_id":"x","label":label}),
                json!({"workspace_id":"y","label":label}),
            ],
            panes: vec![
                pane("x:p1", "x", "c:/work/app", true),
                pane("y:p1", "y", "c:/different", false),
            ],
            ..Default::default()
        };
        let harness = make_harness(scene);
        let LaunchOutcome::Candidate { location, .. } = harness.probe.launch(input(true)) else {
            panic!("歧義時應新建獨立工作區");
        };
        assert_eq!(location.workspace_id, "new");
        assert_eq!(harness.transport.requests_for("workspace.create").len(), 1);
        assert!(harness.transport.requests_for("pane.split").is_empty());
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 1);
    }

    #[test]
    fn launch_no_create_ambiguous_workspace_and_unsupported_shell_are_safe() {
        let scene = Scene {
            workspaces: vec![
                json!({"workspace_id":"x","label":"other"}),
                json!({"workspace_id":"y","label":"other"}),
            ],
            panes: vec![
                pane("x:p1", "x", "c:/work/app", true),
                pane("y:p1", "y", "C:\\WORK\\APP", false),
            ],
            ..Default::default()
        };
        let harness = make_harness(scene);
        assert_eq!(
            harness.probe.launch(input(false)),
            LaunchOutcome::SafeFallback(LaunchError::Workspace(WorkspaceIssue::Ambiguous))
        );
        assert_eq!(harness.transport.requests_for("workspace.create").len(), 0);
        assert_eq!(harness.transport.requests_for("pane.split").len(), 0);
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 0);
        let mut unsupported = input(true);
        unsupported.shell = "cmd.exe".into();
        assert_eq!(
            harness.probe.launch(unsupported),
            LaunchOutcome::SafeFallback(LaunchError::UnsupportedCommand)
        );
        assert_eq!(harness.resolver.0.load(Ordering::SeqCst), 1);
        let mut posix = input(true);
        posix.windows = false;
        assert_eq!(
            harness.probe.launch(posix),
            LaunchOutcome::SafeFallback(LaunchError::UnsupportedCommand)
        );
        assert_eq!(harness.resolver.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn launch_create_failure_and_shell_mismatch_preserve_partial_resources() {
        let harness = make_harness(Scene {
            fail: Some(("workspace.create", Failure::Transport(ProbeError::Io))),
            ..Default::default()
        });
        let outcome = harness.probe.launch(input(true));
        assert!(matches!(
            outcome,
            LaunchOutcome::CreatedUnsubmitted {
                resource: PendingResource {
                    created_workspace: true,
                    pane_id: None,
                    ..
                },
                error: LaunchError::Probe(ProbeError::Io)
            }
        ));
        assert!(harness.transport.requests_for("pane.send_input").is_empty());
        let harness = make_harness(Scene {
            shell: false,
            ..Default::default()
        });
        let outcome = harness.probe.launch(input(true));
        assert!(
            matches!(outcome, LaunchOutcome::CreatedUnsubmitted {resource:PendingResource {pane_id:Some(ref id), ..}, error:LaunchError::ShellUnverified} if id == "new:p1")
        );
        assert!(harness.transport.requests_for("pane.send_input").is_empty());
        assert_eq!(
            harness.transport.requests_for("pane.process_info").len(),
            120
        );
    }

    #[test]
    fn launch_input_lost_response_and_shell_only_never_resubmit() {
        for failure in [
            Failure::Transport(ProbeError::Timeout),
            Failure::WrongId,
            Failure::WrongType,
        ] {
            let harness = make_harness(Scene {
                fail: Some(("pane.send_input", failure)),
                ..Default::default()
            });
            let outcome = harness.probe.launch(input(true));
            assert!(
                matches!(outcome, LaunchOutcome::SubmittedUnconfirmed {location:LaunchLocation {pane_id, ..}, ..} if pane_id == "new:p1")
            );
            assert_eq!(harness.transport.requests_for("pane.send_input").len(), 1);
            assert_eq!(harness.transport.requests_for("pane.process_info").len(), 1);
        }
        let harness = make_harness(Scene {
            candidate: false,
            ..Default::default()
        });
        assert!(matches!(
            harness.probe.launch(input(true)),
            LaunchOutcome::SubmittedUnconfirmed {
                error: LaunchError::IdentityUnverified,
                ..
            }
        ));
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 1);
    }

    #[test]
    fn launch_polls_until_late_foreground_candidate_without_resubmitting() {
        let harness = make_harness(Scene {
            candidate_after: 5,
            ..Default::default()
        });
        assert!(
            matches!(harness.probe.launch(input(true)), LaunchOutcome::Candidate {foreground, ..} if foreground.len() == 1 && foreground[0].pid == 20)
        );
        assert_eq!(harness.transport.requests_for("pane.process_info").len(), 5);
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 1);
    }

    #[test]
    fn launch_shell_only_polls_within_one_deadline_and_bounded_read_count() {
        let harness = make_harness(Scene {
            candidate: false,
            ..Default::default()
        });
        assert!(matches!(
            harness.probe.launch(input(true)),
            LaunchOutcome::SubmittedUnconfirmed {
                error: LaunchError::IdentityUnverified,
                ..
            }
        ));
        let reads = harness.transport.requests_for("pane.process_info").len();
        assert!((2..=122).contains(&reads), "無界輪詢：{reads}");
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 1);
    }

    #[test]
    fn launch_probe_and_mutation_share_deadlines_without_retry() {
        let harness = make_harness(Scene {
            delays: vec![("ping", 500)],
            ..Default::default()
        });
        assert_eq!(
            harness.probe.launch(input(true)),
            LaunchOutcome::SafeFallback(LaunchError::Probe(ProbeError::Timeout))
        );
        assert!(
            harness
                .transport
                .requests_for("workspace.create")
                .is_empty()
        );
        let harness = make_harness(Scene {
            delays: vec![("pane.send_input", 3001)],
            ..Default::default()
        });
        assert!(matches!(
            harness.probe.launch(input(true)),
            LaunchOutcome::SubmittedUnconfirmed {
                error: LaunchError::Probe(ProbeError::Timeout),
                ..
            }
        ));
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 1);
        assert_eq!(harness.transport.requests_for("pane.process_info").len(), 1);
        let harness = make_harness(Scene {
            delays: vec![
                ("workspace.list", 900),
                ("pane.list", 900),
                ("workspace.create", 900),
                ("pane.process_info", 500),
            ],
            ..Default::default()
        });
        assert!(matches!(
            harness.probe.launch(input(true)),
            LaunchOutcome::CreatedUnsubmitted {
                error: LaunchError::Probe(ProbeError::Timeout),
                resource: PendingResource {
                    pane_id: Some(_),
                    ..
                }
            }
        ));
        assert_eq!(harness.transport.requests_for("workspace.create").len(), 1);
        assert!(harness.transport.requests_for("pane.send_input").is_empty());
    }

    #[test]
    fn launch_incompatible_envelopes_before_and_after_create_are_distinct() {
        let harness = make_harness(Scene {
            fail: Some(("workspace.list", Failure::WrongType)),
            ..Default::default()
        });
        assert_eq!(
            harness.probe.launch(input(true)),
            LaunchOutcome::SafeFallback(LaunchError::Probe(ProbeError::Incompatible))
        );
        let harness = make_harness(Scene {
            fail: Some(("workspace.create", Failure::WrongId)),
            ..Default::default()
        });
        assert!(matches!(
            harness.probe.launch(input(true)),
            LaunchOutcome::CreatedUnsubmitted {
                error: LaunchError::Probe(ProbeError::Incompatible),
                ..
            }
        ));
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 0);
        let harness = make_harness(Scene {
            fail: Some(("workspace.create", Failure::WrongOwnership)),
            ..Default::default()
        });
        assert!(
            matches!(harness.probe.launch(input(true)), LaunchOutcome::CreatedUnsubmitted {resource:PendingResource {workspace_id:Some(ref id), ..}, error:LaunchError::Probe(ProbeError::Incompatible)} if id == "new")
        );
        assert!(harness.transport.requests_for("pane.send_input").is_empty());
        let label = workspace_label("c:/work/app");
        let harness = make_harness(Scene {
            workspaces: vec![json!({"workspace_id":"y","label":label})],
            panes: vec![pane("y:p1", "y", "c:/work/app", true)],
            fail: Some(("pane.split", Failure::WrongOwnership)),
            ..Default::default()
        });
        assert!(
            matches!(harness.probe.launch(input(false)), LaunchOutcome::CreatedUnsubmitted {resource:PendingResource {workspace_id:Some(ref id), pane_id:Some(_), ..}, error:LaunchError::Probe(ProbeError::Incompatible)} if id == "y")
        );
        assert!(harness.transport.requests_for("pane.send_input").is_empty());
    }

    #[test]
    fn launch_timeout_owns_one_pending_operation_until_cleanup_finishes() {
        let gate = Arc::new(AtomicBool::new(false));
        let harness = make_harness(Scene {
            delays: vec![("pane.send_input", 3_100)],
            stall: Some(("pane.send_input", gate.clone())),
            ..Default::default()
        });
        assert!(matches!(
            harness.probe.launch(input(true)),
            LaunchOutcome::SubmittedUnconfirmed {
                error: LaunchError::Probe(ProbeError::Timeout),
                ..
            }
        ));
        assert_eq!(
            harness.probe.launch(input(true)),
            LaunchOutcome::SafeFallback(LaunchError::Probe(ProbeError::Busy))
        );
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 1);
        gate.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(1);
        while !harness
            .probe
            .pending
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .load(Ordering::Acquire)
        {
            assert!(Instant::now() < deadline, "探測資源未完成回收");
            std::thread::sleep(Duration::from_millis(1));
        }
        {
            let mut scene = harness.transport.scene.lock().unwrap();
            scene.delays.clear();
            scene.stall = None;
        }
        let mut other = input(true);
        other.project_id = "c:/work/other".into();
        other.cwd = "c:/work/other".into();
        assert!(matches!(
            harness.probe.launch(other),
            LaunchOutcome::Candidate { .. }
        ));
        assert_eq!(harness.transport.requests_for("pane.send_input").len(), 2);
    }
}
