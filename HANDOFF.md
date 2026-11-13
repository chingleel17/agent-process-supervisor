# 3.8 Discovery 交付摘要

## 完成項目

- `crates/core/src/discovery.rs` 實作 `Discovery`：先以完整 `ServiceKey` 查 registry；命中即回傳既有 scope 與 `matched_by`，不觸發外部列舉，也不宣稱已驗證存活。
- 以 `Registry`、`ProcessObserver`、`CandidateEnumerator`、`ProjectPaths` 注入所有外部資料。路徑供應者須回傳真正的 canonical 路徑，並辨識巢狀專案／linked worktree 的根標記；discovery 本身不讀取作業系統程序或檔案系統。
- 外部候選僅在同 domain、canonical cwd 位於 project 內且沒有巢狀專案邊界、argv fingerprint 相符，並核對 PID／start time 時列為 `OBSERVED`；其餘相關線索為 `SUSPECTED`。已確認位於其他 project 或 domain 的候選不納入結果。port 和名稱只記錄線索，不參與匹配。完整匹配排在其他候選之前。
- 候選輸出 `matched_by`、原始 `ProcessEvidence`、canonical cwd、fingerprint 與程序身分證據，具備 serde 序列化能力；外部候選唯讀重用，不能停止。
- 模組內 7 項假物件單元測試涵蓋手動啟動服務、相鄰 port／命令不符、cwd 與 argv 缺失、不同 project／worktree／domain、PID 重用、registry 短路及序列化證據。

## 驗證

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：連續執行 3 次，全部通過；core 共 28 項單元測試，其中 discovery 7 項。

## 未解決問題／主控端整合需求

- 現有 `Registry::get` 只回傳 `ScopeSummary`，沒有 PID、start time 或已儲存 argv fingerprint。主控端的 ensure／reconcile 應取得完整 `ScopeRecord` 並在 registry 命中後完成身分與命令複驗；不能將此模組回傳的 registry 記錄當成存活證明。若須新增讀取完整記錄的 trait，請由主控端修改 `traits.rs` 與對應 registry 實作。
- 主控端須實作候選列舉與 `ProjectPaths`（可串接既有 ProjectResolver），提供 canonical 路徑與巢狀 Git 專案／worktree 根標記；串接 herdr／程序／listener 資料來源及 `inspect`，在對外呈現原始 argv 前套用既有機密遮罩。本輪範圍不含 daemon／CLI 介接，故尚無端到端的 `REUSED_EXISTING` 驗證。
- `ScopeSummary` 尚無 `matched_by` 與證據欄位；inspect 若需持久化查詢，主控端須在 scope 記錄或其關聯資料中保存 `ClassifiedCandidate` 的比對證據，並調整 inspect 輸出。

## 對 spec 的影響建議

- `service-discovery` 可明定 registry 命中僅屬查詢順序，必須完成身分、命令與邊界複驗才可重用；外部 `OBSERVED` 必須有 canonical project、argv fingerprint 與 `(domain, pid, start_time)` 的一致證據。
- 可明定巢狀 worktree 的 project 邊界與證據缺失時的保守處置；不同專案的已確認候選不進入本專案的 discovery 結果。

## 官方文件來源

- Rust 標準函式庫 `std::fs::canonicalize`：https://doc.rust-lang.org/std/fs/fn.canonicalize.html （路徑供應者需解析符號連結並輸出 canonical 絕對路徑）
- Rust 標準函式庫 `Path::starts_with`：https://doc.rust-lang.org/std/path/struct.Path.html#method.starts_with （以完整路徑組件比對，避免字串前綴混淆）
- Serde 1.0.229 官方原始碼／使用說明：https://github.com/serde-rs/serde/blob/v1.0.229/crates-io.md （`Serialize`／`Deserialize` derive；本專案已含此相依）
- Serde enum 表示與命名屬性：https://serde.rs/enum-representations.html 及 https://serde.rs/container-attrs.html
