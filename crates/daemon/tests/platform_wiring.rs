use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_proc_core::discovery::{CandidateEnumerator, CandidateSource, ProjectPaths};
use agent_proc_core::evidence::Evidence;
use agent_proc_core::types::{ExecutionDomain, ProjectId, ServiceKey};
use agent_proc_daemon::platform::{
    BackendConfig, StatePaths, SystemEnumerator, SystemProjectPaths, boot_id, default_backend,
    default_observer, open_registry,
};

static NEXT_CASE: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
#[test]
fn canonical_cwd_accepts_verbatim_prefix_and_trailing_separator() {
    let cwd = std::env::current_dir().unwrap();
    let plain = cwd.to_string_lossy();
    let plain = plain.strip_prefix(r"\\?\").unwrap_or(&plain);
    let decorated = PathBuf::from(format!("\\\\?\\{plain}\\"));
    assert_eq!(
        SystemProjectPaths.canonicalize(&cwd).unwrap(),
        SystemProjectPaths.canonicalize(&decorated).unwrap()
    );
}

struct TempTree(PathBuf);

impl TempTree {
    fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "agent-proc-platform-{}-{now}-{}",
            std::process::id(),
            NEXT_CASE.fetch_add(1, Ordering::Relaxed)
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

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn boot_id_is_nonempty_and_stable() {
    let first = boot_id().unwrap();
    assert!(!first.is_empty());
    assert_eq!(first, boot_id().unwrap());
}

#[test]
fn default_components_can_be_assembled() {
    let config = BackendConfig {
        grace: Duration::from_millis(50),
        holder_executable: Some(std::env::current_exe().unwrap()),
        holder_prefix: vec!["__job-holder".into()],
    };
    let _backend = default_backend(config).unwrap();
    let _observer = default_observer();
}

#[test]
fn state_paths_are_unique_and_private() {
    let tree = TempTree::new();
    let paths = StatePaths::new(tree.0.join("state"));
    let database = paths.registry_database().unwrap();
    assert!(database.ends_with("registry.sqlite"));
    let _registry = open_registry(&paths).unwrap();
    assert!(database.is_file());
    let first = paths.log_path("scope-1").unwrap();
    let second = paths.log_path("scope-1").unwrap();
    assert_ne!(first, second);
    assert_eq!(first.parent(), second.parent());
    assert_eq!(first.parent().unwrap().file_name().unwrap(), "scope-1");
    assert_eq!(first.extension().unwrap(), "log");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for directory in [
            first.parent().unwrap(),
            first.parent().unwrap().parent().unwrap(),
        ] {
            assert_eq!(
                fs::metadata(directory).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }
}

#[test]
fn nested_git_project_is_marked() {
    let tree = TempTree::new();
    let outer = tree.0.join("outer");
    let nested = outer.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&nested)
        .status()
        .unwrap();
    assert!(status.success());
    let paths = SystemProjectPaths;
    assert_eq!(paths.project_marker(&outer), Evidence::Present(false));
    assert_eq!(paths.project_marker(&nested), Evidence::Present(true));
    assert_eq!(
        paths.canonicalize(&nested).unwrap(),
        fs::canonicalize(nested).unwrap()
    );
}

#[test]
fn linked_worktree_is_marked() {
    let tree = TempTree::new();
    let main = tree.0.join("main");
    let linked = tree.0.join("linked");
    fs::create_dir(&main).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&main)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "initial"
            ])
            .current_dir(&main)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["worktree", "add", "-q", "--detach"])
            .arg(&linked)
            .arg("HEAD")
            .current_dir(&main)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        SystemProjectPaths.project_marker(&linked),
        Evidence::Present(true)
    );
    assert!(
        Command::new("git")
            .args(["worktree", "remove", "--force"])
            .arg(&linked)
            .current_dir(&main)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn enumerator_finds_owned_fixture() {
    let child = OwnedChild(
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "platform_fixture_wait"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let key = ServiceKey {
        project: ProjectId("fixture".into()),
        domain: ExecutionDomain("local".into()),
        service_name: "fixture".into(),
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let candidates = SystemEnumerator.enumerate(&key).unwrap();
        if candidates.iter().any(|candidate| {
            candidate.pid == child.0.id()
                && candidate.source == CandidateSource::Process
                && candidate.domain == key.domain
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "未列出測試自行啟動的程序"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore]
fn platform_fixture_wait() {
    std::thread::sleep(Duration::from_secs(30));
}
