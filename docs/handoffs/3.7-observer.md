# tasks 3.7 交接

## 完成項目

- `crates/core/src/port_probe.rs`：可注入 TCP connector 與每次連線逾時，依序探測 IPv4／IPv6 loopback，涵蓋宣告埠至加 10（含上限 65535），逐筆回傳宣告埠、實際埠、位址與漂移標記。TCP 連線成功只表示可連，不作為程序身分或 HTTP 健康的判定。
- `crates/core/src/evidence.rs`：PID、啟動時間、argv、cwd、listener 均使用 `Present`／`Missing(原因)`，區分「成功盤點但無 listener」與「無法盤點」；提供可序列化型別。啟動時間單位依平台不同，跨平台比較時必須先確認 domain 與來源。
- `crates/platform-windows/src/observer.rs`：`GetProcessTimes` 讀取 FILETIME 啟動時間；`GetExtendedTcpTable` 盤點 IPv4／IPv6 LISTEN socket，公開 listener→PID 快照並可依 PID 篩選；同位元架構透過 PEB 取得 command line、cwd，`CommandLineToArgvW` 分解 argv。不同欄位失敗時各自回報缺失。既有 `ProcessObserver` trait 仍可取得 PID＋啟動時間。
- `crates/platform-posix/src/observer.rs`：`cfg(unix)` 區分 Linux `/proc` 的 stat／cmdline／cwd、socket inode 與 TCP 表，及 macOS `libproc` 的啟動時間與 cwd；macOS argv／listener 明確標為 `Unsupported`，其他 Unix 亦保守降級。
- Windows `tests/observation.rs` 以 `crates/fixture` 驗證漂移、無 listener、不健康服務仍可連線、IPv6、缺失證據與 u16 上限；測試使用 RAII 終止並等待子程序。5173／5174 同時可用時使用指定埠，遭占用時改用相鄰可用埠；核心單元測試固定涵蓋 5173→5174。

## 驗證

- Windows x86_64：`cargo fmt --all -- --check`：通過。
- Windows x86_64：`cargo clippy --workspace --all-targets -- -D warnings`：通過。
- Windows x86_64：`cargo test --workspace`：通過（core 10、fixture 12、Windows 模組 1、Windows 整合 5）。
- 曾有一次既有 fixture 的 `occupied_port_drifts_to_next_port` 因相鄰埠同時被占用而失敗；重跑後完整 workspace 通過。該既有測試不在允許修改範圍。
- 本機僅安裝 `x86_64-pc-windows-msvc` target；Linux／macOS 程式碼未經對應平台編譯與執行驗證。

## 未解決問題與主控端銜接

- `crates/core/src/traits.rs` 的既有 `ProcessObserver::inspect` 僅回傳 `Option<ProcessIdentity>`，無法傳遞完整欄位缺失證據。主控端在 3.8／3.9 應擴充 trait（例如加入 `observe` 回傳 `ProcessEvidence`），並將外部程序無法取得 cwd／argv 的情況保守歸類為 SUSPECTED；此處因修改範圍限制未變更 trait。
- Windows PEB／`RTL_USER_PROCESS_PARAMETERS` 並非穩定公開 ABI，欄位可能變動；目前只處理與觀測程序相同位元架構，WOW64 不一致標為 `Unsupported`。`NtQueryInformationProcess` 屬內部 API，現由 ntdll 連結；跨架構、受保護程序、讀取期間程序結束或命令列被程序修改，都不能保證 argv／cwd 可信。`CommandLineToArgvW` 的解析規則也不保證還原每個程序實際接收的 argv。對此類失敗均回報缺失，不以 port 推論身分。
- macOS 的 `libproc` 沒有通用 argv API；socket FD 資料含依 SDK 版本變動的 union，目前刻意回傳 `Unsupported`，不得將 macOS 程序分類為具完整命令或 listener 證據。後續須在 macOS 使用對應 SDK 實測 `sysctl(KERN_PROCARGS2)` 與 `proc_pidinfo(PROC_PIDLISTFDS/PROC_PIDFDSOCKETINFO)`，並核對布局及權限。
- Linux `/proc` 觀測依目前權限、程序及網路 namespace 的快照，socket inode 可能在讀取中失效；Linux、macOS 均須在各自 CI／實機補測。
- Windows 整合測試若單獨執行 `cargo test -p agent-proc-platform-windows`，須先執行 `cargo build -p agent-proc-fixture` 產生 fixture binary；`cargo test --workspace` 會一併建置。

## 對規格的影響建議

- `service-discovery` 可明確規定「port 探測與 listener→PID 映射均為快照，不構成同一服務身分證據」，以及不同平台啟動時間的單位／來源，避免跨 domain 直接比較。
- 若 macOS MVP 必須支援 OBSERVED（需 cwd 與 argv），請由主控端確認 macOS argv 的可信來源及權限降級語意；目前 macOS 僅有 cwd／start time 骨架，不符合完整 OBSERVED 條件。
- `tasks.md` 3.7 勾選未改動，依本 worktree 的檔案限制由主控端處理。

## 官方與可靠文件來源

- Rust 標準函式庫 `TcpStream::connect_timeout`：https://doc.rust-lang.org/std/net/struct.TcpStream.html#method.connect_timeout
- `windows-sys` 0.61.2 產生的 Win32 介面與 feature： https://docs.rs/windows-sys/0.61.2/windows_sys/ 、https://github.com/microsoft/windows-rs/tree/0.61.2/crates/libs/sys 。此處啟用 `Win32_Foundation`、`Win32_NetworkManagement_IpHelper`、`Win32_Networking_WinSock`、`Win32_System_Diagnostics_Debug`、`Win32_System_Memory`、`Win32_System_Threading`、`Win32_UI_Shell`。
- Microsoft `GetProcessTimes`／`OpenProcess`：https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocesstimes 、https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-openprocess
- Microsoft `GetExtendedTcpTable` 與 TCP owner PID row：https://learn.microsoft.com/en-us/windows/win32/api/iphlpapi/nf-iphlpapi-getextendedtcptable 、https://learn.microsoft.com/en-us/windows/win32/api/tcpmib/ns-tcpmib-mib_tcprow_owner_pid 、https://learn.microsoft.com/en-us/windows/win32/api/tcpmib/ns-tcpmib-mib_tcp6row_owner_pid
- Microsoft PEB、內部 `NtQueryInformationProcess`、跨程序記憶體與 argv：https://learn.microsoft.com/en-us/windows/win32/api/winternl/ns-winternl-peb 、https://learn.microsoft.com/en-us/windows/win32/api/winternl/nf-winternl-ntqueryinformationprocess 、https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-readprocessmemory 、https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-commandlinetoargvw 。PEB 欄位布局另參考 System Informer phnt：https://github.com/winsiderss/systeminformer/tree/master/phnt/include 。
- Linux procfs：https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html 、https://man7.org/linux/man-pages/man5/proc_pid_cmdline.5.html 、https://man7.org/linux/man-pages/man5/proc_pid_cwd.5.html 、https://man7.org/linux/man-pages/man5/proc_pid_net.5.html
- Apple XNU `proc_info.h`（`proc_pidinfo` 的 flavor 與結構）：https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info.h
