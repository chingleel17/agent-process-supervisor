---
name: agent-proc
description: 管理本機開發服務的啟動、重用、狀態與日誌。當需要啟動 dev server、確認埠衝突、尋找既有服務或依使用者要求停止服務時使用；跨專案共用 agent-proc，避免重複啟動。
compatibility: 需要可從 PATH 執行的 agent-proc CLI；Windows、macOS 或 Linux。
metadata: {template-version: "1.2.0"}
---

# Agent Process Supervisor

## 1. 確認操作範圍與可用功能

執行 `agent-proc --help`，以本機版本實際提供的命令為準。找不到執行檔時回報需要安裝 CLI，不要自行改用另一套 supervisor。

從本次任務確認專案絕對路徑、服務的工作目錄與啟動命令。專案根與程序 cwd 可以不同；不要使用本 Skill 的安裝目錄或使用者家目錄作為工作專案。

不必在每個專案執行 init，也不必先建立服務清單。每位使用者共用一個 daemon，各專案的服務仍分開識別。

## 2. 查詢既有服務

```text
agent-proc list --project "<project-root>" --refresh --json
```

讀取 scopes，確認 project、服務名稱、process_status、ownership、actual_port 與 stoppable。預設不含 `STOPPED`；需要已停止紀錄時加 `--history`。只有需要跨專案總覽時才執行 `agent-proc list --all --json`。不加 `--json` 時以一個 scope 一行的表格顯示，`--all` 時加上 `PROJECT` 欄。

## 3. 冪等啟動或重用

**Agent 不應使用 `--foreground`／`-f`。** 此模式供人類在終端機手動執行，會持續串流日誌，並在中斷時停止服務，包括本次重用的既有服務；不能與 `--json` 併用。

```text
agent-proc ensure frontend --project "<project-root>" --cwd "<service-directory>" --port 5173 --json -- npm run dev
```

以任務的實際名稱、目錄、命令與埠取代範例。沒有可靠 port 資訊就省略 --port。shell 的引號與 argv 依執行環境正確處理，不拼接未驗證輸入。

Windows 可直接使用 `-- pwsh ...`；不要用 `cmd /c` 包裝 Store 版程式，否則後代可能脫離 Job。

`ensure`／`start` 可指定 `--surface auto|managed|herdr` 與 `--herdr-session <name>`；`--session` 只作為 Agent 來源標籤，不能代替 Herdr session。Herdr 目標優先序為 `--herdr-session`、`HERDR_SOCKET_PATH`、`HERDR_SESSION`、default。CI 變數已設定時 auto 預設 managed；`surface_fallback_reason` 有值時，應向使用者說明降級原因。正式 Herdr 服務管理尚未就緒，明確 herdr 可能回 `SURFACE_UNAVAILABLE`。

非 CI 的 auto 會唯讀探測本次 client 的 Herdr 目標；降級原因以固定分類區分 `provider_not_ready`、`endpoint_not_found`、`permission_denied`、`probe_timeout`、`incompatible`、`cli_not_found` 與 `probe_busy` 等狀態。明確 managed 及 auto+CI 不探測；勿依 ping 成功推論 Herdr 程序管理已可使用。

- STARTED：檢查 readiness_pending；尚未就緒不能聲稱服務已可使用。
- REUSED_EXISTING：使用回傳的 actual_port，未啟動第二個程序。
- REUSED_UNHEALTHY：取得診斷與日誌，向使用者說明，不自行重啟。
- PORT_CONFLICT、SERVICE_CONFLICT、IDENTITY_UNVERIFIED：回報衝突與證據，不能用 kill-port、模糊程序名稱或另開同名服務規避。

Herdr 啟動可能已送出命令但身分未驗證時，同鍵重試仍被持久 gate 阻擋；daemon 重啟也不解除。若使用者明確願意承擔重複啟動風險，可對**精確 scope_id** 執行 `agent-proc pending resolve <scope_id> --acknowledge-duplicate-risk [--json]`。此操作僅記錄 `RELEASED_UNVERIFIED` 並解除 gate，**不停止服務**；原服務可能仍在執行，下次 ensure 可能重複啟動。不得以服務名稱、port 或未確認旗標代替，也不能把解除結果當作已停止證據。

目前 JSON 的 ensure 回應在最外層提供 result、scope_id、actual_port、stoppable、started_new_process 與 readiness_pending，沒有額外的 scope 包裝層。以實際回應欄位為準，不假設一定取得日誌或完整程序控制權。

## 4. 按需查看詳情與日誌

```text
agent-proc inspect <scope-id> --refresh --json
agent-proc logs <scope-id> --lines 100 --bytes 16384 --json
```

Agent 優先有界讀取輸出，避免長時間追蹤阻塞。手動查看 managed 服務時，可用 `agent-proc logs <scope-id> --follow`，先看有界尾段，再依檔案位移持續查看新日誌；日誌重設會提示並從頭續讀，服務結束或按 Ctrl+C 都會離開追蹤。按 Ctrl+C 不會停止服務；`--follow` 不可與 `--json` 併用。

日誌回應的 `source` 標示 managed 檔案或 Herdr pane。兩者均不支援 `--since`；Herdr 的 `--follow` 為可能漏行或重複的 best-effort 輪詢。`readiness_reason: port_ownership_unverified` 表示 Herdr port 歸屬尚未核對，不能聲稱 READY。外部服務為 OBSERVED 時可能無歷史日誌且不可停止；看得見不代表已接管。

## 5. 保留服務與明確停止

任務完成後保留服務，摘要 scope_id、專案、位置、actual_port 與就緒狀態。Agent 結束、失聯或服務不健康，都不是停止意圖。

只有使用者明確要求停止時，才先 inspect 精確 scope、核對專案與 ownership，再預覽停止範圍：

```text
agent-proc stop <scope-id> --dry-run --json
```

以預覽的即時停止權驗證為準，不只依賴 inspect 的快取 stoppable；保留能力降級不等同停止授權失效。OBSERVED 不得停止。預覽有 error 或目標不符時回報原因，不繼續執行。

Herdr 預覽可能提供 `pane_candidate` 與 `unstoppable_reason`；只有當次即時核對的結果可作判斷，不能以舊的 `stoppable` 值授權。正式 Herdr provider 在隔離整合驗收前仍不可用，不能藉 managed backend 代停。

確認為使用者要求的目標且預覽未拒絕後，才執行：

```text
agent-proc stop <scope-id> --json
```

檢查 error、process_status、cleanup.complete、cleanup.remaining 與 cleanup.errors；不能僅因請求送出就宣稱成功。CLEANUP_INCOMPLETE 時回報不確定結果，不重複強殺；重啟須有使用者明確要求且已確認舊服務停止。若本機舊版 help 未提供 stop，回報版本限制，不以 daemon stop、taskkill 或 pkill 取代。

逃逸到 Job 外的程序只列在 error.message 與 cleanup.errors，不會出現在 cleanup.remaining；將其中的 PID 與映像名稱回報使用者，不自行強殺。
