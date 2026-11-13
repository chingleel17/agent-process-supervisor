# SQLite registry 查詢與啟動資料交付摘要

## 完成項目

- `SqliteRegistry` 接上 `Registry` 的 `get_record`、`find`、`list`、`save_launch`、`get_launch` 與 `append_event`；`get_record` 與既有 `get` 共用存活優先的查詢順序。
- `list(None)` 涵蓋所有專案，`list(Some(project))` 只列該專案；依專案、服務名稱及 scope 插入順序穩定排序，包含已停止紀錄。
- schema 升至 v3，保留 v1→v2→v3 的交易式 migration。新增 `scope_launch`，以 JSON 保存已由呼叫端遮罩的 argv 與 surface 參照，另存 cwd、log_path、root_pid；重複保存同一 scope 會更新。`readiness` 原本已存在於 v1 scope 欄位與讀寫路徑，v2 升級測試確認其值保留。
- `append_event` 寫入既有 `event` 表；`details_json` 保存來源與已由呼叫端遮罩的細節，SQLite 寫入時補上 UTC 時間。新增方法往返、跨專案同名服務、清單範圍排序、v2 資料保存、migration 失敗回滾及缺少 launch 時回傳 `None` 的測試。

## 驗證命令與結果

- `cargo test -p agent-proc-registry-sqlite`：通過，4 項單元測試與 10 項整合測試。
- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：連續 3 次通過。

## 未解決問題與交接需求

- `ScopeEvent` 不含 `occurred_at`，目前由 SQLite 於插入時產生 UTC 時間；若需要呼叫端指定原始事件時間，須由主控端調整 core 契約。
- `ScopeLaunch.argv_redacted` 與 `ScopeEvent.details` 的遮罩仍由呼叫端負責，registry 不具備原始命令與遮罩規則的上下文。

## 對 spec 的影響建議

- 可在 `service-registry` 明訂事件寫入時間由 registry 產生、`details_json` 包含 `source` 與 `details`，以及同一 scope 的 launch 補充資料採更新語意；既有 spec 不需在此分支修改。

## 官方文件來源

- rusqlite 0.42.0 交易與回滾：<https://docs.rs/rusqlite/0.42.0/rusqlite/struct.Transaction.html>；查詢與參數：<https://docs.rs/rusqlite/0.42.0/rusqlite/struct.Connection.html>、<https://docs.rs/rusqlite/0.42.0/rusqlite/trait.OptionalExtension.html>、<https://docs.rs/rusqlite/0.42.0/rusqlite/macro.params.html>。
- serde 與 serde_json 1.0.154 序列化：<https://serde.rs/>、<https://docs.rs/serde_json/1.0.154/serde_json/fn.to_string.html>、<https://docs.rs/serde_json/1.0.154/serde_json/fn.from_str.html>。
- SQLite 日期時間函式（`strftime` 的 UTC `now`）：<https://www.sqlite.org/lang_datefunc.html>；交易與 migration：<https://www.sqlite.org/lang_transaction.html>。
