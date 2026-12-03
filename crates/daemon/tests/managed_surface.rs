use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_proc_core::surface::{HostSurfaceProvider, OutputLimits, SurfaceKind};
use agent_proc_core::{
    BoundaryQuality, BoundaryReference, ExecutionDomain, OwnerStatus, Ownership, ProcessBackend,
    ProcessStatus, ProjectId, Readiness, ScopeId, ScopeSummary, ServiceKey, SpawnRequest,
    SpawnedProcess, SurfaceStatus,
};
use agent_proc_daemon::managed_surface::{MAX_OUTPUT_BYTES, ManagedSurface};
use agent_proc_daemon::stub_backend::StubBackend;

/// 平行測試可能取得相同的時間戳，以序號確保暫存目錄名稱唯一。
static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct FixtureTest {
    backend: Arc<StubBackend>,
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
            "agent-proc-managed-{}-{stamp}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        Self {
            backend: Arc::new(StubBackend::new()),
            directory,
            processes: Vec::new(),
        }
    }

    fn request(&self, args: &[&str]) -> SpawnRequest {
        let mut argv = vec![fixture_binary().to_string_lossy().into_owned()];
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        SpawnRequest {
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
        }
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
fn managed_is_always_available_and_client_exit_does_not_stop_fixture() {
    let mut test = FixtureTest::new();
    let provider = ManagedSurface::new(Arc::clone(&test.backend));
    let availability = provider.availability().unwrap();
    assert!(availability.available);
    assert_eq!(availability.reason, None);

    let request = test.request(&[]);
    let result = thread::spawn(move || provider.spawn(&request).unwrap())
        .join()
        .unwrap();
    test.processes.push(result.process.clone());
    assert_eq!(result.surface.kind, SurfaceKind::Managed);
    assert_eq!(result.surface.workspace_id, None);
    assert_eq!(result.surface.pane_id, None);
    assert_eq!(result.surface.boundary_quality, BoundaryQuality::Unverified);
    let spawned = result.process;
    let provider = ManagedSurface::new(Arc::clone(&test.backend));
    test.until(|| {
        provider
            .liveness(&spawned.boundary, &spawned.identity)
            .unwrap()
            == ProcessStatus::Running
            && test.directory.join("service.log").exists()
    });
    drop(provider);
    assert_eq!(
        test.backend
            .inspect(&spawned.boundary, &spawned.identity)
            .unwrap(),
        ProcessStatus::Running
    );

    let provider = ManagedSurface::new(Arc::clone(&test.backend));
    assert_eq!(
        provider
            .liveness(&spawned.boundary, &spawned.identity)
            .unwrap(),
        ProcessStatus::Running
    );
    provider
        .terminate(&spawned.boundary, &spawned.identity)
        .unwrap();
    assert_eq!(
        provider
            .liveness(&spawned.boundary, &spawned.identity)
            .unwrap(),
        ProcessStatus::Stopped
    );

    // 暫代邊界未驗證，不得因 provider 可終止同一實例的子程序就授權 stop。
    let mut scope = ScopeSummary {
        scope_id: ScopeId("fixture".into()),
        service_key: test.request(&[]).service_key,
        process_status: ProcessStatus::Stopped,
        owner_status: OwnerStatus::Ended,
        surface_status: SurfaceStatus::Active,
        readiness: Readiness::Unknown,
        host_surface: "managed".into(),
        ownership: Ownership::Managed,
        boundary_quality: spawned.boundary_quality,
        boundary_reference: Some(spawned.boundary),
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
    assert!(!scope.stoppable());
    scope.boundary_quality = BoundaryQuality::Verified;
    scope.boundary_reference = Some(BoundaryReference::WindowsJob {
        name: "verified-example".into(),
    });
    assert!(!scope.stoppable());
    scope.boundary_verified = true;
    assert!(scope.stoppable());
}

#[test]
fn reads_only_bounded_tail_of_large_fixture_log() {
    let mut test = FixtureTest::new();
    let provider = ManagedSurface::new(Arc::clone(&test.backend));
    let request = test.request(&[]);
    let spawned = provider.spawn(&request).unwrap().process;
    test.processes.push(spawned.clone());
    test.until(|| {
        provider
            .read_output(
                &request,
                OutputLimits {
                    max_lines: 10,
                    max_bytes: 4096,
                },
            )
            .is_ok_and(|snapshot| snapshot.text.contains("\"pid\""))
    });
    assert_eq!(
        provider
            .liveness(&spawned.boundary, &spawned.identity)
            .unwrap(),
        ProcessStatus::Running
    );

    let mut file = OpenOptions::new()
        .append(true)
        .open(&request.log_path)
        .unwrap();
    file.write_all(&vec![b'x'; 2 * 1024 * 1024]).unwrap();
    file.write_all(b"\ntail-one\ntail-two\n").unwrap();
    file.flush().unwrap();
    let lines = provider
        .read_output(
            &request,
            OutputLimits {
                max_lines: 2,
                max_bytes: usize::MAX,
            },
        )
        .unwrap();
    assert_eq!(lines.text, "tail-one\ntail-two\n");
    assert!(lines.truncated);
    let bytes = provider
        .read_output(
            &request,
            OutputLimits {
                max_lines: usize::MAX,
                max_bytes: 5,
            },
        )
        .unwrap();
    assert_eq!(bytes.text, "-two\n");
    assert!(bytes.truncated);
    let capped = provider
        .read_output(
            &request,
            OutputLimits {
                max_lines: usize::MAX,
                max_bytes: usize::MAX,
            },
        )
        .unwrap();
    assert!(capped.text.len() <= MAX_OUTPUT_BYTES);
    assert!(capped.text.ends_with("tail-two\n"));
    assert!(capped.truncated);

    file.write_all("中文字\n".as_bytes()).unwrap();
    file.flush().unwrap();
    let utf8 = provider
        .read_output(
            &request,
            OutputLimits {
                max_lines: 1,
                max_bytes: 7,
            },
        )
        .unwrap();
    assert!(utf8.text.len() <= 7);
    assert!(utf8.text.ends_with('\n'));
}
