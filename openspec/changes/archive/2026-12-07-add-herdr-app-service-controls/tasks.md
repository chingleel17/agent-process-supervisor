# Tasks

## 1. 在來源目錄輸入與啟動

- [x] 1.1 在 `mods/agent-proc-services/main.js` 加入單行輸入、實際 cwd 與送出按鈕；擴充 `scripts/test-herdr-app-service-mod.mjs` 驗證空清單可輸入、全部專案及來源失效不能送出、切換 cwd 不沿用舊草稿。
- [x] 1.2 實作 argv 解析與穩定命名，以測試向量驗證空引數、含空白與反斜線的路徑、等價引號、拒絕串接，以及同專案不同目錄得到不同鍵。
- [x] 1.3 串接非前景 `ensure --json` 與操作回報；用隔離的 daemon 和 fixture 驗證首次啟動、再次取得同一 scope、衝突不重試、自然退出後刷新仍能查看已知結果。更新使用說明列出短指令及首版輸入限制。

## 2. 單一服務停止與操作一致性

- [x] 2.1 加入詳情頁停止預覽、確認、取消與不可停止原因；用面板測試斷言取消只送 dry-run、OBSERVED 不送正式 stop、兩專案同名及列表重排時正式停止只使用預覽 ID。
- [x] 2.2 區別拒絕、失敗、結果不明與成功；以延遲回覆測試連點、切換專案、關閉、逾時及跨窗格舊快取，確認操作至多送出一次且不顯示錯誤目標。補充使用說明，區別關閉窗格、取消預覽與實際停止。

## 3. 交付驗收

- [x] 3.1 更新內嵌 mod 安裝內容與說明，在隔離安裝位置驗證初裝、既有檔案衝突及明確備份更新。同步主規格對新版面板的定位，保留原唯讀版交付歷史。
- [x] 3.2 用實際 Windows herdr-app 和測試專案走過輸入 `npm run dev`、重複送出、查看日誌、關窗後服務仍在、重開面板後確認停止；另以短命指令驗證自然退出不重啟，記錄觀察到的狀態。
- [x] 3.3 執行面板整合測試、`openspec validate add-herdr-app-service-controls --strict` 及 Git Bash `sh scripts/check.sh`，全部通過才交付。

## Workflow follow-up

- 同步變更到正式規格時，一併更新 `herdr-app-service-view` 的 Purpose，讓新版面板不再被描述為僅供查閱。

## Windows 桌面驗收

- Windows 原生 herdr-app 0.1.20／hc 0.1.23，使用隔離的 App、core、supervisor daemon 與 Git 測試專案。先用內嵌安裝版本開啟窗格，再以隔離測試 mod 驅動同一份面板程式的原生 `InputState` 與操作處理函式；觀察到輸入欄 focus 事件，並用 App 自身截圖核對介面。
- 來源是 `frontend` 子目錄。`npm run dev` 首次顯示「已啟動」，再次提交顯示「已在執行」，scope 與 root PID 相同；最近日誌含 fixture 的 ready 訊息與其工作目錄。
- 關閉窗格及 App 後，CLI 仍查到相同 scope、相同 PID、狀態 `RUNNING`。重開 App 與窗格，預覽回傳同一 scope、`dry_run: true`、四個程序成員；確認後 CLI 查到 `STOPPED`。
- `npm run build` 印出完成訊息後自然退出。重新整理顯示「本次服務已結束」及原 scope 的 `STOPPED`；一般清單為 0 項，詳情與日誌仍可查看，沒有重啟，也未以 supervisor 狀態推論退出碼。
