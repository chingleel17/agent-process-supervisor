# macOS 程序觀測交付（tasks 5.2b）

## 變更

- `crates/platform-posix/src/observer.rs`：macOS 使用 `sysctl(KERN_PROCARGS2)` 依 `argc` 解析 argv；環境變數僅存在系統呼叫的暫時緩衝區，解析停止於第 `argc` 筆，不保存或回傳環境內容。權限、程序退出及格式不完整均回傳帶原因的 `Evidence::Missing`。
- 透過 `proc_pidinfo(PROC_PIDLISTFDS)` 與 `proc_pidfdinfo(PROC_PIDFDSOCKETINFO)` 取得 TCP LISTEN 的 IPv4／IPv6 本機位址及網路序轉換後的 port，附上來源 PID；查詢失敗保守標示缺失。Linux 區塊未更動。
- `crates/platform-posix/tests/observer_macos.rs`：本程序系統配發的 IPv4／IPv6 port 與 PID、fixture 空白／中文 argv 及環境隔離、不存在 PID；fixture 子程序由 RAII 回收。macOS 模組單元測試另核對欄位偏移、網路序解碼與只讀 argv 邊界。

## 驗證

- Windows：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 通過；`cargo test --workspace` 於最後一次程式碼變更後連續三次通過。
- Windows 的 `cfg(target_os = "macos")` 程式碼與測試未編譯、未執行。請在 GitHub Actions `macos-latest` 執行同樣命令，特別留意 macOS 測試及 `-D warnings`。

## 尚待 macOS 實機驗證的假設

1. `libproc` 的公開 `proc_pidinfo` 與 `proc_pidfdinfo` 均為五個參數，回傳位元組數；`libproc.dylib` 可由 `#[link(name = "proc")]` 連結。macOS 目標 SDK 對這些介面的符號與權限須實測。
2. XNU `proc_info.h` 的 `vinfo_stat`／`proc_fileinfo`／`socket_info` 與 TCP union 前綴在 macOS x86_64、arm64 的 C 佈局相同；`socket_info.soi_proto` 偏移 240、`socket_fdinfo.psi` 偏移 24，`in_sockinfo.insi_laddr` 偏移 48、`tcp_sockinfo.tcpsi_state` 偏移 80。Rust 只解讀 TCP 前綴，實際 `socket_fdinfo` 的其他 union 成員可能更大，呼叫時預留 4096 位元組。
3. `soi_kind == SOCKINFO_TCP`、`soi_protocol == IPPROTO_TCP`、`tcpsi_state == TSI_S_LISTEN`、`insi_vflag` 與 `soi_family` 能正確標定 listen socket；IPv4 的 `in4in6_addr` 最後四個位元組及 IPv6 的 16 個位元組即為網路序位址，`insi_lport` 的低 16 位元為網路序。雙協定與 IPv6 loopback 是否可用依 CI 主機設定驗證。
4. `sysctl` 對 `[CTL_KERN, KERN_PROCARGS2, pid]` 在 `oldp = NULL` 時回傳可配置長度，後續讀取可能以 `ENOMEM` 重試；資料是本機序 `int argc`、NUL 結尾路徑、連續 NUL、`argc` 個 NUL 結尾 argv，剩餘為環境。對同使用者 fixture 的權限與大小邊界須實測。
5. 已關閉的 fd 以 `EBADF`／`ENOENT` 略過，其餘 fd 查詢錯誤回傳缺失；fd 列舉與 socket 查詢不具原子性，極端 fd churn 可能需要更多重試。對不存在 PID 預期 `ESRCH`／`ENOENT`；系統可能因沙盒或安全性政策回傳其他錯誤，屆時應保守維持 Missing 並調整原因映射。

## 文件來源

- Rust `libc 0.2.191` 的 Apple 型別、`proc_fdinfo` 與 `sysctl`：https://docs.rs/libc/0.2.191/libc/ ；https://github.com/rust-lang/libc/blob/0.2.191/src/unix/bsd/apple/mod.rs
- Apple XNU `bsd/sys/proc_info.h`（flavor、`proc_fdinfo`、`socket_fdinfo`、`in_sockinfo`、`tcp_sockinfo`、TCP 狀態）：https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info.h
- Apple XNU `bsd/sys/sysctl.h`（`CTL_KERN`、`KERN_PROCARGS2`）：https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/sysctl.h
- Apple `sysctl(3)` 手冊（函式參數、`oldlenp` 與 `ENOMEM`）：https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man3/sysctl.3.html
- Apple XNU `bsd/kern/proc_info.c`（fd 清單查詢、socket fd 查詢語意）：https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/proc_info.c
- Apple XNU `bsd/netinet/in_pcb.c`（`htons` 儲存埠號、`ntohs` 讀取）：https://github.com/apple-oss-distributions/xnu/blob/main/bsd/netinet/in_pcb.c
