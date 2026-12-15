# agent-proc

> 跨專案共用的本機 Agent 服務程序管理工具，目標是避免重複啟動服務，並讓服務的落點、狀態與停止操作有明確依據。

## 目前狀態

開發中。已有基本 CLI、daemon、冪等啟動／查詢、managed 單一服務停止、平台 backend 與 fixture，並提供可用的 `init` Skill 安裝流程；完整 MVP 尚未驗收。TUI、herdr adapter 等介面仍待完成，不應當作正式環境的程序管理器。

## 安裝與初始化

在專案根目錄，使用本專案固定的 Rust 工具鏈建置並安裝 CLI：

```powershell
cargo install --path crates/cli --locked
agent-proc --help
agent-proc init --global --platform opencode,claudecode --dry-run
agent-proc init --global --platform opencode,claudecode
```

Cargo 預設安裝至 `~/.cargo/bin`；該目錄須在 PATH。之後可在不同專案直接使用同一個 `agent-proc`，不必在各專案重複 init 或先建立服務設定。裸指令 `agent-proc init` 提供互動選單：方向鍵選擇安裝範圍，再以方向鍵移動、空白鍵勾選 OpenCode／Claude Code／共用 `.agents` 路徑，Enter 確認，Esc 或 q 取消。平台預設不勾選；空選取會提示重新選擇，不會安裝。自動化操作使用明確旗標與 `--json`。

| 平台 | 使用者全域預設 Skill 路徑 |
| --- | --- |
| OpenCode | `~/.config/opencode/skills/agent-proc/SKILL.md` |
| Claude Code | `~/.claude/skills/agent-proc/SKILL.md` |
| Agents 共用路徑（選配） | `~/.agents/skills/agent-proc/SKILL.md` |

如需專案內安裝，使用 `agent-proc init --project . --platform opencode`。目前支援 OpenCode 的 `XDG_CONFIG_HOME` 與 Claude Code 的 `CLAUDE_CONFIG_DIR` 自訂根目錄；必須為絕對路徑。安裝不修改平台 settings、CLAUDE.md 或 AGENTS.md，也不啟動 daemon。

重跑相同版本不重寫 Skill；手改／未知同名檔案回報衝突，只有明確加上 `--force` 才先備份再取代選取目標。`--dry-run` 不建立檔案。全域與專案安裝各自維護 manifest，不假設同名 Skill 的跨平台覆蓋順序。OpenCode 安裝後請重新啟動 session 載入 Skill。

## 平台範圍

Windows 是 MVP 的驗收基準；macOS 與 Linux 規劃提供基本功能。現階段尚未完成各平台的服務管理與驗收。

## 在 Herdr App 管理服務

建置並安裝新版 CLI 後，執行 `agent-proc mod install`，將內嵌面板安裝到 `HERDR_APP_HOME/mods`（預設 `~/.config/herdr-app/mods`）。若已有不同版本，安裝會提示衝突；確定要更新時，執行 `agent-proc mod install --force` 備份原檔再更新，然後重新開啟面板。

從 Herdr App 命令面板選「agent-proc 服務」，或執行 `agent-proc mod open --split`。在「目前專案」確認顯示的執行目錄，輸入例如 `npm run dev` 或 `npm run build`，再按「啟動服務」。同一目錄的等價命令可重用同一服務；面板會顯示本次 scope 與最近日誌。短命程序結束後，可用「重新整理」查看已知狀態；面板不會自動重啟它。

若要在 Herdr App 底部狀態欄顯示執行中服務數，請在個人 layout 的狀態列（`row`）加入以下 block。它每 10 秒讀取一次 `agent-proc list --all --json`，顯示狀態點與 `N proc`，點擊即開啟服務面板：

```json
{ "id": "agent-proc", "type": "block", "size": { "px": 80 },
  "content": { "mod": "agent-proc-services", "props": { "role": "status" } } }
```

輸入限單一程式與引數。用單引號或雙引號包住含空白或空的引數；反斜線原樣保留。面板不展開變數或萬用字元，也不接受換行、未閉合引號或未加引號的 `| & ; < >`。不支援管線、重新導向或串接多條命令。

在「目前專案」或「全部專案」選取一筆服務，按「預覽停止」核對專案、scope 與受影響程序，再按「確認停止」。取消預覽或關閉窗格都不會停止服務；OBSERVED 外部服務只能查看。若操作結果待確認，面板會重新查詢狀態，不會重送命令。

## 建置與驗證

先安裝 Rust 工具鏈（含 Cargo、rustfmt、Clippy），在專案根目錄執行以下命令；Cargo 會依鎖檔解析相依套件：

```text
cargo build --workspace
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

### 品質檢查

`scripts/check.sh` 是本機、git hook 與 CI lint job 共用的檢查入口（Windows 請在 Git Bash 執行）：

```text
sh scripts/check.sh        # 完整檢查：fmt、Clippy、測試、文件、拼字、相依套件
sh scripts/check.sh fast   # 僅 fmt 與 Clippy
sh scripts/check.sh lint   # 僅 cargo doc、typos、cargo-deny、cargo-machete
```

`lint` 需要額外工具，首次請安裝與 CI 相同的版本：`cargo install --locked typos-cli@1.52.2 cargo-deny@0.21.0 cargo-machete@0.10.1`。

clone 後啟用 pre-commit hook，提交前會自動執行 `fast` 檢查：

```text
git config core.hooksPath .githooks
```

CI 在 push 與 PR 時於 Windows／Linux 執行建置、fmt、Clippy 與測試，並另以 Linux 執行 `lint`。本機 Clippy 只檢查目前平台的程式碼，其他平台專屬程式碼由 CI 把關。

建置後，`agent-proc` 與 `agent-proc-fixture` 會位於 `target/debug/`（Windows 的執行檔副檔名為 `.exe`）。安裝測試使用隔離的 home／state／project，不會寫入真實全域 Skill。

## 基本命令與進度

| 命令 | 用途 |
| --- | --- |
| `agent-proc list [--project <path> \| --all] [--history] [--refresh] [--json]` | 列出已登錄服務；`--refresh` 重新核對狀態。 |
| `agent-proc inspect <scope> [--refresh] [--json]` | 查看程序樹、邊界及重用證據。 |
| `agent-proc logs <scope> [--lines <n>] [--bytes <n>]` | 讀取有界日誌；`--follow` 用於互動追蹤。 |
| `agent-proc stop <scope> [--dry-run] [--json]` | 預覽或明確停止單一有權限的服務。 |
| `agent-proc doctor [--json]` | 查看 daemon、registry、平台限制、可疑 scope 與日誌容量提示；daemon 離線時不啟動它。 |
| `agent-proc surfaces [--json]` | 查看 managed 與 Herdr 是否可用及原因。 |
| `agent-proc daemon start\|status\|stop [--json]` | 控制監督程序；停止 daemon 不會停止服務。 |

- 已有 `init`：安裝通用 Skill；與 daemon、專案服務的生命週期分離。
- 已有基本 `ensure`／`start`／`run`、`list`／`inspect`／有界 `logs`、`daemon start|stop|status`；以 `--help` 與實際版本為準。
- `agent-proc list` 預設列出目前專案未標為 `STOPPED` 的 scope；加 `--history` 一併列出已停止紀錄，文字表格與 `--json` 都適用。`--all` 可跨專案列出，文字表格會加上 `PROJECT` 欄。
- 已有 `stop <scope> [--dry-run] [--json]`：重新驗證 managed 邊界與程序身分，優雅停止後按平台政策強制回收，再回報清理結果；不停止 OBSERVED 外部服務。
- Herdr 停止序列僅於隔離注入 provider 下提供：dry-run 唯讀核對並以可選 `pane_candidate`／`unstoppable_reason` 說明候選與拒絕原因；正式 Herdr provider 維持不可用，不會對使用者 pane 送鍵或關閉。
- 已有 `pending resolve <scope_id> --acknowledge-duplicate-risk [--json]`：僅以精確 ID 人工解除未驗證的 Herdr 啟動保護；**不停止原服務**，原服務可能仍在執行，下次 ensure 可能重複啟動。JSON 回傳 `resolution: released_unverified`、`process_status: RELEASED_UNVERIFIED` 與 `risk: may_duplicate_launch`。
- 已登錄 Herdr scope 在注入式 provider 下的 `list/inspect --refresh` 會以保存的 target 取得有界完整 snapshot，並與原服務 OS 身分交叉核對；daemon 可按 `AGENT_PROC_HERDR_RECONCILE_INTERVAL_SECONDS` 定期校正（預設 15 秒、`0` 關閉，僅接受 `0..=3600`），`daemon status --json` 顯示實際週期。正式 Herdr provider 仍不可用，整合實測留待後續驗證。
- managed 健康監看預設每 15 秒核對程序身分；在 daemon 啟動時設定 `AGENT_PROC_HEALTH_INTERVAL_SECONDS=0` 可關閉週期檢查，仍可按需 `--refresh`。`discover --project <path> [--json]` 可按專案唯讀盤點外部服務。
- `ensure`／`start` 可用 `--surface auto|managed|herdr` 與 `--herdr-session <name>` 指定落點；`--session` 僅標記 Agent 來源。auto 的降級原因見 `surface_fallback_reason`，CI 已設定時預設 managed。Herdr 探測完成不等於 Herdr 服務管理可用；在 adapter 啟動、查詢與安全停止能力完成並通過整合驗收前，正式 provider 維持不可用，明確 herdr 會回報 `SURFACE_UNAVAILABLE`。
- 非 CI 的 auto 會以本次 client 指定的 Herdr 目標進行最多 500ms 的唯讀探測；連線成功但 adapter 未就緒時回 `provider_not_ready`，端點不存在、權限拒絕、逾時、不相容、CLI 缺失或 probe 繁忙時回對應的固定分類。原因不包含端點路徑或 Herdr 回應內容；明確 managed 與 auto+CI 不執行 Herdr 探測。
- `logs` 回應的 `source` 標示 `managed` 或 `herdr`。對 managed 服務執行 `agent-proc logs <scope> --follow`，會先顯示有界尾段，再依檔案位移持續顯示新日誌。檔案縮短至已讀位置之前時會提示「日誌已重設」，並從頭續讀。服務結束後會離開追蹤；按 Ctrl+C 也可結束追蹤，服務會繼續執行。`--follow` 不可與 `--json` 併用，managed 尚不支援 `--since`。
- Herdr pane 日誌只在測試注入 provider 驗證，正式 Herdr provider 仍不可用。Herdr 不支援 `--since`；`--follow` 以有界 pane 快照輪詢，可能漏行或重複。Herdr 無法核對 port 歸屬時回報 `readiness_reason: port_ownership_unverified`，不因 TCP 可連就判 READY。

先預覽明確 scope，再依使用者需求停止。以名稱查詢時，優先選取同專案、同執行域中唯一未標為 `STOPPED` 的 scope；若有多筆未停止紀錄，回報候選 ID。若全為 `STOPPED`，則選最近建立的一筆：

```powershell
agent-proc stop <scope-id> --dry-run --json
agent-proc stop <scope-id> --json
```

成功結果包含 `process_status: STOPPED` 與 `cleanup.complete: true`；拒絕或不完整清理以非零退出碼及 `error`／`cleanup.remaining`／`cleanup.errors` 說明，不使用 port 或模糊程序名稱強殺。`daemon stop` 只停止監督，不能代替單一服務停止；它會先等進行中的 ensure／stop 完成（最多約 30 秒），期間新的業務命令回報 `DAEMON_STOPPING`。本版 IPC 協定為 4；registry schema v4 保存同鍵唯一的 Herdr pending reservation，daemon 重啟後依 SQLite 恢復同鍵保護。專案未發布，不提供舊 client／daemon 降版處理。

## 手動以前景模式執行

`ensure` 與 `start` 預設在背景啟動；加上 `--foreground` 或 `-f` 才會在終端機持續顯示服務日誌。前景模式不能與 `--json` 併用，Agent 與腳本不應使用。

在 Windows PowerShell 從專案根目錄執行以下範例（需先建置 workspace）：

```powershell
& .\target\debug\agent-proc.exe ensure foreground-demo -f --surface managed -- (Resolve-Path .\target\debug\agent-proc-fixture.exe).Path --continuous-output --exit-after-secs 10
```

進入前景後，按 Ctrl+C（Windows 也可按 Ctrl+Break）或關閉終端機視窗，都會要求停止該服務，即使服務是從另一個終端機重用的。外部服務（OBSERVED）不會被接管或停止。若在 Windows 啟動期間關閉視窗，CLI 最多等約 4 秒取得服務識別；啟動尚需超過約 4 秒時，服務可能留在背景。強制終止 CLI（例如 `taskkill /F` 或 `kill -9`）也可能讓服務繼續在背景執行；可查到 scope 後再用 `stop` 停止。

## 非目標

第一階段不提供 MCP、Web UI、HTTP gateway、WSL runner、桌面圖形介面、遠端管理，也不提供自動停止、自動重啟或批次停止服務。
