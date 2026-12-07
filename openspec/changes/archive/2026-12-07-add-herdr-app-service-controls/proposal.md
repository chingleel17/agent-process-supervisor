# Proposal

## Why

使用者已在 herdr-app 的右側窗格查看服務，但要執行 `npm run dev` 或終止它仍須回到終端。讓面板接受原本的簡短命令並交給 supervisor，使用者即可在同一處啟動、查看及停止服務。

## What Changes

- 在目前本機專案顯示來源 cwd、命令輸入與「啟動服務」；自動命名，以 `ensure` 回報新啟動、已在執行或失敗。
- 在服務詳情中預覽並明確確認停止單一 scope；保留外部服務的唯讀限制。
- 自然退出後呈現 supervisor 已知的結果，不重跑。第一版不做命令分類、一次性任務模式、服務配方或歷史重啟。

## Capabilities

### New Capabilities

無。

### Modified Capabilities

- `herdr-app-service-view`：從唯讀查閱擴充為可明確操作的本機服務面板；瀏覽與關閉仍不改變生命週期。

## Impact

涉及 `mods/agent-proc-services`、mod 安裝版本更新路徑、面板測試及使用說明。沿用 CLI 與 daemon 既有身分驗證和服務管理契約，不需要 TUI 或新 registry。
