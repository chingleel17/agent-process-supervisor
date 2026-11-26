//! 前景工作階段的 POSIX 訊號處理。

use std::io;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
static INSTALLED: AtomicBool = AtomicBool::new(false);
static PENDING: AtomicBool = AtomicBool::new(false);

extern "C" fn signal_handler(_: libc::c_int) {
    // AtomicBool 在提供此型別的平台為無鎖；訊號處理函式不呼叫其他 API。
    PENDING.store(true, Ordering::Relaxed);
}

/// 維持目前程序唯一的中斷註冊；離開作用域時還原原本的 sigaction。
pub struct InterruptGuard {
    previous: Vec<(libc::c_int, libc::sigaction)>,
    claimed: AtomicBool,
}

/// 一次性的停止資格。請保留到停止操作完成；釋放後也不會重新開放資格。
#[must_use]
pub struct StopClaim<'a> {
    _guard: PhantomData<&'a InterruptGuard>,
}

/// 安裝 SIGINT、SIGTERM 與 SIGHUP 的處理函式；保留原本已忽略的訊號。
pub fn install() -> io::Result<InterruptGuard> {
    let previous = Vec::with_capacity(SIGNALS.len());
    if INSTALLED
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "中斷處理已註冊",
        ));
    }
    let mut guard = InterruptGuard {
        previous,
        claimed: AtomicBool::new(false),
    };
    PENDING.store(false, Ordering::Relaxed);

    // SAFETY: 目標平台的 libc::sigaction 為 C 結構；整數、遮罩儲存空間與可空指標可由零初始化，遮罩再交由 sigemptyset 初始化。
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = signal_handler as *const () as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: action.sa_mask 是可寫入且符合 libc 版面配置的 sigset_t。
    if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0 {
        return Err(io::Error::last_os_error());
    }

    for signal in SIGNALS {
        let mut old = MaybeUninit::uninit();
        // SAFETY: 空的 act 只查詢目前處置；old 指向可寫入的 sigaction 儲存空間。
        if unsafe { libc::sigaction(signal, ptr::null(), old.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: sigaction 成功且 oldact 非空，已填入完整的目前設定。
        if unsafe { old.assume_init_ref() }.sa_sigaction == libc::SIG_IGN {
            continue;
        }
        // SAFETY: action 已初始化，old 可接收安裝當下實際替換的處置。
        if unsafe { libc::sigaction(signal, &action, old.as_mut_ptr()) } != 0 {
            // guard 會還原此之前已成功安裝的訊號。
            return Err(io::Error::last_os_error());
        }
        // SAFETY: sigaction 成功且 oldact 非空，已填入完整的原始設定。
        guard.previous.push((signal, unsafe { old.assume_init() }));
    }
    Ok(guard)
}

impl InterruptGuard {
    /// 讀取並清除一般中斷旗標；多個尚未讀取的訊號可合併成一次通知。
    pub fn take_interrupt(&self) -> bool {
        PENDING.swap(false, Ordering::Relaxed)
    }

    /// 嘗試取得停止資格。每次註冊只有一次能取得。
    pub fn try_begin_stop(&self) -> Option<StopClaim<'_>> {
        (!self.claimed.swap(true, Ordering::Relaxed)).then_some(StopClaim {
            _guard: PhantomData,
        })
    }
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        for (signal, old) in self.previous.iter().rev() {
            // SAFETY: old 是這個訊號安裝前由 sigaction 填入的完整設定；不要求回傳舊值。
            unsafe { libc::sigaction(*signal, old, ptr::null_mut()) };
        }
        INSTALLED.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_signals_set_flags_and_guard_restores_actions_in_child() {
        const CHILD: &str = "APS_POSIX_INTERRUPT_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "interrupt::tests::posix_signals_set_flags_and_guard_restores_actions_in_child",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "子程序未通過：{output:?}");
            // 避免測試名稱拼錯時，子程序執行零項測試卻仍成功。
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }

        fn current_handler(signal: libc::c_int) -> libc::sighandler_t {
            let mut action = MaybeUninit::<libc::sigaction>::uninit();
            // SAFETY: 傳入空的 act 僅查詢目前設定，action 指向可寫入的 sigaction 儲存空間。
            assert_eq!(
                unsafe { libc::sigaction(signal, ptr::null(), action.as_mut_ptr()) },
                0
            );
            // SAFETY: sigaction 已成功填入目前設定。
            unsafe { action.assume_init() }.sa_sigaction
        }

        let previous = SIGNALS.map(current_handler);
        {
            let guard = install().unwrap();
            assert!(
                matches!(install(), Err(error) if error.kind() == io::ErrorKind::AlreadyExists)
            );
            assert!(!guard.take_interrupt());
            for signal in SIGNALS {
                // SAFETY: 只在專用子程序向目前執行緒送出已註冊的訊號，不影響其他程序。
                assert_eq!(unsafe { libc::raise(signal) }, 0);
                assert!(guard.take_interrupt());
                assert!(!guard.take_interrupt());
            }
            let _claim = guard.try_begin_stop().expect("首次應取得停止資格");
            assert!(guard.try_begin_stop().is_none());
        }
        assert_eq!(SIGNALS.map(current_handler), previous);
        // SAFETY: 僅在隔離的測試子程序變更 SIGHUP 處置。
        assert_ne!(
            unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) },
            libc::SIG_ERR
        );
        let guard = install().unwrap();
        assert!(!guard.take_interrupt());
        // SAFETY: 只向隔離子程序內的目前執行緒送出 SIGHUP。
        assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
        assert!(!guard.take_interrupt());
        assert!(guard.try_begin_stop().is_some());
        drop(guard);
        assert_eq!(current_handler(libc::SIGHUP), libc::SIG_IGN);
    }
}
