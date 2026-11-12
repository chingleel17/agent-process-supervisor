# Spec Delta

## Purpose

定義服務的 ownership 分類與 process／owner／surface 三類獨立狀態，並確立「任何非明確停止的事件都不終止服務」的生命週期政策，作為重用與停止授權的基礎。

## ADDED Requirements

### Requirement: Ownership 分類
每個 scope SHALL 標示一種 ownership：MANAGED（工具啟動且有可驗證 boundary）、DESCENDANT（已驗證屬於 MANAGED boundary 的後代）、OBSERVED（由 cwd／argv／路徑等證據發現的外部服務）、SUSPECTED（僅有名稱、port 等不足證據）。

#### Scenario: 工具啟動的服務
- **WHEN** ensure 以 managed backend 成功啟動服務並建立 boundary
- **THEN** 該 scope 的 ownership 為 MANAGED

#### Scenario: 僅 port 相符的外部程序
- **WHEN** discovery 只發現某程序占用相同 port，無專案與命令證據
- **THEN** 該候選列為 SUSPECTED

### Requirement: 依 ownership 決定權限
MANAGED 與 DESCENDANT SHALL 可經明確指令停止；OBSERVED MUST 可查詢及唯讀重用但 `stoppable` 為 false；SUSPECTED MUST 只顯示線索，不可重用也不可停止。

#### Scenario: OBSERVED 服務的 stoppable
- **WHEN** 使用者 inspect 一個 OBSERVED scope
- **THEN** 輸出顯示 `stoppable: false` 與無停止權的原因

#### Scenario: SUSPECTED 不可重用
- **WHEN** ensure 唯一的候選為 SUSPECTED
- **THEN** ensure 不重用該候選

### Requirement: 重用不改變 ownership
重用既有服務 MUST NOT 改變其 ownership，也不得改寫 `started_by_session_id`。session ID 為選填來源標籤，系統 MUST NOT 建立 heartbeat、session registry 或使用關聯。

#### Scenario: 另一個 session 重用服務
- **WHEN** session B 對 session A 啟動的服務執行 ensure 並得到 REUSED_EXISTING
- **THEN** 該 scope 的 `started_by_session_id` 仍為 A，ownership 不變

### Requirement: 三類狀態分離
系統 SHALL 分別維護 `process_status`（CREATED、STARTING、RUNNING、STOPPING、STOPPED、FAILED、UNKNOWN）、`owner_status`（ACTIVE、ENDED、UNREACHABLE、UNKNOWN）與 `surface_status`（ACTIVE、UNREACHABLE、GONE），並另列 readiness、boundary quality 與 `last_verified`。

#### Scenario: owner 結束但程序存活
- **WHEN** 啟動服務的 Agent session 已結束而服務仍運行
- **THEN** 系統顯示 `process_status: RUNNING` 與 `owner_status: ENDED`，不以 owner 狀態取代程序狀態

#### Scenario: 沒有 session 證據
- **WHEN** scope 沒有任何可信的 session 事件
- **THEN** `owner_status` 為 UNKNOWN

### Requirement: 非明確停止事件不終止服務
Agent 正常結束、取消、崩潰或失聯，心跳／lease 逾時，readiness 失敗，疑似殘留，以及程序自行退出，SHALL NOT 觸發任何停止或重啟；系統只更新對應狀態並記錄事件。

#### Scenario: Agent 崩潰
- **WHEN** 啟動服務的 Agent 程序崩潰
- **THEN** 服務及其後代持續運行，僅 owner 狀態在有可信事件時更新

#### Scenario: readiness 失敗
- **WHEN** 服務的 readiness 檢查持續失敗
- **THEN** 系統標示不健康，不停止也不重啟

#### Scenario: 程序自行退出
- **WHEN** managed 服務自行退出
- **THEN** 系統記錄退出碼與 STOPPED／FAILED 狀態，不自動重啟

### Requirement: 拒絕自動停止設定
系統 MUST NOT 提供 `stop_on_session_end`、`--stop-on-session-end` 或 orphan sweeper；遇到這類設定或旗標時 MUST 回報不支援，不得靜默忽略或啟用。

#### Scenario: 使用舊旗標
- **WHEN** 使用者執行 `agent-proc ensure web --stop-on-session-end -- npm run dev`
- **THEN** 命令以 INVALID_REQUEST 失敗並說明此功能不受支援，不啟動服務

### Requirement: 程序健康不證明 Agent 存活
系統 MUST NOT 以程序健康檢查結果替 Agent 續約或推論 Agent 仍存活。

#### Scenario: 服務健康但無 session 事件
- **WHEN** 服務健康檢查持續通過但沒有 session 事件
- **THEN** `owner_status` 維持 UNKNOWN，不變更為 ACTIVE
