#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use agent_proc_core::error::ErrorCode;
use agent_proc_core::traits::ProcessObserver;
use agent_proc_core::traits::{ProcessBackend, SpawnRequest};
use agent_proc_core::types::{
    BoundaryQuality, BoundaryReference, ExecutionDomain, ProcessStatus, ProjectId, ServiceKey,
};
use agent_proc_platform_posix::group_backend::PosixBackend;
use agent_proc_platform_posix::observer::PosixObserver;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn fixture() -> PathBuf {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY
        .get_or_init(|| {
            let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
            let status = std::process::Command::new("cargo")
                .args(["build", "-p", "agent-proc-fixture"])
                .current_dir(&root)
                .status()
                .expect("編譯 fixture");
            assert!(status.success());
            let target = std::env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("target"));
            target.join("debug/agent-proc-fixture")
        })
        .clone()
}

struct Cleanup {
    dir: PathBuf,
    log: PathBuf,
    known: Vec<(u32, u64)>,
    root: Option<(u32, u64)>,
}

impl Cleanup {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "agent-proc-posix-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self {
            log: dir.join("scope.log"),
            dir,
            known: Vec::new(),
            root: None,
        }
    }

    fn track(&mut self, identity: &agent_proc_core::types::ProcessIdentity) {
        self.root = Some((identity.pid, identity.start_time));
    }

    fn records(&mut self) -> usize {
        let text = fs::read_to_string(&self.log).unwrap_or_default();
        for line in text.lines() {
            let Some(pid) = line
                .strip_prefix("{\"pid\":")
                .and_then(|tail| tail.split(',').next())
                .and_then(|pid| pid.parse::<u32>().ok())
            else {
                continue;
            };
            if self.known.iter().any(|(seen, _)| *seen == pid) {
                continue;
            }
            // root 已由 spawn 核對 start time；它退出後不必再能從程序表查到。
            if let Some((root_pid, start)) = self.root
                && root_pid == pid
            {
                self.known.push((pid, start));
                continue;
            }
            if let Ok(Some(identity)) = PosixObserver.inspect(&ExecutionDomain("local".into()), pid)
                && is_fixture(pid)
            {
                self.known.push((pid, identity.start_time));
            }
        }
        self.known.len()
    }

    fn wait_records(&mut self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while self.records() < count && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(self.records() >= count, "fixture 未產生預期的程序層數");
    }

    fn request(&self, args: &[&str]) -> SpawnRequest {
        let mut argv = vec![fixture().to_string_lossy().into_owned()];
        argv.extend(args.iter().map(|arg| (*arg).into()));
        SpawnRequest {
            service_key: ServiceKey {
                project: ProjectId(self.dir.to_string_lossy().into_owned()),
                domain: ExecutionDomain("local".into()),
                service_name: "fixture".into(),
            },
            argv,
            cwd: self.dir.to_string_lossy().into_owned(),
            log_path: self.log.to_string_lossy().into_owned(),
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.records();
        for &(pid, start) in self.known.iter().chain(self.root.iter()) {
            if let Ok(Some(identity)) = PosixObserver.inspect(&ExecutionDomain("local".into()), pid)
                && identity.start_time == start
                && (self.root == Some((pid, start)) || is_fixture(pid))
            {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(target_os = "linux")]
fn is_fixture(pid: u32) -> bool {
    fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|path| path.file_name().map(|name| name == "agent-proc-fixture"))
        .unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn is_fixture(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .is_some_and(|output| String::from_utf8_lossy(&output.stdout).contains("agent-proc-fixt"))
}

fn original_process_running(pid: u32, start: u64) -> bool {
    if !PosixObserver
        .inspect(&ExecutionDomain("local".into()), pid)
        .unwrap()
        .is_some_and(|identity| identity.start_time == start)
    {
        return false;
    }
    let status = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .output()
        .unwrap();
    status.status.success()
        && !String::from_utf8_lossy(&status.stdout)
            .trim_start()
            .starts_with('Z')
}

#[test]
fn detached_backend_keeps_three_generations_and_stops_them() {
    let mut cleanup = Cleanup::new();
    let spawned = {
        let backend = PosixBackend::new(Duration::from_millis(100));
        let spawned = backend
            .spawn(&cleanup.request(&["--descendants", "2", "--continuous-output"]))
            .unwrap();
        cleanup.track(&spawned.identity);
        cleanup.wait_records(3);
        spawned
    };
    let backend = PosixBackend::new(Duration::from_millis(100));
    assert_eq!(
        backend
            .inspect(&spawned.boundary, &spawned.identity)
            .unwrap(),
        ProcessStatus::Running
    );
    backend
        .terminate(&spawned.boundary, &spawned.identity)
        .unwrap();
    assert_eq!(
        backend
            .inspect(&spawned.boundary, &spawned.identity)
            .unwrap(),
        ProcessStatus::Stopped
    );
    assert!(fs::metadata(&cleanup.log).unwrap().len() > 0);
    assert_eq!(
        fs::metadata(&cleanup.log).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn exited_root_still_has_stoppable_descendants() {
    let backend = PosixBackend::new(Duration::from_millis(100));
    for _ in 0..12 {
        let mut cleanup = Cleanup::new();
        let spawned = backend
            .spawn(&cleanup.request(&["--descendants", "2", "--root-exits"]))
            .unwrap();
        cleanup.track(&spawned.identity);
        cleanup.wait_records(3);
        let deadline = Instant::now() + Duration::from_secs(8);
        while original_process_running(spawned.identity.pid, spawned.identity.start_time)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !original_process_running(spawned.identity.pid, spawned.identity.start_time),
            "root 未退出"
        );
        assert_eq!(
            backend
                .inspect(&spawned.boundary, &spawned.identity)
                .unwrap(),
            ProcessStatus::Running
        );
        backend
            .terminate(&spawned.boundary, &spawned.identity)
            .unwrap();
        assert_eq!(
            backend
                .inspect(&spawned.boundary, &spawned.identity)
                .unwrap(),
            ProcessStatus::Stopped
        );
        // 逐一核對每一層後代；已被回收或 PID 被重用也視為原程序結束。
        for &(pid, start) in &cleanup.known {
            assert!(!original_process_running(pid, start), "後代 {pid} 仍在運行");
        }
    }
}

#[test]
fn ignores_term_then_is_killed_after_grace() {
    let mut cleanup = Cleanup::new();
    let backend = PosixBackend::new(Duration::from_millis(70));
    let spawned = backend
        .spawn(&cleanup.request(&["--descendants", "2", "--ignore-stop"]))
        .unwrap();
    cleanup.track(&spawned.identity);
    cleanup.wait_records(3);
    backend
        .terminate(&spawned.boundary, &spawned.identity)
        .unwrap();
    assert_eq!(
        backend
            .inspect(&spawned.boundary, &spawned.identity)
            .unwrap(),
        ProcessStatus::Stopped
    );
}

#[test]
fn rejects_reused_root_and_invalid_group_without_signaling() {
    let mut cleanup = Cleanup::new();
    let backend = PosixBackend::new(Duration::from_millis(50));
    let spawned = backend.spawn(&cleanup.request(&[])).unwrap();
    cleanup.track(&spawned.identity);
    cleanup.wait_records(1);
    let mut reused = spawned.identity.clone();
    reused.start_time += 1;
    assert_eq!(
        backend.inspect(&spawned.boundary, &reused).unwrap(),
        ProcessStatus::Unknown
    );
    assert!(backend.terminate(&spawned.boundary, &reused).is_err());
    for pgid in [0, 1, i64::from(spawned.identity.pid) + 1] {
        let forged = BoundaryReference::ProcessGroup {
            pgid,
            root_start_time: spawned.identity.start_time,
        };
        assert!(backend.terminate(&forged, &spawned.identity).is_err());
    }
    assert_eq!(
        backend
            .inspect(&spawned.boundary, &spawned.identity)
            .unwrap(),
        ProcessStatus::Running
    );
    backend
        .terminate(&spawned.boundary, &spawned.identity)
        .unwrap();
}

#[test]
fn validate_stop_keeps_identity_error_and_denies_empty_group() {
    let mut cleanup = Cleanup::new();
    let backend = PosixBackend::new(Duration::from_millis(50));
    let spawned = backend.spawn(&cleanup.request(&[])).unwrap();
    cleanup.track(&spawned.identity);
    cleanup.wait_records(1);
    backend
        .validate_stop(&spawned.boundary, &spawned.identity)
        .unwrap();
    // inspect 會把身分不符轉成 UNKNOWN；停止權驗證必須保留 IDENTITY_UNVERIFIED。
    let mut reused = spawned.identity.clone();
    reused.start_time += 1;
    assert_eq!(
        backend
            .validate_stop(&spawned.boundary, &reused)
            .unwrap_err()
            .code,
        ErrorCode::IdentityUnverified
    );
    backend
        .terminate(&spawned.boundary, &spawned.identity)
        .unwrap();
    assert_eq!(
        backend
            .validate_stop(&spawned.boundary, &spawned.identity)
            .unwrap_err()
            .code,
        ErrorCode::PolicyDenied
    );
}

#[cfg(target_os = "linux")]
#[test]
fn without_delegation_falls_back_to_degraded_group() {
    let mut cleanup = Cleanup::new();
    let backend = PosixBackend::with_cgroup_parent(Duration::from_millis(50), None);
    let spawned = backend.spawn(&cleanup.request(&[])).unwrap();
    cleanup.track(&spawned.identity);
    cleanup.wait_records(1);
    assert!(matches!(
        spawned.boundary,
        BoundaryReference::ProcessGroup { .. }
    ));
    assert_ne!(spawned.boundary_quality, BoundaryQuality::Verified);
    backend
        .terminate(&spawned.boundary, &spawned.identity)
        .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn setsid_escape_never_claims_verified_group() {
    let mut cleanup = Cleanup::new();
    let backend = PosixBackend::with_cgroup_parent(Duration::from_millis(50), None);
    let binary = fixture().to_string_lossy().into_owned();
    let mut request = cleanup.request(&[]);
    request.argv = vec![
        "sh".into(),
        "-c".into(),
        "setsid \"$1\" & wait".into(),
        "sh".into(),
        binary,
    ];
    let spawned = backend.spawn(&request).unwrap();
    cleanup.track(&spawned.identity);
    cleanup.wait_records(1);
    assert_ne!(spawned.boundary_quality, BoundaryQuality::Verified);
    backend
        .terminate(&spawned.boundary, &spawned.identity)
        .unwrap();
    // 脫離的子程序只由本測試記錄的 PID／start time 回收。
}

#[cfg(target_os = "macos")]
#[test]
fn macos_group_always_reports_degraded() {
    let mut cleanup = Cleanup::new();
    let backend = PosixBackend::new(Duration::from_millis(50));
    let spawned = backend.spawn(&cleanup.request(&[])).unwrap();
    cleanup.track(&spawned.identity);
    cleanup.wait_records(1);
    assert_eq!(spawned.boundary_quality, BoundaryQuality::Degraded);
    backend
        .terminate(&spawned.boundary, &spawned.identity)
        .unwrap();
}
