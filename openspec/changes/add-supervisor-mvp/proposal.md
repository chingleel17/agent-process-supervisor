# Proposal

## Why

Agent 常啟動 Vite、API、watcher 等服務，造成重複啟動、port 衝突、輸出混入對話、來源不明與難以關閉；而 Agent 結束並不代表服務可以停止。需要一個安裝一次、跨專案共用的本機 supervisor，提供冪等啟動、落點可控、集中查看與「只有使用者明確要求才停止」的安全模型（依據 `../../../docs/planning/agent-process-supervisor-project-spec.md` v1.5 第一階段）。

## What Changes

- 新增每使用者單一的本機 supervisor daemon（Rust + Tokio），以 named pipe／Unix domain socket 提供 IPC；按需啟動、client 離開或 daemon 停止都不終止服務。
- 新增冪等 `ensure`：以 `ServiceKey = (canonical_project_id, execution_domain, service_name)`（不含 port）去重，動態登記服務，不需專案 init 或服務設定檔；回傳 STARTED／REUSED_EXISTING／REUSED_UNHEALTHY／PORT_CONFLICT 及衝突錯誤。
- 新增最小 discovery 與身分驗證：PID + start time + argv 等程序身分，外部服務以 OBSERVED 唯讀重用，證據不足列為 SUSPECTED。
- 新增 ownership（MANAGED／DESCENDANT／OBSERVED／SUSPECTED）與 process／owner／surface 三類狀態分離；Agent 結束、逾時、不健康、疑似殘留皆不觸發停止。
- 新增平台 boundary：Windows 具名 Job Object（不設 kill-on-close）、POSIX 獨立 session／process group（Linux 可用時採 cgroup v2）；服務日誌直接寫入每次啟動獨立的檔案。
- 平台範圍：Windows 為 MVP 驗收基準（L01–L12、L14–L16 的核心部分必過）；macOS／Linux 提供基本功能並如實標示限制，herdr 在這兩個平台降級為 managed；完整跨平台驗收列入下一版。
- 新增單一 scope 明確停止（含 `--dry-run`），停止前重新核對身分與 boundary，冪等並回報 cleanup 結果。
- 新增 host surface：managed 背景程序與 herdr 新 pane（可用時），`auto` 有界偵測並降級。
- 新增 CLI：`ensure`、`start`、`run`、`list`、`inspect`、`logs`、`stop`、`discover`、`doctor`、`surfaces`、`daemon`、`init`，非串流／非互動命令提供 `--json`，所有命令使用統一錯誤碼。
- 新增 `init`：使用者全域（推薦）或明確專案範圍，為 `opencode`、`claudecode`、`agents` 安裝同一份通用 `agent-proc` Skill，具 manifest、冪等、衝突保護與 dry-run。
- 新增 SQLite registry、背景健康檢查、daemon 重啟 reconcile、機密遮罩與破壞性操作稽核紀錄。
- 本變更不包含：獨立終端介面（`add-supervisor-tui`）、herdr-app mod（`add-herdr-app-service-mod`）、MCP（M7）、WSL runner 與完整 discovery（M8）、Web UI／HTTP gateway（M9）、Hook、桌面 GUI、自動重啟、自動回收、stop-session、批次停止、session 使用追蹤、adopt／attach、遠端管理、專案服務設定檔。

## Capabilities

### New Capabilities

- `supervisor-daemon`: 每使用者單一 daemon、同使用者權限的本機 IPC、單一實例、按需啟動與 daemon 控制，client／daemon 結束不影響服務。
- `service-ownership`: ownership 分類、process／owner／surface 狀態分離，以及「不自動停止」的生命週期政策。
- `project-resolution`: 操作專案解析、程序 cwd 分離與 `--project`／`--all` 查詢範圍。
- `service-ensure`: ServiceKey、argv 正規化、冪等 ensure／start／run、結果語意、衝突判定與並行臨界區。
- `service-discovery`: 外部程序探索、程序身分驗證、port 探測與 readiness 判定。
- `process-boundary`: 平台程序邊界、服務保留、boundary 品質降級與服務日誌檔。
- `explicit-stop`: 單一 scope 的明確停止契約、dry-run、身分複驗、冪等、cleanup 報告與破壞性操作稽核。
- `host-surface`: managed／herdr surface、自動落點、降級、herdr pane 生命週期與失聯處置。
- `service-registry`: SQLite registry、migration、健康檢查、reconcile、機密遮罩與統一錯誤碼集合。
- `cli-interface`: CLI 命令集、各命令選項、JSON 輸出與 doctor／surfaces／discover 診斷命令。
- `skill-installation`: `init` 安裝範圍、平台路徑、manifest、冪等與衝突處理，以及通用 Skill 的內容契約。

### Modified Capabilities

（無；`openspec/specs/` 目前沒有既有 capability。）

## Impact

- 全新 Rust 專案（workspace、daemon、CLI），目前 repo 尚無程式碼；既有的 `package.json`（devloop-supervisor）與 `devloop.config.json` 不屬於本產品，本變更不修改。
- 新增使用者層級 state 目錄（registry、日誌、全域 install manifest）與 daemon IPC 端點。
- 外部整合：herdr socket API（選用）、OpenCode／Claude Code／agents Skill 目錄。
- 平台相依：Windows Job Object API；Linux process group、cgroup v2、`/proc`、systemd-logind；macOS process group、libproc。
- M0 spike 結果（herdr 行為、Windows Job 保留與重連）可能修正 `process-boundary` 與 `host-surface` 的細節，修正時以本變更的 delta 更新。
