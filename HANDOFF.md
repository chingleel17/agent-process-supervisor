# POSIX backend 交付（OpenSpec 5.2／5.2a／5.2b）

## 完成項目

- `platform-posix` 新增 `PosixBackend` 實作 `ProcessBackend`：`pre_exec` 呼叫 `setsid`、獨立 process group、`/dev/null` stdin、以 0600 建立每次啟動專屬日誌並讓 stdout／stderr 直寫同一檔案；grace period 由建構子注入。`inspect` 以 root PID／start time、pgid、session 與現存成員複驗；`terminate` 先複驗，再 SIGTERM／等待／重新複驗／SIGKILL，拒絕 pgid 0／1 與身分不符的目標，未清完回 `CleanupIncomplete`。
- Linux：偵測標準 `/sys/fs/cgroup` cgroup v2 掛載與目前 cgroup 的可寫子目錄，逐 scope 建立 cgroup；子程序於 exec 前以 PID 寫入 `cgroup.procs`，失敗時重新以 process group 啟動；強制停止以 `cgroup.kill`，不支援時逐一複驗成員送 SIGKILL。無委派時 process group 為 `Degraded`；查詢 `loginctl` 有效 KillUserProcesses 與 Linger，無法確定保留時 `Unverified`。cgroup parent 可注入，供無委派測試。
- macOS：沿用現有 `PosixObserver` 的 root start time，以 process group 管理，品質固定 `Degraded`。
- 新增 Unix fixture 整合測試：backend 丟棄後存活、三層後代、root 先退出、忽略 SIGTERM、身分／群組偽造拒絕、無委派 fallback、Linux setsid 脫離後維持降級品質；記錄 fixture PID/start time，回收自己建立的程序與暫存檔。

## 驗證命令與結果

- `cargo fmt --all -- --check`：通過（調整格式後複驗）。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過（Windows target）。
- `cargo test --workspace`：連續三次通過（Windows target；POSIX 測試顯示 0 tests）。
- `cargo check --workspace`：通過（Windows target）。
- 本機作業系統為 Windows；上述命令**不會編譯或執行 `cfg(unix)` 的 POSIX backend 與 Unix 整合測試**。Linux／macOS 的實際編譯、執行、權限與 cgroup 行為**尚未經任何平台驗證**，須由主控端於 GitHub Actions `ubuntu-latest`、`macos-latest` 驗證並回傳失敗訊息。

## 未解決問題與驗證邊界

- `LinuxCgroup { path }` 在 core 尚未保存 root start time；backend 目前使用傳入 `ProcessIdentity`、受控路徑與 cgroup 成員 start time 保守複驗。若需要對遭替換的 cgroup 路徑提供跨重啟的強身分保證，請主控端擴充 core 的 `BoundaryReference::LinuxCgroup`，加入 root start time／scope 隨機識別及 registry 保存契約。
- process group 快照與 `killpg` 之間仍存在無法由現有 trait 消除的競態；PID／pgid 極短時間重用、群組成員自行移出 cgroup、非標準 cgroup mount namespace 與 logind 使用者例外政策仍須實機驗證。程序脫離 group 後不可由純 process group 完整追蹤；Linux cgroup 可涵蓋留在 cgroup 的脫離程序。linger 只保留 user manager，不保證 session scope 中的服務存活；因此 `KillUserProcesses=yes` 或政策查詢失敗時一律保守標記 `Unverified`。若需即時品質變更、原因與 `PERSISTENCE_UNVERIFIED` 錯誤碼，core 的 `inspect` 目前只回 `ProcessStatus`，須擴充可回傳 boundary quality／診斷原因的介面。
- 5.2b 中 macOS argv／listener PID 屬禁止修改的 `observer.rs`；UDS 路徑長度與 daemon 自身脫離終端機屬禁止修改的 daemon／core 範圍。現有 macOS observer 對 argv、listener 明確回 `Unsupported`，不得據此宣稱該部分已完成；請主控端安排後續實作及平台測試。
- 有委派 cgroup 的整合測試需要具可寫委派的 Linux CI runner；一般 GitHub runner 可能沒有該權限。本次只提供無委派注入測試，**有委派分支尚無實際平台驗證**。Linux `cgroup.kill`、logind／linger 查詢、macOS `ps` 與 libproc 的行為也都尚無實機驗證。
- 啟動後若 observer 無法取得 root start time，backend 會拒絕回傳已驗證參照；已啟動且快速轉交後代的服務可能仍存活，現有 core API 缺少可攜的失敗清理參照，須在 Unix 實機驗證 root 快速退出情境並研議 registry／spawn 錯誤回報。
- fixture 用 `cargo build -p agent-proc-fixture` 準備測試 binary；整合測試只在 Unix 執行。尚未進行真正關閉 terminal／daemon 強殺的端到端平台驗收（OpenSpec 2.8／5.5／8.4）。

## 對 spec 的建議

- 釐清 LinuxCgroup 參照如何持久化 root start time 及防止 cgroup 路徑重用；釐清 process group 在 root 已退出後的可證明程度與群組消失後重用競態，以及 `inspect` 如何呈現實際品質／降級原因。
- 5.2b 的 observer 欄位與 UDS 路徑長度請拆到各自負責的模組／任務；POSIX 平台驗收保留於 2.8／5.5／8.4，不在 Windows 綠燈時標記完成。

## 官方文件來源

- Rust `CommandExt::pre_exec`、`Child`：https://doc.rust-lang.org/stable/std/os/unix/process/trait.CommandExt.html 、https://doc.rust-lang.org/stable/std/process/struct.Child.html
- libc 0.2 系列平台型別／函式： https://docs.rs/libc/0.2.191/libc/ （`pid_t`、`c_int`、`setsid`、`getpid`、`kill`、`killpg`、`write`）
- Linux setsid／killpg／open： https://man7.org/linux/man-pages/man2/setsid.2.html 、https://man7.org/linux/man-pages/man3/killpg.3.html 、https://man7.org/linux/man-pages/man2/open.2.html
- Linux cgroup v2 委派、`cgroup.procs`、`cgroup.kill`：https://docs.kernel.org/admin-guide/cgroup-v2.html#delegation 、https://docs.kernel.org/admin-guide/cgroup-v2.html#core-interface-files 、https://www.kernel.org/doc/html/v5.14/admin-guide/cgroup-v2.html
- `/proc/self/cgroup` 與 mountinfo：https://man7.org/linux/man-pages/man5/proc_pid_cgroup.5.html 、https://man7.org/linux/man-pages/man5/proc_pid_mountinfo.5.html
- systemd-logind 與 loginctl：https://www.freedesktop.org/software/systemd/man/latest/logind.conf.html 、https://www.freedesktop.org/software/systemd/man/latest/loginctl.html 、https://www.freedesktop.org/software/systemd/man/latest/org.freedesktop.login1.html
- Apple `setsid`／libproc 平台來源：https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/setsid.2.html 、https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info.h
