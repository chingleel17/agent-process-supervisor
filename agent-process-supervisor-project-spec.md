# Agent Process Supervisor — 專案規格

| 項目 | 決策 |
| --- | --- |
| 版本 | v1.5（使用者全域優先、跨專案共用、動態服務管理） |
| 修訂日期 | 2026-11-12 |
| 主要平台 | Windows 11 為 MVP 驗收基準；macOS、Linux 於 MVP 提供基本功能並如實標示限制，完整驗收於下一版；WSL runner 後續擴充 |
| 技術方向 | Rust + Tokio、單一本機 daemon、CLI／TUI client、SQLite |
| 核心定位 | 安裝一次、跨專案共用；動態啟動／探索、避免重複、落點可控、明確手動停止 |
| 交付順序 | 第一階段 CLI + skills／init；TUI 與 herdr-app mod 各自獨立交付；第二階段 MCP；第三階段選配 Web UI |

本文件為現行開發依據，取代 v1.3 的自動回收、強制 Hook 導流與桌面 GUI 規劃。工單見 `m0-m3-tasks.md`、`m4-m5-tasks.md`、`m2-m6-tasks.md`。

## 1. 問題與產品目標

Agent 經常啟動 Vite、API、watcher 或測試服務，造成重複啟動、port 衝突、輸出混入對話、服務來源不明與難以關閉。另一方面，由 Agent 啟動的服務可能已被使用者或其他 Agent 使用；Agent 結束不代表服務可以停止。

**核心使用流程：工具安裝一次 → 使用者全域 init 安裝通用 Skill 一次 → 在不同專案按需呼叫 ensure → 透過 CLI 查看同一個 daemon 的紀錄 → 使用者明確停止。** 基本操作不要求專案先執行 init、不要求預先登記服務，也不要求新增專案設定檔。

「共用」限定目前使用者及同一執行環境，不是跨使用者的系統服務，也不等於接管整台電腦所有程序。全域安裝只擴大 Skill 的可用範圍，不改變服務的 project identity、ownership 或停止授權；原生 Windows 與 WSL runner 的跨域整合仍依後續階段交付。

三個核心目標：

1. **不重複啟動**：`ensure` 辨識同專案、同執行域的既有服務；能唯讀重用手動啟動的服務。
2. **落點可控且可見**：herdr 可用時放在相符工作區的新 pane；否則由 daemon 背景管理，以 CLI／TUI 查看日誌。預設不彈新視窗、不灌入 Agent 對話。
3. **手動安全停止**：清楚顯示服務、來源及停止範圍，使用者選擇停止時才終止。失聯、逾時、不健康與疑似殘留均不構成自動終止理由。

### 非目標

- 不開發桌面 GUI、Tauri／Electron App、系統匣程式。
- 不在 MVP 建立 HTTP server、Web 前端、遠端管理、容器編排、自動重啟或自動回收政策。
- 不把 Skill 或 MCP 當成強制攔截機制，也不承諾能管理繞過工具啟動的程序。
- 不根據 port、名稱或 discovery confidence 直接終止外部程序。
- 不承諾服務跨作業系統重開機存活，或在 herdr server 停止後存活。

## 2. 階段與介面

| 階段 | 交付內容 | 完成標準 |
| --- | --- | --- |
| 第一階段 MVP | 共用 daemon、CLI、動態 ensure、最小 discovery、managed／herdr surface、全域優先／專案選配的 init、健康檢查與明確停止 | 未做專案 init／服務登記也能使用；跨專案共用且不誤合併；不需 MCP、Web UI 或 herdr；Windows 通過 L01–L12、L14–L16 的核心部分，macOS／Linux 通過基本功能驗收（§14） |
| 第二階段 | MCP stdio adapter；需要時擴充 discovery 與 WSL runner | MCP 與 CLI 結果一致；MCP 先於 Web UI 交付；WSL 不阻擋 MCP |
| 第三階段（選配） | 本機 Web UI 與薄 HTTP gateway | 瀏覽器查詢／查看日誌／明確停止；關閉網頁或 gateway 不影響服務 |
| 待需求驗證 | session 批次停止／使用關聯、明確 opt-in 的自動回收、adopt／attach、遠端管理 | 另立規格，不預留尚未需要的實作 |

### CLI、Skill 與 MCP 的取捨

CLI 是第一個穩定操作契約：人類、腳本與有 shell 工具的 Agent 都能使用；`--json` 提供結構化回傳，Skill 教導操作流程，不另建狀態機。MCP 在第二階段提供型別化輸入及工具探索，減少 shell quoting 與輸出解析負擔，但不取代 CLI，也不啟動另一份 supervisor。

預設不安裝 Hook。未來若需要強制導流，另行設計 Claude Code Hook／OpenCode plugin adapter；兩者不是同一介面，不沿用單一 PreToolUse 契約。Skill 不保證 Agent 必定遵循，須以真實平台操作驗收。

## 3. 部署架構

```text
CLI / TUI / MCP stdio（第二階段） / HTTP gateway（第三階段）
                            |
                   本機 IPC（單一核心 API）
                            |
                     Supervisor daemon
                 registry / ensure / discovery
                 health / logs / explicit stop
                      |               |
               managed backend    herdr adapter
```

- 每使用者一個 daemon，按需啟動；Windows 使用 named pipe，POSIX 使用 Unix domain socket。
- daemon 端點、registry 與日誌根目錄由使用者層級位置解析，不依目前專案或 Skill 安裝範圍改變。由不同專案呼叫仍連線同一 daemon，資料依 project／domain 分區，不為每個專案另開管理器。
- CLI、TUI、MCP、Web gateway 均為 client，共用資料模型、錯誤碼與操作語意，不各自保存服務真相。
- 以平台獨占端點／鎖實作單一實例；多 client 同時啟動只留下同一 daemon。外部端點占用時有界失敗，不覆蓋端點。
- daemon 不隨最後一個 client 關閉而退出；閒置退出預設停用。
- 關閉 CLI、TUI、Agent session、MCP stdio 或 Web gateway 均不應終止服務。
- `daemon stop` 只停止監督，不暗中呼叫 stop-session；服務保留，之後由 reconcile 找回。若平台無法保留，必須拒絕該操作並說明限制。
- 第一階段只開本機 IPC；不為未來 Web UI 提前加入 HTTP runtime 或前端依賴。
- daemon 常態只執行必要的程序監看、日誌輪替與輕量健康檢查；TUI 無需一直開啟。
- managed 服務的 stdout／stderr 預設直接接至受限權限、每次啟動獨立的日誌檔，不只接到 daemon 持有的 pipe，避免 daemon 崩潰後服務因 broken pipe 結束。MVP 只輪替／清除已停止服務的舊日誌；執行中的檔案超過門檻只提示，不宣稱有硬性容量上限，也不為輪替增加每個 scope 的 logger 程序。M0 須驗證持續輸出跨 daemon 重啟的行為。

## 4. Ownership、狀態與手動停止

### 4.1 Ownership

| 類型 | 定義 | 預設權限 |
| --- | --- | --- |
| MANAGED | 工具啟動，有程序身分及可驗證 boundary | 查詢、日誌、ensure 重用；明確指令可停止 |
| DESCENDANT | 已驗證屬於 MANAGED boundary 的後代 | 隨該 scope 明確停止 |
| OBSERVED | 由 cwd／argv／路徑等發現的外部服務 | 查詢、唯讀重用；`stoppable: false` |
| SUSPECTED | 僅有名稱、port 等不足證據 | 顯示線索；不可重用、不可停止 |

MVP 不實作 ATTACHED／adopt；需要停止外部服務時顯示 PID、來源與無停止權的原因，不提供泛用 kill-port／kill-name 操作。

重用不改變 ownership，也不轉移 `started_by_session_id`。MVP 的 session ID 僅為選填來源標籤，不建立 heartbeat、session registry 或使用關聯。清單可顯示誰啟動，但不能宣稱知道所有正在使用該服務的人；停止前由使用者查看目標資訊並決定。

### 4.2 狀態分離

- `process_status`：CREATED、STARTING、RUNNING、STOPPING、STOPPED、FAILED、UNKNOWN。
- `owner_status`：ACTIVE、ENDED、UNREACHABLE、UNKNOWN；沒有 session 證據時就是 UNKNOWN。
- `surface_status`：ACTIVE、UNREACHABLE、GONE。
- readiness、boundary quality、`last_verified` 另列欄位。

程序 RUNNING 與 owner ENDED 可以同時成立。不以 OWNER_GONE 或 ORPHANED 取代程序存活狀態，也不將「擁有者失聯」顯示為服務已停止。

### 4.3 生命週期政策

| 事件 | 行為 |
| --- | --- |
| Agent 正常結束、取消、崩潰或失聯 | 若有可信事件就更新 owner 狀態；保留全部服務 |
| 心跳／lease 逾時 | 僅為觀測資訊，不停止服務 |
| readiness 失敗 | 顯示不健康或尚未就緒，不停止、不重啟 |
| 疑似殘留 | doctor 提示來源與最後驗證時間，不自動清理 |
| 程序自行退出 | 記錄退出與狀態；不自動重啟 |
| 明確 `stop`／TUI 停止 | 驗證目標與 ownership，優雅停止；逾時後在已驗證 boundary 內強制停止 |

MVP 不提供 `stop_on_session_end`、`--stop-on-session-end` 或自動 orphan sweeper。舊設定出現時回報不支援，不能靜默啟用。也不以程序健康檢查替 Agent 自行續約：程序活著不能證明 Agent 還在。

### 4.4 明確停止契約

- `stop <scope_id>` 接受精確 scope；以名稱指定時必須限制 project／domain 並唯一解析，歧義時拒絕。
- 執行前重新核對 domain、PID、start time、ownership 與 boundary；證據不符或 surface 不可達時拒絕停止，不退回模糊 kill。
- MVP 只支援單一 scope 停止；不提供 stop-session、批次停止、selection_id 或共用 session 使用追蹤。需要停止多個服務時，使用者逐一選擇明確 scope；後續有實際需求再另訂批次契約。
- Agent 只有收到使用者停止／重啟的明確需求時才能下達破壞性操作，不能因工作完成而自行清理；Skill／MCP 描述都要明示此點。核心仍獨立驗證 ownership，不能只靠提示詞保障。
- 重複停止已退出的 scope 為冪等。停止後複驗程序樹，未知結果回傳 `CLEANUP_INCOMPLETE`，不無限重試。

## 5. 平台邊界：以保留服務為預設

### Windows

- 每個 managed scope 使用具名 Job Object，預設**不設定 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`**。
- daemon handle 關閉或 daemon 崩潰不應使受管程序連帶死亡。明確停止時使用 `TerminateJobObject`，不是透過關閉 handle 停止。
- 子程序須脫離呼叫端 console／stdio；避免繼承 Agent 的 kill-on-close Job。必要時以可用的 breakaway 啟動，再納入自身 Job；先 suspended 建立 boundary，再恢復執行，避免後代先逃逸。
- 保存受限 ACL 的 Job 名稱與程序 start time；daemon 重啟先開啟 Job 並驗證 membership，不能僅憑記錄存在宣稱重新取得完整控制。
- M0-S7 實測：Job 名稱在最後一個 handle 關閉後即無法依名稱開啟，即使成員仍存活。因此每個 managed scope 另啟動一個不顯示視窗的輔助程序，作為 Job 成員並持有 Job handle；明確停止時隨 Job 一併結束。這是 §3「不為每個 scope 增加程序」原則的明確例外，僅限 Windows、僅用於維持停止權。輔助程序被外部終止時降級為 `stoppable: false`。
- 不彈視窗以 `CREATE_NO_WINDOW` 達成；`DETACHED_PROCESS` 的後代實測會出現可見 console 視窗，不採用。
- 無法脫離外層 Job、重新取得 boundary 或確認保留能力時回報 `BOUNDARY_DEGRADED`／`PERSISTENCE_UNVERIFIED`；可驗證基本保留能力前不宣告 Windows MVP 完成。
- Job 的生命週期、重新開啟權限、root 已退出但後代存活等情境必須實測；若無法重新取得控制，僅保留觀測並回報 `stoppable: false`。

### macOS／Linux

- 建立獨立 session／process group，避免 daemon 或呼叫端離開時以 SIGHUP 連帶終止。
- 明確停止時 SIGTERM → grace period → SIGKILL；Linux 可使用 cgroup v2，不能取得時退回 process group。
- double-fork、setsid 脫離、權限提升等降低 boundary 保證；明確標示，不追殺不具 ownership 證據的程序。
- MVP 範圍：macOS／Linux 提供 managed backend 的基本功能，herdr surface 在這兩個平台不列入 MVP 驗收（auto 可降級為 managed）。完整保留、重連與停止矩陣於下一版驗收。
- Linux：cgroup v2 需使用者具委派權限，不能取得時退回 process group 並標示 boundary 品質；systemd-logind 啟用 `KillUserProcesses` 時登出會終止使用者程序，偵測到時回報 `PERSISTENCE_UNVERIFIED`。
- macOS：沒有 cgroup，只能以 process group 作為 boundary，boundary 品質固定低於 Windows Job；程序 cwd、argv 與 listener PID 經由系統 API 取得，欄位不可讀時保守降級。
- Unix domain socket 路徑有長度上限（macOS 約 104 bytes），端點位置須在上限內並維持同使用者權限。

### WSL（第二階段擴充）

每個 distro 由 Linux runner 管理 Linux PID／boundary；Windows Job 不涵蓋 WSL 程序。domain 使用 `wsl:<distro>`；一般停止禁止使用 `wsl --terminate` 或 `wsl --shutdown`。runner 失聯只更新可達性，不終止 distro。

## 6. 冪等 ensure 與程序探索

- 服務由完整啟動請求動態加入 registry，不需要先在設定檔宣告。專案設定未來可提供命令捷徑或團隊慣例，但不是初始化或啟動前提；MVP 不增加預先登記服務的設定格式。
- `ServiceKey = (canonical_project_id, execution_domain, service_name)`，**不含 port**。無明確名稱時使用保守正規化的 argv fingerprint。
- canonical path 解決 symlink、Windows 大小寫與分隔符；不同 worktree／專案不得誤合併。
- argv 正規化移除已知 port 參數，保留其他語意；位置參數 port 只對已知命令處理，不廣泛刪除數字或任意 token。
- 比對順序：registry 同 ServiceKey → 同專案與 domain 的 fingerprint → 外部 discovery 候選。外部服務必須有專案與命令證據，port 相鄰不構成同一服務。
- discovery 來源：herdr（可用時）→ 系統程序資訊 → listener 輔助；權限缺欄位時保守降級。
- `declared_port` 與 `actual_port` 分離；可探索 declared 到 declared + 10 的範圍，處理 u16 邊界。分別記錄 IPv4／IPv6 與 domain。
- 重用前必須驗證 PID + start time／foreground argv 等程序身分；實際 port 連線用於 readiness，**不能單靠有 listener 就認為原服務還活著**。
- pane、workspace、cwd 相同或 registry 記載 RUNNING 都不足以證明服務存活。
- 同 ServiceKey 的「探索 → 啟動 → 註冊」置於 daemon 內的臨界區；後到者等待並取得重用，等待有上限。
- 同 ServiceKey 但命令語意不相容時回傳 `SERVICE_CONFLICT`，附既有與請求摘要，不重用錯誤服務、不另開第二個同鍵程序。外部候選的專案或身分證據不足時只列為 SUSPECTED；若可辨識為可能衝突的啟動目標，回報 `IDENTITY_UNVERIFIED`，由人類處理，不把「不能證明」視為「不存在」。

| 結果 | 語意 |
| --- | --- |
| STARTED | 新服務已啟動；readiness 可為 pending |
| REUSED_EXISTING | 既有服務通過身分與 readiness 驗證，未啟動新程序 |
| REUSED_UNHEALTHY | 既有程序身分有效但 readiness 失敗，不自動重啟 |
| PORT_CONFLICT | 不相關服務占用宣告 port；附證據，不終止對方 |

`ensure` 一律 detach，不串流服務輸出；readiness 預設最多等 10 秒，逾時回傳 STARTED + `readiness_pending`。`run` 才是前景串流模式。JSON 至少包含 result、scope_id、process_status、owner_status、host_surface、ownership、stoppable、declared_port、actual_port、port_drifted、started_new_process、last_verified。

### 6.1 專案解析與查詢範圍

- 操作專案依序取明確 `--project <path>` → 目前工作目錄所屬的可驗證 Git worktree root → 目前工作目錄，最後 canonical 化。支援 `.git` 目錄與 linked worktree 的 `.git` 檔，不將不同 worktree 合併。
- 非 Git 專案從子目錄呼叫時，若要共用同一 ProjectId，須明確帶入相同的 `--project`；不猜測任意父目錄為專案根。monorepo 需要獨立子專案身分時亦明確指定。
- 程序的 cwd 是另一個欄位：預設呼叫端目前目錄，或由 `--cwd` 指定；不能因找到 Git root 就默默改變啟動命令的工作目錄。
- `list`／`tui` 預設目前解析的專案；`--project` 選特定專案，`--all` 顯示同使用者 daemon 已知的所有專案，兩者互斥。全專案畫面依 project 分組，顯示 root／domain 以區別同名服務。
- `--all` 不代表掃描全部磁碟或接管所有 listener。外部程序探索仍由 `discover --project` 或 ensure 的最小探索按需觸發。
- 全域 Skill 的安裝目錄、init 執行時的 cwd 及使用者家目錄，都不得被寫死為後續操作的 project／cwd。

## 7. Host surface 與 herdr

- execution domain 與 host surface 正交；`wsl:Ubuntu × herdr pane` 是合法組合。
- `auto` 順序：先重用既有服務 → herdr 相符 workspace 的**新 pane** → 建立帶專案 label 的 workspace → managed 背景程序。
- `--no-create-workspace` 可略過建立工作區；`--surface managed` 不連線 herdr；明確 `--surface herdr` 不可用則回錯，不靜默換位置。
- herdr 偵測有界（建議 500ms）；未安裝、未啟動、不相容時 auto 降級。
- 不依 stdout 是否為 TTY 禁用 herdr：Agent 呼叫 CLI 經常是非 TTY。`CI` 環境預設 managed；一般非 TTY 仍可依設定偵測 herdr。
- 先依 canonical cwd 選 workspace，再選明確 pane_id 做 split；不得使用 `--current` 或在既有忙碌 pane 注入命令。新 pane 不搶焦點。
- socket 依明確 herdr session 選項 → `HERDR_SOCKET_PATH` → `HERDR_SESSION` → 平台預設解析；Windows named pipe 不沿用 Unix socket 路徑。
- `pane.run` 為互動 shell 字串輸入，必須驗證 PowerShell／cmd quoting；無法安全表示的命令改走 managed，不猜測跳脫。
- herdr 持有程序邊界，標示 `boundary_quality: degraded`；服務日誌由 pane.read 代理，readiness 以已驗證程序身分與 port 為主，不解析終端機文字判定存活。
- 明確停止前重新驗證 pane 內仍是預期服務；再 Ctrl+C → 等待 → 必要時 close 專用 pane，之後複驗。若已變成其他工作，不關 pane。
- client detach／socket 斷線：服務可能仍活，標示 surface UNREACHABLE，不停止。
- herdr server 重啟：原程序可能死亡，還原的空 shell 不代表服務存活；驗證後記錄外部終止，不自動重啟。
- 不承諾 agent-proc 能阻止 herdr server 關閉造成的程序終止。

## 8. CLI 與 init 安裝契約

| 命令 | 用途 |
| --- | --- |
| `agent-proc init [--global \| --project <path>] [--platform <names>]` | 選擇安裝範圍與平台；推薦使用者全域，專案安裝選配 |
| `agent-proc ensure <name> -- <argv...>` | 冪等啟動／重用；支援 project、domain、cwd、port、surface、session、json |
| `agent-proc start <name> -- <argv...>` | 明確略過去重的新啟動 |
| `agent-proc run -- <argv...>` | 前景執行與串流 |
| `agent-proc list [--project <path> \| --all] [--refresh] [--json]` | 預設目前專案；可查詢全部已知專案與最後驗證時間 |
| `agent-proc inspect <scope> [--refresh] [--json]` | 詳情、程序樹、啟動來源與停止能力 |
| `agent-proc logs <scope> [--follow] [--since <time>]` | 有界日誌／追蹤輸出 |
| `agent-proc stop <scope> [--dry-run]` | 使用者明確停止單一受管服務 |
| `agent-proc discover --project <path>` | 觀測外部相關程序，不接管 |
| `agent-proc doctor [--json]` | 診斷，不終止程序 |
| `agent-proc surfaces [--json]` | surface 可用性與原因 |
| `agent-proc daemon start\|stop\|status` | 背景監督控制，不暗中停止服務 |
| `agent-proc tui [--project <path> \| --all]` | 預設目前專案，可切換全部已知專案的最小互動介面 |
| `agent-proc mcp` | 第二階段 stdio adapter |
| `agent-proc web start\|stop\|status` | 第三階段選配 Web gateway |

### 8.1 安裝範圍、平台與路徑

第一階段同時支援**目前使用者全域**與**明確專案**兩種範圍；推薦全域安裝通用 Skill，專案安裝供團隊分享或固定版本使用。全域不是系統層級安裝，不要求管理員權限、不寫其他使用者目錄。平台識別名稱固定為 `opencode`、`claudecode`、`agents`。

| 選項 | 使用者全域預設檔案 | 專案檔案（相對明確 project root） |
| --- | --- | --- |
| opencode | `~/.config/opencode/skills/agent-proc/SKILL.md` | `.opencode/skills/agent-proc/SKILL.md` |
| claudecode | `~/.claude/skills/agent-proc/SKILL.md` | `.claude/skills/agent-proc/SKILL.md` |
| agents（共用路徑，不是獨立平台） | `~/.agents/skills/agent-proc/SKILL.md` | `.agents/skills/agent-proc/SKILL.md` |

`~` 由目前使用者 home 解析，不寫死帳號。上表為平台預設；平台支援的自訂設定根目錄由 adapter 依目標版本文件解析並在 dry-run 顯示，不將 runtime／registry 目錄誤當 Skill 目錄。

```text
agent-proc init --global --platform opencode,claudecode
agent-proc init --project . --platform opencode
```

- 有 TTY 且未指定範圍時，以方向鍵單選「目前使用者全域（推薦）」或「目前專案」，再列出全部支援平台供複選：方向鍵移動、空白鍵勾選／取消勾選、Enter 確認、Esc 或 q 取消。平台預設皆不勾選，空選取時留在選單提示至少選一項，不寫入檔案；推薦值不是靜默寫入授權。範圍選單顯示 cwd 解析的專案安裝根目錄，不自動向上安裝。
- `--global` 與 `--project <path>` 互斥，組合出現時在寫入前報錯。專案目標不必有 Git；相對路徑依 init 的 cwd 解析並 canonical 化。
- 非 TTY 或 `--json` 模式必須明確指定範圍與至少一個平台；缺參數／未知平台回傳用法錯誤，不能等待互動，也不推測安裝範圍。
- 全域安裝不在目前專案建立 Skill、manifest 或服務設定；專案安裝不修改全域 Skill。init 不註冊專案、啟動服務或掃描程序。
- 六種範圍／平台組合共用同一份通用 Skill 模板；不寫死任何 project root、cwd、服務命令、port 或安裝時的專案資訊，不使用 symlink 連接兩種範圍。
- OpenCode 也會探索 Claude／agents 相容路徑；複選可能讓同名 Skill 多來源出現。先提示相容路徑重疊，推薦以所選工具的原生路徑安裝，尊重明確複選；不宣稱所有平台都讀取 `.agents`。
- 不以「專案 Skill 一律覆蓋全域 Skill」為設計前提：優先順序依平台與版本而異。檢查所選目標及目前已知可探索來源的同名 Skill，顯示來源／版本與重疊提示；無法判定實際勝出者時明示，不能宣稱已切換生效。此檢查不遞迴掃描全部磁碟或所有專案。
- `--force` 只授權備份並取代本次明確選取的目標檔，不刪除其他範圍或相容來源中的 Skill。更新全域不自動更新專案副本，反之亦然。
- 產生的 Skill frontmatter 至少有 `name: agent-proc`、具觸發條件的 description、template version metadata。
- 相同內容重跑為 no-op；只自動更新所屬 manifest 雜湊吻合的工具產生檔。被手改或無 manifest 的同名檔預設回報 conflict、不覆蓋；明確 `--force` 才備份後取代。
- 全域 manifest 存於工具的使用者持久 state 目錄下 `install-manifest.json`；專案 manifest 存於 `<project>/.agent-proc/install-manifest.json`。兩者各記錄 scope、平台、模板版本、目標根與相對路徑、安裝內容雜湊；不共用更新清單。
- 路徑必須落在本次選取的目標根內，檢查 symlink／junction 及 manifest 路徑不可逃逸；無法驗證時回報衝突，不改寫其他位置。每檔 atomic replace，失敗列出已完成／未完成項，重跑可恢復。
- 初期不改寫 CLAUDE.md、AGENTS.md、平台 settings 或 MCP 設定，不註冊 Hook、不安裝 npm 相依套件，也不由 init 啟動 daemon。
- 安裝摘要列出 scope、實際根目錄、created／updated／unchanged／conflict／failed 及重疊提示；支援 `--dry-run`、`--json`，有 conflict 或失敗回非零退出碼。
- 完成後提示平台技能重新載入方式；OpenCode 建議重新啟動 session，以實際載入驗收，不只檢查檔案存在。

### 8.2 Skill 操作流程

通用 Skill 先確認實際工作的 project／cwd／domain，再 `list --project <root> --refresh --json`，以同一 project 呼叫 `ensure --json`；依 actual_port 存取服務，不將全域安裝位置當成專案。遇到 REUSED_UNHEALTHY／PORT_CONFLICT／SERVICE_CONFLICT／IDENTITY_UNVERIFIED 先回報診斷，不自行 kill、restart 或另開同名服務。日誌按需、有界讀取，不長時間 follow 阻塞 Agent。工作完成後保留服務並摘要位置；只有使用者明確要求才以精確 scope 停止。Skill 不包含秘密、平台專屬允許全部工具設定或無限制 shell 權限。

### 8.3 通用 Skill 與專案設定的分工

- 全域 Skill 教導共通操作；專案 Skill 是選配的團隊分發／版本固定方式，不必為每個新專案複製一份。
- 基本啟動可直接給 command／cwd／port；第一階段不要求 `.agent-proc.toml` 或服務清單存在。
- 若未來實作專案設定，只記錄專案特定的命令捷徑、目錄或慣例，不取代共用 daemon，也不因缺少設定而禁止完整 CLI 請求。具體格式與設定優先序另行設計，不在本階段提前實作。

## 9. 最小 TUI（獨立規格 `add-supervisor-tui`，非 MVP）

- 單一服務列表，加詳情／最近日誌區，不製作複雜儀表板或布局編輯器。
- 預設目前專案；提供「目前專案／全部專案」切換，全專案依 project 分組並顯示路徑。切換只是同一 daemon 的查詢篩選，不建立新的 supervisor。
- 欄位：專案、服務、程序狀態、owner 狀態、actual port、ownership、surface、last_verified、stoppable。
- 操作：重新整理、查看詳情、查看日誌、停止選定服務、離開；CLI 與後續 TUI 都只停止單一服務。
- 停止前顯示精確 scope、命令摘要、專案與預期程序樹；使用者送出停止後才執行。列表刷新不能使動作套到另一列。
- OBSERVED／UNKNOWN boundary 的停止操作停用並顯示原因。只查詢不自動清理。
- client 離開不影響 daemon／服務；不另起健康檢查 scheduler；不為 watch 再維護第二套互動畫面。

## 10. MCP（第二階段，先於 Web UI）

- `agent-proc mcp` 為 stdio 薄 adapter，連線同一 daemon；協定輸出與診斷 stderr 分離。
- 工具：`proc.ensure`、`proc.list`、`proc.inspect`、`proc.tail_logs`、`proc.stop`、`proc.doctor`。
- command 使用 argv 陣列；回傳與 CLI JSON 共用 schema；日誌支援行數／位元組上限。
- stop 僅接受精確 scope_id，不以 port／模糊名稱停止；第二階段 MCP 不為了介面完整而加入尚未需要的批次停止。
- 工具描述標示唯讀／破壞性與「不得因 session 結束自動清理」；client 的工具提示不能取代 daemon 的授權與 boundary 驗證。
- MCP client 中斷不終止服務。CLI／skills 仍可獨立使用。
- 第二階段才設計平台設定檔合併／MCP 自動註冊；`.agents` 不假設有通用 MCP 設定格式。

## 11. Web UI（第三階段、選配）

採**獨立啟動的薄 HTTP gateway**，連線既有 daemon，提供靜態頁面與本機 REST API；不另存 registry 或啟動第二份 supervisor。此選擇讓未使用 Web UI 時沒有 HTTP listener 與前端執行負擔。未來若有明確需求，可改為 daemon 的可選模組，但不影響共同核心 API。

- 僅查詢、詳情、日誌、明確停止與重新整理；不做桌面安裝包。
- 同一 gateway 提供頁面與 API，不依賴獨立 Node 開發伺服器；前端技術待此階段決定，以靜態資產與小型依賴為原則。
- 預設僅 loopback，明確啟動才監聽；具本機認證、Host／Origin 驗證與狀態變更防 CSRF 設計，不把 token 放進 URL 或日誌。
- 關閉瀏覽器或 gateway 不影響 daemon／服務；Web 不可把斷線當成停止意圖。
- 遠端存取不在此階段範圍；API 認證與 gateway 安全測試為交付條件。

## 12. Registry、健康檢查與安全

資料最小集：project、scope、process、port、host_surface、event；是否獨立拆表依查詢需求決定。scope 保存 ServiceKey、argv fingerprint、選填 started_by_session_id、程序／owner／surface 狀態、boundary reference、last_verified、readiness；不加入 session／scope_session_usage 表、自動停止政策或 lease manager。

- SQLite WAL、schema version、交易與 migration；以 SQLite 交易寫 DB，不對資料庫檔使用 temp + replace。
- 儲存於使用者持久 state 目錄，不以 Temp 保存 registry；已停止服務的日誌按容量與天數清除，執行中檔案僅做容量提示，行為依 §3。
- 背景健康檢查預設 15 秒（可設 0）；輕量 PID + start time，異常時深度驗證。ensure／inspect／list --refresh 可按需觸發；所有輸出標示資料新鮮度。
- daemon 重啟 reconcile：核對 domain + PID + start time + boundary，能證明才恢復停止權。身分不一致只更新狀態，不終止。
- 本機 IPC 限同使用者權限；Job／socket／pipe 具適當 ACL，避免其他工作區冒用 scope。
- argv 直接啟動，shell 模式明確指定；stdout／stderr、事件、命令摘要及錯誤須遮罩機密；不保存明文 env secrets。
- 所有破壞性操作記錄呼叫入口、目標、時間、結果；初始化 manifest 不包含認證資料。
- 錯誤碼：INVALID_REQUEST、INIT_CONFLICT、POLICY_DENIED、PORT_CONFLICT、SERVICE_CONFLICT、IDENTITY_UNVERIFIED、BOUNDARY_DEGRADED、PERSISTENCE_UNVERIFIED、SURFACE_UNAVAILABLE、SURFACE_UNREACHABLE、START_FAILED、STOP_TIMEOUT、CLEANUP_INCOMPLETE、UNAUTHORIZED。

## 13. 里程碑與相依

里程碑編號保留既有 M0–M6 對應，M5 改為 skills／init，不再是 Hook。

| 里程碑 | 內容 | 相依 |
| --- | --- | --- |
| M0 | herdr 行為與 Windows 保留服務／Job 重連 spike | 無；及早驗證高風險假設 |
| M1／M3 | 核心型別、SQLite、單一 daemon、ensure、discovery、CLI | 可用 fixture 推進 |
| M2 | 平台保留與明確停止 boundary | M3 fixture／core；不依賴 M4 surface trait |
| M4 | managed／herdr surface、落點與重連 | M3；真實 herdr 部分依 M0 |
| M5 | 通用 CLI Skill、全域優先／專案選配 init、三平台兩範圍 | M3 穩定 CLI 契約 |
| M6 | 健康檢查、reconcile、單一服務手動停止、核心整體驗收 | M2–M5 |
| M7 | MCP stdio | MVP；先於 Web UI |
| M8 | 按需補齊 discovery／WSL | 不阻擋 M7 |
| M9 | 選配 Web gateway／UI | M7 交付、共同 API 已穩定 |

工期須在 M0 與新工單估算後重估；不沿用 v1.3 的 43 天總量或 33–36 天並行估算。

## 14. 驗收標準

本版重訂編號，舊版 A1–A33 不再作為現行工單驗收；使用下列前綴避免混淆。

| 編號 | 必須驗證的行為 |
| --- | --- |
| L01 | Agent 完成／取消／崩潰／未知 session、逾時與 readiness 失敗均不自動停止任何服務 |
| L02 | 關閉 CLI／TUI／Agent、停止或強制終止 daemon 後，managed fixture 及後代保留；Windows 不依賴 kill-on-close |
| L03 | daemon 重啟能驗證並重連存活 scope；不能重取 boundary 時標示不可停止，不誤報完整控制 |
| L04 | 精確 stop 回收 root／child／grandchild；冪等；只作用於驗證的目標；拒絕 PID 重用與證據不足 |
| L05 | OBSERVED 可唯讀重用、不可停止；不因 port 衝突或使用者要求「清理」而模糊 kill |
| L06 | 同專案 ensure 連續／跨 client 並行只啟動一個；不同專案、worktree 或 domain 不誤合併 |
| L07 | port 漂移仍可重用；不相關 listener 不足以證明身分；程序已死但 pane 還原時正常重新啟動 |
| L08 | ensure readiness 有界、detach、不串流；慢啟動回 pending；不健康既有服務不自動重啟 |
| L09 | herdr 自動落在正確新 pane、不搶焦點；auto 失敗降級；不彈窗；一般非 TTY 不錯誤禁用 herdr |
| L10 | herdr detach 不停止；server 重啟正確判為外部終止；pane 已換工作時拒絕關閉 |
| L11 | init 全域／專案 × 三平台六組合、互動推薦、非互動明確範圍／平台、互斥旗標、frontmatter、重跑、分範圍更新、手改 conflict、force 備份、dry-run、路徑逃逸及部分失敗恢復皆通過；全域不污染專案 |
| L12 | 真實 OpenCode／Claude Code 分別載入全域／專案 Skill；同名來源依平台測試不假設覆蓋；全域安裝一次後在兩個未 init 專案可操作同一 daemon，服務／cwd 不串錯；agents 相容性據實驗證 |
| L13 | TUI 查詢／日誌／refresh／明確停止可用，刷新不改變操作目標；離開不停止服務 |
| L14 | owner 狀態與程序狀態分離；不以健康程序證明 Agent 存活；停用輪詢時 refresh 仍正確 |
| L15 | 同 ServiceKey 命令語意不同回 SERVICE_CONFLICT；可能衝突但身分不足時回 IDENTITY_UNVERIFIED；不錯誤重用、不盲目重複啟動；MVP 無批次停止／session tracking 相依 |
| L16 | CLI／TUI 在目前專案及 --all 查詢共享同一 registry；跨專案同名服務可區分；無專案設定亦可動態 ensure；IPC 權限、機密遮罩、日誌輪替與 migration 通過 |
| P01 | 第二階段 MCP 與 CLI 共用契約，stdio 中斷不停止服務，型別化輸入與有界輸出通過 |
| P02 | WSL runner 執行域隔離、失聯保留、不使用 distro shutdown 停止單一服務 |
| W01 | 第三階段 Web gateway 不重複啟動 supervisor；關頁／停 gateway 不影響服務；loopback、認證與 CSRF 測試通過 |

**平台驗收範圍**：MVP 以 Windows 為必過基準；L13 與 L02／L16 的 TUI 情境移至獨立 TUI 驗收。macOS 與 Linux 須通過基本功能驗收：daemon 單一實例與 IPC 權限、managed ensure 去重、list／inspect／logs、client 與 daemon 結束後服務保留、明確停止已驗證 process group、daemon 重啟 reconcile、init 可操作；其餘項目記錄實測結果並如實標示限制。macOS／Linux 的完整 L01–L16 與 herdr 驗收列入下一版。

fixture 需涵蓋慢啟動、port 漂移、不健康、外部退出、多層後代、root 先退出及 argv 特殊字元。以 scope／start time 驗證，不依賴固定 PID。誤殺外部服務或在未收到明確停止意圖時終止已成功啟動的服務，均為 P0；建立失敗時回收該次尚未交付的部分啟動程序屬必要 rollback，只能處理該次持有有效 boundary 的新程序，不得回收重用／外部服務。

## 15. 決策與待驗證事項

- 保留 Rust／Tokio、服務識別鍵、execution domain／host surface 正交、ownership 與唯讀重用等 v1.3 核心設計。
- 廢除預設 session 自動回收、自行續 lease、orphan sweeper、必做 Hook、桌面 GUI 與 kill-on-close 預設。
- CLI + Skill 是最低相依整合，MCP 補結構化操作，不以 MCP 重寫核心。
- 使用者全域 init 為推薦入口，專案安裝選配；安裝範圍、操作專案與 daemon 範圍分離。不要求預先設定服務、不依賴各平台同名 Skill 的覆蓋規則。
- TUI 與 herdr-app 唯讀 mod 分別另立 OpenSpec，皆非第一階段交付；Web UI 是後續可選 client，不把桌面 App 換個包裝重新加入。
- Windows 具名 Job 重開、外層 Job／console 限制與 herdr pane 行為仍須 spike，文件設計不是實測保證。
- M0 必測：herdr workspace／pane ID 重啟穩定性、忙碌 pane、PowerShell／cmd quoting、命令退出辨識、events 補送、版本偵測；Windows 保留與重連矩陣。

## 16. 文件來源與版本紀錄

2026-11-12：v1.4 將規格收斂為輕量手動管理，重整工單與驗收；不代表已實作工具或已安裝 skills。

同日開發前複核：延後批次停止與 session 使用追蹤；移除短效 selection 狀態；TUI 不等待批次工單；區分平台與 herdr 停止驗收；明確區分執行中日誌保留與退出後輪替，補齊 ServiceKey 衝突及啟動失敗 rollback 契約。

2026-11-12：v1.5 明確以跨專案共用工具為核心；全域 Skill 安裝優先、專案安裝選配，新增雙範圍路徑與互斥旗標、獨立 manifest、跨來源同名提示、動態服務登記、專案／cwd 解析與 `--all` 查詢驗收。僅修訂規格，不代表已執行全域安裝。

2026-11-12：v1.5 補充平台驗收範圍：MVP 以 Windows 為驗收基準；macOS／Linux 提供基本功能並通過基本功能驗收，herdr 在這兩個平台不列入 MVP 驗收；補充 Linux cgroup 委派、systemd-logind、macOS process group 與 Unix socket 路徑長度等限制。完整跨平台驗收列入下一版。

2026-11-12：M0-S7 spike 結論納入 §5：Windows 具名 Job 需由每個 scope 的輔助程序持有 handle 才能在 daemon 重啟後重連（使用者選定方案 A），並以 `CREATE_NO_WINDOW` 取代 `DETACHED_PROCESS`。證據見 `docs/spikes/m0-s7.md`、`docs/spikes/m0-s7-handle-holder.md`。

平台 skills 路徑依官方文件查核；實作時鎖定並驗證目標版本：

- [OpenCode Agent Skills](https://opencode.ai/docs/skills/)
- [Claude Code Skills](https://code.claude.com/docs/en/skills)
- [Agent Skills 規格](https://agentskills.io/specification)
- [Microsoft Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)
- [herdr Socket API](https://herdr.dev/docs/socket-api/)
- [herdr CLI reference](https://herdr.dev/docs/cli-reference/)
- [Process Compose](https://github.com/F1bonacc1/process-compose)、[process-wrap](https://github.com/watchexec/process-wrap)、[sysinfo](https://github.com/GuillaumeGomez/sysinfo) 可供底層 spike 參考；不因列出即決定新增相依。
