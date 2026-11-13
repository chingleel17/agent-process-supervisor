# Readiness 探測交付

## 完成項目

- `crates/core/src/readiness.rs` 新增 `ReadinessProbe::probe(SocketAddr, Duration)`；以共用整體時限先連線，再送出 `GET / HTTP/1.1`（含 `Host`、`Connection: close`），最多讀取 4 KiB 狀態列。
- 有效 HTTP 1xx–4xx 回 `Ready`、5xx 回 `Unhealthy`，並回傳 `http` 依據及狀態碼；連線成功但未得到有效狀態列回 `Ready`／`tcp`；連線失敗或零時限回 `Pending`／`none`。`ReadinessResult::unknown()` 提供無 port 服務的 `Unknown`／`none` 結果。
- 結果可用現有 Serde 相依序列化；`ReadinessConnector` 與 `ReadinessConnection` 可分別注入連線及讀寫行為。測試涵蓋假連線、持續送資料的讀取上限、本機 `TcpListener`（由系統配發 port）的 200／404／503／非 HTTP／靜默與分段回應、整體時限及序列化。

## 驗證命令與結果

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：連續三次通過（每次 core 27 個測試，含本次新增的 6 個 readiness 測試；其餘 workspace 測試也通過）。
- `git diff --check`：通過。

## 未解決問題與主控端整合需求

- 目前僅完成 tasks 3.9 的 readiness 探測部分；身分優先、port 接手／PID 重用驗證、`REUSED_UNHEALTHY`、ensure 等待與持久化更新仍由主控端整合，故未勾選 tasks.md 3.9。
- 呼叫端須先驗證程序身分，再以實際 port 的 `SocketAddr` 呼叫 `ReadinessProbe::new().probe(address, timeout)`；無 port 使用 `ReadinessResult::unknown()`。TCP 成功只代表探測結果，不代表該服務的程序存活或身分。
- 若需在 `ScopeSummary`、registry 或 inspect 輸出保留 `basis` 與 `http_status`，須由主控端修改對應型別、儲存及輸出程式碼；本分支依檔案限制未更動 `types.rs` 或呼叫端。

## 對 spec 的影響建議

- D17 與 service-discovery「Readiness 判定」已足以支持本次探測，不需修改既有規格。主控端整合時可明確記錄「TCP 連不上」使用 `Pending`／`none`，並保留「連線成功但 HTTP 無效」的 `Ready`／`tcp`，避免將後者誤判為程序身分證據。

## 官方文件來源

- Rust `TcpStream::connect_timeout`、`set_read_timeout`、`set_write_timeout`：<https://doc.rust-lang.org/stable/std/net/struct.TcpStream.html>
- Rust `Read::read` 與 `Write::write`：<https://doc.rust-lang.org/stable/std/io/trait.Read.html>、<https://doc.rust-lang.org/stable/std/io/trait.Write.html>
- Rust `SocketAddr` 與 `Instant`：<https://doc.rust-lang.org/stable/std/net/enum.SocketAddr.html>、<https://doc.rust-lang.org/stable/std/time/struct.Instant.html>
- 本次未新增第三方 crate 或系統 API；Serde 為 core 已有相依。
