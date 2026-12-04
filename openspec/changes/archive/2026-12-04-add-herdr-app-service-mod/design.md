# Design

## Context
herdr-app 支援以 `main.js` 提供檢視的 mod；服務狀態由 supervisor daemon 提供，`hc` 的 terminal 清單不能代替 registry。

## Decisions
使用來源本機終端的工作目錄執行 `list --json`，由 CLI 解析專案根；總覽以 `list --all --json` 查詢。依 project／domain 分組，以 scope ID 開啟 `inspect` 與有界 `logs`。切換範圍後丟棄先前未完成查詢的回覆。

## Risks / Trade-offs
空清單、CLI 不相容、查詢失敗應各自顯示。第一版只處理本機，不把遠端 space 的路徑當成本機路徑。註冊紀錄可含 FAILED，不能僅因有紀錄就顯示為執行中。

## 分割窗格

- 命令面板與 `agent-proc mod open --split` 都使用 Herdr App 的 `pane.split`，明確以來源窗格為目標。Herdr 的命令面板入口會暫時開啟啟動檢視以取得來源；窗格掛載後立刻關閉，只有失敗時顯示原因。服務清單只在分割窗格呈現。
- 開啟時傳入來源終端與分頁身分。分割檢視以來源終端判定專案，即使焦點移到服務窗格也不會切換專案。來源終端關閉或無法識別時，提示可切至「全部專案」，不自動切換。
- 分割檢視共用查詢與快取，可以調整寬度、查看詳情與有界日誌。關閉分割窗格只關閉檢視。
- 驗收：以 Herdr App 原生載入檢查和雙專案整合測試驗證分割命令、來源綁定、緊湊版面與關閉行為；測試不必操作使用者現有的 Herdr 視窗。
