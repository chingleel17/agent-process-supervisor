# 3.6b 暫代 ProcessBackend 交接

## 完成項目

- `crates/daemon/src/stub_backend.rs` 實作 `ProcessBackend`：由建構函式注入單次啟動日誌路徑，以 `Command` 依原始 argv 和指定 cwd 啟動子程序；stdout／stderr 直接寫入檔案，無 Job／process group 或保留保證。成功回傳 `BoundaryQuality::Unverified`；呼叫端須將 `StubBackend::PERSISTENCE_WARNING`（`PERSISTENCE_UNVERIFIED`）顯示／傳遞給使用者。
- `inspect` 核對 domain、PID、建立時間和暫代識別，並查詢子程序狀態；`terminate` 僅可操作同一 backend 實例啟動且再次核對身分相符的 root 程序。drop 不會自動停止程序；停止不涵蓋後代。
- Windows 以 `OpenProcess`／`GetProcessTimes` 讀取建立時間；Linux 解析 `/proc/<pid>/stat` 第 22 欄，避開 comm 中的空白／括號；macOS 以 `proc_pidinfo(PROC_PIDTBSDINFO)` 讀取微秒級建立時間。查詢失敗時保守回報未知或拒絕停止。
- `crates/daemon/tests/stub_backend.rs` 以 fixture binary 驗證啟動、原樣 argv、stdout／stderr 日誌、存活與退出觀察、模擬 PID 重用、錯誤 boundary、其他實例拒絕停止，以及明確停止；測試自行回收程序與暫存目錄。跨 crate 無法使用 `env!("CARGO_BIN_EXE_agent-proc-fixture")`，測試從測試執行檔所在的 `target/debug/deps` 定位 `target/debug/agent-proc-fixture`，若尚未存在則執行 `cargo build -p agent-proc-fixture`。一般 workspace 測試由 Cargo 建置該 binary。

## 驗證（Windows 11）

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：通過，含 daemon 整合測試與 fixture 的 12 項整合測試。

## 未解決問題與 core 介面需求

- `SpawnRequest` 沒有日誌路徑，目前由 `StubBackend::new(log_path)` 注入；每次啟動需個別建立 backend 實例。若 coordinator 要共用 backend 並對每個 scope 使用不同日誌路徑，主控端須在 `crates/core/src/traits.rs` 增加每次 spawn 的日誌路徑，並同步調整呼叫端。
- `BoundaryReference` 沒有「暫代、非邊界」變體，目前回傳 `ProcessGroup { pgid: 0, root_start_time }` 作為**不可用於作業系統操作**的暫代識別，僅由本實例的追蹤表比對。建議主控端在 `crates/core/src/types.rs` 增加明確 `Stub` 變體，避免其他 backend 將其誤認為真實 group。
- `SpawnedProcess` 沒有附帶警示碼的欄位；目前由關聯常數與模組文件傳達 `PERSISTENCE_UNVERIFIED`。若要在 ensure 回傳 JSON 中攜帶警示，主控端須擴充 core 回傳型別／呼叫端。`ScopeSummary::stoppable()` 僅看 `boundary_verified` 與 ownership／reference，不看 quality；整合時**必須保持 `boundary_verified = false`**，不可因暫代 reference 存在而取得停止權。
- 不可把這個 stub 當作 daemon 重啟後可重新取得停止權的正式 backend；實例失去 Child handle 後只可保守觀測／拒絕停止。Windows 以本機環境驗證，Linux／macOS 的平台限定分支尚未在相應系統執行測試；POSIX 停止時使用標準 `Child::kill`，身分查詢與停止間仍有競態，正式平台 backend 需評估更強的 handle／pidfd 保護。

## 對 spec 的影響建議

- 3.6b 是供 3.10–3.15 使用的暫代方案，不滿足 `process-boundary` 正式保留／重連要求；建議在後續設計及驗收說明中明定 stub 啟動的 scope 一律為未驗證、不可作為 L02／L03／L04 的合格證據。第 5 組完成後改接正式 backend，重跑 3.15。依本任務限制未修改 OpenSpec 文件或 tasks checkbox。

## 官方文件來源

- Rust `std::process::Command`（argv、cwd、重導向）：https://doc.rust-lang.org/std/process/struct.Command.html
- Rust `std::process::Child`（`try_wait`、`kill`、`wait`、drop 語意）：https://doc.rust-lang.org/std/process/struct.Child.html
- Microsoft `OpenProcess`：https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-openprocess
- Microsoft `GetProcessTimes`：https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocesstimes
- Linux `proc_pid_stat(5)`：https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html
- Apple XNU `proc_bsdinfo` 與 `PROC_PIDTBSDINFO`：https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info.h
- Apple XNU `MAXCOMLEN`：https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/param.h
- Cargo 測試 binary 環境變數：https://doc.rust-lang.org/cargo/reference/environment-variables.html
