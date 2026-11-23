//! HerdrPane 的唯讀 OS 程序樹盤點；不授予 Job 停止權。

use std::collections::{HashSet, VecDeque};

use agent_proc_core::CoreError;
use agent_proc_core::error::ErrorCode;
use agent_proc_core::types::ProcessIdentity;

const MAX_TREE_MEMBERS: usize = 1024;

fn unverified(message: &str) -> CoreError {
    CoreError {
        code: ErrorCode::IdentityUnverified,
        message: message.into(),
    }
}

/// Toolhelp parent PID 只提供快照線索；每層需以 OS 重新核對 PID＋start_time 與當下 parent。
/// root 為保存的服務身分而非 pane shell；root 已退出仍以保存的建立時間查其存活後代。
pub(crate) fn members(
    root: &ProcessIdentity,
    relationships: &[(u32, u32)],
    observe: impl Fn(u32) -> Result<Option<ProcessIdentity>, CoreError>,
    current_parent: impl Fn(u32) -> Result<Option<u32>, CoreError>,
) -> Result<Vec<ProcessIdentity>, CoreError> {
    let root_now = observe(root.pid)?;
    if root_now.as_ref().is_some_and(|identity| identity != root) {
        return Err(unverified("Herdr 原服務 PID 已重用"));
    }
    let mut result = root_now.into_iter().collect::<Vec<_>>();
    let mut queue = VecDeque::from([root.clone()]);
    let mut seen = HashSet::from([root.pid]);
    while let Some(parent) = queue.pop_front() {
        if observe(parent.pid)?
            .as_ref()
            .is_some_and(|current| current != &parent)
        {
            return Err(unverified("Herdr 程序樹 parent PID 已重用"));
        }
        for &(pid, parent_pid) in relationships.iter().filter(|(_, id)| *id == parent.pid) {
            if pid == parent_pid || !seen.insert(pid) {
                continue;
            }
            if seen.len() > MAX_TREE_MEMBERS {
                return Err(unverified("Herdr 程序樹超過盤點上限"));
            }
            if current_parent(pid)? != Some(parent.pid) {
                continue;
            }
            let Some(child) = observe(pid)? else {
                continue;
            };
            if child.domain != parent.domain || child.start_time < parent.start_time {
                continue;
            }
            queue.push_back(child.clone());
            result.push(child);
        }
    }
    let mut verified = Vec::new();
    for member in result {
        match observe(member.pid)? {
            Some(current) if current == member => verified.push(member),
            None => {}
            Some(_) => return Err(unverified("Herdr 程序樹成員 PID 已重用")),
        }
    }
    if observe(root.pid)?
        .as_ref()
        .is_some_and(|current| current != root)
    {
        return Err(unverified("Herdr 原服務 PID 在盤點後已重用"));
    }
    Ok(verified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_proc_core::types::ExecutionDomain;
    use std::cell::Cell;

    fn identity(pid: u32, start_time: u64) -> ProcessIdentity {
        ProcessIdentity {
            domain: ExecutionDomain("local".into()),
            pid,
            start_time,
        }
    }

    #[test]
    fn follows_multiple_generations_without_claiming_the_shell_or_foreign_process() {
        let entries = [
            identity(9, 90),
            identity(10, 100),
            identity(20, 120),
            identity(30, 130),
            identity(40, 140),
            identity(50, 150),
        ];
        let links = [(10, 9), (20, 10), (30, 20), (40, 30), (50, 99)];
        let observed = members(
            &entries[1],
            &links,
            |pid| Ok(entries.iter().find(|entry| entry.pid == pid).cloned()),
            |pid| {
                Ok(links
                    .iter()
                    .find(|(child, _)| *child == pid)
                    .map(|(_, parent)| *parent))
            },
        )
        .unwrap();
        assert_eq!(
            observed.iter().map(|member| member.pid).collect::<Vec<_>>(),
            [10, 20, 30, 40]
        );
    }

    #[test]
    fn rejects_reused_parent_and_ignores_older_child() {
        let root = identity(10, 100);
        let old = identity(20, 90);
        assert_eq!(
            members(
                &root,
                &[(20, 10)],
                |pid| Ok(Some(if pid == 10 { root.clone() } else { old.clone() })),
                |_| Ok(Some(10))
            )
            .unwrap(),
            vec![root.clone()]
        );
        assert!(
            members(
                &root,
                &[(20, 10)],
                |pid| Ok(Some(if pid == 10 {
                    identity(10, 200)
                } else {
                    old.clone()
                })),
                |_| Ok(Some(10))
            )
            .is_err()
        );
        assert_eq!(
            members(
                &root,
                &[(20, 10)],
                |pid| Ok(Some(if pid == 10 {
                    root.clone()
                } else {
                    identity(20, 120)
                })),
                |_| Ok(Some(99))
            )
            .unwrap(),
            vec![root]
        );
    }

    #[test]
    fn exited_root_retains_only_verified_descendants_or_returns_empty() {
        let root = identity(10, 100);
        let child = identity(20, 120);
        let observe = |pid| Ok((pid == 20).then(|| child.clone()));
        assert_eq!(
            members(&root, &[(20, 10)], observe, |_| Ok(Some(10))).unwrap(),
            vec![child]
        );
        assert!(
            members(&root, &[], |_| Ok(None), |_| Ok(None))
                .unwrap()
                .is_empty()
        );
        let reads = Cell::new(0);
        assert!(
            members(
                &root,
                &[],
                |pid| {
                    reads.set(reads.get() + 1);
                    Ok((pid == 10 && reads.get() > 2).then(|| identity(10, 999)))
                },
                |_| Ok(None)
            )
            .is_err()
        );
    }
}
