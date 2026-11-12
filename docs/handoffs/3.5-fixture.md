# M3-04 Fixture 交付摘要

## 完成項目

- `crates/fixture` 提供命令列控制的 IPv4／IPv6 監聽、占用後向後漂移最多 10 個 port、HTTP 503 readiness 失敗、延遲監聽、定時指定退出碼、任意層後代與 root 先退出、忽略 Windows Ctrl+Break／POSIX SIGTERM、特殊 argv 原樣 JSON 輸出及持續 stdout 輸出。
- 每層程序各輸出一行包含 PID、Unix 毫秒啟動時間戳、實際 port、模式、層數與 argv 的 JSON。後代輸出供測試逐一登記，不包含產品回收政策。
- `crates/fixture/tests/modes.rs` 共 12 個 Windows 整合測試；測試逐一強制終止自己建立的程序、等待 root 並複驗所有登記的 PID，包含 root 已先退出的後代。POSIX 另有 SIGTERM 測試。
- 僅 fixture 的 Unix target 引入 `libc 0.2.191`；Windows 使用系統 API，不新增 Windows crate。

## 驗證命令與結果

- Windows 11，`x86_64-pc-windows-msvc`：`cargo fmt --all -- --check` 通過。
- `cargo clippy --workspace --all-targets -- -D warnings` 通過。
- `cargo test --workspace` 通過；fixture Windows 整合測試 12/12 通過。
- 本機僅安裝 Windows Rust target；Linux／macOS 原生編譯與執行未於此環境驗證，POSIX 原始碼以 `cfg(unix)` 區隔。

## 未解決問題

- Linux／macOS 的原生測試仍需由對應平台 CI 驗證；目前無該平台 target 與執行環境。

## 對 spec 的影響建議

- `service-discovery` 對 readiness 的敘述為「以實際 port 連線判定」，但本 fixture 的失敗模式以可連線的 HTTP 503 表示。後續使用時宜明確區分 TCP 連線 readiness 與 HTTP 健康回應；如驗收要求 503 判定不健康，請由主控端更新對應 spec。
- 本分支未修改 OpenSpec artifacts；3.5 的勾選請主控端合併後處理。

## 官方文件來源

- Rust 標準函式庫 `Command`／`Child` 與 TCP API：https://doc.rust-lang.org/stable/std/process/struct.Child.html 、https://doc.rust-lang.org/stable/std/net/struct.TcpListener.html
- Rust `libc 0.2.191` 的 Unix 訊號與程序 API：https://github.com/rust-lang/libc/tree/0.2.191/src/unix 、https://docs.rs/libc/0.2.191/libc/fn.sigaction.html
- Windows console handler 與 Ctrl+Break：https://learn.microsoft.com/en-us/windows/console/setconsolectrlhandler 、https://learn.microsoft.com/en-us/windows/console/generateconsolectrlevent
- Windows 程序群組及 Rust `creation_flags`：https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags 、https://doc.rust-lang.org/std/os/windows/process/trait.CommandExt.html
- Windows 測試用程序 handle／console：https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-openprocess 、https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-terminateprocess 、https://learn.microsoft.com/en-us/windows/win32/api/synchapi/nf-synchapi-waitforsingleobject 、https://learn.microsoft.com/en-us/windows/console/allocconsole
