# 平台接線交付摘要

## 完成項目

- `crates/daemon/src/platform.rs` 提供 `StatePaths`（`registry.sqlite` 與 `logs/<scope_id>/<時間戳>.log`）、`boot_id`、`open_registry`、同一組 `BackendConfig`／`default_backend`、`default_observer`、`SystemEnumerator` 及 `SystemProjectPaths`。日誌路徑由平台配置，檔案由現有 backend 排他建立：Windows 使用受限 DACL（目前使用者及 SYSTEM），POSIX 使用 `0600`；Unix state／logs 目錄使用 `0700`。候選只列舉 PID 及 listener 線索，身分仍交給 discovery／observer 判定。
- `crates/platform-windows/src/system.rs` 使用 Toolhelp 快照列舉可查詢的程序，以 `GetTickCount64` 配合 UTC 推估開機時間；`crates/platform-posix/src/system.rs` 在 Linux 讀取 `/proc` 與 boot UUID，在 macOS 透過 `proc_listallpids` 與 `sysctl(KERN_BOOTTIME)` 取得資料。
- Windows Job backend 新增 `with_holder_args(executable, prefix, grace)`。前綴非空時，重連必須同時吻合映像路徑、完整命令列前綴、handle 引數格式及 Job 名稱；空前綴的 `new(executable, grace)` 保留既有獨立 `job-holder.exe` 路徑。停止等待期間亦使用相同辨識。整合測試以同一映像分別啟動 holder 與服務，並驗證錯誤標記沒有停止權；既有獨立 binary 測試維持通過。
- 測試涵蓋同一次執行的 boot ID、日誌路徑唯一性與目錄權限、實際建立的 Windows 日誌 DACL、自行啟動的程序候選、巢狀 Git 專案與 linked worktree 標記，以及 Windows 兩種 holder 路徑。測試只回收自行建立的程序／檔案。

## agent-proc 主程式接線

Windows 在處理一般 CLI 或 daemon 指令**之前**，檢查 argv 第一個引數是否為 `__job-holder`；若是，將其餘兩個引數（繼承的 Job handle 十進位值、Job 名稱）傳給 `agent_proc_platform_windows::job_backend::run_holder(&args[1..])`，失敗時回傳非零退出碼。建立 backend 時，以目前 `agent-proc` 執行檔路徑、`vec!["__job-holder".into()]` 與所需 grace 設定 `BackendConfig`，再呼叫 `default_backend`。這項主程式入口修改不在本 worktree 可修改範圍內，需由主控端處理；測試專用 `shared-holder` 已示範入口處理。若以獨立 binary 部署，仍可用空前綴或 `WindowsJobBackend::new`。

## 驗證結果

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：連續執行三次均通過；平台測試 fixture 的長時間等待案例刻意標為 ignored，僅由測試自行啟動後回收。

## 未解決問題與 spec 建議

- 本機僅安裝 `x86_64-pc-windows-msvc` target；`cfg(unix)` 的 Linux/macOS 路徑無法在此機器編譯或執行。建議在對應 runner 補跑相同檢查與程序列舉測試，尤其是 macOS 的 libproc 連結及 `sysctl` 回傳型別。
- Windows boot ID 由 UTC 減 `GetTickCount64` 推估並取分鐘精度，以避免非原子取樣的毫秒誤差；同一次執行固定，但在分鐘邊界附近跨 daemon 重啟可能得到不同值，極短時間內重新開機也可能碰撞。若 spec 需要嚴格、無碰撞的跨程序開機識別，建議後續改用可取得精確 boot session ID／開機時間的正式系統來源，並增加實機重啟驗證。
- Windows `SystemEnumerator` 只代表目前權杖可查詢的程序，macOS listener 依現有 observer 的能力可能缺失；這些候選不等同所有權或可停止性。既有共用契約無須變更。`crates/daemon/Cargo.toml` 沒有修改，僅透過 Cargo CLI 對 Windows crate 的既有 `windows-sys 0.61.2` 增加 `Win32_System_Diagnostics_ToolHelp` feature。

## 官方文件來源

- Microsoft：[`GetTickCount64`](https://learn.microsoft.com/en-us/windows/win32/api/sysinfoapi/nf-sysinfoapi-gettickcount64)、[Toolhelp 程序快照範例](https://learn.microsoft.com/en-us/windows/win32/toolhelp/taking-a-snapshot-and-viewing-processes)、[`QueryFullProcessImageNameW`](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-queryfullprocessimagenamew)、[程序權限](https://learn.microsoft.com/en-us/windows/win32/procthread/process-security-and-access-rights)、[`GetNamedSecurityInfoW`](https://learn.microsoft.com/en-us/windows/win32/api/aclapi/nf-aclapi-getnamedsecurityinfow)、[`ConvertSecurityDescriptorToStringSecurityDescriptorW`](https://learn.microsoft.com/en-us/windows/win32/api/sddl/nf-sddl-convertsecuritydescriptortostringsecuritydescriptorw)。
- Rust for Windows：[`windows-sys` 原始文件（0.61）](https://github.com/microsoft/windows-rs/blob/0.61.0/crates/libs/sys/readme.md)、[Toolhelp binding](https://microsoft.github.io/windows-docs-rs/doc/windows/Win32/System/Diagnostics/ToolHelp/fn.CreateToolhelp32Snapshot.html)。
- Linux：[`proc(5)`](https://man7.org/linux/man-pages/man5/proc.5)、[`proc_sys_kernel(5)`](https://man7.org/linux/man-pages/man5/proc_sys_kernel.5.html) 與 [`proc_pid_cmdline(5)`](https://man7.org/linux/man-pages/man5/proc_pid_cmdline.5.html)。
- Apple：[`sysctl(3)` 的 `KERN_BOOTTIME`](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man3/sysctl.3.html)、[XNU 程序資訊標頭](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info.h)。Rust [`libc` 0.2.191](https://github.com/rust-lang/libc/blob/0.2.191/README.md) 提供對應的 Unix FFI 型別／函式宣告；libproc 程序快照在 macOS runner 尚待實測。
