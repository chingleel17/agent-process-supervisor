//! 前景工作階段：沿用既有 IPC 操作與程序停止規則。

use std::io::{self, Write};
use std::sync::mpsc;
#[cfg(windows)]
use std::sync::{
    Arc, Condvar, Mutex,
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
    CliError, FOLLOW_INTERVAL, LogBatchError, ended_status, enum_name, herdr_log_batch,
    managed_log_batch, start, stop_request, unexpected_reply, write_ensure, write_stop,
};

const STATUS_INTERVAL: Duration = Duration::from_secs(1);
const IPC_FAILURE_LIMIT: Duration = Duration::from_secs(5);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[cfg(windows)]
#[derive(Default)]
enum CloseState {
    #[default]
    Pending,
    Stoppable(ScopeId),
    NotStoppable,
}

#[cfg(windows)]
#[derive(Default)]
struct CloseScope {
    state: Mutex<CloseState>,
    changed: Condvar,
}

#[cfg(windows)]
impl CloseScope {
    fn publish(&self, scope: Option<&ScopeId>) {
        *self.state.lock().unwrap_or_else(|error| error.into_inner()) = scope
            .cloned()
            .map_or(CloseState::NotStoppable, CloseState::Stoppable);
        self.changed.notify_all();
    }

    fn with_scope<T>(&self, timeout: Duration, action: impl FnOnce(&ScopeId) -> T) -> Option<T> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let (state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |state| matches!(state, CloseState::Pending))
            .unwrap_or_else(|error| error.into_inner());
        let scope = match &*state {
            CloseState::Stoppable(scope) => scope.clone(),
            _ => return None,
        };
        drop(state);
        Some(action(&scope))
    }
}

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
        match self.close_result.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(io::Error::other("關閉回呼未取得停止結果")))
            }
        }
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
        let known = Arc::new(CloseScope::default());
        let closing = Arc::new(AtomicBool::new(false));
        let (send, receive) = mpsc::sync_channel(1);
        let guard = interrupt::install({
            let known = known.clone();
            let closing = closing.clone();
            let endpoint = endpoint.clone();
            move || {
                closing.store(true, Ordering::Release);
                let result = known
                    .with_scope(interrupt::CLOSE_WAIT, |scope_id| {
                        call(
                            &endpoint,
                            stop_request(
                                ScopeTarget::Id {
                                    scope_id: scope_id.clone(),
                                },
                                false,
                            ),
                        )
                    })
                    .unwrap_or_else(|| Err(io::Error::other("關閉時未取得可停止的服務識別")));
                let _ = send.try_send(result);
            }
        })?;
        (
            PlatformSignals {
                guard,
                closing,
                close_result: receive,
            },
            move |id: Option<&ScopeId>| known.publish(id),
        )
    };
    #[cfg(unix)]
    let (signals, ready) = (
        PlatformSignals {
            guard: interrupt::install()?,
        },
        |_: Option<&ScopeId>| (),
    );

    if let Err(error) = start(&endpoint) {
        ready(None);
        return Err(error.into());
    }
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
    ready: impl FnOnce(Option<&ScopeId>),
    output: &mut impl Write,
) -> Result<Exit, CliError> {
    let mut notices = io::stderr();
    let response = match runtime.call(request) {
        Ok(response) => response,
        Err(error) => {
            ready(None);
            return Err(error.into());
        }
    };
    let Response::Ensure(result) = &response else {
        ready(None);
        return unexpected_reply(response);
    };
    let scope = result.scope.clone();
    if result.result == EnsureResult::PortConflict {
        ready(None);
        let _ = write_ensure(output, result);
        return unexpected_reply(Response::error(
            agent_proc_core::error::ErrorCode::PortConflict,
            "服務埠號衝突，無法進入前景模式",
        ));
    }
    if scope.ownership == Ownership::Observed {
        ready(None);
        let _ = write_ensure(output, result);
        let _ = writeln!(notices, "外部服務無法由前景模式接管，服務會繼續執行");
        return Ok(Exit::Observed);
    }
    ready(Some(&scope.scope_id));
    let herdr = scope.host_surface == "herdr";
    let mut request = LogsRequest {
        target: ScopeTarget::Id {
            scope_id: scope.scope_id,
        },
        max_lines: DEFAULT_LOG_LINES,
        max_bytes: DEFAULT_LOG_BYTES,
        after_offset: None,
        follow: !herdr,
    };
    if signals.take_interrupt()
        || signals.closing()
        || write_ensure(output, result).is_err()
        || (herdr
            && writeln!(
                notices,
                "Herdr pane 日誌 best-effort 追蹤；快照可能漏行或重複"
            )
            .is_err())
    {
        return stop(runtime, signals, &request.target, output, &mut notices);
    }
    let mut previous = String::new();
    let mut last_status = runtime.now();
    let mut ended = None;
    let mut outage: Option<(Instant, CheckError)> = None;
    loop {
        if signals.take_interrupt() || signals.closing() {
            return stop(runtime, signals, &request.target, output, &mut notices);
        }
        if let Some((since, failure)) = &outage
            && runtime.now().duration_since(*since) >= IPC_FAILURE_LIMIT
        {
            match failure {
                CheckError::Ipc => {
                    let _ = writeln!(notices, "與 daemon 的連線已中斷，結束前景模式");
                    return Ok(Exit::DaemonUnavailable);
                }
                CheckError::Reply(error) => {
                    let _ = writeln!(notices, "agent-proc [{}]: {}", error.code, error.message);
                    return stop(runtime, signals, &request.target, output, &mut notices);
                }
            }
        }
        let attempt = runtime.now();
        if ended.is_none() && attempt.duration_since(last_status) >= STATUS_INTERVAL {
            match inspect(runtime, &request.target) {
                Ok(status) => {
                    last_status = runtime.now();
                    ended = ended_status(status).then_some(status);
                }
                Err(error) => {
                    note_failure(&mut outage, attempt, error);
                    runtime.sleep(FOLLOW_INTERVAL);
                    continue;
                }
            }
        }
        if signals.take_interrupt() || signals.closing() {
            return stop(runtime, signals, &request.target, output, &mut notices);
        }
        if herdr && let Some(status) = ended {
            // 程序身分消失後，daemon 不再允許讀取 Herdr pane。
            if write_service_ended(&mut notices, status).is_err() {
                return stop(runtime, signals, &request.target, output, &mut notices);
            }
            return Ok(Exit::ServiceEnded);
        }
        let attempt = runtime.now();
        let response = match runtime.call(Request::Logs(request.clone())) {
            Ok(response) => response,
            Err(_) => {
                note_failure(&mut outage, attempt, CheckError::Ipc);
                runtime.sleep(FOLLOW_INTERVAL);
                continue;
            }
        };
        if signals.take_interrupt() || signals.closing() {
            return stop(runtime, signals, &request.target, output, &mut notices);
        }
        if herdr
            && matches!(&response, Response::Error { .. })
            && let Ok(status) = inspect(runtime, &request.target)
            && ended_status(status)
        {
            if write_service_ended(&mut notices, status).is_err() {
                return stop(runtime, signals, &request.target, output, &mut notices);
            }
            return Ok(Exit::ServiceEnded);
        }
        let batch = if herdr {
            herdr_log_batch(response, &mut previous, output, &mut notices)
                .map(|written| written.then_some(false))
        } else {
            managed_log_batch(response, &mut request, output, &mut notices)
        };
        match batch {
            Ok(None) | Err(LogBatchError::Output(_)) => {
                return stop(runtime, signals, &request.target, output, &mut notices);
            }
            Ok(Some(more)) => {
                outage = None;
                if let Some(status) = ended.filter(|_| !more) {
                    if write_service_ended(&mut notices, status).is_err() {
                        return stop(runtime, signals, &request.target, output, &mut notices);
                    }
                    return Ok(Exit::ServiceEnded);
                }
            }
            Err(LogBatchError::Reply(error)) => {
                note_failure(&mut outage, attempt, CheckError::Reply(error))
            }
        }
        runtime.sleep(FOLLOW_INTERVAL);
    }
}

fn note_failure(outage: &mut Option<(Instant, CheckError)>, attempt: Instant, error: CheckError) {
    *outage = Some((outage.as_ref().map_or(attempt, |(since, _)| *since), error));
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

fn write_service_ended(notices: &mut impl Write, status: ProcessStatus) -> io::Result<()> {
    writeln!(notices, "服務已結束，最後狀態：{}", enum_name(&status))
}

fn stop(
    runtime: &mut impl Runtime,
    signals: &impl Signals,
    target: &ScopeTarget,
    output: &mut impl Write,
    notices: &mut impl Write,
) -> Result<Exit, CliError> {
    let mut repeated_interrupt = || {
        if signals.take_interrupt() {
            let _ = writeln!(notices, "停止進行中");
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
    let _ = write_stop(output, notices, result);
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
            port_conflict: None,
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

    fn inspected(status: ProcessStatus) -> Response {
        Response::Inspect(Box::new(ScopeDetail {
            summary: serde_json::from_value(scope(&enum_name(&status), "MANAGED")).unwrap(),
            argv: vec![],
            cwd: None,
            log_path: None,
            root_pid: None,
            members: vec![],
            matched_by: vec![],
            unstoppable_reason: None,
            readiness_basis: agent_proc_core::readiness::ReadinessBasis::None,
            http_status: None,
        }))
    }

    fn busy() -> Response {
        Response::error(
            agent_proc_core::error::ErrorCode::IdentityUnverified,
            "暫時無法核對服務",
        )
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
            |id| assert_eq!(id.unwrap().0, "scope-test"),
            &mut output,
        )
        .unwrap();
        assert_eq!(result, Exit::ServiceEnded);
        assert!(output.ends_with("一\n二\n三\n".as_bytes()));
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
                |id| assert!(id.is_none(), "不應發布外部服務識別"),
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

    #[test]
    fn inspect_and_logs_errors_recover_without_stop() {
        let mut replies = vec![
            ensured("MANAGED"),
            busy(),
            busy(),
            logs("甲\n", 4, false),
            logs("", 4, false),
            busy(),
            busy(),
            inspected(ProcessStatus::Stopped),
            logs("乙\n", 8, false),
        ];
        let mut fake = Fake::new(replies.drain(..));
        let mut output = Vec::new();
        assert_eq!(
            session(
                &mut fake,
                &FakeSignals::default(),
                Request::Ping,
                |_| {},
                &mut output
            )
            .unwrap(),
            Exit::ServiceEnded
        );
        assert!(String::from_utf8(output).unwrap().contains("甲\n乙\n"));
        assert!(!fake.requests.iter().any(|r| matches!(r, Request::Stop(_))));
    }

    #[test]
    fn persistent_inspect_or_logs_error_stops_once_after_five_seconds() {
        struct Persistent {
            fake: Fake,
            inspect_fails: bool,
        }
        impl Runtime for Persistent {
            fn call(&mut self, request: Request) -> io::Result<Response> {
                self.fake.requests.push(request.clone());
                Ok(match request {
                    Request::Ping => ensured("MANAGED"),
                    Request::Inspect(_) if self.inspect_fails => busy(),
                    Request::Inspect(_) => inspected(ProcessStatus::Running),
                    Request::Logs(_) if self.inspect_fails => logs("", 0, false),
                    Request::Logs(_) => busy(),
                    _ => panic!("非預期請求"),
                })
            }
            fn now(&self) -> Instant {
                self.fake.now()
            }
            fn sleep(&mut self, duration: Duration) {
                self.fake.sleep(duration);
            }
            fn stop(&mut self, request: Request, _: impl FnMut()) -> io::Result<Response> {
                self.fake.requests.push(request);
                Ok(stopped(true))
            }
        }
        for inspect_fails in [false, true] {
            let mut runtime = Persistent {
                fake: Fake::new([]),
                inspect_fails,
            };
            assert_eq!(
                session(
                    &mut runtime,
                    &FakeSignals::default(),
                    Request::Ping,
                    |_| {},
                    &mut Vec::new()
                )
                .unwrap(),
                Exit::Stopped
            );
            assert_eq!(
                runtime.fake.elapsed,
                IPC_FAILURE_LIMIT
                    + if inspect_fails {
                        STATUS_INTERVAL
                    } else {
                        Duration::ZERO
                    }
            );
            assert_eq!(
                runtime
                    .fake
                    .requests
                    .iter()
                    .filter(|r| matches!(r, Request::Stop(_)))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn unknown_status_keeps_streaming_until_stopped() {
        let mut replies = vec![ensured("MANAGED")];
        replies.extend((0..4).map(|_| logs("", 0, false)));
        replies.push(inspected(ProcessStatus::Unknown));
        replies.extend((0..4).map(|_| logs("仍在執行\n", 12, false)));
        replies.push(inspected(ProcessStatus::Stopped));
        replies.push(logs("最後日誌\n", 25, false));
        let mut fake = Fake::new(replies);
        let mut output = Vec::new();
        assert_eq!(
            session(
                &mut fake,
                &FakeSignals::default(),
                Request::Ping,
                |_| {},
                &mut output
            )
            .unwrap(),
            Exit::ServiceEnded
        );
        assert_eq!(
            fake.requests
                .iter()
                .filter(|r| matches!(r, Request::Inspect(_)))
                .count(),
            2
        );
        assert!(String::from_utf8(output).unwrap().contains("最後日誌\n"));
    }

    #[test]
    fn output_failure_still_stops_once_and_uses_cleanup_result() {
        struct Disconnected;
        impl Write for Disconnected {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::NotConnected.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::NotConnected.into())
            }
        }
        let mut fake = Fake::new([ensured("MANAGED"), stopped(true)]);
        assert_eq!(
            session(
                &mut fake,
                &FakeSignals::default(),
                Request::Ping,
                |_| {},
                &mut Disconnected
            )
            .unwrap(),
            Exit::Stopped
        );
        assert_eq!(
            fake.requests
                .iter()
                .filter(|r| matches!(r, Request::Stop(_)))
                .count(),
            1
        );
    }

    #[cfg(windows)]
    #[test]
    fn close_waits_for_scope_and_only_stops_when_published() {
        for (scope, publish) in [
            (Some(ScopeId("scope-close".into())), true),
            (None, true),
            (None, false),
        ] {
            let gate = CloseScope::default();
            let (entered, waiting) = mpsc::channel();
            let (sent, requests) = mpsc::channel();
            let start = Instant::now();
            thread::scope(|threads| {
                threads.spawn(|| {
                    entered.send(()).unwrap();
                    gate.with_scope(Duration::from_millis(100), |id| {
                        sent.send(id.clone()).unwrap()
                    });
                });
                waiting.recv().unwrap();
                assert!(requests.try_recv().is_err());
                if publish {
                    gate.publish(scope.as_ref());
                }
            });
            assert_eq!(
                requests.try_iter().collect::<Vec<_>>(),
                scope.into_iter().collect::<Vec<_>>()
            );
            if !publish {
                assert!(start.elapsed() >= Duration::from_millis(100));
            }
        }
    }
}
