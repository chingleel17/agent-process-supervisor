//! 工作區選擇只依注入的 canonical 路徑與固定標籤，不使用目前焦點。

use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub workspace_id: String,
    pub label: String,
    pub active_tab_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneInfo {
    pub pane_id: String,
    pub workspace_id: String,
    pub tab_id: String,
    pub terminal_id: String,
    pub cwd: Option<String>,
    pub focused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub workspaces: Vec<WorkspaceInfo>,
    pub panes: Vec<PaneInfo>,
}

pub trait CwdResolver: Send + Sync {
    fn canonicalize(&self, cwd: &str) -> Option<String>;
}

pub struct OsCwdResolver;
impl CwdResolver for OsCwdResolver {
    fn canonicalize(&self, cwd: &str) -> Option<String> {
        std::fs::canonicalize(Path::new(cwd))
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIssue {
    NoMatch,
    Ambiguous,
    MissingPane,
    UnreadableCwd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceDecision {
    Existing {
        workspace_id: String,
        target_pane_id: String,
    },
    Create,
    Unavailable(WorkspaceIssue),
}

/// `windows` 由執行域注入，讓非 Windows 的 fixture 也能驗證大小寫與分隔符。
pub fn select_workspace(
    snapshot: &WorkspaceSnapshot,
    label: &str,
    service_cwd: &str,
    create_workspace: bool,
    resolver: &dyn CwdResolver,
    windows: bool,
) -> WorkspaceDecision {
    let labeled: Vec<_> = snapshot
        .workspaces
        .iter()
        .filter(|workspace| workspace.label == label)
        .collect();
    let selected = match labeled.as_slice() {
        [only] => Some(*only),
        [] => {
            let Some(service) = resolver.canonicalize(service_cwd) else {
                return WorkspaceDecision::Unavailable(WorkspaceIssue::UnreadableCwd);
            };
            let service = normalize(&service, windows);
            let matches: Vec<_> = snapshot
                .workspaces
                .iter()
                .filter(|workspace| {
                    snapshot.panes.iter().any(|pane| {
                        pane.workspace_id == workspace.workspace_id
                            && pane
                                .cwd
                                .as_deref()
                                .and_then(|cwd| resolver.canonicalize(cwd))
                                .is_some_and(|cwd| normalize(&cwd, windows) == service)
                    })
                })
                .collect();
            match matches.as_slice() {
                [only] => Some(*only),
                [] => return absent(create_workspace, WorkspaceIssue::NoMatch),
                _ => return absent(create_workspace, WorkspaceIssue::Ambiguous),
            }
        }
        _ => return absent(create_workspace, WorkspaceIssue::Ambiguous),
    };
    let selected = selected.expect("唯一工作區已解析");
    // 分割錨點只決定位置，不以目前焦點推論工作區或程序身分。
    let target = snapshot
        .panes
        .iter()
        .filter(|pane| pane.workspace_id == selected.workspace_id)
        .filter(|pane| {
            selected
                .active_tab_id
                .as_ref()
                .is_none_or(|tab| *tab == pane.tab_id)
        })
        .min_by(|left, right| left.pane_id.cmp(&right.pane_id));
    match target {
        Some(pane) => WorkspaceDecision::Existing {
            workspace_id: selected.workspace_id.clone(),
            target_pane_id: pane.pane_id.clone(),
        },
        None => WorkspaceDecision::Unavailable(WorkspaceIssue::MissingPane),
    }
}

fn absent(create_workspace: bool, reason: WorkspaceIssue) -> WorkspaceDecision {
    if create_workspace {
        WorkspaceDecision::Create
    } else {
        WorkspaceDecision::Unavailable(reason)
    }
}

fn normalize(path: &str, windows: bool) -> String {
    if windows {
        path.replace('\\', "/").to_lowercase()
    } else {
        path.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakePaths;
    impl CwdResolver for FakePaths {
        fn canonicalize(&self, cwd: &str) -> Option<String> {
            (!cwd.contains("missing")).then(|| cwd.to_owned())
        }
    }

    fn snapshot(labels: &[(&str, &str)], panes: &[(&str, &str, &str, bool)]) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            workspaces: labels
                .iter()
                .map(|(id, label)| WorkspaceInfo {
                    workspace_id: (*id).into(),
                    label: (*label).into(),
                    active_tab_id: None,
                })
                .collect(),
            panes: panes
                .iter()
                .map(|(id, workspace, cwd, focused)| PaneInfo {
                    pane_id: (*id).into(),
                    workspace_id: (*workspace).into(),
                    tab_id: format!("{workspace}:t1"),
                    terminal_id: format!("term-{id}"),
                    cwd: Some((*cwd).into()),
                    focused: *focused,
                })
                .collect(),
        }
    }

    #[test]
    fn unique_label_wins_over_other_workspace_cwd_and_current_focus() {
        let data = snapshot(
            &[("x", "other"), ("y", "agent-proc:app:123")],
            &[
                ("x:p1", "x", "/project", true),
                ("y:p1", "y", "/different", false),
            ],
        );
        assert_eq!(
            select_workspace(
                &data,
                "agent-proc:app:123",
                "/project",
                true,
                &FakePaths,
                false
            ),
            WorkspaceDecision::Existing {
                workspace_id: "y".into(),
                target_pane_id: "y:p1".into()
            }
        );
    }

    #[test]
    fn duplicate_labels_never_fall_through_to_pane_cwd() {
        let data = snapshot(
            &[("x", "label"), ("y", "label")],
            &[("x:p1", "x", "/project", true)],
        );
        assert_eq!(
            select_workspace(&data, "label", "/project", true, &FakePaths, false),
            WorkspaceDecision::Create
        );
        assert_eq!(
            select_workspace(&data, "label", "/project", false, &FakePaths, false),
            WorkspaceDecision::Unavailable(WorkspaceIssue::Ambiguous)
        );
    }

    #[test]
    fn unique_workspace_by_canonical_pane_cwd_counts_panes_not_workspaces() {
        let data = snapshot(
            &[("x", "other"), ("y", "other")],
            &[
                ("x:p2", "x", r"C:\專案 A\web", true),
                ("x:p1", "x", "c:/專案 a/web", false),
                ("y:p1", "y", "C:/other", false),
            ],
        );
        assert_eq!(
            select_workspace(&data, "label", "c:/專案 a/WEB", true, &FakePaths, true),
            WorkspaceDecision::Existing {
                workspace_id: "x".into(),
                target_pane_id: "x:p1".into()
            }
        );
        let mut conflicting = data;
        conflicting.panes[2].cwd = Some("c:/專案 a/web".into());
        assert_eq!(
            select_workspace(
                &conflicting,
                "label",
                "C:/專案 A/web",
                false,
                &FakePaths,
                true
            ),
            WorkspaceDecision::Unavailable(WorkspaceIssue::Ambiguous)
        );
    }

    #[test]
    fn no_match_no_create_and_missing_pane_never_use_current() {
        let data = snapshot(&[("x", "other")], &[("x:p1", "x", "/other", true)]);
        assert_eq!(
            select_workspace(&data, "label", "/project", true, &FakePaths, false),
            WorkspaceDecision::Create
        );
        assert_eq!(
            select_workspace(&data, "label", "/project", false, &FakePaths, false),
            WorkspaceDecision::Unavailable(WorkspaceIssue::NoMatch)
        );
        let no_pane = snapshot(&[("x", "label")], &[]);
        assert_eq!(
            select_workspace(&no_pane, "label", "/project", true, &FakePaths, false),
            WorkspaceDecision::Unavailable(WorkspaceIssue::MissingPane)
        );
        assert_eq!(
            select_workspace(&data, "label", "/missing", true, &FakePaths, false),
            WorkspaceDecision::Unavailable(WorkspaceIssue::UnreadableCwd)
        );
    }
}
