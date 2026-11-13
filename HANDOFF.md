# Port 歸屬與程序邊界交付摘要

## 變更

- `ProcessBackend::members` 新增預設 root 清單；Windows 由 Job 盤點已驗證成員，對協調器排除 Job handle 持有程序與 console host；POSIX 依程序群組或 Linux cgroup 盤點並核對程序建立時間；StubBackend 只回報仍存活的 root。
- PortProbe 使用 `Evidence<Option<u32>>` 區分無監聽者與無法取得 PID；macOS 目前回報 `Missing(Unsupported)`，待 listener 對應任務完成後接入。協調器以 boundary 成員判定自身 listener，只有已知外部 PID 占用宣告 port 才回 `PORT_CONFLICT`。未知歸屬改由 TCP／HTTP readiness 判定，並保存 `port_ownership_unverified` 事件。
- Fixture 新增 `--descendant-listens` 模式，root 保持存活而後代監聽指定 port；coordinator 與 IPC 測試覆蓋後代重用、外部占用及未知歸屬。

## 契約待辦

現有 `EnsureResponse`／`ScopeSummary` 沒有 port 歸屬證據欄位，`ScopeDetail.readiness_basis` 只有 `Http`、`Tcp`、`None`，無法直接在 ensure 回應中區分「readiness 已通過、監聽者身分未驗證」與「監聽者身分已驗證」。本次使用可持久化的 `port_ownership_unverified` 事件記錄依據；後續需擴充 `protocol.rs`／`types.rs` 的回應契約並處理該證據跨 daemon 重啟後的呈現，此次修改範圍不包含上述檔案。

## 官方 API 依據

- Microsoft：[`QueryInformationJobObject`](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-queryinformationjobobject)、[`JOBOBJECT_BASIC_PROCESS_ID_LIST`](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_process_id_list)、[`IsProcessInJob`](https://learn.microsoft.com/en-us/windows/win32/api/jobapi/nf-jobapi-isprocessinjob)、[`GetProcessTimes`](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocesstimes)、[`QueryFullProcessImageNameW`](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-queryfullprocessimagenamew)；專案使用 `windows-sys 0.61.2`，對應 [crate API](https://docs.rs/windows-sys/0.61.2/windows_sys/Win32/System/JobObjects/fn.QueryInformationJobObject.html)。
- Linux 核心：[`/proc` 檔案系統](https://docs.kernel.org/filesystems/proc.html)、[cgroup v2 `cgroup.procs`](https://docs.kernel.org/admin-guide/cgroup-v2.html)；POSIX 群組參考 [`getpgid(2)`](https://man7.org/linux/man-pages/man2/getpgrp.2.html) 與 [Apple `getpgid(2)`](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/getpgid.2.html)。專案使用 `libc 0.2.191`，參考 [crate API](https://docs.rs/libc/0.2.191/libc/fn.getpgid.html)。

## 驗證

Windows 本機已執行 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 及 `cargo test --workspace` 三次；POSIX 與 macOS 分支仍須在相應 CI 環境編譯與驗證。
