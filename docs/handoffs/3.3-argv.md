# 任務 3.3 交接摘要

## 完成項目

- `crates/core/src/fingerprint.rs` 提供 `normalize_argv(&[String], windows: bool) -> Vec<String>` 與 `fingerprint_argv(&[String], windows: bool) -> String`。呼叫端注入目標執行域是否為 Windows；啟動程序仍使用原始 argv。
- 已知命令樣式由 `KNOWN_PORT_COMMANDS` 常數表定義，可擴充：
  - `vite`：`--port <u16>`、`--port=<u16>`。
  - `next dev`：`--port <u16>`、`--port=<u16>`、`-p <u16>`、`-p=<u16>`。
  - `npm run <script>`：只在轉發分隔符 `--` 後移除 `--port`；如果分隔符後只有 port 參數，連同分隔符一起移除。
  - `pnpm/yarn/bun run <script>`：腳本名稱後轉發的 `--port`，接受有或沒有 `--` 分隔符；僅剩 port 時一併移除分隔符。
  - `python/python3 -m http.server <port>`：只移除模組名稱後第一個有效 u16 位置參數。
  - `php artisan serve`：`--port`。
  - `rails server`：`--port`、`-p`。
- 未知命令不移除 port 或位置數字；無效 port 值保持原樣。Windows 僅對明確路徑 token（磁碟機根路徑、UNC、明確 `./` 或 `../` 相對路徑）統一斜線及 ASCII 大小寫；首個 token 是這類路徑時，移除程式名稱 `.exe`／`.cmd` 尾碼。非路徑字串、引號及中文 token 保持原樣。
- 64-bit FNV-1a 以固定版本前綴與逐 token 的 little-endian u64 UTF-8 位元組長度框定資料；輸出 16 碼小寫十六進位，不依賴 Rust 預設 hasher，也沒有新增相依套件。這是重現性識別碼，不作為身分或安全性驗證。
- 模組內表格驅動測試涵蓋所有上述命令及負面案例、Windows 路徑與引號中文、token 邊界及 FNV 已知向量。

## 驗證命令與結果

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：通過；core 9 項單元測試、fixture 12 項整合測試，其餘 workspace 測試及 doc tests 均通過。
- `git diff --check`：通過；Git 提示工作樹的 LF 日後可能依設定轉為 CRLF，無空白錯誤。

## 未解決問題與整合需求

- 目前 `ScopeSummary`、`SpawnRequest`／`Registry` 介面尚未保存或傳遞 argv fingerprint；後續 3.4、3.8、3.10 的負責端須在允許修改相關型別／儲存結構時串接，並由執行域選擇 `windows`，不可直接以本機 `cfg!(windows)` 代替。此工作樹未改動 `lib.rs`、`types.rs`、`traits.rs` 或 `tasks.md`；`fingerprint` 模組已由 `lib.rs` 公開，呼叫端可使用 `agent_proc_core::fingerprint::{normalize_argv, fingerprint_argv}`。
- 本次沒有外部 crate 或系統 API；若日後擴充命令語法，應逐項確認該工具的旗標與轉發行為，並加入測試，避免錯誤合併不同服務。

## 對 spec 的影響建議

- `service-ensure` 的「已知命令」可明列本次初始清單、`npm` 的 `--` 轉發條件、僅移除有效 u16 port 與 Windows 可判定為路徑的規則；尚無必要修改現有 spec。若日後變更清單、路徑或雜湊版本，需考量既有 registry fingerprint 的重新計算／版本相容。
- 不建議單憑 fingerprint 判定外部程序身分；仍依 `service-discovery` 的專案、命令與程序身分證據核對。

## 官方文件來源

- Rust `str` 字串方法（`strip_prefix`、`strip_suffix`、`as_bytes`、`to_ascii_lowercase`）：https://doc.rust-lang.org/stable/std/primitive.str.html
- Rust `Hash` 的可攜性說明：https://doc.rust-lang.org/stable/std/hash/trait.Hash.html#portability
- Rust `DefaultHasher` 演算法未指定：https://doc.rust-lang.org/stable/std/hash/struct.DefaultHasher.html
- Rust `Path` 與 Windows 路徑前綴：https://doc.rust-lang.org/stable/std/path/struct.Path.html 、https://doc.rust-lang.org/stable/std/path/enum.Prefix.html
