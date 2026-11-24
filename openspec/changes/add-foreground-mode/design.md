# Design

## Context

- ensure／start 由 CLI 送 IPC 給 daemon，daemon 啟動服務後即回應；managed 服務由 daemon 以 Job Object／process group 啟動，不附著在使用者的終端機上，所以使用者按 Ctrl+C 時，console 事件不會直接送到服務。
- managed 日誌由 daemon 寫入 state 目錄下的檔案，`logs` 目前只讀檔尾的有界內容；`logs --follow` 只支援 Herdr（輪詢 pane 快照），managed 直接拒絕。
- 停止流程完全在 daemon 端（`stop` 請求），包含程序樹核對與完整性確認。
- `platform-windows` 已啟用 `Win32_System_Console`，`platform-posix` 已有 `libc`，處理中斷事件不需新增相依。

## Goals / Non-Goals

**Goals:**
- 前景模式完全由 CLI 端編排，daemon 端只新增 managed 日誌依位移續讀，不新增「前景 session」狀態。
- 中斷處理在 Windows（Ctrl+C、Ctrl+Break、關閉視窗）與 POSIX（SIGINT、SIGHUP、SIGTERM）行為一致。
- managed 日誌追蹤可精確續讀，同時用於 `logs --follow` 與前景模式。

**Non-Goals:**
- 不處理 CLI 被強制終止（`taskkill /F`、`kill -9`、工作管理員結束工作）的情況；這類情況服務會繼續在背景執行，可再用 `stop` 處理。
- 不讓前景模式成為預設，也不提供環境變數預設值。
- 不改變 Herdr 日誌的 best-effort 語意，也不在前景模式中把服務 attach 到目前的 console。

## Decisions

### D1：CLI 端編排，而不是 daemon 端租約
前景模式的流程是：ensure → 印摘要 → 註冊中斷處理 → 迴圈（讀新日誌、定期核對狀態）→ 收到中斷時送 stop → 印結果並結束。
- 替代方案：daemon 保存「前景租約」，client 斷線時由 daemon 自動 stop。此方案可涵蓋強制終止，但需要新增 daemon 狀態、心跳與重用語意（多個前景 client 共用同一 scope 時誰持有租約），複雜度不符合目前 MVP 規模，因此不採用，強制終止列為 Non-Goal。

### D2：中斷處理由平台層提供最小封裝
- Windows：以 `SetConsoleCtrlHandler` 處理 `CTRL_C_EVENT`、`CTRL_BREAK_EVENT`、`CTRL_CLOSE_EVENT`、`CTRL_LOGOFF_EVENT`、`CTRL_SHUTDOWN_EVENT`。前兩者只設定旗標，由主迴圈送 stop。關閉類事件中，系統約 5 秒後會強制結束程序，所以 handler 本身在同一執行緒直接送出 stop 請求並等待到期限，不依賴主迴圈。
- POSIX：以 `libc` 註冊 SIGINT、SIGHUP、SIGTERM，handler 只寫入 self-pipe 或原子旗標，由主迴圈處理。
- 兩個平台都用「stop 只送一次」的原子旗標保護，第二次中斷只印「停止進行中」。
- 替代方案：引入 `ctrlc` crate。它的 Windows 實作未涵蓋 `CTRL_CLOSE_EVENT` 的同步送出需求，而且專案已有所需的系統相依，因此不採用。

### D3：stop 送達後由 daemon 完成
CLI 送出 stop 後即使被終止，daemon 端的連線處理仍會讀完請求並執行 handler，完成後才回寫；回寫失敗不影響停止結果。實作時以整合測試確認：client 在送出 stop 後立刻斷線，服務仍被完整停止。若現行 listener 在 client 斷線時會提早取消，需要調整為完成後才丟棄回應。

### D4：managed 日誌以位移續讀
- `LogsRequest` 新增選填 `after_offset: Option<u64>`；`LogsResponse` 新增 `next_offset: Option<u64>` 與 `reset: bool`。欄位皆為選填，舊 client 不送時行為不變。協定版本是否需要調升，依現行相容規則判斷；若需要，在同一變更中處理。
- daemon 讀取 `[after_offset, 檔尾)`，每次以 `max_bytes` 為上限，只回傳到最後一個換行為止的完整行，`next_offset` 指向下一個未回傳位元組。若一整段都沒有換行且已達上限，則整段回傳，避免卡住。
- 檔案長度小於 `after_offset` 時，視為日誌被截斷或重建，回傳 `reset: true` 並從 0 開始讀。
- 遮罩規則與現行有界讀取相同，以行為單位套用。
- CLI 以約 250ms 輪詢；第一次呼叫不帶位移，先取得有界的最後一段與當下的 `next_offset`。
- 替代方案：daemon 推送串流。需要在 IPC 加入長連線與背壓，改動面過大，因此不採用。

### D5：服務自行結束的偵測
前景迴圈約每 1 秒以 `inspect --refresh` 核對 process_status。狀態變為 STOPPED、FAILED 或 UNKNOWN 時，先把剩餘日誌讀完，再印出結束訊息並以非零碼結束。IPC 連續失敗超過 5 秒則視為 daemon 中斷。

### D6：外部服務與 JSON
- ensure 結果的 ownership 為 OBSERVED 時，不進入迴圈：印摘要與說明，以非零碼結束。
- `--foreground` 與 `--json` 在 CLI 參數解析階段就拒絕，不連線 daemon。

### D7：退出碼
沿用 CLI 現有的錯誤碼對應：
- 使用者中斷且 `cleanup.complete=true`：0。
- stop 回錯誤：沿用 stop 的錯誤退出碼。
- 服務自行結束、拒絕接管外部服務、daemon 中斷：1，或現有通用失敗碼。
實作時以單一列舉集中定義，避免分散寫死。

## Risks / Trade-offs

- [Windows 關閉視窗只有約 5 秒] → handler 直接送 stop，不等主迴圈；stop 本身期限較長，但只要請求送達，daemon 就會完成（D3）。CLI 可能來不及印出結果，這是可接受的。
- [強制終止 CLI 時服務會留在背景] → 屬於 Non-Goal；之後 `list` 會顯示 RUNNING，可再手動 stop。
- [Ctrl+C 一律停止，也會停掉其他終端機或 Agent 正在用的重用服務] → 這是使用者明確選擇的行為；在說明與 Skill 中註明 Agent 不應使用 `--foreground`。
- [輪詢造成額外 IPC 負載] → 250ms 日誌輪詢加 1 秒狀態核對，都是有界的本機呼叫；實測若影響 daemon，再調整間隔。
- [日誌在半個 UTF-8 字元或半行處切開] → 只回傳到完整換行，必要時才整段回傳；顯示時以 lossy 解碼。
