//! 前景工作階段的 Windows console 中斷處理。

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use windows_sys::Win32::Foundation::{FALSE, TRUE};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows_sys::core::BOOL;

// 關閉類事件受 Windows 的處理時限限制；讓已取得資格的一方有時間完成停止。
/// 關閉事件可用來等待服務識別或已開始的停止操作的時間。
pub const CLOSE_WAIT: Duration = Duration::from_secs(4);
static SESSION: Mutex<Option<Arc<Session>>> = Mutex::new(None);

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Interrupt,
    Close,
}

fn classify(event: u32) -> Option<Event> {
    match event {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => Some(Event::Interrupt),
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => Some(Event::Close),
        _ => None,
    }
}

struct Session {
    pending: AtomicBool,
    claimed: AtomicBool,
    finished: Mutex<bool>,
    finished_changed: Condvar,
    on_close: Box<dyn Fn() + Send + Sync>,
}

impl Session {
    fn new(on_close: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            pending: AtomicBool::new(false),
            claimed: AtomicBool::new(false),
            finished: Mutex::new(false),
            finished_changed: Condvar::new(),
            on_close: Box::new(on_close),
        }
    }

    fn dispatch(&self, event: Event) {
        match event {
            Event::Interrupt => self.pending.store(true, Ordering::Relaxed),
            Event::Close => {
                if let Some(_claim) = self.try_begin_stop() {
                    // 不讓呼叫端回呼的 panic 跨越系統回呼邊界。
                    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| (self.on_close)())) {
                        // panic payload 的 Drop 也可能 panic；關閉時不執行它。
                        std::mem::forget(payload);
                    }
                } else {
                    // 先回傳可能讓 Windows 在另一個執行緒送出 stop 前終止程序。
                    let finished = self.finished.lock().unwrap_or_else(|err| err.into_inner());
                    drop(self.finished_changed.wait_timeout_while(
                        finished,
                        CLOSE_WAIT,
                        |finished| !*finished,
                    ));
                }
            }
        }
    }

    fn try_begin_stop(&self) -> Option<StopClaim<'_>> {
        (!self.claimed.swap(true, Ordering::Relaxed)).then(|| StopClaim { session: self })
    }
}

unsafe extern "system" fn console_handler(event: u32) -> BOOL {
    let Some(event) = classify(event) else {
        return FALSE;
    };
    let session = SESSION
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    if let Some(session) = session {
        session.dispatch(event);
        TRUE
    } else {
        FALSE
    }
}

/// 維持目前程序唯一的中斷註冊；離開作用域時移除 handler。
pub struct InterruptGuard {
    session: Arc<Session>,
}

/// 一次性的停止資格。請保留到停止操作完成；釋放後也不會重新開放資格。
#[must_use]
pub struct StopClaim<'a> {
    session: &'a Session,
}

impl Drop for StopClaim<'_> {
    fn drop(&mut self) {
        *self
            .session
            .finished
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = true;
        self.session.finished_changed.notify_all();
    }
}

/// 安裝中斷 handler。關閉類事件取得停止資格時，在系統的 handler 執行緒同步執行 `on_close`。
/// 回呼不應依賴主迴圈、主迴圈持有的鎖或 console I/O；Windows 可能在時限內終止程序。
pub fn install(on_close: impl Fn() + Send + Sync + 'static) -> io::Result<InterruptGuard> {
    let session = Arc::new(Session::new(on_close));
    let mut current = SESSION.lock().unwrap_or_else(|err| err.into_inner());
    if current.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "中斷處理已註冊",
        ));
    }
    // SAFETY: console_handler 使用系統要求的 ABI，且其程式碼與 SESSION 在程序存活期間皆有效。
    if unsafe { SetConsoleCtrlHandler(Some(console_handler), TRUE) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    *current = Some(session.clone());
    Ok(InterruptGuard { session })
}

impl InterruptGuard {
    /// 讀取並清除一般中斷旗標；多個尚未讀取的事件可合併成一次通知。
    pub fn take_interrupt(&self) -> bool {
        self.session.pending.swap(false, Ordering::Relaxed)
    }

    /// 與關閉類 handler 競爭停止資格。未取得時不可再送出停止請求。
    pub fn try_begin_stop(&self) -> Option<StopClaim<'_>> {
        self.session.try_begin_stop()
    }
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        let mut current = SESSION.lock().unwrap_or_else(|err| err.into_inner());
        // SAFETY: 使用安裝時的同一個有效函式指標移除 handler；已取得 Arc 的回呼可安全完成。
        unsafe { SetConsoleCtrlHandler(Some(console_handler), FALSE) };
        *current = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn console_events_distinguish_interrupt_from_close() {
        for event in [CTRL_C_EVENT, CTRL_BREAK_EVENT] {
            assert_eq!(classify(event), Some(Event::Interrupt));
        }
        for event in [CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT] {
            assert_eq!(classify(event), Some(Event::Close));
        }
        assert_eq!(classify(u32::MAX), None);
    }

    #[test]
    fn general_interrupt_only_sets_flag_and_close_claims_stop_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let session = Session::new({
            let calls = calls.clone();
            move || {
                calls.fetch_add(1, Ordering::Relaxed);
            }
        });
        session.dispatch(Event::Interrupt);
        assert!(session.pending.swap(false, Ordering::Relaxed));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        session.dispatch(Event::Close);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(session.try_begin_stop().is_none());
        session.dispatch(Event::Close);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn close_does_not_run_callback_when_caller_owns_stop() {
        let called = Arc::new(AtomicBool::new(false));
        let session = Session::new({
            let called = called.clone();
            move || called.store(true, Ordering::Relaxed)
        });
        let claim = session.try_begin_stop().expect("首次應取得停止資格");
        assert!(session.try_begin_stop().is_none());
        std::thread::scope(|scope| {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let session = &session;
            scope.spawn(move || {
                entered_tx.send(()).unwrap();
                session.dispatch(Event::Close);
                done_tx.send(()).unwrap();
            });
            entered_rx.recv().unwrap();
            let early = done_rx.recv_timeout(Duration::from_millis(50));
            drop(claim);
            assert_eq!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout));
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        });
        assert!(!called.load(Ordering::Relaxed));
    }
}
