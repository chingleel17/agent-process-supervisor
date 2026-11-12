# Spec Delta

## Purpose

定義 `agent-proc` CLI 作為第一個穩定操作契約：第一階段命令集、共通選項、穩定的 JSON 輸出與退出碼，以及唯讀診斷命令，供人類、腳本與 Agent 共用。

## ADDED Requirements

### Requirement: 第一階段命令集
CLI SHALL 提供 `ensure`、`start`、`run`、`list`、`inspect`、`logs`、`stop`、`discover`、`doctor`、`surfaces`、`daemon`、`tui`、`init`。`mcp` 與 `web` MUST NOT 在第一階段提供功能。

#### Scenario: 查看說明
- **WHEN** 使用者執行 `agent-proc --help`
- **THEN** 列出上述第一階段命令

### Requirement: 啟動命令選項
`ensure` 與 `start` SHALL 支援 `--project`、`--domain`、`--cwd`、`--port`、`--surface`、`--no-create-workspace`、選填 `--session` 與 `--json`。argv MUST 以 `--` 之後的參數直接傳遞，shell 模式 MUST 明確指定。

#### Scenario: 指定 port 與 surface
- **WHEN** 執行 `agent-proc ensure web --port 5173 --surface managed --json -- npm run dev`
- **THEN** 服務以 managed 啟動，JSON 中 `declared_port` 為 5173

### Requirement: JSON 輸出涵蓋範圍
`ensure`、`start`、`list`、`inspect`、`stop`、`discover`、`doctor`、`surfaces`、`daemon status` 與 `init` SHALL 支援 `--json`；`run`、`logs` 與 `tui` 為串流或互動命令，不要求 `--json`。

#### Scenario: stop 的 JSON 結果
- **WHEN** 執行 `agent-proc stop <scope_id> --json`
- **THEN** 輸出包含 scope_id、最終 process_status 與 cleanup 結果

### Requirement: argv 原樣傳遞
CLI MUST 將 `--` 之後的參數原樣作為 argv，不重新切割或展開。

#### Scenario: 含空白與中文的路徑
- **WHEN** 執行 `agent-proc ensure web --cwd "D:\專案 A\web" -- npm run dev`
- **THEN** 服務以該路徑為 cwd 啟動，argv 不被重新切割

### Requirement: 穩定 JSON 輸出
`--json` 輸出 SHALL 為單一 JSON 文件、欄位使用 snake_case，並與 TUI 及後續 MCP 共用 schema；錯誤 MUST 以包含錯誤碼與訊息的 JSON 輸出，並以非零退出碼結束。

#### Scenario: JSON 錯誤
- **WHEN** 以 `--json` 執行一個回傳 SERVICE_CONFLICT 的 ensure
- **THEN** stdout 為含 `error.code: "SERVICE_CONFLICT"` 的 JSON，退出碼非零

### Requirement: 精簡人類可讀摘要
未指定 `--json` 時 CLI SHALL 輸出精簡摘要，包含 scope、狀態、actual port、surface 與 stoppable；OBSERVED 服務 MUST 明示不可停止。

#### Scenario: 重用外部服務
- **WHEN** ensure 唯讀重用 OBSERVED 服務
- **THEN** 摘要標示該服務為外部服務且不可由工具停止

### Requirement: list 與 inspect
`list [--project|--all] [--refresh] [--json]` SHALL 列出服務與 last_verified；`inspect <scope> [--refresh] [--json]` SHALL 顯示詳情、程序樹、啟動來源、matched_by 與停止能力。

#### Scenario: inspect 程序樹
- **WHEN** 使用者 inspect 一個有子程序的 managed scope
- **THEN** 輸出列出 root 與後代的 PID、start time 與命令摘要

### Requirement: 有界日誌
`logs <scope> [--follow] [--since <time>]` SHALL 預設輸出有界的行數或位元組；`--follow` 僅於明確指定時持續追蹤。

#### Scenario: 預設讀取日誌
- **WHEN** 使用者執行 `agent-proc logs <scope>` 且日誌有 100 MB
- **THEN** 只輸出最後一段有界內容並結束

### Requirement: 唯讀診斷命令
`doctor [--json]` SHALL 提供 daemon、registry、boundary、疑似殘留與日誌容量等診斷及人工處理線索；`surfaces [--json]` SHALL 列出各 surface 可用性與原因。兩者 MUST NOT 終止或修復任何程序。

#### Scenario: doctor 發現疑似殘留
- **WHEN** doctor 發現 registry 中狀態可疑的 scope
- **THEN** 輸出來源、最後驗證時間與建議人工操作，不停止任何程序

#### Scenario: surfaces 顯示 herdr 不可用
- **WHEN** herdr 未啟動時執行 `agent-proc surfaces`
- **THEN** 顯示 managed 可用、herdr 不可用及原因

### Requirement: 不需專案設定
所有第一階段命令 SHALL 在專案未執行 init、沒有服務設定檔時可正常使用；系統 MUST NOT 要求 `.agent-proc.toml` 或服務清單。

#### Scenario: 全新專案
- **WHEN** 在空目錄執行 `agent-proc ensure web -- node server.js`
- **THEN** 命令成功，且不在該目錄建立任何設定檔
