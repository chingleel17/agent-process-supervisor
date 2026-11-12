# 任務 3.14：機密遮罩交接

## 完成項目

- `crates/core/src/redact.rs` 提供 `redact_argv(&[String]) -> Vec<String>` 與 `redact_text(&str) -> String`，一律以 `***` 取代偵測到的機密值。
- 可擴充的 `SECRET_KEYS` 常數清單涵蓋 token、password、api-key、secret 等變體，大小寫不敏感，連字號與底線等價；僅完整符合欄位名稱才遮罩。
- 遮罩 argv 的 `--key=value` 與 `--key value`、文字的 key=value／key: value、Authorization: Bearer、URL user:password@ 與 query 參數；保留其餘文字、引號及 UTF-8 中文。
- 模組內表格驅動單元測試涵蓋正例、中文及 `tokenizer` 等誤判案例；未新增相依套件。

## 驗證命令與結果

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：通過；core 9 項單元測試與 fixture 12 項整合測試均通過。

## 未解決問題與主控端接線需求

- 目前 CLI／daemon 的 list、inspect、logs 與事件輸出尚未實作；請在序列化及顯示前，對 argv／命令摘要呼叫 `redact_argv`，對日誌行、事件文字、錯誤訊息呼叫 `redact_text`。若輸出為結構化 JSON，應逐欄位處理，而非僅對序列化後的 JSON 字串執行文字遮罩。
- registry 不保存明文環境變數機密的要求須由 registry／daemon 實作；此模組僅處理輸出內容，並不攔截磁碟上的原始日誌。受限於本分支允許的檔案範圍，未修改其他模組及 `tasks.md` 的勾選狀態。

## 對 spec 的影響建議

- `service-registry` 的機密遮罩要求仍適用；建議後續實作明確定義所有輸出邊界及結構化欄位遮罩時機，並於 CLI 可用後補上 list／inspect／logs 的端到端驗證。

## 官方文件來源

- Rust 標準函式庫 `str::split_once`：https://doc.rust-lang.org/std/primitive.str.html#method.split_once
- Rust 標準函式庫 `str::find`：https://doc.rust-lang.org/std/primitive.str.html#method.find
- 未使用第三方 crate 或系統 API。
