# Agent Process Supervisor — M5／M4 可執行工單

**對應規格** `agent-process-supervisor-project-spec.md` v1.5  
**修訂日期** 2026-11-12  
**範圍** M5 CLI skills／init、M4 host surface／herdr。

M5 採「全域通用 Skill 優先、專案安裝選配」，兩種範圍共用同一 daemon，不要求服務預先登記。第一階段不安裝 Hook、不改平台設定、不註冊 MCP。MCP 在第二階段、Web UI 之前交付。無桌面 GUI 工單。

## M5：skills 與 init

### M5-01 共用 skill 模板與 CLI workflow

以單一模板渲染 `agent-proc` skill；frontmatter 有 name、description 與 template version metadata。description 清楚涵蓋 dev server、port 衝突、查看日誌與停止需求。

正文流程：
1. 依實際工作確認 project／cwd／domain，先 list --project <root> --refresh --json；不將 Skill 的全域安裝位置或 init 時的 cwd 當成工作專案。
2. 以 ensure --json 啟動／重用，使用 actual_port，不自行重複啟動。
3. 不健康或衝突先診斷，不自行 kill／restart；按需讀取有界日誌。
4. 任務完成後保留服務、摘要位置；只有使用者明確要求才停止精確 scope。

驗收：範例符合實際 CLI help／JSON；六種範圍／平台組合共用不寫死專案的正文；不要求專案先 init 或先設定服務；不依賴 Bash 專屬語法，不含機密、任意權限授予或 session 結束清理；不宣稱 Skill 強制導流。

相依：M3-10。

### M5-02 安裝範圍、平台 adapter 與選擇流程

| platform 值 | 使用者全域預設路徑 | 相對專案路徑 |
| --- | --- | --- |
| opencode | `~/.config/opencode/skills/agent-proc/SKILL.md` | `.opencode/skills/agent-proc/SKILL.md` |
| claudecode | `~/.claude/skills/agent-proc/SKILL.md` | `.claude/skills/agent-proc/SKILL.md` |
| agents | `~/.agents/skills/agent-proc/SKILL.md` | `.agents/skills/agent-proc/SKILL.md` |

有 TTY 且未指定範圍時，以方向鍵單選「目前使用者全域（推薦）」／「目前專案」，再顯示全部三個平台供空白鍵複選；Enter 確認，Esc 或 q 取消。平台預設不勾選，空選取時提示重選、不寫入。非互動使用 `--global --platform opencode,claudecode` 或 `--project . --platform opencode`；非 TTY／--json 缺明確範圍或平台即報錯。--global 與 --project 互斥；未知平台在任何寫入前拒絕。

驗收：六組合、互動推薦、單選／複選／取消／空選擇／互斥旗標；列出 scope 與確切路徑。掃描選取目標及已知可探索的同名來源，提示版本與重疊，不依賴跨平台覆蓋順序、不掃描全部磁碟。agents 是共用路徑，不聲稱所有 Agent 都支援。自訂平台設定根目錄依鎖定版本文件測試。

相依：M5-01。

### M5-03 雙範圍路徑與安裝邊界

全域以目前使用者 home／平台設定根解析，不需管理員權限；不寫目前專案檔案。專案由明確 --project 或互動選取的 cwd 解析，canonical 化、不要求 Git、不自動向上安裝。只寫本次選取的根目錄；檢查 manifest 路徑與 symlink／junction 不逃逸，不修改另一範圍。

驗收：以暫存 home／project fixture 驗證全域不污染專案、專案不修改全域；空白、中文、Windows 大小寫、Git／非 Git、不同 cwd 的全域安裝位置一致、嵌套專案不向上安裝；不存在 project 回錯；dry-run 不建立目錄／manifest、不啟動 daemon。

相依：M5-02。

### M5-04 冪等安裝與升級

全域 manifest 放工具的使用者持久 state 目錄；專案 manifest 放 `<project>/.agent-proc/install-manifest.json`。各保存 scope、平台、目標根／相對檔案、版本與內容雜湊，互不混用。建立／更新採 per-file atomic replace；不使用 symlink。

- 同內容重跑 no-op。
- 舊工具產生檔只有與 manifest 雜湊吻合時才能自動更新。
- 手動修改或無 manifest 的同名檔預設 conflict、不覆蓋；--force 備份後取代。
- --force 只作用於明確選取目標；不刪除另一範圍或相容來源的同名 Skill。全域更新不連帶更新專案副本。
- 部分失敗保存成功項與摘要，重跑可恢復；manifest 不宣稱失敗項已安裝。

驗收：兩範圍各測新安裝、重跑、模板升級、手改檔、無 manifest、force 備份、寫入權限失敗、途中中斷後重跑；更新清單／manifest 不跨範圍，其他 skill 與平台設定不變。

相依：M5-03。

### M5-05 init CLI 與輸出

完成 `agent-proc init [--global | --project <path>] [--platform ...] [--dry-run] [--force] [--json]`。--json 不互動，缺明確範圍／平台報錯。摘要列 scope、目標根、created／updated／unchanged／conflict／failed 與重疊來源提示，衝突或失敗回非零退出碼。

驗收：輸出可機器解析，安裝後清楚說明載入方式；OpenCode 提示重啟 session。init 不改 CLAUDE.md、AGENTS.md、settings、MCP 設定，不安裝依賴或啟動 daemon。

相依：M5-04。

### M5-06 真實平台整合驗收

驗證 L11、L12：
- OpenCode／Claude Code 各測使用者全域與專案路徑；`.agents/skills` 與 `~/.agents/skills` 在已確認支援的 OpenCode 上實測，不要求其他平台支援。
- 全域安裝一次，在兩個未 init／無服務設定檔的專案操作，仍連同一 daemon，project／cwd／scope 不串錯；不是每個專案再複製 Skill。
- 測同範圍相容來源、全域與專案同名來源，記錄各平台／版本實際載入結果與安裝提示，不假設專案版優先、不能只測檔案存在。
- Agent 透過 skill 執行 list／ensure／logs；手動既有服務不重複啟動、不誤殺；任務結束保留。
- 使用者明確要求停止時，Agent 以精確 scope 操作。

相依：M5-05；完整端到端依 M2／M4。

## M4：Host surface／herdr

### M4-01 Surface 抽象與 managed provider

提供 availability、spawn、read_output、liveness、terminate；managed 委派 M2 backend。原生 boundary trait 放 core／platform，不讓 M2 反向依賴此工單。可持久化的是 boundary reference，不是 OS handle 本身。

驗收：managed 可背景啟動、保留與明確停止；provider 不因 drop／client 離線清理程序；stoppable 由有效 boundary 決定。

相依：M3-01、M3-05；真實 managed boundary 依 M2。

### M4-02 Surface 資料與 PlacementEngine

保存 kind、workspace／pane ID、boundary quality、surface 狀態。流程：重用 → herdr 相符 workspace 新 pane → 新 workspace → managed。先用 herdr unavailable stub。

驗收：auto 失敗降級；明確 --surface herdr 不可用回錯；--surface managed 不探測 herdr；CI 預設 managed；非 TTY 不直接視為 CI；任何路徑不彈窗。

相依：M4-01、M3-03。

### M4-03 herdr 偵測與版本相容

socket 解析順序依主規格；區分 Agent session 與 herdr session 選項。Windows named pipe／POSIX UDS；500ms 有界 probe；不相容回 availability 診斷。

驗收：未裝、未啟動、權限失敗、逾時皆可 auto 降級；不阻塞 ensure。版本與端點規則依 spike 結果。

相依：M4-02、M0-S6。

### M4-04 Workspace 匹配、新 pane 與命令

以 canonical project root 比對 cwd／foreground_cwd；多候選採可重現規則並記錄原因。以目標 workspace 內明確 pane_id split，不用 --current，不向既有 pane 注入命令；--no-focus。

無相符 workspace 時建立帶專案 label 的工作區；--no-create-workspace 可略過。命令 quoting 依 M0-S3；無法安全表示則退回 managed。

驗收：正確專案、空白／中文路徑、從 herdr 外呼叫、從其他 workspace 呼叫、無相符 workspace、建立失敗降級。

相依：M4-03、M0-S1／S2／S3。

### M4-05 Readiness、輸出與 discovery

重用 M3 身分驗證及 PortProbe；pane.read 只用於日誌，不解析畫面判存活。無 port 的服務以已驗證程序身分標示 readiness_unknown。herdr discovery 候選與一般候選共用規則。

驗收：宣告／實際 port 分離、服務退出只剩 shell、不健康服務、不可讀 pane；只讀日誌不搶焦點。

相依：M4-04、M3-07、M0-S4。

### M4-06 失聯、重連與明確停止

client detach／socket 斷線只標 surface UNREACHABLE；server 重啟按實際程序身分更新 STOPPED，不把空 shell 當原服務。ID 是否重綁依 M0-S1，事件遺失以 snapshot 校正。

只有明確停止且 pane 仍對應該受管服務，才 Ctrl+C → grace → close 專用 pane；複驗程序退出。已執行其他工作或不可達時拒絕破壞性操作，不猜測。

驗收：L09、L10；Agent 結束不觸發上述停止序列；不能宣稱 agent-proc 保證 herdr server 重啟時服務仍存活。

相依：M4-05、M3-01 停止契約。M0-S5 的事件訂閱調查不阻擋首版：可先用有界 snapshot／程序輪詢完成重連；events.subscribe 待證明有必要再實作。

### M4-07 整合驗收

Windows 原生 herdr + 無 herdr 對照組；涵蓋 placement、日誌、外部觀測唯讀重用、detach／server restart、pane 換工作與手動停止。與 M2 一起驗證 managed 保留、停止及 daemon 重連。

相依：M4-06。

## 階段完成後

M5 完成即具 CLI skill 導流；M4 完成則落點可控。M6 補最小 TUI 供人類查看與手動停止。後續 M7 MCP、M9 Web UI 皆走同 daemon，不新增桌面 App。
