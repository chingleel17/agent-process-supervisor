# Spec Delta

## Purpose

定義使用者明確停止單一受管服務的唯一契約：精確指定目標、停止前重新核對身分與 boundary、只作用於已驗證範圍，並以冪等與 cleanup 報告確保不誤殺。

## ADDED Requirements

### Requirement: 精確目標解析
`stop` SHALL 接受精確 scope_id；以名稱指定時 MUST 限定在明確的 project 與 domain 內唯一解析，名稱歧義時 MUST 拒絕。

#### Scenario: 以 scope_id 停止
- **WHEN** 使用者執行 `agent-proc stop <scope_id>`
- **THEN** 只有該 scope 進入停止流程

#### Scenario: 名稱歧義
- **WHEN** 名稱在指定範圍內對應多個 scope
- **THEN** 命令以 INVALID_REQUEST 失敗並列出候選 scope_id，不停止任何程序

#### Scenario: 他專案同名服務不受影響
- **WHEN** 專案 A 與 B 都有 `web`，使用者在 A 停止 `web`
- **THEN** 只有 A 的 `web` 被停止

### Requirement: 停止前重新核對
執行停止前 MUST 重新核對 domain、PID、start time、ownership 與 boundary，不得信任先前快照；證據不符或 surface 不可達時 MUST 拒絕停止，不得退回以 PID、port 或名稱模糊終止。

邊界存在性無法確認（例如 Windows Job 名稱因持有程序消失而無法重新開啟）時狀態 MUST 為 UNKNOWN，不得視為已退出：同鍵 ensure MUST 以 IDENTITY_UNVERIFIED 拒絕另開程序，stop MUST 拒絕且不終止任何程序，refresh 只標示該 scope 為 UNKNOWN。只有下列證據可判定邊界已無成員：backend 即時盤點為空、Windows 持有程序在確認 Job 只剩自身後留下的結束證明，或 registry 以核心開機識別確認紀錄屬於前次開機（此時清除舊 boundary reference）。邊界已確認清空但原 root PID 被重用時，stop 依「PID 已被重用」回報；同鍵 ensure 可重新啟動。

#### Scenario: PID 已被重用
- **WHEN** 停止時發現原 root PID 的 start time 已改變，且沒有其他有效 boundary 能證明仍有成員程序
- **THEN** 系統絕不終止該 PID，並回傳 IDENTITY_UNVERIFIED

#### Scenario: root 已退出但 boundary 內仍有後代
- **WHEN** root PID 已被其他程序重用，但已驗證的 boundary 內仍有該 scope 的後代
- **THEN** 系統只停止 boundary 內的後代，不終止重用該 PID 的程序

#### Scenario: surface 不可達
- **WHEN** herdr 服務的 surface 為 UNREACHABLE
- **THEN** 回傳 SURFACE_UNREACHABLE，不執行停止

### Requirement: 只停止有權限的 scope
系統 MUST 只停止 MANAGED（含其 DESCENDANT）且具有效 boundary 的 scope；OBSERVED、SUSPECTED 或 boundary 無法驗證的 scope MUST 回傳 POLICY_DENIED 並顯示 PID、來源與無停止權原因。系統 MUST NOT 提供 kill-port、kill-name 等泛用終止操作。

停止權 MUST 由 backend 的即時驗證決定，不以 registry 的 boundary_verified 快取或 PERSISTENCE_UNVERIFIED 標記替代；無法保證脫離外層 Job 不必然代表目前沒有有效停止邊界。backend 未實作即時驗證時 SHALL 預設拒絕。

#### Scenario: 停止 OBSERVED 服務
- **WHEN** 使用者對 OBSERVED scope 執行 stop
- **THEN** 回傳 POLICY_DENIED 與該程序的 PID、來源資訊，程序不受影響

#### Scenario: 使用者要求清理 port
- **WHEN** Agent 為釋放被外部程序占用的 port 嘗試停止它
- **THEN** 系統沒有可用的 port 層級終止操作，外部程序不受影響

### Requirement: 停止序列
停止已驗證的 managed scope SHALL 先優雅停止，等待 grace period，逾時後在已驗證 boundary 內強制停止，最後重新盤點程序樹。

#### Scenario: 拒絕優雅停止的程序
- **WHEN** 服務忽略優雅停止訊號
- **THEN** grace period 後在 boundary 內強制停止 root、child 與 grandchild

### Requirement: Dry-run 預覽
`stop --dry-run` SHALL 顯示精確 scope、命令摘要、專案、來源與預期程序樹，MUST NOT 終止任何程序。

#### Scenario: 預覽停止
- **WHEN** 使用者執行 `agent-proc stop <scope_id> --dry-run`
- **THEN** 輸出預期停止的程序樹，所有程序持續運行

### Requirement: 冪等與 cleanup 報告
對已退出的 scope 重複 stop SHALL 成功且無副作用。停止後 MUST 複驗程序樹；結果無法完全確認時 MUST 回傳 CLEANUP_INCOMPLETE 並列出 remaining、attempts、errors，不得無限重試。

cleanup.attempts SHALL 表示 backend 停止序列呼叫次數；優雅與強制階段由平台 backend 完成。停止後可有界重查程序退出狀態，但不得因此重送終止。證據不可讀 MUST NOT 被當作程序已退出；Windows 程序物件保留建立時間亦不構成存活證據。確認完整清理後才清除受管 boundary reference，供後續重複 stop 冪等回應。

#### Scenario: 重複停止
- **WHEN** 對已 STOPPED 的 scope 再次執行 stop
- **THEN** 回傳成功且狀態維持 STOPPED

#### Scenario: 停止後仍有殘留
- **WHEN** 強制停止後 boundary 內仍有程序
- **THEN** 回傳 CLEANUP_INCOMPLETE 與殘留程序清單

### Requirement: 只支援單一 scope
MVP MUST 只支援單一 scope 停止，不提供 stop-session、批次停止或 selection_id。

#### Scenario: 嘗試批次停止
- **WHEN** 使用者在一次 stop 命令中提供多個 scope
- **THEN** 命令以 INVALID_REQUEST 失敗

### Requirement: 停止不需 session
明確受管 scope SHALL 可在沒有任何 session 資訊的情況下停止。

#### Scenario: 無 session 標籤
- **WHEN** scope 沒有 `started_by_session_id`
- **THEN** 使用者仍可以 scope_id 停止它

### Requirement: 破壞性操作稽核
每次停止嘗試 SHALL 記錄呼叫入口（CLI、TUI）、目標、時間與結果。

#### Scenario: 停止紀錄
- **WHEN** 使用者經由 CLI 停止服務
- **THEN** registry 事件記錄入口為 CLI、目標 scope_id、時間與結果
