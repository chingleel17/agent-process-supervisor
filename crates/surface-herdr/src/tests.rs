use super::*;

#[test]
fn isolated_session_metadata_requires_unique_running_non_default_entry() {
    let name = "aps-accept-test";
    let good = serde_json::json!({"sessions":[
        {"name":"default","default":true,"running":true,"socket_path":"other"},
        {"name":name,"default":false,"running":true,"socket_path":"isolated-endpoint"}
    ]});
    assert_eq!(
        parse_isolated_session_list(good.to_string().as_bytes(), name).unwrap(),
        "isolated-endpoint"
    );
    for bad in [
        serde_json::json!({"sessions":[{"name":name,"default":true,"running":true,"socket_path":"isolated-endpoint"}]}),
        serde_json::json!({"sessions":[{"name":name,"default":false,"running":false,"socket_path":"isolated-endpoint"}]}),
        serde_json::json!({"sessions":[{"name":name,"default":false,"running":true,"socket_path":"isolated-endpoint"},
            {"name":name,"default":false,"running":true,"socket_path":"other"}]}),
    ] {
        assert!(parse_isolated_session_list(bad.to_string().as_bytes(), name).is_err());
    }
}
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

struct FakeClock {
    start: Instant,
    elapsed: AtomicU64,
}
impl FakeClock {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            elapsed: AtomicU64::new(0),
        }
    }
    fn advance(&self, ms: u64) {
        self.elapsed.fetch_add(ms, Ordering::SeqCst);
    }
}
impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.start + Duration::from_millis(self.elapsed.load(Ordering::SeqCst))
    }
}

struct Ready(bool);
impl AdapterReadiness for Ready {
    fn ready(&self) -> bool {
        self.0
    }
}

struct FakeResolver {
    calls: AtomicUsize,
    endpoint: Result<String, ProbeError>,
    delay_ms: u64,
    clock: Arc<FakeClock>,
}
impl EndpointResolver for FakeResolver {
    fn resolve(
        &self,
        target: &HerdrTarget,
        _: Instant,
        _: &dyn Clock,
    ) -> Result<String, ProbeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.clock.advance(self.delay_ms);
        if let HerdrTarget::Endpoint(endpoint) = target {
            return Ok(endpoint.clone());
        }
        self.endpoint.clone()
    }
}

type ResponseFn = dyn Fn(usize, &str, &[u8]) -> Result<Vec<u8>, ProbeError> + Send + Sync;

struct FakeTransport {
    calls: AtomicUsize,
    clock: Arc<FakeClock>,
    delay_ms: u64,
    response: Box<ResponseFn>,
}
impl Transport for FakeTransport {
    fn exchange(
        &self,
        endpoint: &str,
        request: &[u8],
        _: Instant,
        _: &dyn Clock,
    ) -> Result<Vec<u8>, ProbeError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.clock.advance(self.delay_ms);
        (self.response)(call, endpoint, request)
    }
}

fn reply(call: usize) -> Vec<u8> {
    if call == 0 {
        b"{\"id\":\"probe:ping\",\"result\":{\"type\":\"pong\",\"extra\":42}}\n".to_vec()
    } else {
        b"{\"id\":\"probe:snapshot\",\"result\":{\"type\":\"session_snapshot\",\"snapshot\":{\"version\":\"preview\",\"protocol\":22},\"extra\":true}}\n".to_vec()
    }
}

fn fixture(
    response: impl Fn(usize, &str, &[u8]) -> Result<Vec<u8>, ProbeError> + Send + Sync + 'static,
    resolver_delay: u64,
    transport_delay: u64,
    ready: bool,
) -> (HerdrProbe, Arc<FakeResolver>, Arc<FakeTransport>) {
    let clock = Arc::new(FakeClock::new());
    let resolver = Arc::new(FakeResolver {
        calls: AtomicUsize::new(0),
        endpoint: Ok("private-endpoint".into()),
        delay_ms: resolver_delay,
        clock: Arc::clone(&clock),
    });
    let transport = Arc::new(FakeTransport {
        calls: AtomicUsize::new(0),
        clock: Arc::clone(&clock),
        delay_ms: transport_delay,
        response: Box::new(response),
    });
    (
        HerdrProbe::new(
            resolver.clone(),
            transport.clone(),
            clock,
            Arc::new(Ready(ready)),
        ),
        resolver,
        transport,
    )
}

#[test]
fn successful_probe_keeps_pending_adapter_unavailable() {
    let (probe, resolver, transport) = fixture(
        |call, endpoint, request| {
            assert_eq!(endpoint, "explicit-endpoint");
            let value: Value = serde_json::from_slice(request).unwrap();
            assert!(request.ends_with(b"\n"));
            assert_eq!(
                value["method"],
                if call == 0 {
                    "ping"
                } else {
                    "session.snapshot"
                }
            );
            assert!(value["id"].is_string());
            Ok(reply(call))
        },
        0,
        0,
        false,
    );
    let report = probe.probe(&HerdrTarget::Endpoint("explicit-endpoint".into()));
    assert_eq!(report.result.unwrap().protocol, 22);
    assert!(!report.availability.available);
    assert!(
        report
            .availability
            .reason
            .unwrap()
            .starts_with("provider_not_ready")
    );
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn ready_adapter_and_session_target_are_independent() {
    let (probe, _, transport) = fixture(
        |call, endpoint, _| {
            assert_eq!(endpoint, "private-endpoint");
            Ok(reply(call))
        },
        0,
        0,
        true,
    );
    let report = probe.probe(&HerdrTarget::Session("selected".into()));
    assert!(report.availability.available);
    assert_eq!(report.result.unwrap().version, "preview");
    assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn consecutive_completed_probes_never_report_busy() {
    let (probe, resolver, transport) = fixture(|call, _, _| Ok(reply(call % 2)), 0, 0, true);
    for attempt in 0..1_000 {
        let report = probe.probe(&HerdrTarget::Default);
        assert_eq!(
            report.result,
            Ok(ProbeSuccess {
                version: "preview".into(),
                protocol: 22,
            }),
            "第 {attempt} 次已完成探測後不應回報繁忙"
        );
    }
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1_000);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 2_000);
}

#[test]
fn unavailable_and_permission_denied_are_redacted() {
    for error in [ProbeError::NotFound, ProbeError::PermissionDenied] {
        let (probe, _, transport) = fixture(move |_, _, _| Err(error), 0, 0, true);
        let report = probe.probe(&HerdrTarget::Default);
        assert_eq!(report.result, Err(error));
        assert!(!report.availability.available);
        let reason = report.availability.reason.unwrap();
        assert!(reason.contains(':'));
        assert!(!reason.contains("private-endpoint"));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn wrong_id_envelope_and_unsupported_method_are_rejected() {
    let cases = [
        (
            b"{\"id\":\"wrong\",\"result\":{\"type\":\"pong\"}}\n".to_vec(),
            ProbeError::InvalidResponse,
        ),
        (
            b"{\"id\":\"probe:ping\",\"error\":{\"code\":\"unsupported_method\"}}\n".to_vec(),
            ProbeError::Incompatible,
        ),
        (
            b"{\"id\":\"probe:ping\",\"result\":{\"type\":\"other\"}}\n".to_vec(),
            ProbeError::Incompatible,
        ),
    ];
    for (bytes, expected) in cases {
        let (probe, _, _) = fixture(move |_, _, _| Ok(bytes.clone()), 0, 0, true);
        assert_eq!(probe.probe(&HerdrTarget::Default).result, Err(expected));
    }
    let (probe, _, _) = fixture(
        |call, _, _| {
            if call == 0 {
                Ok(reply(call))
            } else {
                Ok(b"{\"id\":\"probe:snapshot\",\"result\":{\"type\":\"session_snapshot\",\"version\":\"wrong-level\"}}\n".to_vec())
            }
        },
        0,
        0,
        true,
    );
    assert_eq!(
        probe.probe(&HerdrTarget::Default).result,
        Err(ProbeError::Incompatible)
    );
}

#[test]
fn malformed_utf8_json_truncated_and_oversized_lines_are_rejected() {
    for bytes in [vec![0xff, b'\n'], b"not json\n".to_vec(), b"{}".to_vec()] {
        let (probe, _, _) = fixture(move |_, _, _| Ok(bytes.clone()), 0, 0, true);
        assert_eq!(
            probe.probe(&HerdrTarget::Default).result,
            Err(ProbeError::InvalidResponse)
        );
    }
    let (probe, _, _) = fixture(
        |_, _, _| Ok(vec![b'x'; MAX_HERDR_LINE_BYTES + 1]),
        0,
        0,
        true,
    );
    assert_eq!(
        probe.probe(&HerdrTarget::Default).result,
        Err(ProbeError::ResponseTooLarge)
    );
}

#[test]
fn shared_deadline_stops_after_discovery_and_first_exchange_delays() {
    let (probe, _, transport) = fixture(|call, _, _| Ok(reply(call)), 200, 300, true);
    assert_eq!(
        probe.probe(&HerdrTarget::Default).result,
        Err(ProbeError::Timeout)
    );
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn connect_write_read_delays_share_one_500ms_deadline() {
    let clock = Arc::new(FakeClock::new());
    let resolver = Arc::new(FakeResolver {
        calls: AtomicUsize::new(0),
        endpoint: Ok("isolated".into()),
        delay_ms: 30,
        clock: clock.clone(),
    });
    struct StagedTransport(Arc<FakeClock>, AtomicUsize);
    impl Transport for StagedTransport {
        fn exchange(
            &self,
            _: &str,
            _: &[u8],
            deadline: Instant,
            clock: &dyn Clock,
        ) -> Result<Vec<u8>, ProbeError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            for delay in [170, 160, 150] {
                if clock.now() >= deadline {
                    return Err(ProbeError::Timeout);
                }
                self.0.advance(delay);
            }
            Ok(reply(0))
        }
    }
    let transport = Arc::new(StagedTransport(clock.clone(), AtomicUsize::new(0)));
    let probe = HerdrProbe::new(resolver, transport.clone(), clock, Arc::new(Ready(true)));
    assert_eq!(
        probe.probe(&HerdrTarget::Default).result,
        Err(ProbeError::Timeout)
    );
    assert_eq!(transport.1.load(Ordering::SeqCst), 1);
}

#[test]
fn delayed_transport_has_single_pending_slot_and_recovers() {
    let (probe, _, transport) = fixture(
        |call, _, _| {
            if call == 0 {
                std::thread::sleep(Duration::from_millis(650));
            }
            Ok(reply(call % 2))
        },
        0,
        0,
        true,
    );
    assert_eq!(
        probe.probe(&HerdrTarget::Default).result,
        Err(ProbeError::Timeout)
    );
    for _ in 0..4 {
        assert_eq!(
            probe.probe(&HerdrTarget::Default).result,
            Err(ProbeError::Busy)
        );
    }
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    std::thread::sleep(Duration::from_millis(180));
    assert!(probe.probe(&HerdrTarget::Default).result.is_ok());
}

#[test]
fn concurrent_probe_reports_busy_without_waiting_for_first_deadline() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let entered_tx = Mutex::new(Some(entered_tx));
    let (probe, _, _) = fixture(
        move |call, _, _| {
            if call == 0 {
                entered_tx.lock().unwrap().take().unwrap().send(()).unwrap();
                std::thread::sleep(Duration::from_millis(600));
            }
            Ok(reply(call % 2))
        },
        0,
        0,
        true,
    );
    let probe = Arc::new(probe);
    let first = Arc::clone(&probe);
    let worker = std::thread::spawn(move || first.probe(&HerdrTarget::Default));
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let start = Instant::now();
    assert_eq!(
        probe.probe(&HerdrTarget::Default).result,
        Err(ProbeError::Busy)
    );
    assert!(start.elapsed() < Duration::from_millis(100));
    assert_eq!(worker.join().unwrap().result, Err(ProbeError::Timeout));
}

#[test]
fn resolver_failure_never_connects_elsewhere() {
    let clock = Arc::new(FakeClock::new());
    let resolver = Arc::new(FakeResolver {
        calls: AtomicUsize::new(0),
        endpoint: Err(ProbeError::NotFound),
        delay_ms: 0,
        clock: clock.clone(),
    });
    let transport = Arc::new(FakeTransport {
        calls: AtomicUsize::new(0),
        clock: clock.clone(),
        delay_ms: 0,
        response: Box::new(|_, _, _| Ok(reply(0))),
    });
    let probe = HerdrProbe::new(resolver, transport.clone(), clock, Arc::new(Ready(true)));
    assert_eq!(
        probe.probe(&HerdrTarget::Session("missing".into())).result,
        Err(ProbeError::NotFound)
    );
    assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn session_list_selects_explicit_or_default_without_fallback() {
    let list = br#"{"sessions":[{"name":"other","default":true,"socket_path":"default-pipe"},{"name":"selected","default":false,"socket_path":"selected-pipe"}]}"#;
    assert_eq!(
        parse_session_list(list, &HerdrTarget::Session("selected".into())).unwrap(),
        "selected-pipe"
    );
    assert_eq!(
        parse_session_list(list, &HerdrTarget::Default).unwrap(),
        "default-pipe"
    );
    assert_eq!(
        parse_session_list(list, &HerdrTarget::Session("missing".into())),
        Err(ProbeError::NotFound)
    );
    assert_eq!(
        parse_session_list(
            b"{\"sessions\":[{\"name\":\"selected\"}]}",
            &HerdrTarget::Session("selected".into())
        ),
        Err(ProbeError::NotFound)
    );
    assert_eq!(
        parse_session_list(b"not json", &HerdrTarget::Default),
        Err(ProbeError::Discovery)
    );
}

#[test]
fn discovery_missing_or_timed_out_never_starts_transport() {
    for failure in [
        ProbeError::CliNotFound,
        ProbeError::NotFound,
        ProbeError::Timeout,
        ProbeError::Discovery,
    ] {
        let clock = Arc::new(FakeClock::new());
        let resolver = Arc::new(FakeResolver {
            calls: AtomicUsize::new(0),
            endpoint: Err(failure),
            delay_ms: 0,
            clock: clock.clone(),
        });
        let transport = Arc::new(FakeTransport {
            calls: AtomicUsize::new(0),
            clock: clock.clone(),
            delay_ms: 0,
            response: Box::new(|_, _, _| Ok(reply(0))),
        });
        let probe = HerdrProbe::new(resolver, transport.clone(), clock, Arc::new(Ready(true)));
        assert_eq!(probe.probe(&HerdrTarget::Default).result, Err(failure));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn missing_cli_has_distinct_redacted_reason() {
    assert_eq!(
        classify_cli_spawn(&std::io::Error::from(std::io::ErrorKind::NotFound)),
        ProbeError::CliNotFound
    );
    assert_eq!(
        ProbeError::CliNotFound.reason(),
        "cli_not_found: 找不到 Herdr CLI，無法解析 session"
    );
    let clock = Arc::new(FakeClock::new());
    let resolver = Arc::new(FakeResolver {
        calls: AtomicUsize::new(0),
        endpoint: Err(ProbeError::CliNotFound),
        delay_ms: 0,
        clock: clock.clone(),
    });
    let transport = Arc::new(FakeTransport {
        calls: AtomicUsize::new(0),
        clock: clock.clone(),
        delay_ms: 0,
        response: Box::new(|_, _, _| unreachable!()),
    });
    let probe = HerdrProbe::new(resolver, transport.clone(), clock, Arc::new(Ready(true)));
    let report = probe.probe(&HerdrTarget::Default);
    assert_eq!(report.result, Err(ProbeError::CliNotFound));
    assert!(
        report
            .availability
            .reason
            .unwrap()
            .starts_with("cli_not_found:")
    );
    assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
}

#[cfg(unix)]
mod socket {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TestSocket(PathBuf);
    impl TestSocket {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!(
                "aps-herdr-probe-{}-{}.sock",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            )))
        }

        fn endpoint(&self) -> String {
            self.0.to_str().unwrap().to_owned()
        }
    }
    impl Drop for TestSocket {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn server(socket: &TestSocket, respond: bool) -> std::thread::JoinHandle<()> {
        let listener = UnixListener::bind(&socket.0).unwrap();
        std::thread::spawn(move || {
            for call in 0..if respond { 2 } else { 1 } {
                let (mut peer, _) = listener.accept().unwrap();
                let mut byte = [0u8];
                loop {
                    peer.read_exact(&mut byte).unwrap();
                    if byte[0] == b'\n' {
                        break;
                    }
                }
                if !respond {
                    std::thread::sleep(Duration::from_millis(600));
                    return;
                }
                let response = reply(call);
                peer.write_all(&response[..12]).unwrap();
                std::thread::sleep(Duration::from_millis(2));
                peer.write_all(&response[12..]).unwrap();
            }
        })
    }

    #[test]
    fn native_socket_available_with_segmented_response_and_missing_endpoint() {
        let socket = TestSocket::new();
        let peer = server(&socket, true);
        let probe = HerdrProbe::native();
        let report = probe.probe(&HerdrTarget::Endpoint(socket.endpoint()));
        assert!(report.result.is_ok(), "{:?}", report.result);
        assert!(!report.availability.available);
        peer.join().unwrap();

        let missing = TestSocket::new();
        assert_eq!(
            HerdrProbe::native()
                .probe(&HerdrTarget::Endpoint(missing.endpoint()))
                .result,
            Err(ProbeError::NotFound)
        );
    }

    #[test]
    fn native_socket_unresponsive_peer_times_out_then_recovers() {
        let socket = TestSocket::new();
        let peer = server(&socket, false);
        let probe = HerdrProbe::native();
        assert_eq!(
            probe
                .probe(&HerdrTarget::Endpoint(socket.endpoint()))
                .result,
            Err(ProbeError::Timeout)
        );
        peer.join().unwrap();
        std::fs::remove_file(&socket.0).unwrap();

        let peer = server(&socket, true);
        let mut recovered = false;
        for _ in 0..30 {
            match probe
                .probe(&HerdrTarget::Endpoint(socket.endpoint()))
                .result
            {
                Ok(_) => {
                    recovered = true;
                    break;
                }
                Err(ProbeError::Busy) => std::thread::sleep(Duration::from_millis(10)),
                other => panic!("unexpected: {other:?}"),
            }
        }
        assert!(recovered);
        peer.join().unwrap();
    }
}

#[cfg(windows)]
mod pipe {
    use super::*;
    use std::io::{Read, Write};
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    fn name() -> String {
        format!(
            r"\\.\pipe\aps-herdr-probe-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        )
    }
    fn server(path: String, respond: bool) -> std::thread::JoinHandle<()> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
            let instances: Vec<_> = (0..if respond { 2 } else { 1 })
                .map(|_| {
                    let pipe = unsafe {
                        CreateNamedPipeW(
                            wide.as_ptr(),
                            PIPE_ACCESS_DUPLEX,
                            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                            2,
                            4096,
                            4096,
                            0,
                            std::ptr::null(),
                        )
                    };
                    assert_ne!(pipe, INVALID_HANDLE_VALUE);
                    pipe
                })
                .collect();
            ready_tx.send(()).unwrap();
            for (call, pipe) in instances.into_iter().enumerate() {
                let connected = unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) };
                assert!(connected != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED);
                let mut file = unsafe { std::fs::File::from_raw_handle(pipe) };
                let mut bytes = Vec::new();
                loop {
                    let mut byte = [0];
                    if file.read(&mut byte).unwrap_or(0) == 0 {
                        return;
                    }
                    bytes.push(byte[0]);
                    if byte[0] == b'\n' {
                        break;
                    }
                }
                if !respond {
                    std::thread::sleep(Duration::from_millis(600));
                    return;
                }
                let response = reply(call);
                file.write_all(&response[..12]).unwrap();
                std::thread::sleep(Duration::from_millis(2));
                file.write_all(&response[12..]).unwrap();
            }
        });
        ready_rx.recv().unwrap();
        thread
    }

    #[test]
    fn native_pipe_available_and_missing_endpoint() {
        let endpoint = name();
        let peer = server(endpoint.clone(), true);
        let probe = HerdrProbe::native();
        let report = probe.probe(&HerdrTarget::Endpoint(endpoint));
        assert!(report.result.is_ok(), "{:?}", report.result);
        assert!(!report.availability.available);
        peer.join().unwrap();
        assert_eq!(
            probe.probe(&HerdrTarget::Endpoint(name())).result,
            Err(ProbeError::NotFound)
        );
    }

    #[test]
    fn native_pipe_unresponsive_peer_cancel_then_recovers() {
        let endpoint = name();
        let peer = server(endpoint.clone(), false);
        let probe = HerdrProbe::native();
        assert_eq!(
            probe.probe(&HerdrTarget::Endpoint(endpoint.clone())).result,
            Err(ProbeError::Timeout)
        );
        peer.join().unwrap();
        // 上一次取消完成後才可接受同一個 probe 的新請求。
        let peer = server(endpoint.clone(), true);
        let mut recovered = false;
        for _ in 0..30 {
            match probe.probe(&HerdrTarget::Endpoint(endpoint.clone())).result {
                Ok(_) => {
                    recovered = true;
                    break;
                }
                Err(ProbeError::Busy) => std::thread::sleep(Duration::from_millis(10)),
                other => panic!("unexpected: {other:?}"),
            }
        }
        assert!(recovered);
        peer.join().unwrap();
    }
}
