# SQLite registry 交接摘要（tasks.md 3.4）

## 完成項目

- 使用 `rusqlite 0.42.0` 的 `bundled` feature：內嵌 SQLite 避免各主機 SQLite 版本與系統函式庫相依差異；相較 `sqlx`，此同步、本機資料庫元件可直接使用 `Connection` 與交易，不需引入 async runtime。代價是編譯時間與執行檔體積增加。
- 呼叫端注入資料庫檔案路徑與此次開機的 `boot_id`；開啟時要求 WAL、啟用外鍵，並以立即交易執行 `schema_version` 版本 1 → 2 migration。資料庫只由 SQLite 原生寫入，不以檔案 replace 更新。
- 建立 `project`、`scope`、`process`、`port`、`host_surface`、`event` 六張表。scope 保存 ServiceKey 三欄、argv fingerprint、選填啟動 session、process／owner／surface 三類狀態、readiness、JSON boundary reference、PID start time、last_verified；存活及待確認狀態使用唯一部分索引。沒有 session 使用關聯、lease 或自動停止政策資料。
- 實作 `agent_proc_core::Registry`，並提供 `ScopeRecord`、`save_record`、`get_record`、程序／port／surface／事件寫入及 `with_transaction`。既有 scope 的 trait `save` 保留原始 ownership、啟動 session、fingerprint 與 PID start time；新 scope 必須用完整紀錄 API 建立，不接受空白 fingerprint。
- 測試 ServiceKey 查詢、六表持久化、交易回滾、存活唯一性、舊版 schema 升級及升級失敗回滾、重開機舊紀錄、同檔案 WAL 更新；檔案測試在 `crates/registry-sqlite/tests/`，建立的暫存目錄由測試清理。

## 重開機與重連判斷

呼叫端需取得作業系統此次開機期間穩定、跨開機不同的識別並傳入 `SqliteRegistry::open(path, boot_id)`；registry 不自行猜測 OS 開機識別。重新開啟時，`boot_id` 不符或舊版紀錄沒有 boot id 的存活 scope 改為 `STOPPED`、撤銷 boundary 驗證並清空 `last_verified`；相同 boot id 的存活 scope 改為 `UNKNOWN`、撤銷驗證並保留在存活唯一索引內，等待 daemon 以 domain、PID、start time、argv 與 boundary 主動 reconcile。此層不會依 registry 的 RUNNING 字樣直接認定程序存活，也不會終止程序。

## 驗證命令與結果

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：通過；registry 2 項單元測試、6 項檔案整合測試皆通過。

## 未解決問題與交接需求

- `crates/core/src/traits.rs` 的 `Registry::save(&ScopeSummary)` 沒有 argv fingerprint 與 PID start time，不能安全新增完整 scope；主控端在整合 daemon 時須決定擴充 core trait／型別，以完整紀錄 API 為初始登錄入口。現有 trait 的 `save` 僅更新已存在的紀錄；core 檔案未由此分支修改。
- OS boot id 的跨平台取得、程序身分複驗、事件內容的機密遮罩，以及使用者 state 路徑與權限，須由呼叫端及後續 daemon／平台任務提供；事件 API 的 `details` 預期呼叫端先遮罩，不應傳原始 argv 或環境變數。

## 對 spec 的影響建議

- 建議在 `service-registry` 的整合契約明訂「同一次開機重連先標示 UNKNOWN，複驗完成前不恢復停止權」及 boot id 由平台層注入；也應明訂 `Registry` 新建 scope 的完整欄位契約。此處未修改 spec 或 tasks.md。

## 官方文件來源

- rusqlite bundled feature 與建置方式：https://github.com/rusqlite/rusqlite/blob/master/README.md
- rusqlite Connection／PRAGMA／交易 API：https://docs.rs/rusqlite/0.42.0/rusqlite/struct.Connection.html
- rusqlite 交易 drop 預設回滾：https://docs.rs/rusqlite/0.42.0/rusqlite/struct.Transaction.html
- SQLite WAL：https://www.sqlite.org/wal.html
- SQLite 部分索引與唯一約束：https://www.sqlite.org/partialindex.html
- SQLite 交易語意：https://www.sqlite.org/lang_transaction.html
- SQLite PRAGMA：https://www.sqlite.org/pragma.html
- serde_json 序列化 API：https://docs.rs/serde_json/1.0.154/serde_json/
