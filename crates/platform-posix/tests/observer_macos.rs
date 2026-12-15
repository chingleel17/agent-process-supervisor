#![cfg(target_os = "macos")]

use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use agent_proc_core::evidence::Evidence;
use agent_proc_platform_posix::observer::PosixObserver;

fn fixture() -> PathBuf {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY
        .get_or_init(|| {
            let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
            let status = Command::new("cargo")
                .args(["build", "-p", "agent-proc-fixture"])
                .current_dir(&root)
                .status()
                .expect("編譯 fixture");
            assert!(status.success());
            std::env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("target"))
                .join("debug/agent-proc-fixture")
        })
        .clone()
}

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn own_tcp_listeners_resolve_to_pid_and_local_address() {
    let ipv4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let ipv6 = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let expected = [ipv4.local_addr().unwrap(), ipv6.local_addr().unwrap()];
    let pid = std::process::id();
    let Evidence::Present(listeners) = PosixObserver.observe(pid).listeners else {
        panic!("無法盤點本程序的 listener");
    };
    for address in expected {
        assert!(
            listeners
                .iter()
                .any(|entry| entry.pid == pid && entry.address == address),
            "缺少 {address} 的 listener"
        );
    }
}

#[test]
fn fixture_argv_keeps_unicode_and_spaces_without_environment() {
    let binary = fixture(); // 計時從編譯完成後才開始。
    let cwd = std::env::temp_dir().canonicalize().unwrap();
    let child = Command::new(binary)
        .current_dir(&cwd)
        .args(["--", "has spaces", "繁體中文"])
        .env("AGENT_PROC_OBSERVER_ENV_ONLY", "not-an-argument")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut child = OwnedChild(child);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let evidence = PosixObserver.observe(child.0.id());
        if let Evidence::Present(argv) = evidence.argv {
            assert!(matches!(evidence.start_time, Evidence::Present(time) if time > 0));
            let Evidence::Present(actual_cwd) = evidence.cwd else {
                panic!("同使用者 fixture 的 cwd 不可讀")
            };
            assert_eq!(PathBuf::from(actual_cwd).canonicalize().unwrap(), cwd);
            assert_eq!(&argv[1..], &["--", "has spaces", "繁體中文"]);
            assert!(
                !argv
                    .iter()
                    .any(|arg| arg.contains("AGENT_PROC_OBSERVER_ENV_ONLY")
                        || arg.contains("not-an-argument"))
            );
            break;
        }
        assert!(child.0.try_wait().unwrap().is_none(), "fixture 過早退出");
        assert!(Instant::now() < deadline, "無法取得 fixture 的 argv");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn nonexistent_pid_reports_missing_evidence() {
    let evidence = PosixObserver.observe(i32::MAX as u32);
    assert!(matches!(evidence.argv, Evidence::Missing(_)));
    assert!(matches!(evidence.listeners, Evidence::Missing(_)));
}
