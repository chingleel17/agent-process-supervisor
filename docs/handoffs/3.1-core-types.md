# 交付摘要：add-supervisor-mvp 3.1（M3-01）

## 完成項目

- `crates/core` 定義 ProjectId、ExecutionDomain、ServiceKey（僅 project、domain、service_name）、ScopeId、ownership、三類獨立狀態、BoundaryQuality、可序列化且不含 OS handle 的 BoundaryReference、ScopeSummary、EnsureResult／EnsureResponse，以及完整錯誤碼集合與 typed error。
- `ScopeSummary` 的 `stoppable` 依 ownership、boundary reference 與當次驗證結果推導；OBSERVED／SUSPECTED 一律為 false。ensure JSON 含規格必要欄位，欄位採 snake_case，規格列舉值採大寫底線形式。
- 定義 ProcessBackend 的 spawn／inspect／terminate，以及 Registry、ProcessObserver、HostSurfaceProvider 的最小介面。新增七項核心單元測試。
- 只在 `crates/core/Cargo.toml` 加入 serde、thiserror 及測試用 serde_json；同步更新根目錄 Cargo.lock。

## 驗證命令與結果

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：通過；core 七項測試全部通過。

## 未解決問題

- 平台邊界是否可重新取得停止權，須待 M0-S7 與後續平台實作驗證；目前 `boundary_verified` 只是由驗證流程填入的狀態，並未實作驗證流程。
- `BoundaryQuality` 暫以 VERIFIED／DEGRADED／UNVERIFIED 表示品質；各平台等級與降級細節仍待 M0 結論。ProjectId 的 canonical 化屬 3.2，尚未加入解析流程。

## 對 spec 的影響建議

- 主控端合併後可勾選 tasks.md 3.1；不需變動現有行為規格。
- 待 M0 結論出爐後，建議在 `process-boundary` spec 明定 boundary quality 各等級的名稱及「品質」與「已重新驗證停止權」的區別，以免後續各平台輸出不一致。

## 第三方套件官方文件

- serde 1.0.229：<https://docs.rs/serde/1.0.229/serde/>；欄位與列舉命名：<https://serde.rs/attr-rename.html>。
- serde_json 1.0.154：<https://docs.rs/serde_json/1.0.154/serde_json/>。
- thiserror 2.0.21：<https://docs.rs/thiserror/2.0.21/thiserror/>。
