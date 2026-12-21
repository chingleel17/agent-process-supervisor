# Design

## Context

repo 目前沒有任何產品程式碼，只有主規格 `../../../docs/planning/agent-process-supervisor-project-spec.md` v1.5 與三份工單（`../../../docs/planning/m0-m3-tasks.md`、`../../../docs/planning/m4-m5-tasks.md`、`../../../docs/planning/m2-m6-tasks.md`）。根目錄的 `package.json`（devloop-supervisor）與 `devloop.config.json` 是既有的示範工具，與本產品無關，本變更不碰。動機見 proposal.md - Why；行為契約見各 `specs/*/spec.md`。

主要約束：
- Windows 11 為 MVP 驗收基準（L01–L12、L14–L16 的核心部分必過）；macOS／Linux 提供基本功能並通過主規格 §14 的基本功能驗收，完整驗收與 herdr 支援列入下一版；WSL runner 屬第二階段。
- 技術方向已定為 Rust + Tokio、單一本機 daemon、SQLite。
- 高風險假設（Windows Job 保留／重連、herdr pane 行為）尚未實測，必須先以 M0 spike 驗證。

## Goals / Non-Goals

**Goals:**
- 以 trait 注入 registry、程序觀測、boundary 與 surface，讓 core 可用 fixture 測試，平台與 herdr 實作可並行開發。
- CLI、TUI 共用同一 daemon API 與 JSON schema，第二階段 MCP 可直接沿用。
- 每項「不停止／不重用」的負面行為都有自動化測試覆蓋。

**Non-Goals:**
- 不為 MCP、Web gateway、WSL runner 預留實作或依賴（不加入 HTTP runtime、前端框架）。
- 不設計專案層級服務設定檔格式。
- 不實作 session 追蹤、批次停止、adopt／attach。

## Decisions

### D1. Cargo workspace 分層
建議分為 `core`（型別、ServiceKey、錯誤碼、trait：`Registry`、`ProcessObserver`、`ProcessBackend`、`HostSurfaceProvider`）、`registry-sqlite`、`platform-windows`、`platform-posix`、`surface-herdr`、`daemon`、`cli`、`fixture`（測試用程序）。
- 理由：M2（平台）、M4（surface）、M5（init）只依賴 core 契約，可並行；core 不依賴任何平台 crate。
- 替代方案：單一 crate 以 module 區分。拒絕原因：平台條件編譯與測試 fixture 容易互相污染，也較難強制「M2 不依賴 M4」。

### D2. 單一 binary，daemon 為同一執行檔的子命令
`agent-proc` 同時是 client 與 daemon（隱藏子命令 `agent-proc daemon run`）。client 發現 daemon 未運行時以 detached 方式啟動自身。
- 理由：安裝一次即可、版本必然一致。
- 替代方案：獨立 `agent-procd`。拒絕原因：增加安裝與版本不一致風險。

### D3. IPC 與單一實例
Windows 使用 named pipe（`FILE_FLAG_FIRST_PIPE_INSTANCE` 搭配同使用者 ACL），POSIX 使用 Unix domain socket（0600 權限，所在目錄 0700）加上 state 目錄中的 lock 檔。socket 位置：Linux 優先 `$XDG_RUNTIME_DIR/agent-proc/`，不存在時退回 state 目錄；macOS 須確認完整路徑在約 104 bytes 上限內，超過時改用較短的使用者專屬目錄（候選為 `$TMPDIR` 下的子目錄，只放 socket，不放 registry）。協定為長度前綴的 JSON 訊息，首個訊息交換協定版本。
- 理由：平台原生的獨占建立即可實現單一實例；JSON 與 CLI `--json` 共用 serde 型別，MCP 可直接轉接。
- 替代方案：gRPC／HTTP over loopback。拒絕原因：違反「第一階段不開網路 listener」。

### D4. Ensure 臨界區
daemon 內以 `ServiceKey → async Mutex` 的 map 實作 per-key 鎖，外加整體等待上限；鎖內完成「registry 查詢 → 身分驗證 → discovery → spawn → 註冊」。失敗路徑一律以 guard 釋放並將 scope 寫成 FAILED。
- 理由：所有 client 都走 daemon，單程序內鎖即足夠，不需要跨程序檔案鎖。

### D5. `start` 的同鍵語意
`start` 只略過 fingerprint 與外部 discovery 的重用比對；若同 ServiceKey 已有存活 scope，回傳 SERVICE_CONFLICT（已與使用者確認）。這維持「一個 ServiceKey 至多一個存活 scope」的不變量，registry 可對存活狀態建立唯一性約束。

### D6. 程序身分
身分 = `(domain, pid, start_time)`，輔以 argv 與 cwd；Windows 以 `GetProcessTimes` 取 creation time，Linux 以 `/proc/<pid>/stat` starttime，macOS 以 `proc_pidinfo`。系統程序資訊的取得可評估 `sysinfo`，但欄位缺失必須回傳「缺少證據」而非預設值。listener → PID：Windows 用 `GetExtendedTcpTable`，Linux 用 `/proc/net/tcp*` 的 inode 對應 `/proc/<pid>/fd`，macOS 用 libproc 列舉 socket fd；以上皆為候選做法，於 2.8 spike 確認權限與可行性。
- 理由：單靠 PID 或 port 會誤判 PID 重用與 port 接手（見 `service-discovery` spec）。

### D7. Windows boundary
做法：root 以 suspended 建立 → 納入具名 Job → resume；可用時 breakaway 脫離呼叫端 Job；脫離呼叫端 console／stdio；不設 `KILL_ON_JOB_CLOSE`；停止使用 `TerminateJobObject`。Job 名稱含使用者識別與 scope_id 並設定受限 DACL。breakaway 失敗時仍啟動但標示 PERSISTENCE_UNVERIFIED。
- 旗標（M0-S7 實測）：root 與輔助程序使用 `CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW`。不使用 `DETACHED_PROCESS`：實測其後代會彈出可見 console 視窗。`CREATE_NO_WINDOW` 只在 console fixture 驗證過，GUI 程式與自行要求新 console 的子程序不在保證範圍。
- Job handle 持有（M0-S7 後續實測，使用者選定方案 A）：Job 的名稱在最後一個 handle 關閉後即無法依名稱開啟，即使成員仍存活。因此每個 scope 啟動一個輔助程序（同一執行檔的隱藏子命令），以可繼承 handle 取得 Job handle、加入該 Job 後等待；Job handle 在 root 建立後才開啟 inherit 旗標，避免服務 root 繼承。`TerminateJobObject` 會連同輔助程序一併結束。實測成本約 6.7 MB working set。
- Store（MSIX）版程式：建立時即位於套件自己的 Job，只能再納入空的 Job，因此順序固定為 root（suspended）先納入、輔助程序後納入、最後 resume root。root 另設桌面應用程式政策 `PROCESS_CREATION_DESKTOP_APP_BREAKAWAY_DISABLE_PROCESS_TREE`，否則後代會逃出 Job；兩者缺一不可。一般程式再啟動 Store 版程式時仍會逃出，停止時只偵測並回報 `CLEANUP_INCOMPLETE`，不以 PID 強殺。
  - 替代方案 B（`DuplicateHandle` 進服務 root）不採用：root 先退出後即失去停止權，而 shell wrapper 啟動後自行結束很常見。
  - 替代方案 C（每使用者一個集中保管程序）未實測，不採用：有單點故障與 IPC 授權問題。
  - 「重啟後以記錄的 PID 納入新 Job」不採用：等同以 PID 取代 boundary。
  - 輔助程序被外部終止且 daemon 不在時，重啟後無法開啟 Job，降級為 `stoppable: false`。
- daemon 本身由 Agent shell 按需啟動時，也要以 breakaway 脫離 Agent 的 Job／console。外層 Job 禁止 breakaway 時不帶 breakaway 降級啟動並回報 PERSISTENCE_UNVERIFIED；輔助程序無法對抗外層 Job 的終止。實測 Claude Code shell 的外層 Job 允許 breakaway，OpenCode shell 與空白 herdr pane 不在 Job 內。
- 開發注意：`cargo run`／`cargo test` 會把子程序放進設有 kill-on-close 的 Job，保留相關的整合測試須以 breakaway 或直接執行 binary 的方式啟動 daemon。
- 參考：可評估 `process-wrap` 作為底層，但不因列出即決定引入。

### D8. POSIX boundary
`setsid()` 建立新 session；Linux 若可寫入使用者委派的 cgroup v2 子樹則為每個 scope 建立 cgroup，否則退回 process group。停止：SIGTERM → grace → SIGKILL（以 group 或 cgroup.kill）。
- 重連驗證：以 pgid + root start time 與 group 成員核對；group 仍有成員時 pgid 不會被重用，root 先退出仍可辨識後代。
- Linux：偵測 systemd-logind `KillUserProcesses` 與 linger 狀態，無法保證登出後保留時回報 PERSISTENCE_UNVERIFIED。
- macOS：只用 process group；boundary 品質標示低於 Windows Job 與 Linux cgroup。
- daemon 本身以 setsid + 重新導向 stdio 的方式脫離呼叫端終端機。
- MVP 只驗收基本功能，完整矩陣列入下一版。

### D9. 日誌
每次啟動在 `<state>/logs/<scope_id>/<start_ts>.log` 建立檔案，以 OS handle 直接交給子程序作為 stdout／stderr（兩者合併或分檔待 M0 決定）。daemon 讀取時才遮罩機密；輪替只作用於已停止 scope 的目錄。

### D10. Registry
SQLite（WAL），以 `rusqlite` 或 `sqlx` 擇一，內建 migration 版本表。資料表：`project`、`scope`、`process`、`port`、`host_surface`、`event`；`scope` 對 `(service_key)` 建立「存活狀態唯一」的部分索引。

### D11. Surface 抽象與 placement
`HostSurfaceProvider`：availability、spawn、read_output、liveness、terminate。managed provider 委派 `ProcessBackend`。`PlacementEngine` 依 `host-surface` spec 的順序選擇；herdr 先以「不可用」stub 實作，M0 完成後接真實 adapter。herdr 事件訂閱延後，首版以有界 snapshot／程序輪詢重連。

herdr spike 結論（`docs/spikes/m0-s1.md`～`m0-s6.md`，實測版本 0.9.4-preview、protocol 22）：
- workspace／pane ID 跨 server 冷重啟不變，但原程序消失、terminal ID 與 shell PID 改變；ID 只作候選定位，身分一律以 `(domain, pid, start_time)` 驗證。
- pane 存在或 `pane.process-info` 只列出 shell 都不能判定服務存活；herdr 沒有可靠的 exit code 欄位，退出碼維持 unknown。
- `events.subscribe` 斷線後不補送事件，事件只用來讓快取失效；重連後以 snapshot 加程序驗證 reconcile，並定期校正。
- quoting 採白名單：只對實測過的 PowerShell／cmd 組合使用 pane，cmd 的 `%` 等會展開的樣式一律退回 managed。
- Windows 端點為 named pipe；500ms 為整體操作期限。

### D17. Readiness 判定
身分驗證通過後，先做有界 TCP 連線，再對同一 port 送出 `GET /` 的 HTTP/1.1 請求（有界逾時）：5xx 判為不健康，其他狀態碼判為就緒；無有效 HTTP 回應（含 TLS 或非 HTTP 協定）時以 TCP 結果為準，並記錄判定依據（http／tcp）。使用者已確認要看回應碼。
- 假設：探測路徑固定為 `/`，MVP 不提供自訂健康檢查路徑或 HTTPS 探測；有需求時再加。
- 替代方案：只看 TCP。不採用，因為服務可連線但持續回 5xx 時會被誤判為健康。

### D12. init
Skill 模板以 `include_str!` 內嵌，渲染只注入模板版本；平台 adapter 回傳全域／專案的目標路徑。寫入採同目錄 temp 檔 + rename，manifest 最後寫入。路徑逃逸檢查：canonicalize 目標根與目標檔父目錄，確認前綴關係，並拒絕 reparse point／symlink 指向根外。

### D13. 獨立介面變更
終端介面及其停止確認移至 `add-supervisor-tui`；herdr-app 唯讀面板由 `add-herdr-app-service-mod` 另行交付。兩者均不阻擋 MVP。

### D14. 以名稱停止的解析範圍
`stop <name>` 的 project 依 `project-resolution` 的解析順序（明確 `--project` → Git worktree root → cwd）決定，domain 預設為目前執行域；在該範圍內必須唯一解析，否則回 INVALID_REQUEST。此為依主規格 §4.4 與 §6.1 推導的假設。

### D15. 第三方套件為未查證建議
D3 的長度前綴 JSON、D10 的 `rusqlite`／`sqlx`、D6 的 `sysinfo` 皆為建議，尚未依目前版本文件查證；開工時先查證相容性與 Windows 支援再決定。

### D16. 測試策略
- 單元測試：ServiceKey、argv 正規化（表格案例）、狀態轉移、init 路徑邏輯，放在各 crate。
- 功能測試：以 `fixture` binary（可設 port、漂移、慢啟動、不健康、定時退出、多層後代、root 先退、忽略 SIGTERM、特殊 argv）啟動真實程序，驗證 L01–L12、L14–L16 的核心部分；放在獨立的 integration test 目錄。
- 每個測試明確回收自己建立的 fixture；回收行為屬測試，不屬產品政策。
- 平台限定測試以 `cfg` 區分，Windows 為必過。

## Risks / Trade-offs

- [Windows 外層 Job 不允許 breakaway（例如某些 Agent 或終端機）] → 偵測失敗時回報 PERSISTENCE_UNVERIFIED，M0-S7 必須涵蓋 Claude Code／OpenCode 實際啟動環境。
- [具名 Job 在 daemon 重啟後無法以受限 ACL 重新開啟] → 降級為唯讀觀測；Windows MVP 完成標準依 M0-S7 結果。
- [herdr pane 行為（ID 穩定性、quoting、exit 偵測）與假設不符] → herdr 為選用 surface，auto 可降級到 managed；不符的部分在 M0 後修正 `host-surface` spec。
- [argv 正規化過寬造成誤合併] → 只處理已知命令清單，未知命令不移除任何 token，以表格測試鎖定。
- [單一 daemon 崩潰造成短暫不可用] → 服務不受影響（日誌直寫檔案），client 下次呼叫自動重啟 daemon 並 reconcile。
- [Skill 無法保證 Agent 遵循] → 不宣稱強制；以 M5-06 真實平台驗收觀察，必要時於後續階段另行設計 Hook。
- [macOS／Linux 未經完整驗收即釋出] → 以 boundary 品質、PERSISTENCE_UNVERIFIED 與 doctor 的平台限制說明如實標示；macOS／Linux 的 herdr 在 MVP 一律降級為 managed，避免未驗證的 shell quoting。
- [Linux 使用者登出後服務被 logind 終止] → 偵測並回報，不承諾保留；文件說明可啟用 linger。
- [日誌讀取時才遮罩，磁碟上的日誌檔為原文] → 日誌檔與目錄使用受限權限（僅目前使用者）；這是讓服務直寫檔案、不經 daemon pipe 的必然代價。
- [單一大型 change 範圍過廣] → tasks 依里程碑分組並保留原工單編號，可逐組 apply；必要時可再拆成多個 change。

## Migration Plan

全新產品，無既有資料或使用者需遷移。發佈步驟：
1. 依里程碑合併實作；M6-05 整體驗收通過且無已知 P0／P1 才發佈第一版 binary。
2. 使用者安裝 binary 後執行 `agent-proc init --global --platform ...`。
3. Rollback：移除 binary；已安裝的 Skill 可依 manifest 手動刪除。registry schema 自第一版起即有版本，後續升級走 migration。

## Open Questions

以下不影響 spec 或任務切分，可於實作時決定：
- 使用者 state 目錄的實際位置（例如 Windows `%LOCALAPPDATA%\agent-proc`、Linux `$XDG_STATE_HOME/agent-proc`、macOS `~/Library/Application Support/agent-proc`），以 `directories` 類套件解析。
- 停止的 grace period 預設值、ensure 臨界區等待上限、`logs` 預設行數／位元組上限、執行中日誌提示門檻。
- 已知命令的 port 參數清單初始範圍（vite、next、npm/pnpm/yarn/bun run、python -m http.server 等）。
- stdout 與 stderr 合併或分檔（依 M0-S7 的觀測）。
- `rusqlite` 與 `sqlx` 擇一。
