# Tasks

## 1. managed 日誌依位移續讀（D4）

- [x] 1.1 在 core 協定的 `LogsRequest` 加入選填 `after_offset`，`LogsResponse` 加入選填 `next_offset` 與 `reset`；確認舊格式請求仍可解析、回應序列化不變，以 core 單元測試驗證向後相容
- [x] 1.2 daemon 的 managed 日誌讀取支援位移：只回傳到最後換行、達上限才整段回傳、檔案縮短時回 `reset=true` 並從 0 開始、遮罩規則不變；以 daemon 單元測試涵蓋：一般續讀、半行、無換行超量、截斷重設、遮罩
- [x] 1.3 CLI `logs --follow` 支援 managed：第一次讀有界尾段，之後依 `next_offset` 每 250ms 輪詢，`reset` 時提示「日誌已重設」；Ctrl+C 只結束追蹤不停止服務。以整合測試驗證三行新輸出各出現一次，並更新 README 與 SKILL.md 中 `logs --follow` 的說明

## 2. 中斷事件處理（D2）

- [x] 2.1 在 platform-windows 以 `SetConsoleCtrlHandler` 封裝中斷事件：區分「一般中斷」（Ctrl+C、Ctrl+Break）與「關閉類」（關閉視窗、登出、關機），關閉類可在 handler 內同步執行回呼；以單元測試驗證事件分類與只觸發一次的旗標
- [x] 2.2 在 platform-posix 以 `libc` 處理 SIGINT、SIGHUP、SIGTERM，handler 只設定旗標或寫入 self-pipe；以單元測試或對自身送訊號的測試驗證旗標被設定，且程序不會被預設行為終止

## 3. 前景模式編排（D1、D3、D5、D6、D7）

- [x] 3.1 CLI 解析 `--foreground`／`-f`：只接受於 ensure／start，與 `--json` 併用時在連線 daemon 前就以 INVALID_REQUEST 拒絕；其他命令帶此旗標時拒絕。以 CLI 參數解析測試驗證
- [x] 3.2 以單一列舉集中定義前景退出碼（使用者中斷且完整停止為 0；stop 錯誤沿用其碼；服務自行結束、拒絕外部服務、daemon 中斷為非零），以單元測試驗證對應
- [x] 3.3 實作前景迴圈：ensure 成功後印摘要；結果為 OBSERVED 時說明並以非零碼結束；否則串流日誌（Herdr 沿用 best-effort 並提示）、每秒核對狀態、IPC 連續失敗 5 秒視為 daemon 中斷。以可注入 IPC 與時鐘的單元測試涵蓋：重用、OBSERVED 拒絕、服務自行結束、daemon 中斷
- [x] 3.4 中斷時只送一次 stop：一般中斷由主迴圈送出；關閉類事件在 handler 內同步送出；重複中斷只提示「停止進行中」。以單元測試驗證只送一次，並在 Windows 以子程序送出 Ctrl+Break 的整合測試驗證服務被停止且退出碼為 0
- [x] 3.5 確認 D3：寫整合測試，client 送出 stop 請求後立即斷線，daemon 仍完整停止服務。若失敗，調整 listener 讓 handler 執行完成後再丟棄回應，並使測試通過
- [x] 3.6 更新 CLI `--help` 用法、README（前景模式範例、Ctrl+C 一律停止、強制終止時服務會留在背景）與 `crates/cli/assets/agent-proc/SKILL.md`（明確註明 Agent 不應使用 `--foreground`），並確認文件中的指令可照寫執行

## 4. 整合驗證

- [x] 4.1 Windows 實機：以 `agent-proc ensure web -f --port <port> -- php artisan serve --port=<port>`（或 Node fixture）驗證啟動後持續輸出、Ctrl+C 停止且 port 釋放、關閉視窗後 `list --history` 顯示 STOPPED、重用另一終端機啟動的服務後 Ctrl+C 也會停止；記錄結果
  - 2026-11-26 以 `php -S`（Herd 的 php.bat）、worktree 建置的 binary 與隔離 state 在 Herdr pane 驗證：持續輸出日誌；Ctrl+C 後退出碼 0、`cmd.exe` 與 `php.exe` 皆結束、port 釋放；重用背景啟動的同一服務（未啟動第二份）後 Ctrl+C 同樣停止且退出碼 0；直接關閉 pane 後 `list --history` 顯示 STOPPED 且 port 釋放。
  - 驗收中發現前景狀態核對每秒觸發 HTTP readiness 探測（30 秒內 31 筆 `GET /`），已以 `InspectRequest.skip_readiness` 修正；重測 15 秒內只剩啟動時的 1 筆。
- [x] 4.2 執行 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`，若 `scripts/check.sh` 已合併至 main 也一併執行，全部通過

## Workflow follow-up

- 實作完成並經使用者確認後合併至 main。
- add-supervisor-mvp 封存後再封存本變更，並確認 `cli-interface` 主規格合併結果。
