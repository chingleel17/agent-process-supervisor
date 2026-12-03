# Design

## Context
herdr-app 支援以 `main.js` 提供檢視的 mod；服務狀態由 supervisor daemon 提供，`hc` 的 terminal 清單不能代替 registry。

## Decisions
從目前檢視取得本機專案根；無可靠對應時提示選擇專案。以獨立引數呼叫 `list --project <root> --json` 或 `list --all --json`；依 project／domain 分組，以 scope ID 開啟 `inspect` 與有界 `logs`。切換專案後丟棄先前未完成查詢的回覆。

## Risks / Trade-offs
空清單、CLI 不相容、查詢失敗應各自顯示。第一版只處理本機，不把遠端 space 的路徑當成本機路徑。註冊紀錄可含 FAILED，不能僅因有紀錄就顯示為執行中。
