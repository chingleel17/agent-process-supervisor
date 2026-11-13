# CLI／IPC 交付摘要（tasks 3.12、3.12a）

## 完成項目

- IPC 改用 `agent_proc_core::protocol::{Request, Response, RequestHandler}`；`Listener::run(Arc<dyn RequestHandler>)` 注入業務處理者。版本握手、Ping／Status／Shutdown、同使用者端點權限與單一實例行為保留。訊框上限提高到 1 MiB，仍在配置記憶體前檢查長度。
- daemon 的組裝點集中於 `crates/cli/src/main.rs` 的 `daemon_handler()`；目前回傳 `UnwiredHandler`，所有業務請求皆回 `START_FAILED` 與「尚未接線」訊息。主控端合併 Coordinator 時，在此函式注入正式 `Arc<dyn RequestHandler>`；IPC 與 CLI 不必另訂業務契約。
- CLI 實作 ensure／start（`LaunchMode` 分流）、run（前景繼承輸出、傳遞退出碼）、list、inspect、logs。專案與 cwd 由 client 的 `ProjectResolver` 分開解析；`--` 後 argv 原樣保留。daemon 未運行時沿用按需啟動。錯誤 JSON 含 `code`、`message`、`existing` 並以非零碼退出；OBSERVED 或不可停止 scope 的文字摘要明示不可由工具停止。
- `--follow`／`--since` 與 `--stop-on-session-end` 回傳 `INVALID_REQUEST`；日誌請求預設 200 行／64 KiB，上限 10000 行／128 KiB，以免 JSON 跳脫後超過 1 MiB 訊框。
- 單元與整合測試涵蓋引號、空白、中文路徑、互斥／缺漏／未知旗標、假 handler 的請求內容與 JSON／退出碼、前景 run 退出碼、1 MiB 內大型日誌、按需啟動佔位 handler；既有版本握手／單一實例／權限測試保留。

## 驗證

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：連續執行三次，皆通過（Windows 11）。

## 未解決問題與主控端接線

- `crates/daemon/src/coordinator.rs` 目前仍只有佔位宣告；主控端需實作 Coordinator 與相依注入，並替換 `daemon_handler()`。目前真實 daemon 的 ensure／list／inspect／logs 會刻意回 `START_FAILED`，假 handler 整合測試只驗證 CLI 到 IPC 的契約，不代表服務啟動流程已完成。
- `ScopeId` 目前只是透明字串，沒有與服務名稱不重疊的格式。CLI 暫以 `scope-` 前綴或標準 UUID 外形判定為 ID，其餘視為名稱；若正式產生器使用其他格式，需在共用契約定義無歧義的解析方式並調整 `target()`。
- 現有單一連線同步 listener 在處理較慢的 ensure 時會阻塞其他請求；主控端接上實際 Coordinator 時需評估多連線與 per-key 並行，尤其 Windows named pipe 目前只有一個實例。這不影響目前假 handler 測試，但不能以此宣稱同鍵／不同鍵並行的完整驗收。
- `--follow`／`--since` 依本波範圍暫未實作；正式規格 `cli-interface` 仍列為必備功能。建議在下一波明定交付時程、logs 預設／最大長度與 UTF-8 截斷語意，並明確規定 scope ID 格式及 `matched_by` 保存來源。業務回應中的機密遮罩應由 Coordinator／資料來源在序列化前完成。

## 官方文件來源

- Rust `std::process::Command`、`ExitStatus`、`Stdio`：https://doc.rust-lang.org/stable/std/process/
- Rust Unix socket／`UnixListener`：https://doc.rust-lang.org/stable/std/os/unix/net/struct.UnixListener.html
- Microsoft Windows named pipe API（windows-sys 0.61.2）：https://microsoft.github.io/windows-docs-rs/doc/windows_sys/Win32/System/Pipes/
- serde_json 1.0.154 序列化／反序列化：https://docs.rs/serde_json/1.0.154/serde_json/
