# Spec Delta

## Purpose

定義服務狀態的持久化、健康監看與 daemon 重啟後的 reconcile，以及機密遮罩等安全要求，確保 registry 內容可被驗證、輸出標示新鮮度，且任何校正都不會終止存活程序。

## ADDED Requirements

### Requirement: 持久化 registry
registry SHALL 以 SQLite（WAL、交易、schema version、migration）保存於使用者持久 state 目錄，MUST NOT 存放於 Temp，也不得以 temp 檔取代方式寫入資料庫檔。

#### Scenario: daemon 重啟後保留記錄
- **WHEN** daemon 重啟
- **THEN** 先前的 project、scope 與事件記錄仍可查詢

#### Scenario: schema 升級
- **WHEN** 新版 daemon 開啟舊版 schema 的 registry
- **THEN** 系統在交易中完成 migration，失敗時 rollback 並保留原資料

### Requirement: 最小資料內容
registry SHALL 保存 project、scope、process、port、host_surface 與 event 資訊；scope MUST 包含 ServiceKey、argv fingerprint、選填 started_by_session_id、三類狀態、boundary reference、PID start time、readiness 與 last_verified。registry MUST NOT 包含 session 使用關聯、自動停止政策或 lease 資料。

#### Scenario: 查詢 scope 詳情
- **WHEN** 使用者執行 `agent-proc inspect <scope_id> --json`
- **THEN** 輸出包含上述 scope 欄位

### Requirement: 背景健康監看
daemon SHALL 以預設 15 秒週期執行輕量 PID + start time 驗證，週期可設為 0 以停用；異常時進行深度驗證。ensure、inspect 與 `list --refresh` MUST 可按需觸發驗證，且所有輸出標示 `last_verified`。

#### Scenario: 外部退出被偵測
- **WHEN** managed 服務被外部終止
- **THEN** 下一次健康檢查後 process_status 更新為 STOPPED 或 FAILED

#### Scenario: 停用輪詢時 refresh
- **WHEN** 健康檢查週期設為 0，服務已退出，使用者執行 `list --refresh`
- **THEN** 輸出顯示正確的已停止狀態與新的 last_verified

### Requirement: daemon 重啟 reconcile
daemon 啟動時 SHALL 以 domain、PID、start time、argv 與 boundary 核對 registry 與作業系統；可證明時才恢復停止權，身分不一致只更新記錄。reconcile MUST NOT 終止任何程序，也不得啟動第二份服務。

#### Scenario: 複驗完成前不授予停止權
- **WHEN** daemon 在同一次開機內重新啟動，registry 中有先前記錄為存活的 scope，尚未完成複驗
- **THEN** 該 scope 的 process_status 為 UNKNOWN 且 `stoppable` 為 false，直到身分與 boundary 複驗通過

#### Scenario: 重啟後找回服務
- **WHEN** daemon 停止期間服務持續運行，daemon 重新啟動
- **THEN** reconcile 將該 scope 標示 RUNNING 並恢復可停止狀態，不啟動新程序

#### Scenario: 系統重開機後的舊記錄
- **WHEN** 作業系統重開機後 registry 中的 PID 被其他程序使用
- **THEN** reconcile 判定原服務已停止，不終止該 PID

### Requirement: 機密遮罩
stdout／stderr 輸出、事件、命令摘要與錯誤訊息 MUST 遮罩機密；registry MUST NOT 保存明文環境變數機密。

#### Scenario: 命令含 token
- **WHEN** 服務 argv 含 `--token=abc123`
- **THEN** list、inspect 與事件中顯示遮罩後的值

### Requirement: 錯誤碼集合
所有介面 SHALL 使用統一錯誤碼：INVALID_REQUEST、INIT_CONFLICT、POLICY_DENIED、PORT_CONFLICT、SERVICE_CONFLICT、IDENTITY_UNVERIFIED、BOUNDARY_DEGRADED、PERSISTENCE_UNVERIFIED、SURFACE_UNAVAILABLE、SURFACE_UNREACHABLE、START_FAILED、STOP_TIMEOUT、CLEANUP_INCOMPLETE、UNAUTHORIZED。

#### Scenario: 未授權連線
- **WHEN** 不具權限的 client 送出請求
- **THEN** daemon 回傳 UNAUTHORIZED
