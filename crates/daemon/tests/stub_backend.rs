use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_proc_core::{
    BoundaryQuality, BoundaryReference, ErrorCode, ExecutionDomain, ProcessBackend,
    ProcessIdentity, ProcessStatus, ProjectId, ServiceKey, SpawnRequest, SpawnedProcess,
};
use agent_proc_daemon::stub_backend::StubBackend;

/// 平行測試可能取得相同的時間戳，以序號確保暫存目錄名稱唯一。
static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct FixtureTest {
    backend: StubBackend,
    directory: PathBuf,
    processes: Vec<SpawnedProcess>,
}

impl FixtureTest {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "agent-proc-stub-{}-{stamp}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        let backend = StubBackend::new();
        Self {
            backend,
            directory,
            processes: Vec::new(),
        }
    }

    fn spawn(&mut self, args: &[&str]) -> SpawnedProcess {
        let mut argv = vec![fixture_binary().to_string_lossy().into_owned()];
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        let spawned = self
            .backend
            .spawn(&SpawnRequest {
                service_key: ServiceKey {
                    project: ProjectId(self.directory.to_string_lossy().into_owned()),
                    domain: ExecutionDomain("local".into()),
                    service_name: "fixture".into(),
                },
                argv,
                cwd: self.directory.to_string_lossy().into_owned(),
                log_path: self
                    .directory
                    .join("service.log")
                    .to_string_lossy()
                    .into_owned(),
            })
            .unwrap();
        self.processes.push(spawned.clone());
        spawned
    }

    fn until(&self, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "等待 fixture 逾時");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for FixtureTest {
    fn drop(&mut self) {
        for process in &self.processes {
            let _ = self.backend.terminate(&process.boundary, &process.identity);
        }
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn fixture_binary() -> PathBuf {
    let name = format!("agent-proc-fixture{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(name);
    if !path.exists() {
        let result = Command::new("cargo")
            .args(["build", "-p", "agent-proc-fixture"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .unwrap();
        assert!(result.success(), "fixture 編譯失敗");
    }
    path
}

#[test]
fn spawn_logs_inspect_identity_and_terminate() {
    let mut test = FixtureTest::new();
    assert_eq!(
        StubBackend::PERSISTENCE_WARNING,
        ErrorCode::PersistenceUnverified
    );
    let process = test.spawn(&["--continuous-output", "--", "a b", "繁體中文"]);
    assert_eq!(process.boundary_quality, BoundaryQuality::Unverified);
    assert!(matches!(process.boundary, BoundaryReference::Stub { .. }));
    test.until(|| {
        fs::read_to_string(test.directory.join("service.log")).is_ok_and(|log| {
            log.contains("\"argv\":[\"a b\",\"繁體中文\"]") && log.contains("tick ")
        })
    });
    assert_eq!(
        test.backend
            .inspect(&process.boundary, &process.identity)
            .unwrap(),
        ProcessStatus::Running
    );

    let reused_pid = ProcessIdentity {
        start_time: process.identity.start_time.saturating_add(1),
        ..process.identity.clone()
    };
    assert_ne!(
        test.backend
            .inspect(&process.boundary, &reused_pid)
            .unwrap(),
        ProcessStatus::Running
    );
    assert_eq!(
        test.backend
            .terminate(&process.boundary, &reused_pid)
            .unwrap_err()
            .code,
        ErrorCode::IdentityUnverified
    );
    let wrong_boundary = BoundaryReference::Stub {
        root_start_time: process.identity.start_time.saturating_add(1),
    };
    assert_eq!(
        test.backend
            .terminate(&wrong_boundary, &process.identity)
            .unwrap_err()
            .code,
        ErrorCode::IdentityUnverified
    );
    let foreign = StubBackend::new();
    assert_eq!(
        foreign
            .terminate(&process.boundary, &process.identity)
            .unwrap_err()
            .code,
        ErrorCode::PolicyDenied
    );
    assert_eq!(
        test.backend
            .inspect(&process.boundary, &process.identity)
            .unwrap(),
        ProcessStatus::Running
    );
    test.backend
        .terminate(&process.boundary, &process.identity)
        .unwrap();
    assert_eq!(
        test.backend
            .inspect(&process.boundary, &process.identity)
            .unwrap(),
        ProcessStatus::Stopped
    );

    let failed = test.spawn(&["--not-a-fixture-option"]);
    test.until(|| {
        test.backend
            .inspect(&failed.boundary, &failed.identity)
            .unwrap()
            == ProcessStatus::Stopped
    });
    assert!(
        fs::read_to_string(test.directory.join("service.log"))
            .unwrap()
            .contains("fixture 錯誤")
    );
}
