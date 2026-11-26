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
前景模式的流程是：先註冊中斷處理 → ensure → 公布可接管的 scope 並印摘要 → 迴圈（讀新日誌、定期核對狀態）→ 收到中斷時送 stop → 印結果並結束。ensure 等待期間的一般中斷先保留旗標，成功取得 scope 後立即處理；ensure 失敗時仍以原錯誤結束。OBSERVED 不公布 scope，也不送 stop。Windows 關閉類回呼由 `OnceLock` 取得 scope；尚未得知 scope 時不送 stop，且回呼不碰終端機輸出。
- 替代方案：daemon 保存「前景租約」，client 斷線時由 daemon 自動 stop。此方案可涵蓋強制終止，但需要新增 daemon 狀態、心跳與重用語意（多個前景 client 共用同一 scope 時誰持有租約），複雜度不符合目前 MVP 規模，因此不採用，強制終止列為 Non-Goal。

### D2：中斷處理由平台層提供最小封裝
- Windows：以 `SetConsoleCtrlHandler` 處理 `CTRL_C_EVENT`、`CTRL_BREAK_EVENT`、`CTRL_CLOSE_EVENT`、`CTRL_LOGOFF_EVENT`、`CTRL_SHUTDOWN_EVENT`。前兩者只設定旗標，由主迴圈送 stop。關閉類事件中，系統約 5 秒後會強制結束程序，所以 handler 本身在同一執行緒直接送出 stop 請求並等待到期限，不依賴主迴圈。
- POSIX：以 `libc::sigaction` 註冊 SIGINT、SIGHUP、SIGTERM。三者皆由 handler 設定無鎖原子旗標，再交給主迴圈，不在訊號處理函式中執行關閉回呼。Guard 釋放時還原原本的 sigaction。
- 兩個平台都用一次性的原子停止資格保護，主迴圈應將資格保留到停止操作完成；普通中斷可再讀取旗標並提示「停止進行中」。若 Windows 收到關閉類事件但停止資格已被取得，handler 不重送 stop，最多等待 4 秒讓持有者完成，以免提早回傳導致程序在請求送達前被終止。Guard 釋放時移除 console handler。
- 替代方案：引入 `ctrlc` crate。它的 Windows 實作未涵蓋 `CTRL_CLOSE_EVENT` 的同步送出需求，而且專案已有所需的系統相依，因此不採用。

### D3：stop 送達後由 daemon 完成
CLI 送出 stop 後即使被終止，daemon 端的連線處理仍會讀完請求並執行 handler，完成後才回寫；回寫失敗不影響停止結果。實作時以整合測試確認：client 在送出 stop 後立刻斷線，服務仍被完整停止。若現行 listener 在 client 斷線時會提早取消，需要調整為完成後才丟棄回應。

### D4：managed 日誌以位移續讀
- `LogsRequest` 新增選填 `after_offset: Option<u64>` 與 `follow: bool`；日誌回應新增選填 `next_offset: Option<u64>` 與 `reset: bool`。未帶追蹤欄位的請求與回應維持原格式。協定允許未知欄位，版本維持 3；舊 daemon 忽略追蹤欄位，CLI 若沒收到 `next_offset`，會回報「daemon 版本過舊，不支援 managed 日誌追蹤」並結束，不輸出該次尾段。
- daemon 讀取 `[after_offset, 檔尾)`，每次以 `max_bytes` 為上限，只回傳到最後一個換行為止的完整行，`next_offset` 指向下一個未回傳位元組。若一整段都沒有換行且已達上限，則整段回傳，避免卡住。
- 檔案長度小於 `after_offset` 時，視為日誌被截斷或重建，回傳 `reset: true` 並從 0 開始讀。
- 遮罩規則與現行有界讀取相同，以行為單位套用。
- CLI 以約 250ms 輪詢；第一次呼叫帶 `follow: true`、不帶位移，先取得有界尾段與 `next_offset`，再用 `after_offset` 續讀。尾段末尾若尚未換行，留給續讀處理。行數上限用於首次尾段，續讀以位元組上限分批，位移按遮罩與解碼前的原始位元組計算。
- 替代方案：daemon 推送串流。需要在 IPC 加入長連線與背壓，改動面過大，因此不採用。

### D5：服務自行結束的偵測
前景迴圈約每 1 秒透過 `InspectRequest` 核對 `process_status`。狀態變為 STOPPED、FAILED、UNKNOWN 或 RELEASED_UNVERIFIED 時，managed 先讀完可續讀的日誌，再印出結束訊息並以非零碼結束；Herdr 一旦失去程序身分便不能再讀取 pane，保留先前收到的快照。自首次 IPC 失敗的嘗試起計時，成功通訊會重設計時；連續失敗達 5 秒則在輪詢檢查時視為 daemon 中斷。

前景模式與 managed `logs --follow` 的定期狀態核對帶 `refresh: true`、`skip_readiness: true`。daemon 仍校正 pending 狀態、核對程序身分與存活並儲存結果，但不發送 readiness 探測，以免探測流量混入服務日誌。`skip_readiness` 為選填，預設 `false` 且為 `false` 時不序列化；手動 `inspect --refresh` 保持原行為。舊 daemon 忽略此欄位，追蹤仍可運作，但會照常發送 readiness 探測；協定版本維持 3。

### D6：外部服務與 JSON
- ensure 結果的 ownership 為 OBSERVED 時，不進入迴圈：印摘要與說明，以非零碼結束。
- `--foreground` 與 `--json` 在 CLI 參數解析階段就拒絕，不連線 daemon。

### D7：退出碼
沿用 CLI 現有的錯誤碼對應：
- 使用者中斷且 `cleanup.complete=true`：0。
- stop 回錯誤或 `cleanup.complete=false`：1，沿用 CLI 的停止失敗退出碼。
- 服務自行結束、拒絕接管外部服務、daemon 中斷：1，或現有通用失敗碼。
實作時以單一列舉集中定義，避免分散寫死。

## Risks / Trade-offs

- [Windows 關閉視窗只有約 5 秒] → handler 直接送 stop，不等主迴圈；stop 本身期限較長，但只要請求送達，daemon 就會完成（D3）。CLI 可能來不及印出結果，這是可接受的。
- [強制終止 CLI 時服務會留在背景] → 屬於 Non-Goal；之後 `list` 會顯示 RUNNING，可再手動 stop。
- [Ctrl+C 一律停止，也會停掉其他終端機或 Agent 正在用的重用服務] → 這是使用者明確選擇的行為；在說明與 Skill 中註明 Agent 不應使用 `--foreground`。
- [輪詢造成額外 IPC 負載] → 250ms 日誌輪詢加 1 秒狀態核對，都是有界的本機呼叫；實測若影響 daemon，再調整間隔。
- [日誌在半個 UTF-8 字元或半行處切開] → 只回傳到完整換行，必要時才整段回傳；顯示時以 lossy 解碼。
