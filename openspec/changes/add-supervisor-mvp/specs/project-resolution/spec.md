# Spec Delta

## Purpose

定義如何從命令參數與工作目錄解析出 canonical 的操作專案身分，並將專案身分、程序 cwd 與查詢範圍分離，確保跨專案共用同一 daemon 時不誤合併也不串錯。

## ADDED Requirements

### Requirement: 操作專案解析順序
系統 SHALL 依序取明確 `--project <path>`、目前工作目錄所屬的可驗證 Git worktree root、目前工作目錄，作為操作專案，並將結果 canonical 化。

#### Scenario: 明確指定 project
- **WHEN** 使用者在任意目錄執行 `agent-proc list --project D:\work\app`
- **THEN** 操作專案為 `D:\work\app` 的 canonical 路徑

#### Scenario: 位於 Git 子目錄
- **WHEN** 使用者在 Git repo 的 `src/web` 子目錄執行命令且未指定 `--project`
- **THEN** 操作專案為該 repo 的 worktree root

#### Scenario: 非 Git 目錄
- **WHEN** 使用者在非 Git 目錄執行命令且未指定 `--project`
- **THEN** 操作專案為目前工作目錄，不向上猜測父目錄

### Requirement: Canonical 化與 worktree 隔離
專案路徑 canonical 化 MUST 解析 symlink、Windows 大小寫與分隔符差異；linked worktree（`.git` 為檔案）MUST 視為獨立專案，不得與主 worktree 合併。

#### Scenario: 大小寫與分隔符不同
- **WHEN** 以 `d:/Work/App` 與 `D:\work\app` 指定同一目錄
- **THEN** 兩者解析為同一 ProjectId

#### Scenario: linked worktree
- **WHEN** 主 worktree 與 linked worktree 各自執行 `ensure web`
- **THEN** 兩者為不同 ProjectId，各自擁有獨立 scope

### Requirement: 專案身分與程序 cwd 分離
程序 cwd SHALL 為獨立欄位，預設為呼叫端目前目錄或由 `--cwd` 指定；解析出 Git root MUST NOT 改變啟動命令的工作目錄。

#### Scenario: 從子目錄啟動
- **WHEN** 使用者在 repo 的 `frontend` 子目錄執行 `agent-proc ensure web -- npm run dev`
- **THEN** 服務的 project 為 repo root，程序 cwd 為 `frontend`

### Requirement: 安裝位置不作為專案
全域 Skill 的安裝目錄、init 執行時的 cwd 與使用者家目錄 MUST NOT 被寫死為後續操作的 project 或 cwd。

#### Scenario: 全域 Skill 下的操作
- **WHEN** Agent 依全域 Skill 在專案 A 執行 ensure
- **THEN** 服務的 project 為專案 A，而非 Skill 安裝目錄或家目錄

### Requirement: 查詢範圍
`list` 與 `tui` SHALL 預設只顯示目前解析的專案；`--project <path>` 選定特定專案；`--all` 顯示同一 daemon 已知的全部專案並依 project 分組。`--project` 與 `--all` MUST 互斥。

#### Scenario: 預設只顯示目前專案
- **WHEN** 專案 A、B 各有名為 `web` 的服務，使用者在 A 執行 `agent-proc list`
- **THEN** 只顯示 A 的 `web`

#### Scenario: 全部專案
- **WHEN** 使用者執行 `agent-proc list --all`
- **THEN** A 與 B 的 `web` 分別列出並顯示各自 root 與 domain

#### Scenario: 互斥旗標
- **WHEN** 使用者同時指定 `--all` 與 `--project`
- **THEN** 命令以 INVALID_REQUEST 失敗

### Requirement: --all 不代表全面掃描
`--all` SHALL 只查詢 registry 中已知的專案，MUST NOT 掃描全部磁碟或接管所有 listener。

#### Scenario: 執行 list --all
- **WHEN** 使用者執行 `agent-proc list --all`
- **THEN** 系統不執行任何外部程序探索，只回傳 registry 內容與其新鮮度
