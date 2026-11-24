# Proposal

## Why

人類手動使用 `agent-proc ensure` 啟動開發服務（例如 `php artisan serve`）時，服務一律在背景執行，看不到輸出，也不能像直接執行命令那樣按 Ctrl+C 結束；要查看或停止都得另外查 scope_id 再下 `logs`、`stop`。此外，managed 服務的 `logs --follow` 目前直接回「尚未支援」，連持續查看輸出的替代做法都沒有。需要一個保留監督（去重、狀態、停止驗證）但操作手感接近前景執行的模式。

## What Changes

- `ensure` 與 `start` 新增 `--foreground`（短旗標 `-f`）。預設行為不變，仍在背景執行並立即返回，Agent 與腳本不受影響。
- 前景模式先照常完成 ensure／start（啟動或重用、去重、readiness），之後留在目前終端機持續輸出該 scope 的日誌。
- 前景模式中使用者按 Ctrl+C、關閉終端機視窗或終端機斷線時，CLI 一律對該 scope 送出正式 stop（不論本次是新啟動還是重用既有服務），印出停止結果後以對應退出碼結束。
- 服務在前景期間自行結束、或 daemon 中斷時，CLI 印出原因並以非零退出碼結束。
- managed 服務新增可持續追蹤的日誌讀取：以檔案位移續讀，不漏行、不重複；`logs --follow` 因此也開始支援 managed 服務。
- `--foreground` 與 `--json` 互斥；唯讀重用外部（OBSERVED）服務時不進入前景模式。

## Capabilities

### New Capabilities

- `foreground-session`: 前景模式的生命週期契約，包含進入條件、日誌串流、Ctrl+C／關閉視窗／斷線時的停止行為、服務自行結束與 daemon 中斷時的處理，以及退出碼。

### Modified Capabilities

<!-- 主規格目錄 openspec/specs/ 目前為空（MVP 仍在 add-supervisor-mvp 變更中），以下行為變更以本變更的 ADDED 需求表達，不修改既有主規格。 -->
- `cli-interface`: `ensure`／`start` 增加 `--foreground`／`-f` 選項與 `--json` 互斥規則；`logs --follow` 從僅 Herdr 擴大為 managed 也支援（以新增需求表達）。

## Impact

- `crates/cli`：參數解析、前景迴圈、Ctrl+C 與視窗關閉事件處理（Windows console control handler、POSIX SIGINT／SIGHUP／SIGTERM）、退出碼。
- `crates/core` 協定：`LogsRequest`／`LogsResponse` 增加 managed 續讀位移欄位（向後相容的選填欄位）。
- `crates/daemon`：managed 日誌依位移續讀；client 中途斷線時已收到的 stop 仍須完成。
- 文件：README、`crates/cli/assets/agent-proc/SKILL.md` 的用法說明（Skill 需註明 Agent 不應使用 `--foreground`）。
- 可能新增跨平台終止訊號處理相依（如需要，依專案規則以 `cargo add` 加入）。
