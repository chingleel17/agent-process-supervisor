//! 同專案服務探索與外部候選的保守分類。

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, ErrorCode};
use crate::evidence::{Evidence, MissingReason, ProcessEvidence};
use crate::fingerprint::fingerprint_argv;
use crate::traits::{ProcessObserver, Registry};
use crate::types::{ExecutionDomain, Ownership, ProcessIdentity, ScopeSummary, ServiceKey};

/// 候選來源僅供診斷，不作為身分或命令相符的依據。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateSource {
    Herdr,
    Process,
    Listener,
}

/// 列舉器可由平台或 surface 實作；PID 必須由觀測器重新核對。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessCandidate {
    pub domain: ExecutionDomain,
    pub pid: u32,
    pub source: CandidateSource,
    pub name: Option<String>,
    pub port: Option<u16>,
}

pub trait CandidateEnumerator {
    fn enumerate(&self, key: &ServiceKey) -> Result<Vec<ProcessCandidate>, CoreError>;
    /// 依已驗證的 shell 身分列舉直接子程序；不支援時不能將空清單當成權威證據。
    fn direct_children(&self, _: &ProcessIdentity) -> Result<Vec<ProcessIdentity>, CoreError> {
        Err(CoreError {
            code: ErrorCode::IdentityUnverified,
            message: "此列舉器尚未支援直接子程序查詢".into(),
        })
    }
}

/// 由外部注入 canonical 路徑與巢狀專案標記，discovery 不直接存取檔案系統。
pub trait ProjectPaths {
    fn canonicalize(&self, path: &Path) -> Result<PathBuf, MissingReason>;
    /// 回傳該目錄是否為其他專案／worktree 的根；不可讀時保守降級。
    fn project_marker(&self, directory: &Path) -> Evidence<bool>;
    /// 只供 Windows 比對已解析的可執行檔；不能以相同 basename 冒充相同檔案。
    fn resolve_executable(&self, _: &str) -> Option<PathBuf> {
        None
    }
}

/// fingerprint 仍使用原始命令；僅當兩個 `argv[0]` 經檔案系統證實是同一映像，
/// 才以原 token 計算 OS 觀測 fingerprint，其他 token 與 port 規則保持原狀。
pub fn observed_argv_fingerprint<P: ProjectPaths + ?Sized>(
    paths: &P,
    original_program: &str,
    observed: &[String],
    windows: bool,
) -> String {
    let same_executable = windows
        && observed.first().is_some_and(|actual| {
            let Some(expected) = paths.resolve_executable(original_program) else {
                return false;
            };
            matches!((paths.canonicalize(&expected), paths.canonicalize(Path::new(actual))),
            (Ok(expected), Ok(actual)) if expected == actual)
        });
    if same_executable {
        let mut normalized = observed.to_vec();
        normalized[0] = original_program.into();
        fingerprint_argv(&normalized, windows)
    } else {
        fingerprint_argv(observed, windows)
    }
}

/// Herdr 啟動候選的其他 token 必須逐項相等；只有 `argv[0]` 可由 canonical
/// 映像身分證明等價，不套用 fingerprint 的 port 正規化放寬啟動驗證。
pub fn exact_argv_with_resolved_executable<P: ProjectPaths + ?Sized>(
    paths: &P,
    expected: &[String],
    observed: &[String],
    windows: bool,
) -> bool {
    if expected.len() != observed.len() || expected.is_empty() || expected[1..] != observed[1..] {
        return false;
    }
    if expected[0] == observed[0] {
        return true;
    }
    windows && paths.resolve_executable(&expected[0]).is_some_and(|resolved| {
        matches!((paths.canonicalize(&resolved), paths.canonicalize(Path::new(&observed[0]))),
            (Ok(resolved), Ok(actual)) if resolved == actual)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchCriterion {
    RegistryServiceKey,
    ProjectCwd,
    ArgvFingerprint,
    ProcessIdentity,
    CommandArgv,
}

/// 保留原始缺失原因與 canonical 路徑，供 inspect 呈現比對依據。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateEvidence {
    pub process: ProcessEvidence,
    pub canonical_cwd: Evidence<String>,
    pub argv_fingerprint: Evidence<String>,
    pub identity: Evidence<ProcessIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifiedCandidate {
    pub candidate: ProcessCandidate,
    pub ownership: Ownership,
    pub matched_by: Vec<MatchCriterion>,
    pub evidence: CandidateEvidence,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<CandidateSourceDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSourceDetail {
    pub source: CandidateSource,
    #[serde(default)]
    pub listener_ports: Vec<u16>,
}

impl ClassifiedCandidate {
    /// 只有完整交叉驗證的外部程序可供唯讀重用；停止權一律不授予。
    pub fn reusable(&self) -> bool {
        self.ownership == Ownership::Observed
    }

    pub fn stoppable(&self) -> bool {
        false
    }
}

/// Registry 命中僅表示有同鍵記錄；存活與重用須由後續協調器重新驗證。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiscoveryResult {
    Registry {
        scope: Box<ScopeSummary>,
        matched_by: Vec<MatchCriterion>,
    },
    Candidates {
        candidates: Vec<ClassifiedCandidate>,
    },
}

pub struct Discovery<'a, R: ?Sized, O: ?Sized, C: ?Sized, P: ?Sized> {
    registry: &'a R,
    observer: &'a O,
    enumerator: &'a C,
    paths: &'a P,
}

impl<
    'a,
    R: Registry + ?Sized,
    O: ProcessObserver + ?Sized,
    C: CandidateEnumerator + ?Sized,
    P: ProjectPaths + ?Sized,
> Discovery<'a, R, O, C, P>
{
    pub fn new(registry: &'a R, observer: &'a O, enumerator: &'a C, paths: &'a P) -> Self {
        Self {
            registry,
            observer,
            enumerator,
            paths,
        }
    }

    /// 先查同鍵 registry，再以專案、命令與程序身分交叉核對外部候選。
    /// `windows` 由執行域的呼叫端指定，不能由目前主機平台推定。
    pub fn discover(
        &self,
        key: &ServiceKey,
        argv: &[String],
        windows: bool,
    ) -> Result<DiscoveryResult, CoreError> {
        self.discover_with_candidates(key, argv, windows, Vec::new())
    }

    /// Herdr 候選只由呼叫端本次 target 提供；仍須通過與 OS 候選相同的核對。
    pub fn discover_with_candidates(
        &self,
        key: &ServiceKey,
        argv: &[String],
        windows: bool,
        extra: Vec<ProcessCandidate>,
    ) -> Result<DiscoveryResult, CoreError> {
        if let Some(scope) = self.registry.get(key)? {
            return Ok(DiscoveryResult::Registry {
                scope: Box::new(scope),
                matched_by: vec![MatchCriterion::RegistryServiceKey],
            });
        }

        let candidates =
            self.classify(key, Path::new(&key.project.0), Some(argv), windows, extra)?;
        Ok(DiscoveryResult::Candidates { candidates })
    }

    /// 專案盤點不比對服務鍵或命令 fingerprint，也不登記候選。
    pub fn project_candidates(
        &self,
        key: &ServiceKey,
        project_root: &Path,
        extra: Vec<ProcessCandidate>,
    ) -> Result<Vec<ClassifiedCandidate>, CoreError> {
        self.classify(key, project_root, None, cfg!(windows), extra)
    }

    fn classify(
        &self,
        key: &ServiceKey,
        project_root: &Path,
        requested_argv: Option<&[String]>,
        windows: bool,
        extra: Vec<ProcessCandidate>,
    ) -> Result<Vec<ClassifiedCandidate>, CoreError> {
        let project = self
            .paths
            .canonicalize(project_root)
            .map_err(|error| CoreError {
                code: ErrorCode::InvalidRequest,
                message: format!("無法解析專案路徑：{error:?}"),
            })?;
        let argv = requested_argv.unwrap_or_default();
        let expected = (!argv.is_empty()).then(|| fingerprint_argv(argv, windows));
        let mut candidates = Vec::new();
        for candidate in self.enumerator.enumerate(key)?.into_iter().chain(extra) {
            // 執行域不同的 PID 完全不參與這次探索。
            if candidate.domain != key.domain {
                continue;
            }
            let process = if requested_argv.is_none() {
                self.observer
                    .observe_process(&candidate.domain, candidate.pid)
            } else {
                self.observer.observe(&candidate.domain, candidate.pid)
            };
            let canonical_cwd = match &process.cwd {
                Evidence::Present(cwd) => match self.paths.canonicalize(Path::new(cwd)) {
                    Ok(path) => match path.into_os_string().into_string() {
                        Ok(path) => Evidence::Present(path),
                        Err(_) => Evidence::Missing(MissingReason::Unavailable(
                            "canonical cwd 無法表示為 UTF-8".into(),
                        )),
                    },
                    Err(reason) => Evidence::Missing(reason),
                },
                Evidence::Missing(reason) => Evidence::Missing(reason.clone()),
            };
            let within_project = matches!(&canonical_cwd, Evidence::Present(cwd) if belongs_to_project(self.paths, Path::new(cwd), &project));
            // 已明確屬於其他專案／worktree 的程序不歸入本專案結果。
            if matches!(&canonical_cwd, Evidence::Present(_)) && !within_project {
                continue;
            }
            // 無關聯證據的全機程序不出現在專案查詢；Herdr 候選已依 workspace 篩選。
            if requested_argv.is_none()
                && !within_project
                && candidate.source != CandidateSource::Herdr
            {
                continue;
            }
            let argv_fingerprint = match &process.argv {
                Evidence::Present(args) if !args.is_empty() => {
                    Evidence::Present(argv.first().map_or_else(
                        || fingerprint_argv(args, windows),
                        |program| observed_argv_fingerprint(self.paths, program, args, windows),
                    ))
                }
                Evidence::Present(_) => {
                    Evidence::Missing(MissingReason::Unavailable("argv 為空".into()))
                }
                Evidence::Missing(reason) => Evidence::Missing(reason.clone()),
            };
            let command_matches = matches!((&expected, &argv_fingerprint), (Some(expected), Evidence::Present(actual)) if expected == actual);
            let identity = match self.observer.inspect(&candidate.domain, candidate.pid) {
                Ok(Some(identity)) => Evidence::Present(identity),
                Ok(None) => {
                    Evidence::Missing(MissingReason::Unavailable("無法核對程序身分".into()))
                }
                Err(error) if requested_argv.is_none() => {
                    Evidence::Missing(MissingReason::Unavailable(error.message))
                }
                Err(error) => return Err(error),
            };
            let identity_matches = matches!(
                (&identity, &process.pid, &process.start_time),
                (Evidence::Present(identity), Evidence::Present(pid), Evidence::Present(start_time))
                    if identity.domain == key.domain && identity.pid == candidate.pid && *pid == candidate.pid && identity.start_time == *start_time
            );
            let observed_argv = requested_argv.is_none()
                && matches!(&process.argv, Evidence::Present(args) if args.first().is_some_and(|program| !program.is_empty()));
            let observed = within_project && (command_matches || observed_argv) && identity_matches;
            let mut matched_by = Vec::new();
            if within_project {
                matched_by.push(MatchCriterion::ProjectCwd);
            }
            if command_matches {
                matched_by.push(MatchCriterion::ArgvFingerprint);
            } else if observed_argv {
                matched_by.push(MatchCriterion::CommandArgv);
            }
            if identity_matches {
                matched_by.push(MatchCriterion::ProcessIdentity);
            }
            candidates.push(ClassifiedCandidate {
                sources: vec![CandidateSourceDetail {
                    source: candidate.source,
                    listener_ports: candidate
                        .port
                        .filter(|_| candidate.source == CandidateSource::Listener)
                        .into_iter()
                        .collect(),
                }],
                candidate,
                ownership: if observed {
                    Ownership::Observed
                } else {
                    Ownership::Suspected
                },
                matched_by,
                evidence: CandidateEvidence {
                    process,
                    canonical_cwd,
                    argv_fingerprint,
                    identity,
                },
            });
        }
        let mut unique: Vec<ClassifiedCandidate> = Vec::new();
        let mut by_identity = HashMap::new();
        for mut candidate in candidates {
            let key = match (
                &candidate.evidence.identity,
                &candidate.evidence.process.start_time,
            ) {
                (Evidence::Present(identity), Evidence::Present(start_time))
                    if identity.start_time == *start_time =>
                {
                    Some((identity.domain.clone(), identity.pid, identity.start_time))
                }
                _ => None,
            };
            if let Some(index) = key.as_ref().and_then(|key| by_identity.get(key).copied()) {
                let existing: &mut ClassifiedCandidate = &mut unique[index];
                if candidate.ownership != Ownership::Observed {
                    existing.ownership = Ownership::Suspected;
                }
                existing
                    .matched_by
                    .retain(|criterion| candidate.matched_by.contains(criterion));
                for source in candidate.sources.drain(..) {
                    if let Some(saved) = existing
                        .sources
                        .iter_mut()
                        .find(|saved| saved.source == source.source)
                    {
                        saved.listener_ports.extend(source.listener_ports);
                    } else {
                        existing.sources.push(source);
                    }
                }
                if source_rank(candidate.candidate.source) < source_rank(existing.candidate.source)
                {
                    existing.candidate = candidate.candidate;
                }
            } else {
                if let Some(key) = key {
                    by_identity.insert(key, unique.len());
                }
                unique.push(candidate);
            }
        }
        for candidate in &mut unique {
            candidate
                .sources
                .sort_by_key(|source| source_rank(source.source));
            for source in &mut candidate.sources {
                source.listener_ports.sort_unstable();
                source.listener_ports.dedup();
            }
        }
        // 同專案、同命令的完整匹配先於僅有線索的外部候選。
        unique.sort_by_key(|candidate| !candidate.reusable());
        Ok(unique)
    }
}

fn source_rank(source: CandidateSource) -> u8 {
    match source {
        CandidateSource::Process => 0,
        CandidateSource::Listener => 1,
        CandidateSource::Herdr => 2,
    }
}

/// 已落在其他 Git worktree／巢狀專案時，不以外層專案的 cwd 證據重用。
fn belongs_to_project(paths: &(impl ProjectPaths + ?Sized), cwd: &Path, project: &Path) -> bool {
    if !cwd.starts_with(project) {
        return false;
    }
    let mut directory = cwd;
    while directory != project {
        match paths.project_marker(directory) {
            Evidence::Present(false) => {}
            Evidence::Present(true) | Evidence::Missing(_) => return false,
        }
        let Some(parent) = directory.parent() else {
            return false;
        };
        directory = parent;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::Listener;
    use crate::types::{
        BoundaryQuality, OwnerStatus, ProcessStatus, ProjectId, Readiness, ScopeId, SurfaceStatus,
    };
    use std::cell::Cell;
    use std::collections::HashMap;

    #[test]
    fn observed_full_executable_matches_only_the_resolved_original_program() {
        struct ResolvedPaths;
        impl ProjectPaths for ResolvedPaths {
            fn canonicalize(&self, path: &Path) -> Result<PathBuf, MissingReason> {
                Ok(path.to_path_buf())
            }
            fn project_marker(&self, _: &Path) -> Evidence<bool> {
                Evidence::Present(false)
            }
            fn resolve_executable(&self, program: &str) -> Option<PathBuf> {
                (program == "node").then(|| PathBuf::from("C:/test-bin/node.exe"))
            }
        }
        let expected = ["node".into(), "server.js".into()];
        let original = fingerprint_argv(&expected, true);
        assert_eq!(
            observed_argv_fingerprint(
                &ResolvedPaths,
                "node",
                &["C:/test-bin/node.exe".into(), "server.js".into()],
                true
            ),
            original
        );
        assert_ne!(
            observed_argv_fingerprint(
                &ResolvedPaths,
                "node",
                &["C:/other/node.exe".into(), "server.js".into()],
                true
            ),
            original
        );
        assert_ne!(
            observed_argv_fingerprint(
                &ResolvedPaths,
                "node",
                &["C:/test-bin/node.exe".into(), "other.js".into()],
                true
            ),
            original
        );
        assert_ne!(
            observed_argv_fingerprint(
                &ResolvedPaths,
                "node",
                &["C:/test-bin/node.exe".into(), "server.js".into()],
                false
            ),
            original
        );
        let (observer, enumerator) = setup(vec![(
            candidate(10, "local", 5173),
            evidence(
                10,
                Evidence::Present("C:/work/service".into()),
                Evidence::Present(vec!["C:/test-bin/node.exe".into(), "server.js".into()]),
            ),
        )]);
        let registry = FakeRegistry { scope: None };
        let discovered = discovered(
            Discovery::new(&registry, &observer, &enumerator, &ResolvedPaths)
                .discover(&key(Path::new("C:/work"), "local"), &expected, true)
                .unwrap(),
        );
        assert_eq!(discovered[0].ownership, Ownership::Observed);
    }

    struct FakeRegistry {
        scope: Option<ScopeSummary>,
    }

    impl Registry for FakeRegistry {
        fn get(&self, _: &ServiceKey) -> Result<Option<ScopeSummary>, CoreError> {
            Ok(self.scope.clone())
        }
        fn save(&self, _: &ScopeSummary) -> Result<(), CoreError> {
            unreachable!()
        }
        fn create(&self, _: &crate::types::ScopeRecord) -> Result<(), CoreError> {
            unreachable!()
        }
    }

    struct FakeObserver {
        evidence: HashMap<u32, ProcessEvidence>,
        wrong_start_time: bool,
    }

    impl ProcessObserver for FakeObserver {
        fn inspect(
            &self,
            domain: &ExecutionDomain,
            pid: u32,
        ) -> Result<Option<ProcessIdentity>, CoreError> {
            Ok(self.evidence.get(&pid).and_then(|evidence| {
                if let (Evidence::Present(actual_pid), Evidence::Present(start_time)) =
                    (&evidence.pid, &evidence.start_time)
                {
                    Some(ProcessIdentity {
                        domain: domain.clone(),
                        pid: *actual_pid,
                        start_time: *start_time + u64::from(self.wrong_start_time),
                    })
                } else {
                    None
                }
            }))
        }
        fn observe(&self, _: &ExecutionDomain, pid: u32) -> ProcessEvidence {
            self.evidence.get(&pid).cloned().expect("測試候選需有證據")
        }
    }

    struct FakeEnumerator {
        candidates: Vec<ProcessCandidate>,
        calls: Cell<usize>,
    }

    impl CandidateEnumerator for FakeEnumerator {
        fn enumerate(&self, _: &ServiceKey) -> Result<Vec<ProcessCandidate>, CoreError> {
            self.calls.set(self.calls.get() + 1);
            Ok(self.candidates.clone())
        }
    }

    struct FakePaths {
        nested_marker: Option<PathBuf>,
    }

    impl ProjectPaths for FakePaths {
        fn canonicalize(&self, path: &Path) -> Result<PathBuf, MissingReason> {
            if path
                .to_string_lossy()
                .contains("nonexistent-discovery-path")
            {
                Err(MissingReason::Unavailable("無法讀取 cwd".into()))
            } else {
                Ok(path.to_path_buf())
            }
        }

        fn project_marker(&self, directory: &Path) -> Evidence<bool> {
            Evidence::Present(self.nested_marker.as_deref() == Some(directory))
        }
    }

    fn paths() -> FakePaths {
        FakePaths {
            nested_marker: None,
        }
    }

    fn key(project: &Path, domain: &str) -> ServiceKey {
        ServiceKey {
            project: ProjectId(project.to_string_lossy().into_owned()),
            domain: ExecutionDomain(domain.into()),
            service_name: "web".into(),
        }
    }

    fn candidate(pid: u32, domain: &str, port: u16) -> ProcessCandidate {
        ProcessCandidate {
            domain: ExecutionDomain(domain.into()),
            pid,
            source: CandidateSource::Listener,
            name: Some("web".into()),
            port: Some(port),
        }
    }

    fn evidence(pid: u32, cwd: Evidence<String>, argv: Evidence<Vec<String>>) -> ProcessEvidence {
        ProcessEvidence {
            pid: Evidence::Present(pid),
            start_time: Evidence::Present(u64::from(pid) * 100),
            argv,
            cwd,
            listeners: Evidence::Present(Vec::<Listener>::new()),
        }
    }

    fn args() -> Vec<String> {
        ["vite", "--port", "5173"].map(str::to_owned).to_vec()
    }

    fn setup(entries: Vec<(ProcessCandidate, ProcessEvidence)>) -> (FakeObserver, FakeEnumerator) {
        let mut candidates = Vec::new();
        let mut evidence = HashMap::new();
        for (candidate, observation) in entries {
            evidence.insert(candidate.pid, observation);
            candidates.push(candidate);
        }
        (
            FakeObserver {
                evidence,
                wrong_start_time: false,
            },
            FakeEnumerator {
                candidates,
                calls: Cell::new(0),
            },
        )
    }

    fn discovered(result: DiscoveryResult) -> Vec<ClassifiedCandidate> {
        match result {
            DiscoveryResult::Candidates { candidates } => candidates,
            _ => panic!("預期外部候選"),
        }
    }

    #[test]
    fn manual_service_is_observed_with_serializable_evidence() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (observer, enumerator) = setup(vec![(
            candidate(10, "local", 5174),
            evidence(
                10,
                Evidence::Present(project.join("src").to_string_lossy().into_owned()),
                Evidence::Present(["vite", "--port", "5174"].map(str::to_owned).to_vec()),
            ),
        )]);
        let items = discovered(
            Discovery::new(
                &FakeRegistry { scope: None },
                &observer,
                &enumerator,
                &paths(),
            )
            .discover(&key(project, "local"), &args(), false)
            .unwrap(),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].ownership, Ownership::Observed);
        assert!(items[0].reusable());
        assert!(!items[0].stoppable());
        assert_eq!(
            items[0].matched_by,
            vec![
                MatchCriterion::ProjectCwd,
                MatchCriterion::ArgvFingerprint,
                MatchCriterion::ProcessIdentity
            ]
        );
        let value = serde_json::to_value(&items[0]).unwrap();
        assert_eq!(value["ownership"], "OBSERVED");
        assert_eq!(value["matched_by"][0], "project_cwd");
        assert_eq!(
            value["evidence"]["process"]["cwd"]["Present"],
            project.join("src").to_string_lossy().as_ref()
        );
    }

    #[test]
    fn adjacent_port_and_name_do_not_override_command_or_project() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let other = project.parent().unwrap().join("fixture");
        let (observer, enumerator) = setup(vec![
            (
                candidate(11, "local", 5174),
                evidence(
                    11,
                    Evidence::Present(project.to_string_lossy().into_owned()),
                    Evidence::Present(vec!["vite".into(), "build".into()]),
                ),
            ),
            (
                candidate(12, "local", 5174),
                evidence(
                    12,
                    Evidence::Present(other.to_string_lossy().into_owned()),
                    Evidence::Present(args()),
                ),
            ),
        ]);
        let items = discovered(
            Discovery::new(
                &FakeRegistry { scope: None },
                &observer,
                &enumerator,
                &paths(),
            )
            .discover(&key(project, "local"), &args(), false)
            .unwrap(),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].ownership, Ownership::Suspected);
        assert!(!items[0].reusable());
        assert_eq!(
            items[0].matched_by,
            vec![MatchCriterion::ProjectCwd, MatchCriterion::ProcessIdentity]
        );
    }

    #[test]
    fn missing_or_unreadable_cwd_and_argv_are_not_observed() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (observer, enumerator) = setup(vec![
            (
                candidate(13, "local", 5173),
                evidence(
                    13,
                    Evidence::Missing(MissingReason::AccessDenied),
                    Evidence::Present(args()),
                ),
            ),
            (
                candidate(14, "local", 5173),
                evidence(
                    14,
                    Evidence::Present(
                        project
                            .join("nonexistent-discovery-path")
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    Evidence::Present(args()),
                ),
            ),
            (
                candidate(15, "local", 5173),
                evidence(
                    15,
                    Evidence::Present(project.to_string_lossy().into_owned()),
                    Evidence::Missing(MissingReason::Unsupported),
                ),
            ),
        ]);
        let items = discovered(
            Discovery::new(
                &FakeRegistry { scope: None },
                &observer,
                &enumerator,
                &paths(),
            )
            .discover(&key(project, "local"), &args(), false)
            .unwrap(),
        );
        assert_eq!(items.len(), 3);
        assert!(
            items
                .iter()
                .all(|item| item.ownership == Ownership::Suspected)
        );
        assert_eq!(
            items[0].evidence.canonical_cwd,
            Evidence::Missing(MissingReason::AccessDenied)
        );
        assert!(matches!(
            items[1].evidence.canonical_cwd,
            Evidence::Missing(MissingReason::Unavailable(_))
        ));
        assert_eq!(
            items[2].evidence.argv_fingerprint,
            Evidence::Missing(MissingReason::Unsupported)
        );
    }

    #[test]
    fn project_inventory_keeps_incomplete_project_evidence_but_excludes_unrelated_processes() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cwd = Evidence::Present(project.to_string_lossy().into_owned());
        let (observer, enumerator) = setup(vec![
            (
                candidate(30, "local", 5173),
                evidence(30, cwd, Evidence::Missing(MissingReason::AccessDenied)),
            ),
            (
                candidate(31, "local", 5173),
                evidence(
                    31,
                    Evidence::Missing(MissingReason::AccessDenied),
                    Evidence::Present(args()),
                ),
            ),
        ]);
        let scoped_herdr = ProcessCandidate {
            source: CandidateSource::Herdr,
            ..candidate(31, "local", 5173)
        };
        let paths = paths();
        let registry = FakeRegistry { scope: None };
        let discovery = Discovery::new(&registry, &observer, &enumerator, &paths);
        let key = key(project, "local");
        let candidates = discovery.project_candidates(&key, project, vec![]).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].candidate.pid, 30);
        assert_eq!(candidates[0].ownership, Ownership::Suspected);
        assert!(!candidates[0].stoppable());
        let candidates = discovery
            .project_candidates(&key, project, vec![scoped_herdr])
            .unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[1].candidate.pid, 31);
        assert_eq!(candidates[1].ownership, Ownership::Suspected);
        assert_eq!(
            candidates[1].evidence.canonical_cwd,
            Evidence::Missing(MissingReason::AccessDenied)
        );
    }

    #[test]
    fn distinct_project_worktree_and_domain_are_not_merged() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let sibling = project.parent().unwrap().join("fixture");
        let (observer, enumerator) = setup(vec![
            (
                candidate(16, "local", 5173),
                evidence(
                    16,
                    Evidence::Present(sibling.to_string_lossy().into_owned()),
                    Evidence::Present(args()),
                ),
            ),
            (
                candidate(17, "other-domain", 5173),
                evidence(
                    17,
                    Evidence::Present(project.to_string_lossy().into_owned()),
                    Evidence::Present(args()),
                ),
            ),
        ]);
        let items = discovered(
            Discovery::new(
                &FakeRegistry { scope: None },
                &observer,
                &enumerator,
                &paths(),
            )
            .discover(&key(project, "local"), &args(), false)
            .unwrap(),
        );
        assert!(items.is_empty());
        let items = discovered(
            Discovery::new(
                &FakeRegistry { scope: None },
                &observer,
                &enumerator,
                &paths(),
            )
            .discover(&key(&sibling, "local"), &args(), false)
            .unwrap(),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].candidate.pid, 16);
    }

    #[test]
    fn reused_pid_with_different_start_time_is_suspected() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (mut observer, enumerator) = setup(vec![(
            candidate(18, "local", 5173),
            evidence(
                18,
                Evidence::Present(project.to_string_lossy().into_owned()),
                Evidence::Present(args()),
            ),
        )]);
        observer.wrong_start_time = true;
        let items = discovered(
            Discovery::new(
                &FakeRegistry { scope: None },
                &observer,
                &enumerator,
                &paths(),
            )
            .discover(&key(project, "local"), &args(), false)
            .unwrap(),
        );
        assert_eq!(items[0].ownership, Ownership::Suspected);
        assert_eq!(
            items[0].matched_by,
            vec![MatchCriterion::ProjectCwd, MatchCriterion::ArgvFingerprint]
        );
    }

    #[test]
    fn nested_worktree_does_not_belong_to_outer_project() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let nested = project.join("nested-worktree");
        let (observer, enumerator) = setup(vec![(
            candidate(19, "local", 5173),
            evidence(
                19,
                Evidence::Present(nested.to_string_lossy().into_owned()),
                Evidence::Present(args()),
            ),
        )]);
        let paths = FakePaths {
            nested_marker: Some(nested),
        };
        let items = discovered(
            Discovery::new(
                &FakeRegistry { scope: None },
                &observer,
                &enumerator,
                &paths,
            )
            .discover(&key(project, "local"), &args(), false)
            .unwrap(),
        );
        assert!(items.is_empty());
    }

    #[test]
    fn registry_hit_skips_external_enumeration() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let service_key = key(project, "local");
        let scope = ScopeSummary {
            scope_id: ScopeId("scope".into()),
            service_key: service_key.clone(),
            process_status: ProcessStatus::Unknown,
            owner_status: OwnerStatus::Unknown,
            surface_status: SurfaceStatus::Unreachable,
            readiness: Readiness::Unknown,
            host_surface: "managed".into(),
            ownership: Ownership::Managed,
            boundary_quality: BoundaryQuality::Unverified,
            boundary_reference: None,
            boundary_verified: false,
            herdr_stop_verified: false,
            declared_port: None,
            actual_port: None,
            port_drifted: false,
            started_by_session_id: None,
            last_verified: None,
            log_size_warning: None,
            readiness_reason: None,
        };
        let (observer, enumerator) = setup(vec![]);
        let result = Discovery::new(
            &FakeRegistry {
                scope: Some(scope.clone()),
            },
            &observer,
            &enumerator,
            &paths(),
        )
        .discover(&service_key, &args(), false)
        .unwrap();
        assert_eq!(
            result,
            DiscoveryResult::Registry {
                scope: Box::new(scope),
                matched_by: vec![MatchCriterion::RegistryServiceKey]
            }
        );
        assert_eq!(enumerator.calls.get(), 0);
    }

    #[test]
    fn same_os_identity_merges_sources_without_changing_match_criteria_or_stop_rights() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let observation = evidence(
            42,
            Evidence::Present(project.to_string_lossy().into_owned()),
            Evidence::Present(args()),
        );
        let entries = vec![
            (
                ProcessCandidate {
                    source: CandidateSource::Process,
                    port: None,
                    ..candidate(42, "local", 5173)
                },
                observation.clone(),
            ),
            (candidate(42, "local", 5174), observation.clone()),
            (candidate(42, "local", 5173), observation.clone()),
            (candidate(42, "local", 5174), observation.clone()),
            (
                ProcessCandidate {
                    source: CandidateSource::Herdr,
                    port: None,
                    ..candidate(42, "local", 5173)
                },
                observation,
            ),
        ];
        let (observer, enumerator) = setup(entries);
        let items = discovered(
            Discovery::new(
                &FakeRegistry { scope: None },
                &observer,
                &enumerator,
                &paths(),
            )
            .discover(&key(project, "local"), &args(), false)
            .unwrap(),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].ownership, Ownership::Observed);
        assert!(!items[0].stoppable());
        assert_eq!(items[0].candidate.source, CandidateSource::Process);
        assert_eq!(items[0].candidate.port, None);
        assert_eq!(
            items[0].matched_by,
            vec![
                MatchCriterion::ProjectCwd,
                MatchCriterion::ArgvFingerprint,
                MatchCriterion::ProcessIdentity
            ]
        );
        assert_eq!(
            items[0].sources,
            vec![
                CandidateSourceDetail {
                    source: CandidateSource::Process,
                    listener_ports: vec![]
                },
                CandidateSourceDetail {
                    source: CandidateSource::Listener,
                    listener_ports: vec![5173, 5174]
                },
                CandidateSourceDetail {
                    source: CandidateSource::Herdr,
                    listener_ports: vec![]
                },
            ]
        );
        let mut old = serde_json::to_value(&items[0]).unwrap();
        old.as_object_mut().unwrap().remove("sources");
        assert!(
            serde_json::from_value::<ClassifiedCandidate>(old)
                .unwrap()
                .sources
                .is_empty()
        );
    }

    #[test]
    fn missing_start_time_never_merges_into_a_verified_identity() {
        struct AlternatingObserver {
            calls: Cell<usize>,
            path: String,
        }
        impl ProcessObserver for AlternatingObserver {
            fn inspect(
                &self,
                domain: &ExecutionDomain,
                pid: u32,
            ) -> Result<Option<ProcessIdentity>, CoreError> {
                Ok(Some(ProcessIdentity {
                    domain: domain.clone(),
                    pid,
                    start_time: 42,
                }))
            }
            fn observe(&self, _: &ExecutionDomain, pid: u32) -> ProcessEvidence {
                let call = self.calls.get();
                self.calls.set(call + 1);
                ProcessEvidence {
                    pid: Evidence::Present(pid),
                    start_time: if call == 0 {
                        Evidence::Missing(MissingReason::AccessDenied)
                    } else {
                        Evidence::Present(42)
                    },
                    argv: Evidence::Present(args()),
                    cwd: Evidence::Present(self.path.clone()),
                    listeners: Evidence::Present(vec![]),
                }
            }
        }
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let observer = AlternatingObserver {
            calls: Cell::new(0),
            path: project.to_string_lossy().into_owned(),
        };
        let enumerator = FakeEnumerator {
            candidates: vec![
                ProcessCandidate {
                    source: CandidateSource::Herdr,
                    port: None,
                    ..candidate(42, "local", 5173)
                },
                candidate(42, "local", 5173),
            ],
            calls: Cell::new(0),
        };
        let items = discovered(
            Discovery::new(
                &FakeRegistry { scope: None },
                &observer,
                &enumerator,
                &paths(),
            )
            .discover(&key(project, "local"), &args(), false)
            .unwrap(),
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].ownership, Ownership::Observed);
        assert_eq!(items[1].ownership, Ownership::Suspected);
        assert_eq!(items[1].sources[0].source, CandidateSource::Herdr);
    }
}
