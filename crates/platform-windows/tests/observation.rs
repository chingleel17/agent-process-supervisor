#![cfg(windows)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use agent_proc_core::evidence::{Evidence, MissingReason};
use agent_proc_core::port_probe::PortProbe;
use agent_proc_platform_windows::observer::WindowsObserver;
use agent_proc_platform_windows::system::direct_child_ids;

struct Fixture(Child);

#[test]
fn retained_handle_for_exited_process_is_not_reported_as_alive() {
    let (mut fixture, _) = Fixture::start(&["--exit-after-secs", "0"]);
    let pid = fixture.0.id();
    fixture.0.wait().unwrap();
    // Child 仍持有程序 handle；GetProcessTimes 的建立時間可能仍讀得到。
    assert_eq!(
        WindowsObserver.observe(pid).start_time,
        Evidence::Missing(MissingReason::ProcessExited)
    );
}

impl Fixture {
    fn start(args: &[&str]) -> (Self, serde_json::Value) {
        let path = std::env::var_os("CARGO_BIN_EXE_agent-proc-fixture")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::current_exe()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("agent-proc-fixture.exe")
            });
        let mut child = Command::new(path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("啟動 fixture");
        let stdout = child.stdout.take().unwrap();
        let (send, recv) = mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            let _ = send.send(line);
        });
        let line = recv
            .recv_timeout(Duration::from_secs(5))
            .expect("fixture 啟動逾時");
        let startup = serde_json::from_str(&line).expect("fixture 啟動 JSON");
        (Self(child), startup)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn toolhelp_direct_child_and_live_parent_pid_agree_for_owned_fixture() {
    let (_fixture, startup) = Fixture::start(&["--exit-after-secs", "10"]);
    let pid = startup["pid"].as_u64().unwrap() as u32;
    assert!(direct_child_ids(std::process::id()).unwrap().contains(&pid));
    assert_eq!(WindowsObserver.parent_pid(pid).unwrap(), std::process::id());
}

#[test]
fn drift_to_next_port_and_pid_listener() {
    let (occupied, declared) = if let Ok(first) = TcpListener::bind((Ipv4Addr::LOCALHOST, 5173)) {
        if let Ok(next) = TcpListener::bind((Ipv4Addr::LOCALHOST, 5174)) {
            drop(next);
            (first, 5173)
        } else {
            drop(first);
            available_pair()
        }
    } else {
        available_pair()
    };
    let (_fixture, startup) =
        Fixture::start(&["--port", &declared.to_string(), "--drift", "--", "繁體中文"]);
    let pid = startup["pid"].as_u64().unwrap() as u32;
    // 平行測試可能搶走相鄰的臨時埠，因此只要求漂移到宣告埠之後、探測範圍內的埠。
    let actual = startup["actual_port"].as_u64().unwrap() as u16;
    assert!(actual > declared && actual <= declared.saturating_add(10));
    let probe = PortProbe::new(Duration::from_millis(100));
    let found = probe.scan(declared);
    assert!(
        found
            .iter()
            .any(|item| item.actual_port == actual && item.port_drifted)
    );
    let observed = WindowsObserver.observe(pid);
    assert!(matches!(observed.start_time, Evidence::Present(time) if time > 0));
    assert!(
        matches!(observed.argv, Evidence::Present(args) if args.iter().any(|arg| arg == "繁體中文"))
    );
    assert!(matches!(observed.cwd, Evidence::Present(cwd) if !cwd.is_empty()));
    assert!(matches!(observed.listeners, Evidence::Present(listeners)
        if listeners.iter().any(|listener| listener.pid == pid && listener.address.port() == actual)));
    assert!(
        matches!(WindowsObserver.listeners(), Evidence::Present(listeners)
        if listeners.iter().any(|listener| listener.pid == pid && listener.address.port() == actual))
    );
    drop(occupied);
}

fn available_pair() -> (TcpListener, u16) {
    for _ in 0..100 {
        let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = first.local_addr().unwrap().port();
        if port < u16::MAX
            && let Ok(next) = TcpListener::bind((Ipv4Addr::LOCALHOST, port + 1))
        {
            drop(next);
            return (first, port);
        }
    }
    panic!("找不到相鄰的可用測試埠")
}

#[test]
fn idle_has_no_listener() {
    let (_fixture, startup) = Fixture::start(&[]);
    let observed = WindowsObserver.observe(startup["pid"].as_u64().unwrap() as u32);
    assert_eq!(observed.listeners, Evidence::Present(Vec::new()));
}

#[test]
fn tcp_connection_does_not_prove_health_or_identity() {
    let (_fixture, startup) = Fixture::start(&["--port", "0", "--readiness-fail"]);
    let pid = startup["pid"].as_u64().unwrap() as u32;
    let port = startup["actual_port"].as_u64().unwrap() as u16;
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 503"));
    let observed = WindowsObserver.observe(pid);
    assert!(
        matches!(observed.listeners, Evidence::Present(listeners) if listeners.iter().any(|item| item.address.port() == port))
    );
    assert!(
        PortProbe::new(Duration::from_millis(100))
            .scan(port)
            .iter()
            .any(|item| item.actual_port == port)
    );
}

#[test]
fn ipv6_and_u16_boundary() {
    let (_fixture, startup) = Fixture::start(&["--ip", "6", "--port", "0"]);
    let pid = startup["pid"].as_u64().unwrap() as u32;
    let port = startup["actual_port"].as_u64().unwrap() as u16;
    assert!(
        PortProbe::new(Duration::from_millis(100))
            .scan(port)
            .iter()
            .any(|item| item.address.is_ipv6() && item.actual_port == port)
    );
    assert!(
        matches!(WindowsObserver.observe(pid).listeners, Evidence::Present(listeners)
        if listeners.iter().any(|item| item.address == SocketAddr::from((Ipv6Addr::LOCALHOST, port))))
    );
    let result = PortProbe::new(Duration::from_millis(20)).scan(65530);
    assert!(
        result
            .iter()
            .all(|item| (65530..=65535).contains(&item.actual_port))
    );
}

#[test]
fn inaccessible_process_has_missing_evidence() {
    let evidence = WindowsObserver.observe(u32::MAX);
    assert!(matches!(evidence.start_time, Evidence::Missing(_)));
    assert!(matches!(evidence.argv, Evidence::Missing(_)));
    assert!(matches!(evidence.cwd, Evidence::Missing(_)));
    assert_ne!(
        Evidence::<String>::Missing(MissingReason::AccessDenied),
        Evidence::Present(String::new())
    );
}
