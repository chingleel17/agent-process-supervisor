# 平台接線交付摘要

## 完成項目

- `crates/daemon/src/platform.rs` 提供 `StatePaths`（`registry.sqlite` 與 `logs/<scope_id>/<時間戳>.log`）、`boot_id`、`open_registry`、同一組 `BackendConfig`／`default_backend`、`default_observer`、`SystemEnumerator` 及 `SystemProjectPaths`。日誌路徑由平台配置，檔案由現有 backend 排他建立：Windows 使用受限 DACL（目前使用者及 SYSTEM），POSIX 使用 `0600`；Unix state／logs 目錄使用 `0700`。候選只列舉 PID 及 listener 線索，身分仍交給 discovery／observer 判定。
- `crates/platform-windows/src/system.rs` 使用 Toolhelp 快照列舉可查詢的程序，並從核心的 `SystemBootEnvironmentInformation.BootIdentifier` 直接讀取開機 GUID。每次呼叫都重新查詢，不依程序內快取、系統時鐘推估或時間取整；查詢失敗就回傳錯誤，不能把可能錯誤的開機識別交給 registry。`crates/platform-posix/src/system.rs` 在 Linux 讀取 `/proc` 與 boot UUID，在 macOS 透過 `proc_listallpids` 與 `sysctl(KERN_BOOTTIME)` 取得資料。
- Windows Job backend 新增 `with_holder_args(executable, prefix, grace)`。前綴非空時，重連必須同時吻合映像路徑、完整命令列前綴、handle 引數格式及 Job 名稱；空前綴的 `new(executable, grace)` 保留既有獨立 `job-holder.exe` 路徑。停止等待期間亦使用相同辨識。整合測試以同一映像分別啟動 holder 與服務，並驗證錯誤標記沒有停止權；既有獨立 binary 測試維持通過。
- 測試涵蓋同一次執行的 boot ID、Windows 等待至少三秒再查詢與子程序獨立查詢結果完全相同、日誌路徑唯一性與目錄權限、實際建立的 Windows 日誌 DACL、自行啟動的程序候選、巢狀 Git 專案與 linked worktree 標記，以及 Windows 兩種 holder 路徑。測試只回收自行建立的程序／檔案。

## agent-proc 主程式接線

Windows 在處理一般 CLI 或 daemon 指令**之前**，檢查 argv 第一個引數是否為 `__job-holder`；若是，將其餘兩個引數（繼承的 Job handle 十進位值、Job 名稱）傳給 `agent_proc_platform_windows::job_backend::run_holder(&args[1..])`，失敗時回傳非零退出碼。建立 backend 時，以目前 `agent-proc` 執行檔路徑、`vec!["__job-holder".into()]` 與所需 grace 設定 `BackendConfig`，再呼叫 `default_backend`。這項主程式入口修改不在本 worktree 可修改範圍內，需由主控端處理；測試專用 `shared-holder` 已示範入口處理。若以獨立 binary 部署，仍可用空前綴或 `WindowsJobBackend::new`。

## 驗證結果

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：連續執行三次均通過；平台測試 fixture 的長時間等待案例刻意標為 ignored，僅由測試自行啟動後回收。

## 未解決問題與 spec 建議

- 本機僅安裝 `x86_64-pc-windows-msvc` target；`cfg(unix)` 的 Linux/macOS 路徑無法在此機器編譯或執行。建議在對應 runner 補跑相同檢查與程序列舉測試，尤其是 macOS 的 libproc 連結及 `sysctl` 回傳型別。
- Windows 現在使用開機 GUID 而非 `BootTime`：GUID 不由目前 UTC 推算，系統時間調整理應不會改變此識別；但 Microsoft 僅正式記載 `NtQuerySystemInformation` 函式，**未公開 `SystemBootEnvironmentInformation` 的類別值、結構布局、BootIdentifier 的時間調整行為或跨版本保證**，也提醒此內部 API 可能變更。實作動態取得函式、檢查 NTSTATUS／回傳長度／全零 GUID，失敗即中止 registry 初始化，不使用不穩定的 fallback。需在所支援 Windows 版本與重啟、系統時間調整情境實機驗證；若未來要有 Microsoft 正式保證，應另訂可用的公開契約。Microsoft 公開的 `SystemTimeOfDayInformation` 將 `BootTime` 所在位置標為 opaque `Reserved1[48]`，也沒有承諾時間校正後保持不變，因此未採用。
- 舊版已保存的 `windows-boot-<分鐘>` 與新 GUID 格式不同，部署此版時第一次讀取舊 registry 可能誤判為跨開機；由主控端處理升級遷移／啟動前複驗策略，不能直接把舊值無條件改寫成新 GUID。這項變更不在本 worktree 允許修改的 registry 範圍內。
- Windows `SystemEnumerator` 只代表目前權杖可查詢的程序，macOS listener 依現有 observer 的能力可能缺失；這些候選不等同所有權或可停止性。既有共用契約無須變更。`crates/daemon/Cargo.toml` 沒有修改，僅透過 Cargo CLI 對 Windows crate 的既有 `windows-sys 0.61.2` 增加 `Win32_System_Diagnostics_ToolHelp` 與 `Win32_System_LibraryLoader` feature。

## 官方文件來源

- Microsoft：[`NtQuerySystemInformation`（內部 API；公開的 `SystemTimeOfDayInformation` 僅有 opaque 欄位）](https://learn.microsoft.com/en-us/windows/win32/api/winternl/nf-winternl-ntquerysysteminformation)、[`GetModuleHandleW`](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-getmodulehandlew)、[`GetProcAddress`](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-getprocaddress)、[Toolhelp 程序快照範例](https://learn.microsoft.com/en-us/windows/win32/toolhelp/taking-a-snapshot-and-viewing-processes)、[`QueryFullProcessImageNameW`](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-queryfullprocessimagenamew)、[程序權限](https://learn.microsoft.com/en-us/windows/win32/procthread/process-security-and-access-rights)、[`GetNamedSecurityInfoW`](https://learn.microsoft.com/en-us/windows/win32/api/aclapi/nf-aclapi-getnamedsecurityinfow)、[`ConvertSecurityDescriptorToStringSecurityDescriptorW`](https://learn.microsoft.com/en-us/windows/win32/api/sddl/nf-sddl-convertsecuritydescriptortostringsecuritydescriptorw)。
- Rust for Windows：[`windows-sys` 原始文件（0.61）](https://github.com/microsoft/windows-rs/blob/0.61.0/crates/libs/sys/readme.md)、[Toolhelp binding](https://microsoft.github.io/windows-docs-rs/doc/windows/Win32/System/Diagnostics/ToolHelp/fn.CreateToolhelp32Snapshot.html)。
- Linux：[`proc(5)`](https://man7.org/linux/man-pages/man5/proc.5)、[`proc_sys_kernel(5)`](https://man7.org/linux/man-pages/man5/proc_sys_kernel.5.html) 與 [`proc_pid_cmdline(5)`](https://man7.org/linux/man-pages/man5/proc_pid_cmdline.5.html)。
- Apple：[`sysctl(3)` 的 `KERN_BOOTTIME`](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man3/sysctl.3.html)、[XNU 程序資訊標頭](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info.h)。Rust [`libc` 0.2.191](https://github.com/rust-lang/libc/blob/0.2.191/README.md) 提供對應的 Unix FFI 型別／函式宣告；libproc 程序快照在 macOS runner 尚待實測。
