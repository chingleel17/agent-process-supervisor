# POSIX 快速退出 root 競態交付

## 根因與完成項目

- 原實作在 `Command::spawn` 返回後才輪詢 root 的 start time。`spawn` 等待 `exec` 完成；root 在這段期間已可啟動後代並退出，macOS 對退出的 root 即使尚未回收也可能無法透過 `proc_pidinfo` 讀取 start time，造成 `IdentityUnverified`，並可能遺留未管理的後代。
- `group_backend.rs` 以 `UnixStream::pair` 建立具 close-on-exec 語意的雙向握手通道；另一條執行緒呼叫 `Command::spawn`。子程序的 `pre_exec` 先 `setsid`，Linux 如有委派則先寫入 `cgroup.procs`，再以 `getpid` 回報 `pid_t` 的原生位元組，等待父執行緒回覆。父執行緒在 root 被阻擋、保證尚未退出時，以既有 `PosixObserver` 查得 start time，才送出放行位元。Linux 讀 `/proc/<pid>/stat` 第 22 欄；macOS 沿用既有 `proc_pidinfo(PROC_PIDTBSDINFO)` 的啟動時間。沒有新增相依套件或更動共用契約。
- 不會死結：呼叫 `spawn` 的工作執行緒即使等待 `exec`，父執行緒仍能讀取通道並放行；若 `fork`／`pre_exec`／`exec` 失敗，工作執行緒關閉通道使讀取結束。查不到身分時，父端關閉寫入方向，阻擋中的子程序讀到 EOF 並在 `exec` 前失敗；若工作執行緒意外回報已啟動的 `Child`，只對本次新建、仍由 `Child` 持有 PID 的群組送 SIGKILL，等待回收後才回報錯誤，回收失敗則回 `CleanupIncomplete`。Linux 準備的空 cgroup 也在失敗時移除。`pre_exec` 中沒有 allocation、鎖、observer 查詢或 Rust I/O 物件操作；只有 libc 的 `close`、`setsid`、`getpid`、`read`、`write`（含原有的 cgroup 寫入）及不配置記憶體的 OS 錯誤碼封裝；父端使用一般 Rust I/O。
- `backend.rs` 的立即退出 root 測試連續進行 12 輪，每輪等待三層 fixture 記錄及 root 確實退出後，驗證 `inspect == Running`，停止並驗證 `inspect == Stopped` 與每個原後代已退出或為 zombie；不靠固定 sleep 製造競態。另以注入無法取得 start time 的觀測函式測試 `exec` 前失敗與 root 回收。

## 驗證命令與結果

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過（Windows target）。
- `cargo test --workspace`：連續三次通過（Windows target）。
- `git diff --check`：通過。
- 本機為 Windows，`cfg(unix)` 程式碼及 POSIX 測試在上述命令中未編譯、未執行；請主控端在 `ubuntu-latest`、`macos-latest` 跑相同檢查並回傳結果，尤其是 macOS 的 fork 前 `proc_pidinfo`、Linux cgroup fallback、12 輪退出測試。

## 未解決問題與規格影響建議

- 此修正消除啟動與 start time 查詢之間的時序競態；process group/cgroup 的既有跨重啟識別及脫離群組限制仍依 `docs/handoffs/5.2-posix.md`。目前沒有需要變更 `protocol.rs`、`traits.rs`、`types.rs` 或 OpenSpec 契約的事項；建議將「exec 前握手取得 root 身分並在失敗時回收本次新建群組」納入 `process-boundary` 的實作驗收案例。規格檔不在本工作範圍，由主控端處理。

## 官方文件來源

- Rust `CommandExt::pre_exec`：https://doc.rust-lang.org/std/os/unix/process/trait.CommandExt.html#tymethod.pre_exec （fork 後限制及錯誤回傳）。
- Rust `Command::spawn`：https://doc.rust-lang.org/std/process/struct.Command.html#method.spawn ；標準函式庫 Unix `do_exec`（pre_exec 於 exec 前執行）：https://github.com/rust-lang/rust/blob/main/library/std/src/sys/process/unix/unix.rs 。
- Rust `UnixStream::pair` 與 close-on-exec：https://doc.rust-lang.org/std/os/unix/net/struct.UnixStream.html#method.pair 、https://github.com/rust-lang/rust/blob/main/library/std/src/os/unix/net/stream.rs 。
- libc 0.2.191（`pid_t`、`read`、`write`、`close`、`getpid`、`setsid`、`killpg`）：https://docs.rs/libc/0.2.191/libc/ 。
- POSIX async-signal-safe 函式清單：https://pubs.opengroup.org/onlinepubs/9799919799/functions/V2_chap02.html#tag_15_04 。
- Linux `/proc/<pid>/stat` 的 starttime 欄位：https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html 。
- Apple `proc_bsdinfo` 與 `PROC_PIDTBSDINFO`：https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info.h 。
