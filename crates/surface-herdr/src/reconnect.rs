//! 保存的 target 下以完整快照與明確 pane 進行唯讀重新對應。

use std::collections::HashSet;
use std::time::Duration;

use agent_proc_core::protocol::HerdrTarget;
use agent_proc_core::surface::SurfaceReference;
use serde_json::{Value, json};

use crate::launch::{ForegroundProcess, LaunchLocation};
use crate::readonly::{ReadonlyError, exchange, field, map_probe_error};
use crate::{HerdrProbe, workspace_label};

pub const HERDR_RECONCILE_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
pub struct ReconcileRequest {
    pub target: HerdrTarget,
    pub project_id: String,
    pub cwd: String,
    pub windows: bool,
    pub surface: SurfaceReference,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    Unreachable(ReadonlyError),
    Gone,
    Ambiguous,
    TerminalChanged,
    Matched {
        location: LaunchLocation,
        foreground: Vec<ForegroundProcess>,
    },
}

impl HerdrProbe {
    /// 單一 1.5 秒期限涵蓋 endpoint、snapshot、pane.get 與 process_info。
    pub fn reconcile(&self, input: ReconcileRequest) -> ReconcileOutcome {
        let children = std::sync::Arc::clone(&self.children);
        self.run_readonly_with_timeout(
            HERDR_RECONCILE_TIMEOUT,
            move |resolver, transport, clock, cwd_resolver, deadline| {
                let endpoint =
                    resolver
                        .resolve(&input.target, deadline, clock)
                        .map_err(|error| {
                            invalid_at(
                                map_probe_error(error),
                                ReadonlyError::InvalidReconcileTarget,
                            )
                        })?;
                let result = exchange(
                    transport,
                    clock,
                    &endpoint,
                    "reconcile:snapshot",
                    "session.snapshot",
                    json!({}),
                    deadline,
                )?;
                if result["type"] != "session_snapshot" {
                    return Err(ReadonlyError::Incompatible);
                }
                let snapshot = &result["snapshot"];
                let (workspaces, panes) = parse_snapshot(snapshot)?;
                let saved = &input.surface;
                let original = saved
                    .pane_id
                    .as_deref()
                    .and_then(|id| panes.iter().find(|pane| pane.pane_id == id))
                    .filter(|pane| {
                        saved.workspace_id.as_deref() == Some(&pane.workspace_id)
                            && saved.tab_id.as_deref() == Some(&pane.tab_id)
                    });
                if let Some(pane) = original {
                    if saved.terminal_id.is_none() {
                        return Ok(ReconcileOutcome::Ambiguous);
                    }
                    if saved.terminal_id.as_deref() != Some(&pane.terminal_id) {
                        return Ok(ReconcileOutcome::TerminalChanged);
                    }
                }
                let candidate = if let Some(pane) = original {
                    Some(pane)
                } else {
                    let label = workspace_label(&input.project_id);
                    let labeled: Vec<_> = workspaces
                        .iter()
                        .filter(|(id, name)| {
                            let _ = id;
                            name == &label
                        })
                        .collect();
                    let workspace = if labeled.len() > 1 {
                        return Ok(ReconcileOutcome::Ambiguous);
                    } else if let Some((id, _)) = labeled.first() {
                        Some(id.as_str())
                    } else {
                        let cwd = cwd_resolver.canonicalize(&input.cwd).ok_or(
                            ReadonlyError::Workspace(crate::WorkspaceIssue::UnreadableCwd),
                        )?;
                        let matched: Vec<_> = workspaces
                            .iter()
                            .filter(|(id, _)| {
                                panes.iter().any(|pane| {
                                    pane.workspace_id == *id
                                        && pane
                                            .cwd
                                            .as_deref()
                                            .and_then(|path| cwd_resolver.canonicalize(path))
                                            .is_some_and(|path| {
                                                equal_cwd(&path, &cwd, input.windows)
                                            })
                                })
                            })
                            .collect();
                        if matched.len() > 1 {
                            return Ok(ReconcileOutcome::Ambiguous);
                        }
                        matched.first().map(|(id, _)| id.as_str())
                    };
                    let candidates: Vec<_> = panes
                        .iter()
                        .filter(|pane| {
                            Some(pane.workspace_id.as_str()) == workspace
                                && saved.terminal_id.as_deref() == Some(&pane.terminal_id)
                        })
                        .collect();
                    if candidates.len() > 1 {
                        return Ok(ReconcileOutcome::Ambiguous);
                    }
                    candidates.first().copied()
                };
                let Some(pane) = candidate else {
                    return Ok(ReconcileOutcome::Gone);
                };
                let get = match exchange(
                    transport,
                    clock,
                    &endpoint,
                    "reconcile:get",
                    "pane.get",
                    json!({"pane_id": pane.pane_id}),
                    deadline,
                ) {
                    Err(ReadonlyError::PaneNotFound) => return Ok(ReconcileOutcome::Gone),
                    result => result
                        .map_err(|error| invalid_at(error, ReadonlyError::InvalidReconcilePane))?,
                };
                if get["type"] != "pane_info" {
                    return Err(ReadonlyError::InvalidReconcilePane);
                }
                let actual = &get["pane"];
                let pane_field =
                    |name| field(actual, name).map_err(|_| ReadonlyError::InvalidReconcilePane);
                if pane_field("pane_id")? != pane.pane_id
                    || pane_field("workspace_id")? != pane.workspace_id
                    || pane_field("tab_id")? != pane.tab_id
                    || actual["focused"].as_bool().is_none()
                    || actual["revision"].as_u64().is_none()
                    || actual["agent_status"].as_str().is_none()
                {
                    return Err(ReadonlyError::InvalidReconcilePane);
                }
                if pane_field("terminal_id")? != pane.terminal_id {
                    return if original.is_some() {
                        Ok(ReconcileOutcome::TerminalChanged)
                    } else {
                        Err(ReadonlyError::InvalidReconcilePane)
                    };
                }
                let process = exchange(
                    transport,
                    clock,
                    &endpoint,
                    "reconcile:process",
                    "pane.process_info",
                    json!({"pane_id": pane.pane_id}),
                    deadline,
                )
                .map_err(|error| invalid_at(error, ReadonlyError::InvalidReconcileProcessInfo))?;
                if process["type"] != "pane_process_info"
                    || process["process_info"]["pane_id"].as_str() != Some(&pane.pane_id)
                {
                    return Err(ReadonlyError::InvalidReconcileProcessInfo);
                }
                let mut foreground = read_processes(&process["process_info"])
                    .map_err(|_| ReadonlyError::InvalidReconcileProcessInfo)?;
                if foreground.is_empty()
                    && let Some(shell) = process["process_info"]["shell_pid"]
                        .as_u64()
                        .and_then(|pid| u32::try_from(pid).ok())
                {
                    foreground = children
                        .direct_children(shell)
                        .map_err(ReadonlyError::Transport)?;
                }
                Ok(ReconcileOutcome::Matched {
                    location: LaunchLocation {
                        workspace_id: pane.workspace_id.clone(),
                        tab_id: pane.tab_id.clone(),
                        pane_id: pane.pane_id.clone(),
                        terminal_id: pane.terminal_id.clone(),
                        created_workspace: saved.created_workspace,
                        created_pane: saved.created_pane,
                    },
                    foreground,
                })
            },
        )
        .unwrap_or_else(ReconcileOutcome::Unreachable)
    }
}

fn invalid_at(error: ReadonlyError, stage: ReadonlyError) -> ReadonlyError {
    if error == ReadonlyError::Incompatible {
        stage
    } else {
        error
    }
}

#[derive(Debug)]
pub(super) struct SnapshotPane {
    pub(super) pane_id: String,
    pub(super) workspace_id: String,
    pub(super) tab_id: String,
    pub(super) terminal_id: String,
    cwd: Option<String>,
}

pub(super) type Snapshot = (Vec<(String, String)>, Vec<SnapshotPane>);

pub(super) fn parse_snapshot(body: &Value) -> Result<Snapshot, ReadonlyError> {
    if field(body, "version").is_err()
        || body["protocol"].as_u64().is_none()
        || !body["layouts"].is_array()
        || !body["agents"].is_array()
    {
        return Err(ReadonlyError::Incompatible);
    }
    let mut workspaces_seen = HashSet::new();
    let workspaces = body["workspaces"]
        .as_array()
        .ok_or(ReadonlyError::Incompatible)?
        .iter()
        .map(|row| {
            let id = field(row, "workspace_id")?.to_owned();
            if !workspaces_seen.insert(id.clone()) {
                return Err(ReadonlyError::Incompatible);
            }
            Ok((
                id,
                row["label"]
                    .as_str()
                    .ok_or(ReadonlyError::Incompatible)?
                    .to_owned(),
            ))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut tabs = std::collections::HashMap::new();
    for row in body["tabs"].as_array().ok_or(ReadonlyError::Incompatible)? {
        let id = field(row, "tab_id")?.to_owned();
        let workspace = field(row, "workspace_id")?.to_owned();
        if !workspaces_seen.contains(&workspace) || tabs.insert(id, workspace).is_some() {
            return Err(ReadonlyError::Incompatible);
        }
    }
    let mut panes_seen = HashSet::new();
    let panes = body["panes"]
        .as_array()
        .ok_or(ReadonlyError::Incompatible)?
        .iter()
        .map(|row| {
            let pane_id = field(row, "pane_id")?.to_owned();
            let workspace_id = field(row, "workspace_id")?.to_owned();
            let tab_id = field(row, "tab_id")?.to_owned();
            if !panes_seen.insert(pane_id.clone()) || tabs.get(&tab_id) != Some(&workspace_id) {
                return Err(ReadonlyError::Incompatible);
            }
            let cwd = match row.get("cwd") {
                Some(Value::String(path)) => Some(path.clone()),
                None | Some(Value::Null) => None,
                _ => return Err(ReadonlyError::Incompatible),
            };
            if row["focused"].as_bool().is_none() {
                return Err(ReadonlyError::Incompatible);
            }
            Ok(SnapshotPane {
                pane_id,
                workspace_id,
                tab_id,
                terminal_id: field(row, "terminal_id")?.to_owned(),
                cwd,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((workspaces, panes))
}

fn equal_cwd(left: &str, right: &str, windows: bool) -> bool {
    if windows {
        left.replace('\\', "/")
            .eq_ignore_ascii_case(&right.replace('\\', "/"))
    } else {
        left == right
    }
}

pub(super) fn read_processes(info: &Value) -> Result<Vec<ForegroundProcess>, ReadonlyError> {
    let shell = match info.get("shell_pid") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 0)
                .ok_or(ReadonlyError::Incompatible)?,
        ),
    };
    let Some(shell) = shell else {
        return Ok(Vec::new());
    };
    info["foreground_processes"]
        .as_array()
        .ok_or(ReadonlyError::Incompatible)?
        .iter()
        .filter_map(|row| {
            let pid = row["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok());
            if pid == Some(shell) {
                None
            } else {
                Some((row, pid))
            }
        })
        .map(|(row, pid)| {
            let pid = pid
                .filter(|pid| *pid > 0)
                .ok_or(ReadonlyError::Incompatible)?;
            let argv = match row.get("argv") {
                None | Some(Value::Null) => None,
                Some(Value::Array(items)) => Some(
                    items
                        .iter()
                        .map(|item| {
                            item.as_str()
                                .map(str::to_owned)
                                .ok_or(ReadonlyError::Incompatible)
                        })
                        .collect::<Result<_, _>>()?,
                ),
                _ => return Err(ReadonlyError::Incompatible),
            };
            Ok(ForegroundProcess {
                pid,
                name: field(row, "name")?.to_owned(),
                argv,
                argv0: optional_field(row, "argv0")?,
                cmdline: optional_field(row, "cmdline")?,
                cwd: optional_field(row, "cwd")?,
            })
        })
        .collect()
}

fn optional_field(row: &Value, name: &str) -> Result<Option<String>, ReadonlyError> {
    match row.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        _ => Err(ReadonlyError::Incompatible),
    }
}
