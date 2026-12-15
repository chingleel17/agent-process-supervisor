# 使用指南

繁體中文 | [English](usage.en.md) | [回到 README](../README.md)

## 讓 Agent 使用

安裝 Skill 後，Agent 會先查詢既有服務，再決定重用或啟動。建議先以 `--dry-run` 預覽：

```text
agent-proc init --global --platform opencode,claudecode --dry-run
agent-proc init --global --platform opencode,claudecode
```

| 平台 | 全域安裝路徑 |
| --- | --- |
| `opencode` | `~/.config/opencode/skills/agent-proc/SKILL.md` |
| `claudecode` | `~/.claude/skills/agent-proc/SKILL.md` |
| `agents` | `~/.agents/skills/agent-proc/SKILL.md` |

- 只執行 `agent-proc init` 會開啟互動選單；只安裝到單一專案時使用 `--project <路徑>`。
- 支援以 `XDG_CONFIG_HOME`（OpenCode）與 `CLAUDE_CONFIG_DIR`（Claude Code）自訂根目錄，必須是絕對路徑。
- 不會修改平台設定、`CLAUDE.md` 或 `AGENTS.md`。遇到內容不同的同名檔案會回報衝突，加上 `--force` 才會備份後取代。
- 安裝後請重新啟動 Agent session 以載入 Skill。

## 命令一覽

| 命令 | 用途 |
| --- | --- |
| `ensure <name> -- <argv...>` | 啟動服務；已在執行時重用。 |
| `list [--all] [--history] [--refresh]` | 列出目前專案的服務；`--all` 跨專案，`--history` 包含已停止的紀錄。 |
| `inspect <scope> [--refresh]` | 查看程序樹、程序邊界與重用依據。 |
| `logs <scope> [--lines <n>] [--bytes <n>] [--follow]` | 讀取或持續追蹤日誌；按 Ctrl+C 只會離開追蹤。 |
| `stop <scope> [--dry-run]` | 預覽或停止單一服務。 |
| `discover --project <path>` | 唯讀盤點專案中的外部服務。 |
| `doctor` | 診斷 daemon、資料庫、平台限制與可疑紀錄。 |
| `surfaces` | 查看可用的服務執行位置與原因。 |
| `daemon start\|status\|stop` | 管理 daemon；停止 daemon 不會停止服務。 |
| `init` | 安裝 Agent Skill。 |
| `mod install`、`mod open --split` | 安裝或開啟 Herdr App 面板。 |

完整選項請執行 `agent-proc --help`。Agent 與腳本應加上 `--json`；停止結果以 `process_status` 與 `cleanup.complete` 為準。

### 前景模式

`ensure` 與 `start` 預設在背景執行。手動操作時可加上 `--foreground`（或 `-f`）持續顯示日誌：

```text
agent-proc ensure frontend -f --port 5173 -- npm run dev
```

此時按 Ctrl+C 或關閉終端機視窗會**停止服務**，即使它原本是從另一個終端機啟動的。前景模式不能與 `--json` 併用，也不適合 Agent 或腳本使用。強制終止 CLI 時，服務可能繼續在背景執行，可再以 `stop` 停止。

## Herdr App 面板

安裝面板後，從 Herdr App 的命令面板選擇「agent-proc 服務」，或以命令開啟：

```text
agent-proc mod install
agent-proc mod open --split
```

面板可查看目前專案或全部專案的服務與最近日誌、輸入單一命令啟動服務，並在預覽受影響的程序後確認停止。命令欄不支援管線、重新導向、變數展開或串接多條命令。更新 CLI 後，執行 `agent-proc mod install --force` 可備份並更新面板。

若要在狀態列顯示執行中的服務數，請在個人 layout 的狀態列（`row`）加入：

```json
{ "id": "agent-proc", "type": "block", "size": { "px": 80 },
  "content": { "mod": "agent-proc-services", "props": { "role": "status" } } }
```

面板管理的是由 daemon 在背景執行的服務。將服務直接啟動在 Herdr 終端窗格（`--surface herdr`）的功能尚未開放，目前會回報 `SURFACE_UNAVAILABLE`。

## 資料與隱私

所有資料都留在本機，`agent-proc` 不包含遙測，也不提供遠端管理或 HTTP 介面。CLI 與 daemon 透過 named pipe（Windows）或 Unix socket 溝通。

| 平台 | 資料目錄 |
| --- | --- |
| Windows | `%LOCALAPPDATA%\agent-proc` |
| Linux | `$XDG_STATE_HOME/agent-proc`，預設 `~/.local/state/agent-proc` |
| macOS | `~/Library/Application Support/agent-proc` |

目錄中包含 SQLite 資料庫與服務日誌。啟動參數會先遮罩常見的機密欄位再保存，但日誌是服務的原始輸出，可能包含服務自行印出的敏感資訊，分享前請先檢查。

### 環境變數

以下設定在 daemon 啟動時讀取：

| 變數 | 用途 |
| --- | --- |
| `AGENT_PROC_STATE_DIR` | 自訂資料目錄。 |
| `AGENT_PROC_HEALTH_INTERVAL_SECONDS` | 健康檢查間隔，預設 15 秒，`0` 關閉。 |
| `AGENT_PROC_LOG_WARN_BYTES` | 日誌容量提示門檻，預設 100 MiB。 |
| `AGENT_PROC_STOPPED_LOG_MAX_AGE_DAYS`、`AGENT_PROC_STOPPED_LOG_MAX_TOTAL_BYTES` | 清除已停止服務的舊日誌；兩者須同時設定才會啟用。 |

