---
name: agent-proc
description: 管理本機開發服務的啟動、重用、狀態與日誌。當需要啟動 dev server、確認埠衝突、尋找既有服務或依使用者要求停止服務時使用；跨專案共用 agent-proc，避免重複啟動。
compatibility: 需要可從 PATH 執行的 agent-proc CLI；Windows、macOS 或 Linux。
metadata: {template-version: "1.0.1"}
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

讀取 scopes，確認 project、服務名稱、process_status、ownership、actual_port 與 stoppable。只有需要跨專案總覽時才執行 `agent-proc list --all --json`。

## 3. 冪等啟動或重用

```text
agent-proc ensure frontend --project "<project-root>" --cwd "<service-directory>" --port 5173 --json -- npm run dev
```

以任務的實際名稱、目錄、命令與埠取代範例。沒有可靠 port 資訊就省略 --port。shell 的引號與 argv 依執行環境正確處理，不拼接未驗證輸入。

- STARTED：檢查 readiness_pending；尚未就緒不能聲稱服務已可使用。
- REUSED_EXISTING：使用回傳的 actual_port，未啟動第二個程序。
- REUSED_UNHEALTHY：取得診斷與日誌，向使用者說明，不自行重啟。
- PORT_CONFLICT、SERVICE_CONFLICT、IDENTITY_UNVERIFIED：回報衝突與證據，不能用 kill-port、模糊程序名稱或另開同名服務規避。

目前 JSON 的 ensure 回應在最外層提供 result、scope_id、actual_port、stoppable、started_new_process 與 readiness_pending，沒有額外的 scope 包裝層。以實際回應欄位為準，不假設一定取得日誌或完整程序控制權。

## 4. 按需查看詳情與日誌

```text
agent-proc inspect <scope-id> --refresh --json
agent-proc logs <scope-id> --lines 100 --bytes 16384 --json
```

有界讀取輸出，避免長時間 follow 阻塞 Agent。外部服務為 OBSERVED 時可能無歷史日誌且不可停止；看得見不代表已接管。

## 5. 保留服務與明確停止

任務完成後保留服務，摘要 scope_id、專案、位置、actual_port 與就緒狀態。Agent 結束、失聯或服務不健康，都不是停止意圖。

只有使用者明確要求停止或重啟時，才先 inspect 精確 scope、核對專案與 stoppable，再使用本機 help 所列的停止介面。本版本若未提供 `stop`，清楚回報尚未支援，不以 `daemon stop`、taskkill 或 pkill 取代；daemon 控制不是單一服務停止。

停止介面可用時只針對已驗證、可停止的明確 scope 操作；OBSERVED 不得停止。停止後查詢確認實際結果，不能僅因請求送出就宣稱成功。
