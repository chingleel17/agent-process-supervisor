# Agent Process Supervisor — M2／M6 可執行工單

**對應規格** `agent-process-supervisor-project-spec.md` v1.5  
**修訂日期** 2026-11-12  
**範圍** 平台保留與明確停止、健康檢查、reconcile、最小 TUI、MVP 驗收。

## 執行策略

M2 與 M4／M5 可並行，依賴 core 的 boundary 契約，不依賴 surface 實作。M6 於 M2–M5 整合後驗收。所有工單以手動停止為預設；移除舊版 session 自動回收、lease 自行續約與 orphan sweeper。

## M2：平台邊界

### M2-01 Windows Job 與服務保留

內容：
- 依 M0-S7 實測結果建立具名 Job，預設不設 KILL_ON_JOB_CLOSE。
- root suspended 啟動，納入 Job 後 resume；保存 Job reference／ACL、PID、start time 與 boundary evidence。
- 子程序不繼承呼叫端 stdio／console；處理外層 Job 與 breakaway，不讓 Agent 結束連帶停止服務。
- stdout／stderr 直接連到每次啟動獨立的日誌檔，驗證 daemon 崩潰不造成 broken pipe；執行中的檔案不輪替，容量超限只提示，已停止服務的舊檔才套用保留政策。
- 重新開啟具名 Job 後先核對 membership；無法證明就只觀測。
- 明確停止使用 TerminateJobObject，關 handle 不是停止操作。

驗收 L02、L03：
- Agent、CLI、TUI、console 關閉；daemon stop／強制 kill 後 root／child／grandchild 仍存活。
- daemon 重啟恢復已驗證控制；root 先退出時後代仍可辨識。
- 無法脫離外層 Job、權限不足、Job 不可開啟時明示 persistence／boundary 限制，不誤報保證。
- 正常退出與錯誤處理不因 destructor／kill-on-drop 自動終止服務。

相依：M0-S7、M3-01、M3-04。

### M2-02 POSIX backend

建立獨立 session／process group，避免 daemon／呼叫端退出導致 SIGHUP。Linux cgroup 可用時採用，否則 group fallback；記錄 membership 與降級限制。

驗收：client／daemon 退出後保留；明確 stop 可對已驗證 group 送 SIGTERM，逾時 SIGKILL；double-fork／setsid 脫離標 degraded，不誤殺其他 group。Linux 偵測 cgroup v2 委派與 systemd-logind `KillUserProcesses`，無法保證時回報 PERSISTENCE_UNVERIFIED；macOS 僅 process group，boundary 品質如實標示。MVP 以主規格 §14 的基本功能驗收為準，完整矩陣列入下一版。

相依：M3-01、M3-04，可與 Windows backend 並行。

### M2-03 明確停止協調與 cleanup report

本工單只實作 ProcessBackend 的 managed 停止：先驗證 ownership、domain、PID start time、boundary，再停止平台 boundary；不能以 port 或名稱取代 scope 證據。M4 的 HostSurfaceProvider 委派此 backend；herdr 的 Ctrl+C／close 在 M4-06 驗收，M2 不等待 M4。

驗收 L04、L05：
- grace period → 必要時強制停止 → 重新盤點 → cleanup report。
- stop 冪等；OBSERVED／證據不足／surface 不可達不停止。
- 不完整結果回 CLEANUP_INCOMPLETE，報 remaining／attempts／errors，不無限重試。

相依：M3-01 與目標平台 backend（Windows 為 M2-01，POSIX 為 M2-02）；兩個平台可獨立驗收。

### M2-04 平台整合驗收

矩陣涵蓋單程序、多層後代、shell wrapper、root 先退出、拒絕優雅停止、PID 重用、daemon 正常與異常退出、重新連線與失去控制。

驗收：L02–L05 在主要 Windows 平台通過；macOS／Linux 通過主規格 §14 的基本功能驗收，其餘結果各別記錄。明確區分「保留服務」與「完整停止保證」，不能因有 PID 就宣稱 boundary 完整。

相依：M2-03、M3-03b。

## M6：MVP 收尾

### M6-01 健康監看與 owner 狀態

內容：
- 輕量 PID + start time 輪詢預設 15 秒、可設 0；異常或 refresh／inspect／ensure 時深度驗證。
- process_status、owner_status、surface_status 分離，輸出 last_verified。
- 無 session 事件來源時 owner 為 UNKNOWN；程序健康不代表 Agent 活著，不自行續約。
- 可接收的可信 session 結束事件只更新 owner 狀態，不送停止請求。
- 不提供 stop_on_session_end；遇舊自動停止設定明確回錯。

驗收 L01、L14：
- Agent 完成／取消／失聯／崩潰、逾時、不健康均保留全部服務。
- 程序外部退出可偵測；輪詢停用時 refresh 仍正確。
- PID 重用不誤認存活；readiness 失敗不重啟、不停止。
- owner ENDED + process RUNNING 正確顯示，不用 owner_gone 取代程序狀態。

相依：M3-03、M3-05、M3-07。

### M6-02 單一 scope 停止 CLI

完成 `stop <scope_id> [--dry-run]`；名稱只能在明確 project／domain 中唯一解析，歧義回錯。預覽顯示目標、來源與程序樹；實際停止前重新核對身分，不信任舊快照。

驗收 L04、L05：無 session 仍可停止明確受管 scope；OBSERVED／證據不足拒絕；名字相同的其他專案不受影響。MVP 不實作 stop-session、selection_id、使用關聯或批次狀態管理。

相依：M3-10、M2-03。無需等待健康檢查 scheduler。

### M6-03 Reconcile 與唯讀診斷

啟動核對 registry 與 OS：domain、PID start time、argv、Job／group／pane。復原控制需要有效 boundary；僅能看見時標 stoppable false。記錄本身可校正，但不自動終止存活程序。

驗收 L03、L10：
- daemon 重啟恢復現況，不啟動第二份服務、不殺舊程序。
- PID 重用／系統重開機／跨 domain 相同 PID 不造成誤殺。
- herdr detach 標 UNREACHABLE；server 重啟且原程序死亡記外部 STOPPED。
- doctor 提供診斷與人工操作線索，不包含自動 orphan sweeper 或 repair 隱式停止。

相依：M6-01、M2-04、M4-06。

### M6-04 最小 TUI

建立服務列表 + 詳情／最近日誌區，共用 CLI API。欄位：project、name、process_status、owner_status、actual_port、ownership、surface、last_verified、stoppable。

預設目前專案，可切換全部已知專案或以 --all 進入；全專案依 project 分組並顯示 root／domain，兩個專案同名服務仍綁定各自 scope。所有查詢連同一使用者 daemon，不因 Skill 安裝範圍改變。

操作：refresh、inspect、logs、停止選定服務、quit。停止前顯示精確 scope／命令摘要／專案／程序樹，使用者送出才執行；綁定 scope_id 而不是 row index。MVP 不做批次 TUI、layout editor、常駐通知或桌面 App。

驗收 L13、L16：
- 刷新／重排時不會停止另一列；OBSERVED／無有效 boundary 不可停止。
- 關閉 TUI 不停止 daemon／服務；TUI 重開可查看原服務。
- 不另起健康 scheduler、不重複保存 registry。
- 日誌有界；遮罩機密；Windows 終端機與 herdr pane 都能操作。

相依：M6-02、M6-03。

### M6-05 發佈前一致性與整體驗收

執行主規格 L01–L16，第二階段 P01／P02 與第三階段 W01 不納入 MVP。

端到端流程：
1. 全域 init 選平台一次 → 真實 Agent 在兩個未 init／無服務設定的專案載入通用 Skill → 動態 ensure → 共用 daemon／TUI 查詢各專案及全部專案，project／cwd／port 不串錯；另測專案選配安裝與同名來源提示。
2. 手動先開服務 → ensure 唯讀重用 → 任務結束不影響服務。
3. Agent／TUI 關閉 → managed 服務保留 → daemon 重啟 reconcile → 使用者明確停止。
4. herdr 可用／不可用對照；socket 斷線／server 重啟分別處置。
5. 多 Agent／多專案並行去重、同鍵不同命令、身分不足及 PID／port 被重用負面案例。

交付條件：無已知 P0／P1；平台限制與實測證據完整；CLI help、skills 與 JSON schema 一致；不宣稱 Skill 強制 Agent 遵循。測試使用的 fixture 由測試明確收尾，不因產品預設保留而留下測試殘留。

相依：M2-04、M3-11、M4-07、M5-06、M6-04。

## 第二階段與第三階段工單入口

| 編號 | 內容 | 完成條件 |
| --- | --- | --- |
| M7-01 | MCP stdio 薄 adapter 與 CLI 共用 schema | 不複製狀態、不新增 supervisor；argv 型別化；stdout 協定／stderr 診斷分離 |
| M7-02 | proc.ensure／list／inspect／tail_logs／stop／doctor | 精確 scope、ownership 規則與 CLI 相同；有界輸出；不追加批次／session tracking |
| M7-03 | MCP 真實平台與斷線驗收 | P01；中斷不影響服務；先於任何 Web UI 交付；自動註冊另核對平台設定格式 |
| M8 | 按需完整 discovery／WSL runner | P02；與 MCP 可獨立推進，不反向阻擋 M7 |
| M9-01 | 選配 HTTP gateway，連同一 daemon | 明確啟動才監聽；同服務提供靜態資產／REST；無第二份 registry |
| M9-02 | 最小 Web 列表／詳情／日誌／明確停止 | W01；loopback、認證、Host／Origin／CSRF；關閉頁面／gateway 不停服務 |

沒有桌面 GUI、Electron／Tauri 或系統匣工單；前端框架與資源預算於 M9 開工前決定，不為尚未需要的 Web UI 提前安裝依賴。新工期於 M0 完成及各里程碑細估後建立。
