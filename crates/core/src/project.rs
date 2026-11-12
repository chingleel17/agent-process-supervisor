//! 操作專案與程序工作目錄的獨立解析。

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::{CoreError, ErrorCode};
use crate::types::ProjectId;

/// 將檔案系統操作與解析規則分離，方便以記憶體資料測試。
pub trait ProjectFileSystem {
    fn current_dir(&self) -> io::Result<PathBuf>;
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
    fn is_dir(&self, path: &Path) -> bool;
    fn is_file(&self, path: &Path) -> bool;
    fn read_to_string(&self, path: &Path) -> io::Result<String>;
}

pub struct OsProjectFileSystem;

impl ProjectFileSystem for OsProjectFileSystem {
    fn current_dir(&self) -> io::Result<PathBuf> {
        env::current_dir()
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProject {
    pub project_id: ProjectId,
    pub project_root: PathBuf,
    pub cwd: PathBuf,
}

pub struct ProjectResolver<F> {
    file_system: F,
}

impl<F: ProjectFileSystem> ProjectResolver<F> {
    pub fn new(file_system: F) -> Self {
        Self { file_system }
    }

    /// `--project` 與 `--cwd` 各自以呼叫端工作目錄為相對路徑基準。
    pub fn resolve(
        &self,
        project: Option<&Path>,
        cwd: Option<&Path>,
    ) -> Result<ResolvedProject, CoreError> {
        let caller_dir = self
            .file_system
            .current_dir()
            .map_err(|error| invalid_path("目前目錄", error))?;
        let caller_dir = self.canonical_directory(&caller_dir, "目前目錄")?;
        let project_root = if let Some(project) = project {
            self.canonical_directory(&absolute_from(&caller_dir, project), "--project")?
        } else {
            self.find_git_root(&caller_dir)
                .unwrap_or_else(|| caller_dir.clone())
        };
        let cwd = match cwd {
            Some(cwd) => self.canonical_directory(&absolute_from(&caller_dir, cwd), "--cwd")?,
            None => caller_dir,
        };
        let project_id = ProjectId(project_identity(&project_root));
        Ok(ResolvedProject {
            project_id,
            project_root,
            cwd,
        })
    }

    fn canonical_directory(&self, path: &Path, label: &str) -> Result<PathBuf, CoreError> {
        let canonical = self
            .file_system
            .canonicalize(path)
            .map_err(|error| invalid_path(label, error))?;
        if !self.file_system.is_dir(&canonical) {
            return Err(CoreError {
                code: ErrorCode::InvalidRequest,
                message: format!("{label} 不是目錄: {}", path.display()),
            });
        }
        #[cfg(windows)]
        {
            Ok(PathBuf::from(windows_without_verbatim(
                &canonical.to_string_lossy(),
            )))
        }
        #[cfg(not(windows))]
        {
            Ok(canonical)
        }
    }

    fn find_git_root(&self, caller_dir: &Path) -> Option<PathBuf> {
        for directory in caller_dir.ancestors() {
            let marker = directory.join(".git");
            if self.file_system.is_dir(&marker) || self.file_system.is_file(&marker) {
                // 遇到無效的 .git 標記時不再向上推測另一個專案。
                return self
                    .valid_git_marker(directory, &marker)
                    .then(|| directory.to_path_buf());
            }
        }
        None
    }

    fn valid_git_marker(&self, root: &Path, marker: &Path) -> bool {
        if self.file_system.is_dir(marker) {
            return self.file_system.is_file(&marker.join("HEAD"))
                && self.file_system.is_file(&marker.join("config"));
        }
        let Ok(content) = self.file_system.read_to_string(marker) else {
            return false;
        };
        let Some(gitdir) = content.trim().strip_prefix("gitdir: ") else {
            return false;
        };
        if gitdir.is_empty() {
            return false;
        }
        let gitdir = absolute_from(root, Path::new(gitdir));
        if !self.file_system.is_dir(&gitdir) || !self.file_system.is_file(&gitdir.join("HEAD")) {
            return false;
        }
        // linked worktree 的管理目錄須回指此 worktree，且共用目錄須存在。
        let (Ok(backlink), Ok(common)) = (
            self.file_system.read_to_string(&gitdir.join("gitdir")),
            self.file_system.read_to_string(&gitdir.join("commondir")),
        ) else {
            return false;
        };
        if backlink.trim().is_empty() || common.trim().is_empty() {
            return false;
        }
        let backlink = absolute_from(&gitdir, Path::new(backlink.trim()));
        let common = absolute_from(&gitdir, Path::new(common.trim()));
        if !self.file_system.is_dir(&common) || !self.file_system.is_file(&common.join("config")) {
            return false;
        }
        match (
            self.file_system.canonicalize(&backlink),
            self.file_system.canonicalize(marker),
        ) {
            (Ok(backlink), Ok(marker)) => project_identity(&backlink) == project_identity(&marker),
            _ => false,
        }
    }
}

fn absolute_from(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn invalid_path(label: &str, error: io::Error) -> CoreError {
    CoreError {
        code: ErrorCode::InvalidRequest,
        message: format!("無法解析 {label}: {error}"),
    }
}

fn project_identity(path: &Path) -> String {
    let value = path.to_string_lossy();
    #[cfg(windows)]
    {
        windows_identity(&value)
    }
    #[cfg(not(windows))]
    {
        value.into_owned()
    }
}

#[cfg(any(windows, test))]
fn windows_identity(value: &str) -> String {
    windows_without_verbatim(value)
        .to_lowercase()
        .replace('\\', "/")
}

#[cfg(any(windows, test))]
fn windows_without_verbatim(value: &str) -> String {
    let value = value.replace('/', "\\");
    if let Some(unc) = value.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{unc}")
    } else {
        value.strip_prefix("\\\\?\\").unwrap_or(&value).to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct MemoryFileSystem {
        cwd: PathBuf,
        directories: HashSet<PathBuf>,
        files: HashMap<PathBuf, String>,
        aliases: HashMap<PathBuf, PathBuf>,
    }

    impl ProjectFileSystem for MemoryFileSystem {
        fn current_dir(&self) -> io::Result<PathBuf> {
            Ok(self.cwd.clone())
        }
        fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
            let target = self.aliases.get(path).map_or(path, PathBuf::as_path);
            if self.directories.contains(target) || self.files.contains_key(target) {
                Ok(target.to_path_buf())
            } else {
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
        }
        fn is_dir(&self, path: &Path) -> bool {
            self.directories.contains(path)
        }
        fn is_file(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }
        fn read_to_string(&self, path: &Path) -> io::Result<String> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
    }

    struct FixedCwd(PathBuf);

    impl ProjectFileSystem for FixedCwd {
        fn current_dir(&self) -> io::Result<PathBuf> {
            Ok(self.0.clone())
        }
        fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
            fs::canonicalize(path)
        }
        fn is_dir(&self, path: &Path) -> bool {
            path.is_dir()
        }
        fn is_file(&self, path: &Path) -> bool {
            path.is_file()
        }
        fn read_to_string(&self, path: &Path) -> io::Result<String> {
            fs::read_to_string(path)
        }
    }

    #[test]
    fn injected_filesystem_keeps_project_and_cwd_independent() {
        let root = PathBuf::from("/demo");
        let child = root.join("frontend");
        let other = PathBuf::from("/other");
        let fs = MemoryFileSystem {
            cwd: child.clone(),
            directories: [
                root.clone(),
                child.clone(),
                root.join(".git"),
                other.clone(),
            ]
            .into_iter()
            .collect(),
            files: [
                (root.join(".git/HEAD"), "ref: refs/heads/main".into()),
                (root.join(".git/config"), "[core]".into()),
            ]
            .into_iter()
            .collect(),
            aliases: HashMap::new(),
        };
        let resolver = ProjectResolver::new(fs);
        let result = resolver.resolve(None, Some(&other)).unwrap();
        assert_eq!(result.project_id, ProjectId(project_identity(&root)));
        assert_eq!(result.cwd, other);
        let explicit = resolver.resolve(Some(&child), None).unwrap();
        assert_eq!(explicit.project_root, child);
        assert_eq!(explicit.cwd, child);
        assert_eq!(resolver.file_system.cwd, child);
    }

    #[test]
    fn invalid_marker_does_not_claim_parent_repository() {
        let root = PathBuf::from("/demo");
        let child = root.join("frontend");
        let fs = MemoryFileSystem {
            cwd: child.clone(),
            directories: [root.clone(), child.clone(), root.join(".git")]
                .into_iter()
                .collect(),
            files: [(child.join(".git"), "not a gitfile".into())]
                .into_iter()
                .collect(),
            aliases: HashMap::new(),
        };
        assert_eq!(
            ProjectResolver::new(fs)
                .resolve(None, None)
                .unwrap()
                .project_root,
            child
        );
    }

    #[test]
    fn windows_case_separators_and_verbatim_prefix_are_equivalent() {
        assert_eq!(
            windows_identity("d:/Work/App"),
            windows_identity("\\\\?\\D:\\work\\app")
        );
        assert_eq!(
            windows_identity("\\\\?\\UNC\\Server\\Share\\App"),
            "//server/share/app"
        );
    }

    #[cfg(windows)]
    #[test]
    fn real_windows_case_and_separator_variants_resolve_together() {
        let tree = TempTree::new();
        let directory = tree.0.join("MixedCase");
        fs::create_dir(&directory).unwrap();
        let variant = PathBuf::from(
            directory
                .to_string_lossy()
                .to_uppercase()
                .replace('\\', "/"),
        );
        let resolver = ProjectResolver::new(OsProjectFileSystem);
        let original = resolver.resolve(Some(&directory), None).unwrap();
        let alternate = resolver.resolve(Some(&variant), None).unwrap();
        assert_eq!(original.project_id, alternate.project_id);
        assert!(
            !original
                .project_root
                .to_string_lossy()
                .starts_with("\\\\?\\")
        );
    }

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempTree(PathBuf);

    impl TempTree {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = env::temp_dir().join(format!(
                "agent-proc-project-{}-{nonce}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn git(directory: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(directory)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn real_git_linked_worktree_is_distinct_and_cwd_is_unchanged() {
        let tree = TempTree::new();
        let main = tree.0.join("main");
        let linked = tree.0.join("linked");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q"]);
        git(
            &main,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "initial",
            ],
        );
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().unwrap(),
                "HEAD",
            ],
        );
        let nested = linked.join("frontend");
        fs::create_dir(&nested).unwrap();
        let before = env::current_dir().unwrap();
        let primary = ProjectResolver::new(FixedCwd(main.clone()))
            .resolve(None, None)
            .unwrap();
        let secondary = ProjectResolver::new(FixedCwd(nested.clone()))
            .resolve(None, None)
            .unwrap();
        assert_ne!(primary.project_id, secondary.project_id);
        assert_eq!(
            secondary.project_id,
            ProjectId(project_identity(&fs::canonicalize(&linked).unwrap()))
        );
        assert_eq!(
            project_identity(&secondary.cwd),
            project_identity(&fs::canonicalize(&nested).unwrap())
        );
        assert_eq!(env::current_dir().unwrap(), before);
        git(
            &main,
            &["worktree", "remove", "--force", linked.to_str().unwrap()],
        );
    }

    #[test]
    fn non_git_child_and_missing_explicit_project() {
        let tree = TempTree::new();
        let child = tree.0.join("child");
        fs::create_dir(&child).unwrap();
        let resolver = ProjectResolver::new(FixedCwd(child.clone()));
        assert_eq!(
            resolver.resolve(None, None).unwrap().project_id,
            ProjectId(project_identity(&fs::canonicalize(&child).unwrap()))
        );
        assert_eq!(
            resolver
                .resolve(Some(Path::new("missing")), None)
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            resolver
                .resolve(None, Some(Path::new("missing")))
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn real_symlink_resolves_to_same_project() {
        let tree = TempTree::new();
        let target = tree.0.join("target");
        let link = tree.0.join("link");
        fs::create_dir(&target).unwrap();
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_dir(&target, &link);
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&target, &link);
        if let Err(error) = created {
            #[cfg(windows)]
            if error.kind() == io::ErrorKind::PermissionDenied {
                eprintln!("跳過 symlink 測試：Windows 未授權建立符號連結");
                return;
            }
            panic!("無法建立測試用符號連結: {error}");
        }
        let resolver = ProjectResolver::new(OsProjectFileSystem);
        let direct = resolver.resolve(Some(&target), None).unwrap();
        let aliased = resolver.resolve(Some(&link), None).unwrap();
        assert_eq!(direct.project_id, aliased.project_id);
    }
}
