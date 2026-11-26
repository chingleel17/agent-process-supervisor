//! 前景工作階段：沿用既有 IPC 操作與程序停止規則。

use std::io::{self, Write};
use std::sync::mpsc;
#[cfg(windows)]
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use agent_proc_core::protocol::{
    DEFAULT_LOG_BYTES, DEFAULT_LOG_LINES, InspectRequest, LogsRequest, Request, Response,
    ScopeTarget,
};
use agent_proc_core::types::{EnsureResult, Ownership, ProcessStatus, ScopeId};
use agent_proc_daemon::ipc::{self, Endpoint};

#[cfg(unix)]
use agent_proc_platform_posix::interrupt;
#[cfg(windows)]
use agent_proc_platform_windows::interrupt;

use super::{
    CliError, FOLLOW_INTERVAL, ListOptions, ended_status, enum_name, herdr_log_batch,
    managed_log_batch, render, start, stop_request, unexpected_reply,
};

const STATUS_INTERVAL: Duration = Duration::from_secs(1);
const IPC_FAILURE_LIMIT: Duration = Duration::from_secs(5);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq)]
enum Exit {
    Stopped,
    StopFailed,
    ServiceEnded,
    Observed,
    DaemonUnavailable,
}

impl Exit {
    fn code(self) -> i32 {
        match self {
            Self::Stopped => 0,
            Self::StopFailed | Self::ServiceEnded | Self::Observed | Self::DaemonUnavailable => 1,
        }
    }
}

trait Runtime {
    fn call(&mut self, request: Request) -> io::Result<Response>;
    fn now(&self) -> Instant;
    fn sleep(&mut self, duration: Duration);
    fn stop(&mut self, request: Request, on_wait: impl FnMut()) -> io::Result<Response>;
}

trait Signals {
    fn take_interrupt(&self) -> bool;
    fn claim(&self) -> Option<impl Sized + '_>;
    fn closing(&self) -> bool {
        false
    }
    fn close_result(&self) -> Option<io::Result<Response>> {
        None
    }
}

struct PlatformSignals {
    guard: interrupt::InterruptGuard,
    #[cfg(windows)]
    closing: Arc<AtomicBool>,
    #[cfg(windows)]
    close_result: mpsc::Receiver<io::Result<Response>>,
}

impl Signals for PlatformSignals {
    fn take_interrupt(&self) -> bool {
        self.guard.take_interrupt()
    }
    fn claim(&self) -> Option<impl Sized + '_> {
        self.guard.try_begin_stop()
    }

    #[cfg(windows)]
    fn closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    #[cfg(windows)]
    fn close_result(&self) -> Option<io::Result<Response>> {
        self.close_result.try_recv().ok()
    }
}

struct IpcRuntime(Endpoint);

fn call(endpoint: &Endpoint, request: Request) -> io::Result<Response> {
    ipc::call(endpoint, ipc::PROTOCOL_VERSION, request)
}

impl Runtime for IpcRuntime {
    fn call(&mut self, request: Request) -> io::Result<Response> {
        call(&self.0, request)
    }
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&mut self, duration: Duration) {
        thread::sleep(duration);
    }

    fn stop(&mut self, request: Request, mut on_wait: impl FnMut()) -> io::Result<Response> {
        thread::scope(|scope| {
            let (send, receive) = mpsc::sync_channel(1);
            let endpoint = &self.0;
            scope.spawn(move || {
                let _ = send.send(call(endpoint, request));
            });
            loop {
                let result = receive.recv_timeout(STOP_POLL_INTERVAL);
                on_wait();
                match result {
                    Ok(result) => return result,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(io::Error::other("停止請求未取得回應"));
                    }
                }
            }
        })
    }
}

pub(super) fn execute(endpoint: Endpoint, request: Request) -> Result<i32, CliError> {
    #[cfg(windows)]
    let (signals, ready) = {
        let known = Arc::new(OnceLock::<ScopeId>::new());
        let closing = Arc::new(AtomicBool::new(false));
        let (send, receive) = mpsc::sync_channel(1);
        let guard = interrupt::install({
            let known = known.clone();
            let closing = closing.clone();
            let endpoint = endpoint.clone();
            move || {
                closing.store(true, Ordering::Release);
                if let Some(scope_id) = known.get() {
                    let result = call(
                        &endpoint,
                        stop_request(
                            ScopeTarget::Id {
                                scope_id: scope_id.clone(),
                            },
                            false,
                        ),
                    );
                    let _ = send.try_send(result);
                } else {
                    let _ = send.try_send(Err(io::Error::other("關閉時尚未取得服務識別")));
                }
            }
        })?;
        (
            PlatformSignals {
                guard,
                closing,
                close_result: receive,
            },
            move |id: &ScopeId| {
                let _ = known.set(id.clone());
            },
        )
    };
    #[cfg(unix)]
    let (signals, ready) = (
        PlatformSignals {
            guard: interrupt::install()?,
        },
        |_: &ScopeId| (),
    );

    start(&endpoint)?;
    session(
        &mut IpcRuntime(endpoint),
        &signals,
        request,
        ready,
        &mut io::stdout(),
    )
    .map(Exit::code)
}

fn session(
    runtime: &mut impl Runtime,
    signals: &impl Signals,
    request: Request,
    ready: impl FnOnce(&ScopeId),
    output: &mut impl Write,
) -> Result<Exit, CliError> {
    let response = runtime.call(request)?;
    let Response::Ensure(result) = &response else {
        return unexpected_reply(response);
    };
    let scope = result.scope.clone();
    if result.result == EnsureResult::PortConflict {
        render(response, false, ListOptions::default())?;
        return unexpected_reply(Response::error(
            agent_proc_core::error::ErrorCode::PortConflict,
            "服務埠號衝突，無法進入前景模式",
        ));
    }
    if scope.ownership == Ownership::Observed {
        render(response, false, ListOptions::default())?;
        eprintln!("外部服務無法由前景模式接管，服務會繼續執行");
        return Ok(Exit::Observed);
    }
    ready(&scope.scope_id);
    render(response, false, ListOptions::default())?;

    let herdr = scope.host_surface == "herdr";
    if herdr {
        eprintln!("Herdr pane 日誌 best-effort 追蹤；快照可能漏行或重複");
    }
    let mut request = LogsRequest {
        target: ScopeTarget::Id {
            scope_id: scope.scope_id,
        },
        max_lines: DEFAULT_LOG_LINES,
        max_bytes: DEFAULT_LOG_BYTES,
        after_offset: None,
        follow: !herdr,
    };
    let mut previous = String::new();
    let mut last_status = runtime.now();
    let mut ended = None;
    let mut outage = None;
    loop {
        if let Some(exit) = handle_interrupt(runtime, signals, &request.target)? {
            return Ok(exit);
        }
        if let Some(since) = outage
            && runtime.now().duration_since(since) >= IPC_FAILURE_LIMIT
        {
            eprintln!("與 daemon 的連線已中斷，結束前景模式");
            return Ok(Exit::DaemonUnavailable);
        }
        let attempt = runtime.now();
        if ended.is_none() && attempt.duration_since(last_status) >= STATUS_INTERVAL {
            match inspect(runtime, &request.target) {
                Ok(status) => {
                    outage = None;
                    last_status = runtime.now();
                    ended = ended_status(status).then_some(status);
                }
                Err(CheckError::Ipc) => {
                    outage.get_or_insert(attempt);
                    runtime.sleep(FOLLOW_INTERVAL);
                    continue;
                }
                Err(CheckError::Reply(error)) => return Err(error),
            }
        }
        if let Some(exit) = handle_interrupt(runtime, signals, &request.target)? {
            return Ok(exit);
        }
        if herdr && let Some(status) = ended {
            // 程序身分消失後，daemon 不再允許讀取 Herdr pane。
            return Ok(service_ended(status));
        }
        let attempt = runtime.now();
        let response = match runtime.call(Request::Logs(request.clone())) {
            Ok(response) => {
                outage = None;
                response
            }
            Err(_) => {
                outage.get_or_insert(attempt);
                runtime.sleep(FOLLOW_INTERVAL);
                continue;
            }
        };
        if let Some(exit) = handle_interrupt(runtime, signals, &request.target)? {
            return Ok(exit);
        }
        if herdr {
            if matches!(&response, Response::Error { .. })
                && let Ok(status) = inspect(runtime, &request.target)
                && ended_status(status)
            {
                return Ok(service_ended(status));
            }
            if !herdr_log_batch(response, &mut previous, output)? {
                return stop(runtime, signals, &request.target);
            }
        } else {
            match managed_log_batch(response, &mut request, output)? {
                None => return stop(runtime, signals, &request.target),
                Some(false) if ended.is_some() => return Ok(service_ended(ended.unwrap())),
                Some(_) => {}
            }
        }
        runtime.sleep(FOLLOW_INTERVAL);
    }
}

enum CheckError {
    Ipc,
    Reply(CliError),
}

fn inspect(runtime: &mut impl Runtime, target: &ScopeTarget) -> Result<ProcessStatus, CheckError> {
    match runtime
        .call(Request::Inspect(InspectRequest {
            target: target.clone(),
            refresh: true,
            skip_readiness: true,
        }))
        .map_err(|_| CheckError::Ipc)?
    {
        Response::Inspect(detail) => Ok(detail.summary.process_status),
        response => unexpected_reply(response).map_err(CheckError::Reply),
    }
}

fn service_ended(status: ProcessStatus) -> Exit {
    eprintln!("服務已結束，最後狀態：{}", enum_name(&status));
    Exit::ServiceEnded
}

fn handle_interrupt(
    runtime: &mut impl Runtime,
    signals: &impl Signals,
    target: &ScopeTarget,
) -> Result<Option<Exit>, CliError> {
    if signals.take_interrupt() || signals.closing() {
        stop(runtime, signals, target).map(Some)
    } else {
        Ok(None)
    }
}

fn stop(
    runtime: &mut impl Runtime,
    signals: &impl Signals,
    target: &ScopeTarget,
) -> Result<Exit, CliError> {
    let mut repeated_interrupt = || {
        if signals.take_interrupt() {
            eprintln!("停止進行中");
        }
    };
    let response = if let Some(_claim) = signals.claim() {
        runtime.stop(stop_request(target.clone(), false), &mut repeated_interrupt)
    } else {
        // Windows 的關閉回呼已取得資格；本執行緒只等結果，不再送請求。
        loop {
            if let Some(result) = signals.close_result() {
                break result;
            }
            repeated_interrupt();
            runtime.sleep(STOP_POLL_INTERVAL);
        }
    };
    let response = response?;
    let Response::Stop(result) = &response else {
        return unexpected_reply(response);
    };
    let success = result.cleanup.complete && result.error.is_none();
    render(response, false, ListOptions::default())?;
    Ok(if success {
        Exit::Stopped
    } else {
        Exit::StopFailed
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_proc_core::protocol::{CleanupReport, LogSource, ScopeDetail, StopResponse};
    use agent_proc_core::types::EnsureResponse;
    use std::cell::Cell;
    use std::collections::VecDeque;

    fn scope(status: &str, ownership: &str) -> serde_json::Value {
        serde_json::json!({
            "scope_id":"scope-test", "service_key":{"project":"project","domain":"local","service_name":"web"},
            "process_status":status,"owner_status":"ACTIVE","surface_status":"ACTIVE","readiness":"READY",
            "host_surface":"managed","ownership":ownership,"boundary_quality":"UNVERIFIED","boundary_verified":false,
            "port_drifted":false
        })
    }

    fn ensured(ownership: &str) -> Response {
        Response::Ensure(Box::new(EnsureResponse {
            scope: serde_json::from_value(scope("RUNNING", ownership)).unwrap(),
            result: EnsureResult::ReusedExisting,
            started_new_process: false,
            readiness_pending: false,
            surface_fallback_reason: None,
        }))
    }

    fn stopped(complete: bool) -> Response {
        Response::Stop(Box::new(StopResponse {
            scope: serde_json::from_value(scope("STOPPED", "MANAGED")).unwrap(),
            dry_run: false,
            source: agent_proc_core::protocol::CallerSource::Cli,
            argv: vec![],
            cwd: None,
            root_pid: None,
            members: vec![],
            pane_candidate: None,
            unstoppable_reason: None,
            cleanup: CleanupReport {
                attempts: 1,
                complete,
                remaining: vec![],
                errors: vec![],
            },
            error: None,
        }))
    }

    fn logs(text: &str, next_offset: u64, truncated: bool) -> Response {
        Response::Logs {
            text: text.into(),
            truncated,
            source: Some(LogSource::Managed),
            next_offset: Some(next_offset),
            reset: false,
        }
    }

    struct Fake {
        start: Instant,
        elapsed: Duration,
        replies: VecDeque<Response>,
        requests: Vec<Request>,
    }

    impl Fake {
        fn new(replies: impl IntoIterator<Item = Response>) -> Self {
            Self {
                start: Instant::now(),
                elapsed: Duration::ZERO,
                replies: replies.into_iter().collect(),
                requests: vec![],
            }
        }
    }

    impl Runtime for Fake {
        fn call(&mut self, request: Request) -> io::Result<Response> {
            self.requests.push(request);
            self.replies
                .pop_front()
                .ok_or_else(|| io::ErrorKind::BrokenPipe.into())
        }
        fn now(&self) -> Instant {
            self.start + self.elapsed
        }
        fn sleep(&mut self, duration: Duration) {
            self.elapsed += duration;
        }
        fn stop(&mut self, request: Request, mut on_wait: impl FnMut()) -> io::Result<Response> {
            on_wait();
            on_wait();
            self.call(request)
        }
    }

    #[derive(Default)]
    struct FakeSignals {
        pending: Cell<u8>,
        claimed: Cell<bool>,
    }
    impl Signals for FakeSignals {
        fn take_interrupt(&self) -> bool {
            let count = self.pending.get();
            self.pending.set(count.saturating_sub(1));
            count != 0
        }
        fn claim(&self) -> Option<impl Sized + '_> {
            (!self.claimed.replace(true)).then_some(())
        }
    }

    #[test]
    fn reused_scope_streams_and_drains_logs_after_service_ends() {
        let detail: ScopeDetail = serde_json::from_value(scope("STOPPED", "MANAGED"))
            .unwrap_or_else(|_| {
                let mut value = scope("STOPPED", "MANAGED");
                for (key, field) in [
                    ("argv", serde_json::json!([])),
                    ("members", serde_json::json!([])),
                    ("matched_by", serde_json::json!([])),
                    ("readiness_basis", serde_json::json!("none")),
                ] {
                    value[key] = field;
                }
                serde_json::from_value(value).unwrap()
            });
        let mut fake = Fake::new([
            ensured("MANAGED"),
            logs("一\n", 4, false),
            logs("", 4, false),
            logs("", 4, false),
            logs("", 4, false),
            Response::Inspect(Box::new(detail)),
            logs("二\n", 8, true),
            logs("三\n", 12, false),
        ]);
        let mut output = Vec::new();
        let result = session(
            &mut fake,
            &FakeSignals::default(),
            Request::Ping,
            |id| assert_eq!(id.0, "scope-test"),
            &mut output,
        )
        .unwrap();
        assert_eq!(result, Exit::ServiceEnded);
        assert_eq!(output, "一\n二\n三\n".as_bytes());
        assert!(
            matches!(&fake.requests[1], Request::Logs(log) if log.follow && log.after_offset.is_none())
        );
        assert!(
            matches!(&fake.requests[5], Request::Inspect(inspect) if inspect.refresh && inspect.skip_readiness)
        );
        assert!(matches!(&fake.requests[7], Request::Logs(log) if log.after_offset == Some(8)));
        assert!(
            fake.requests
                .iter()
                .all(|request| !matches!(request, Request::Stop(_)))
        );
    }

    #[test]
    fn observed_scope_is_never_published_or_stopped() {
        let mut fake = Fake::new([ensured("OBSERVED")]);
        let signals = FakeSignals {
            pending: Cell::new(1),
            ..Default::default()
        };
        assert_eq!(
            session(
                &mut fake,
                &signals,
                Request::Ping,
                |_| panic!("不應發布外部服務識別"),
                &mut Vec::new()
            )
            .unwrap(),
            Exit::Observed
        );
        assert_eq!(fake.requests, [Request::Ping]);
    }

    #[test]
    fn daemon_outage_exits_after_five_seconds_without_stop() {
        let mut fake = Fake::new([ensured("MANAGED")]);
        assert_eq!(
            session(
                &mut fake,
                &FakeSignals::default(),
                Request::Ping,
                |_| {},
                &mut Vec::new()
            )
            .unwrap(),
            Exit::DaemonUnavailable
        );
        assert_eq!(fake.elapsed, Duration::from_secs(5));
        assert!(
            fake.requests
                .iter()
                .all(|request| !matches!(request, Request::Stop(_)))
        );
    }

    #[test]
    fn pending_and_repeated_interrupts_issue_a_single_stop() {
        let mut fake = Fake::new([ensured("MANAGED"), stopped(true)]);
        let signals = FakeSignals {
            pending: Cell::new(3),
            ..Default::default()
        };
        assert_eq!(
            session(&mut fake, &signals, Request::Ping, |_| {}, &mut Vec::new()).unwrap(),
            Exit::Stopped
        );
        assert_eq!(signals.pending.get(), 0);
        assert!(signals.claim().is_none());
        assert!(
            matches!(&fake.requests[..], [Request::Ping, Request::Stop(stop)] if !stop.dry_run && stop.target == ScopeTarget::Id { scope_id: ScopeId("scope-test".into()) })
        );
    }

    #[test]
    fn foreground_exit_codes_require_confirmed_cleanup() {
        for (exit, expected) in [
            (Exit::Stopped, 0),
            (Exit::StopFailed, 1),
            (Exit::ServiceEnded, 1),
            (Exit::Observed, 1),
            (Exit::DaemonUnavailable, 1),
        ] {
            assert_eq!(exit.code(), expected);
        }
        let mut fake = Fake::new([ensured("MANAGED"), stopped(false)]);
        let signals = FakeSignals {
            pending: Cell::new(1),
            ..Default::default()
        };
        assert_eq!(
            session(&mut fake, &signals, Request::Ping, |_| {}, &mut Vec::new()).unwrap(),
            Exit::StopFailed
        );
    }
}
