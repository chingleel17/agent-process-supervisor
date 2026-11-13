# tasks 6.1：HostSurfaceProvider 與 managed provider 交接

## 完成項目

- `crates/core/src/surface.rs`：定義 availability、spawn、read_output、liveness、terminate 契約；新增可序列化的 managed／herdr surface 類別與 registry 用參照（workspace／pane 識別及 boundary quality），以及輸出上限與回應型別。surface 參照不含 `stoppable` 欄位。
- `crates/daemon/src/managed_surface.rs`：透過 `Arc<ProcessBackend>` 注入 backend；啟動、存活檢查及終止均委派 backend。日誌依 `SpawnRequest.log_path` 自檔尾有界讀取，單次最多 64 KiB／1000 行，且套用呼叫端較小的上限；讀取與物件釋放均不清理程序。
- `crates/daemon/tests/managed_surface.rs`：使用既有 `StubBackend` 及 fixture，驗證 availability、背景啟動、模擬 client 結束及 provider drop 後仍存活、明確停止及 liveness、大檔尾端／行數／位元組／UTF-8 界線；測試 guard 自行終止所啟動程序並刪除日誌。
- 未增加相依套件，未修改 Cargo.toml 或 Cargo.lock。

## 驗證

在 Windows 11 worktree 執行，全部通過：

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`：連續 3 次通過（含新增的 1 項 core 單元測試與 2 項 managed 整合測試）。

## 未解決問題與主控端後續

- `ScopeSummary::stoppable()` 目前僅檢查 ownership、`boundary_verified` 與非空 `boundary_reference`，不會自行排除 `BoundaryReference::Stub`。整合 registry／停止協調時必須確保 Stub 永遠維持 `boundary_verified = false`；若要由型別層防範錯誤標記，須由主控端修改不在本分支範圍的 `crates/core/src/types.rs`。
- 現有 `SpawnRequest`／`SpawnedProcess` 未實作 serde，若後續 IPC 需直接傳輸這些型別，須由主控端評估並修改不在本分支範圍的 `crates/core/src/traits.rs`。本次僅要求 registry 可保存的 surface 參照序列化。
- Stub backend 無跨實例重連與正式程序邊界保證；正式保留／停止語意待平台 backend 完成。

## 對 spec 的影響建議

- `host-surface` 的 managed 需求目前無需修改；可於後續 CLI logs 規格明定預設／最大讀取行數與位元組，以及截斷時的 UTF-8 替代字元行為。本實作先以 1000 行／64 KiB 為硬上限。
- 請維持 boundary quality 與「已重新驗證停止權」分離；僅有 managed surface 或 backend 可呼叫 terminate 不代表 registry scope 可停止。

## 官方文件來源

- Rust 標準函式庫 [`File`](https://doc.rust-lang.org/stable/std/fs/struct.File.html)、[`Seek`](https://doc.rust-lang.org/stable/std/io/trait.Seek.html)、[`Read::take`](https://doc.rust-lang.org/stable/std/io/trait.Read.html#method.take)：以檔案位置及讀取器上限取得有界尾端資料。
- Rust 標準函式庫 [`Child`](https://doc.rust-lang.org/stable/std/process/struct.Child.html)：drop 不會自動終止子程序；明確終止仍委派既有 backend。
- [Serde v1.0.229 官方文件](https://github.com/serde-rs/serde/blob/v1.0.229/README.md)、[serde.rs attributes](https://serde.rs/attributes.html)：使用專案既有 serde derive 與 enum 值命名規則，未增加套件。
