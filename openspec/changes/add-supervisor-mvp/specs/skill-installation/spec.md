# Spec Delta

## Purpose

定義 `agent-proc init` 將通用 `agent-proc` Skill 安裝到使用者全域（推薦）或明確專案範圍的行為，涵蓋三個平台路徑、互動與非互動選擇、manifest 冪等更新、衝突保護，以及 Skill 內容必須遵守的操作契約。

## ADDED Requirements

### Requirement: 安裝範圍與平台路徑
init SHALL 支援 `--global` 與 `--project <path>` 兩種範圍及 `opencode`、`claudecode`、`agents` 三個平台。全域預設路徑為 `~/.config/opencode/skills/agent-proc/SKILL.md`、`~/.claude/skills/agent-proc/SKILL.md`、`~/.agents/skills/agent-proc/SKILL.md`；專案路徑為 `.opencode/`、`.claude/`、`.agents/` 下的 `skills/agent-proc/SKILL.md`。`~` 由目前使用者 home 解析。

#### Scenario: 全域安裝兩平台
- **WHEN** 執行 `agent-proc init --global --platform opencode,claudecode`
- **THEN** 只在使用者 home 下的兩個平台路徑建立 Skill，目前專案不產生任何檔案

#### Scenario: 專案安裝
- **WHEN** 執行 `agent-proc init --project . --platform opencode`
- **THEN** 只建立 `<project>/.opencode/skills/agent-proc/SKILL.md` 與專案 manifest，不修改全域 Skill

### Requirement: 全域安裝權限與自訂設定根
全域安裝 SHALL 只寫入目前使用者可寫的位置，MUST NOT 要求管理員權限或寫入其他使用者目錄。平台支援自訂設定根目錄時，adapter SHALL 依鎖定版本的平台文件解析，並在 dry-run 顯示實際路徑；MUST NOT 將工具的 runtime 或 registry 目錄當成 Skill 目錄。

#### Scenario: 一般使用者權限安裝
- **WHEN** 以非管理員身分執行 `agent-proc init --global --platform claudecode`
- **THEN** 安裝成功，不要求提升權限

#### Scenario: 平台使用自訂設定根
- **WHEN** 平台的自訂設定根目錄已依其文件設定，執行 `init --global --dry-run`
- **THEN** dry-run 顯示依該設定解析出的 Skill 路徑

### Requirement: 參數驗證
`--global` 與 `--project` MUST 互斥；未知平台、缺少範圍或平台 MUST 在任何寫入前以用法錯誤失敗。非 TTY 或 `--json` 模式 MUST 明確指定範圍與至少一個平台，不得等待互動或推測。

#### Scenario: 互斥旗標
- **WHEN** 執行 `agent-proc init --global --project . --platform opencode`
- **THEN** 命令失敗且未寫入任何檔案

#### Scenario: 非 TTY 缺少範圍
- **WHEN** 以非 TTY 執行 `agent-proc init --platform claudecode`
- **THEN** 命令立即以用法錯誤失敗，不等待輸入

#### Scenario: 未知平台
- **WHEN** 執行 `agent-proc init --global --platform cursor`
- **THEN** 命令在寫入前失敗並列出支援的平台

### Requirement: 互動選擇流程
有 TTY 且未指定範圍時，init SHALL 以方向鍵單選「目前使用者全域（推薦）」或「目前專案」，再列出全部支援平台供複選。平台選單 MUST 支援方向鍵移動、空白鍵切換勾選、Enter 確認、Esc 或 q 取消，且預設不勾選任何平台；空選取時 SHALL 提示至少選一項並留在選單，不寫入檔案。推薦值 MUST NOT 被視為靜默寫入授權。範圍選單 MUST 顯示 cwd 解析出的專案安裝根目錄，不自動向上安裝。

#### Scenario: 互動取消
- **WHEN** 使用者在任一互動選單按 Esc 或 q 取消
- **THEN** init 結束且未寫入任何檔案

#### Scenario: 空白鍵複選平台
- **WHEN** 使用者以方向鍵移動並用空白鍵勾選 OpenCode 與 Claude Code，再按 Enter
- **THEN** init 僅將這兩個平台加入安裝計畫，不必輸入平台名稱或逗號

#### Scenario: 空選取不安裝
- **WHEN** 使用者未勾選任何平台就按 Enter
- **THEN** init 顯示至少選擇一個平台的提示，留在平台選單且未寫入任何檔案

### Requirement: 專案目標解析
專案安裝的路徑 SHALL 依 init 的 cwd 解析並 canonical 化，不要求 Git；目標不存在時 MUST 回錯。

#### Scenario: 不存在的專案路徑
- **WHEN** 執行 `agent-proc init --project D:\not-exist --platform opencode`
- **THEN** 命令失敗且未建立該目錄

#### Scenario: 嵌套專案
- **WHEN** 在嵌套於另一個 Git repo 內的子目錄以 `--project .` 安裝
- **THEN** Skill 安裝於該子目錄，不安裝到外層 repo

### Requirement: 單一通用模板
六種範圍／平台組合 SHALL 使用同一份通用 Skill 模板，MUST NOT 寫死 project root、cwd、服務命令、port 或安裝時的專案資訊，也不得以 symlink 連接兩種範圍。frontmatter MUST 包含 `name: agent-proc`、具觸發條件的 description 與 template version metadata。

#### Scenario: 比較兩範圍內容
- **WHEN** 同版本工具分別安裝全域與專案 Skill
- **THEN** 兩份 SKILL.md 內容相同且皆為一般檔案

### Requirement: Skill 操作流程內容
Skill 正文 SHALL 教導：先確認實際工作的 project／cwd／domain，執行 `list --project <root> --refresh --json`，再以同一 project 執行 `ensure --json` 並使用 actual_port；遇 REUSED_UNHEALTHY、PORT_CONFLICT、SERVICE_CONFLICT、IDENTITY_UNVERIFIED 先回報診斷；日誌按需有界讀取；工作完成後保留服務並摘要位置。

#### Scenario: 範例與 CLI 一致
- **WHEN** 將 Skill 中的每個命令範例在實際 CLI 上執行或比對 `--help`
- **THEN** 命令與旗標皆存在，JSON 欄位名稱一致

### Requirement: Skill 禁止事項
Skill MUST 明示 Agent 只有在使用者明確要求時才能以精確 scope 停止或重啟服務，不得因工作完成或 session 結束而清理；MUST NOT 包含機密、允許全部工具的設定、無限制 shell 權限或 Bash 專屬語法，也不得宣稱 Skill 能強制導流。

#### Scenario: 檢查 Skill 內容
- **WHEN** 審查產生的 SKILL.md
- **THEN** 內容包含「僅在使用者明確要求時停止」的規則，且無 kill、restart 自動清理指示

### Requirement: 獨立 manifest
全域 manifest SHALL 存於工具使用者持久 state 目錄的 `install-manifest.json`；專案 manifest 存於 `<project>/.agent-proc/install-manifest.json`。兩者各記錄 scope、平台、模板版本、目標根、相對路徑與內容雜湊，MUST NOT 共用更新清單。

#### Scenario: 全域更新不影響專案
- **WHEN** 已有全域與專案安裝，使用者以新版執行 `init --global`
- **THEN** 只更新全域 Skill 與全域 manifest，專案副本不變

### Requirement: 冪等與衝突保護
相同內容重跑 SHALL 為 no-op；只有雜湊與 manifest 吻合的工具產生檔可自動更新。被手改或無 manifest 的同名檔 MUST 回報 INIT_CONFLICT 且不覆蓋；`--force` 只授權備份並取代本次選取的目標檔，不刪除其他範圍或相容來源的 Skill。

#### Scenario: 重跑相同版本
- **WHEN** 連續執行兩次相同的 init
- **THEN** 第二次所有項目為 unchanged，檔案未被改寫

#### Scenario: 手改後重跑
- **WHEN** 使用者手動修改已安裝的 SKILL.md 後執行 init
- **THEN** 該檔回報 conflict、內容保留，退出碼非零

#### Scenario: 使用 --force
- **WHEN** 對 conflict 的檔案執行 `init --global --platform claudecode --force`
- **THEN** 原檔備份後被取代，其他平台與專案的 Skill 不變

### Requirement: 安裝路徑邊界與原子寫入
寫入路徑 MUST 落在本次選取的目標根內，檢查 symlink／junction 與 manifest 路徑不可逃逸，無法驗證時回報衝突。每檔 SHALL 以 atomic replace 寫入；部分失敗時列出已完成與未完成項，manifest 不記錄失敗項，重跑可恢復。

#### Scenario: 目標目錄為指向外部的 junction
- **WHEN** 目標 skills 目錄是指向範圍外的 junction
- **THEN** 該項回報 conflict，範圍外檔案未被寫入

#### Scenario: 途中寫入失敗
- **WHEN** 第二個平台因權限不足寫入失敗
- **THEN** 摘要列出第一個已完成、第二個失敗，修正權限後重跑可完成

### Requirement: 同名來源提示
init SHALL 檢查所選目標及目前已知可探索來源的同名 Skill，顯示來源、版本與重疊提示；無法判定實際生效者時 MUST 明示，不得宣稱已切換生效。檢查 MUST NOT 遞迴掃描全部磁碟或所有專案。

#### Scenario: 全域與專案皆有安裝
- **WHEN** 已有全域 claudecode Skill，再於專案安裝 claudecode Skill
- **THEN** 摘要提示存在兩個同名來源，不宣稱專案版一定優先

### Requirement: init 輸出與副作用限制
init SHALL 支援 `--dry-run` 與 `--json`，摘要列出 scope、實際根目錄及 created／updated／unchanged／conflict／failed，有 conflict 或失敗時以非零碼結束，並提示平台重新載入方式。init MUST NOT 修改 CLAUDE.md、AGENTS.md、平台 settings 或 MCP 設定，不註冊 Hook、不安裝依賴、不啟動 daemon、不註冊專案或掃描程序。

#### Scenario: dry-run
- **WHEN** 執行 `agent-proc init --global --platform opencode --dry-run`
- **THEN** 輸出預計寫入的確切路徑，未建立任何目錄、檔案或 manifest，daemon 未啟動

#### Scenario: OpenCode 完成提示
- **WHEN** 安裝 opencode 平台完成
- **THEN** 輸出提示重新啟動 OpenCode session 以載入 Skill
