# Agent Process Supervisor — M0／M3 可執行工單

**對應規格** `agent-process-supervisor-project-spec.md` v1.5  
**修訂日期** 2026-11-12  
**範圍** 技術驗證、daemon、冪等啟動與 CLI；取代 v1.3 同名工單。

## 執行原則

- 第一階段以共用 CLI／daemon + 全域優先／專案選配 skills init + 最小 TUI 交付，不依賴 MCP、Web UI 或 Hook；操作不要求專案 init 或預先登記服務。
- 所有服務預設保留；session 消失、不健康及疑似殘留不能觸發停止。
- Rust 核心透過 trait 注入 registry、程序觀測、boundary 與 surface；型別與錯誤集中定義。
- 測試使用可控 fixture，需驗證負面情境與不誤殺；不以放寬證據條件讓測試通過。
- 估時於 M0 結束後重估，不沿用舊版總工期。

## M0：技術驗證

| 編號 | 調查項目 | 交付與完成條件 |
| --- | --- | --- |
| M0-S1 | herdr workspace／pane ID 跨 server 重啟穩定性 | 記錄 ID、原程序 PID／start time、還原後 shell；決定以穩定 ID 或 cwd + label 重新對應；不得把版面還原視為服務存活 |
| M0-S2 | 忙碌 pane、Ctrl+C 與關閉 pane | 記錄 run／send_keys／close 行為；停止前驗證身分；決定服務已換成其他工作時如何拒絕停止 |
| M0-S3 | Windows PowerShell／cmd 的 pane.run quoting | 測空白、引號、反引號、美元符號、中文與 argv；列出安全轉換規則及必須退回 managed 的案例 |
| M0-S4 | 命令退出後 pane 與 foreground process | 判斷服務退出／只剩 shell 的證據；是否能取得 exit code；不能以 pane 存在判存活 |
| M0-S5 | events.subscribe 斷線與補送 | 保存實際 payload，判斷是否需要定期 snapshot reconcile |
| M0-S6 | herdr 最低版本與 Windows named pipe | 確認偵測及相容性策略、500ms 失敗降級；不猜 Unix 路徑 |
| M0-S7 | Windows managed 保留與具名 Job 重連（最高優先） | 不設 kill-on-close；驗證 Agent／console／daemon 正常與強制退出後 root／child／grandchild 存活；新 daemon 可開啟具名 Job 並驗證 membership；涵蓋外層 Job、breakaway 權限、root 先退出、ACL 與 handle 釋放；每次啟動獨立日誌，持續輸出不因 daemon 關閉而退出；輪替僅清除已停止服務的舊檔 |

每項記錄工具版本、OS、命令、觀測證據、限制與影響的規格章節。S7 未通過時不能宣告 Windows 保留服務能力完成；失去控制時須降級為唯讀，不用 PID 追殺代替 boundary。

## M3：核心與 CLI

### M3-01 核心型別與狀態契約

產出 ProjectId、ExecutionDomain、ServiceKey、ScopeId、Ownership、ProcessStatus、OwnerStatus、SurfaceStatus、ScopeSummary 與 typed errors。

驗收：
- ServiceKey 不含 port；project canonical 化後一致，不合併不同 worktree。
- ProjectResolver 依明確 --project → Git worktree root → cwd；解析 project 不改程序 cwd，非 Git 子目錄需明確指定共用 project，不以 Skill 安裝位置識別專案。
- 程序 RUNNING 可與 owner ENDED／UNKNOWN 並存；OBSERVED 的 stoppable 為 false。
- JSON 使用 snake_case，CLI／TUI／後續 MCP 共用 schema。
- scope 只保留選填 started_by_session_id 來源標籤，不建立 session 使用關聯或 stop_on_session_end。
- 定義 ProcessBackend 的 spawn／inspect／terminate 與 BoundaryReference，M2 不等待 M4 才有共通停止契約。

相依：無。

### M3-02 argv 正規化與 fingerprint

以已知命令樣式移除具名或位置 port，保留服務語意與其他參數；Windows 正規化路徑。不任意移除 token 樣式或數字，以免誤合併不同服務。

驗收：dev 與加 port 的同一 dev 命令可匹配；build／test 不同；未知位置數字不移除；跨專案不得僅憑 fingerprint 合併。以表格案例驗證。

相依：M3-01。

### M3-03 SQLite registry

建立 project、scope、process、port、host_surface、event 資料；具 boundary reference、PID start time、三類狀態與 last_verified。SQLite WAL、交易、migration、複合索引與持久 state 路徑。不建立 session／使用關聯資料表。

驗收：查詢 ServiceKey、rollback、升級與重開機舊記錄不誤識別；不使用檔案 replace 方式寫 SQLite。無自動停止政策／lease manager。

相依：M3-01。

### M3-03b daemon 與本機 IPC

按需啟動、單一實例、版本化請求與同使用者權限；提供 daemon start／stop／status。client 離開不停止 daemon；daemon stop 不停止服務。

驗收：由兩個不同專案並行的 10 個 client 仍只建立一個使用者 daemon／registry；端點不依 cwd 或 init 範圍改變；端點被非本工具占用時有界失敗；未安裝 herdr 仍可用。M2 完成後補驗證 daemon stop／kill 後服務保留及重連。

相依：M3-01、M3-03。

### M3-04 可控程序 fixture

fixture 支援 port、port 漂移、readiness 失敗、慢啟動、定時退出、多層後代、root 先退出、拒絕優雅停止與特殊 argv。測試結束由測試本身明確回收自己建立的程序。

驗收：可跨平台重複執行；程序身分使用 PID + start time；測試 fixture 的清理行為不得成為產品自動回收政策。

相依：無，可與型別工作並行。

### M3-05 PortProbe 與程序觀測

提供 IPv4／IPv6 有界 TCP 探測、listener PID、PID start time／argv／cwd；鄰近範圍預設 +10 並處理 u16 溢位。欄位不可讀時回傳缺失證據。

驗收：5173→5174、無 listener、不健康服務、不同 domain、權限缺值；port 可連不等於 ownership 或原程序存活。

相依：M3-04。

### M3-06 同專案 discovery 與候選識別

registry ServiceKey → 同 project／domain 的 fingerprint → 外部同專案候選。先以系統觀測完成；M4 完成後接入 herdr 第一順位來源。

驗收：手動服務為 OBSERVED；相鄰 port 但命令／專案不符不重用；不同 project／worktree／domain 不誤合併。證據與 matched_by 可查詢。

相依：M3-02、M3-03、M3-05。

### M3-07 存活與 readiness 驗證

先核對程序身分（domain、PID、start time、argv／boundary），再判 readiness。pane 存在、cwd 符合與 registry RUNNING 都不充分；只有 port 可連也不充分。

驗收：原程序退出後 port 被別人接手，不能重用；PID 重用不能判活；原程序活但 readiness 失敗可判 REUSED_UNHEALTHY。身分不足保守回報，不將其誤認為已驗證服務。

相依：M3-05、M3-06。

### M3-08 EnsureCoordinator

整合 STARTED、REUSED_EXISTING、REUSED_UNHEALTHY、PORT_CONFLICT。外部服務可唯讀重用，不改 ownership；不健康與衝突不自動 restart／kill。spawn 透過抽象介面，先用 fixture／managed stub。

驗收：四種結果與 started_new_process 正確；重用不轉移 started_by_session_id；三次 ensure 只一個服務。同鍵不同命令回 SERVICE_CONFLICT；可能衝突但身分不足回 IDENTITY_UNVERIFIED，不錯誤重用也不盲目啟動。啟動失敗只 rollback 該次未交付且有有效 boundary 的新程序。

相依：M3-06、M3-07。

### M3-09 並行臨界區

daemon 內以 ServiceKey 鎖涵蓋探索、啟動、註冊整段；後到者等待並重用，有界逾時。多 CLI 都必須走同 daemon，不在 client 自行 spawn。

驗收：10 個跨 client ensure 只一個 STARTED；不同鍵不互阻塞；失敗釋鎖，不留下永久 STARTING。

相依：M3-03b、M3-08。

### M3-10 CLI／JSON 與非阻塞 ensure

建立 ensure、start、run、list、inspect、logs 與共通 project／domain 選項；完整命令即可動態加入服務，不檢查專案是否 init 或有服務設定。list 預設目前專案，--all 查同 daemon 全部已知專案，與 --project 互斥。ensure 脫離輸出，最多等待 readiness 10 秒，慢啟動回 pending。run 才串流。

驗收：摘要精簡；JSON 有穩定欄位與錯誤碼；引號／中文路徑可用；無專案設定也能操作；兩專案同名服務可在 --all 區分、預設查詢只顯示目前專案；project 解析不改 cwd；關閉 CLI 不關服務；OBSERVED 明示不可停止。

相依：M3-09；最終保留保證依 M2。

### M3-11 M3 整合驗收

執行 L05–L08、L15：手動先開 Vite 可重用、port 漂移、外部退出／PID 重用／port 被接手、同鍵不同命令、身分不足、並行去重、不同專案隔離、慢啟動不阻塞。M2／M4 完成後以真實 backend／surface 重測相關路徑。

相依：M3-10。

## 後續順序

M3 → M5 skills／init 可先交付 Agent 整合；M2 平台 boundary 與 M4 surface 可並行。M6 收斂健康檢查、reconcile、手動停止與最小 TUI；M7 MCP 先於 M9 Web UI。
