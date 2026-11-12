# Spec Delta

## Purpose

提供冪等的服務啟動／重用契約：以不含 port 的 ServiceKey 識別服務、動態登記、在 daemon 內序列化同鍵操作，並以明確結果碼回報啟動、重用、不健康或衝突，避免重複啟動與錯誤重用。

## ADDED Requirements

### Requirement: ServiceKey 定義
服務 SHALL 以 `ServiceKey = (canonical_project_id, execution_domain, service_name)` 識別，MUST NOT 包含 port。未提供明確名稱時，以保守正規化的 argv fingerprint 作為識別。

#### Scenario: 不同 port 的同一服務
- **WHEN** 同專案同 domain 先 `ensure web --port 5173`，再 `ensure web --port 5180`
- **THEN** 兩次請求對應同一 ServiceKey

#### Scenario: 不同專案同名服務
- **WHEN** 專案 A 與專案 B 各自 `ensure web`
- **THEN** 兩者為不同 ServiceKey，不會互相重用

### Requirement: argv 正規化
argv fingerprint 正規化 MUST 只移除已知命令樣式中的具名或位置 port 參數，保留其他語意，並在 Windows 正規化路徑；MUST NOT 任意移除數字或其他 token。

#### Scenario: 加上 port 參數的 dev 命令
- **WHEN** 比對 `vite` 與 `vite --port 5174`
- **THEN** 兩者 fingerprint 相同

#### Scenario: 不同子命令
- **WHEN** 比對 `npm run dev` 與 `npm run build`
- **THEN** 兩者 fingerprint 不同

#### Scenario: 未知命令的位置數字
- **WHEN** 比對 `mytool serve 3000` 與 `mytool serve 4000`，且 `mytool` 非已知命令
- **THEN** 數字不被移除，兩者 fingerprint 不同

### Requirement: 動態登記服務
ensure SHALL 以完整啟動請求（名稱、argv、cwd、port 等）動態加入 registry，MUST NOT 要求專案先執行 init 或存在服務設定檔。

#### Scenario: 未 init 的新專案
- **WHEN** 在從未執行 init、無任何設定檔的專案執行 `agent-proc ensure api -- node server.js`
- **THEN** 服務成功啟動並登記

### Requirement: 比對順序
ensure SHALL 依序比對：registry 中相同 ServiceKey、同專案同 domain 的 fingerprint、外部 discovery 候選。外部候選 MUST 具備專案與命令證據才可重用。

#### Scenario: registry 已有同鍵服務
- **WHEN** registry 有通過身分驗證的同 ServiceKey 服務
- **THEN** ensure 直接重用，不進行外部探索

### Requirement: ensure 結果語意
ensure SHALL 回傳以下結果之一：STARTED（已啟動新程序，readiness 可為 pending）、REUSED_EXISTING（既有服務通過身分與 readiness 驗證）、REUSED_UNHEALTHY（身分有效但 readiness 失敗，不自動重啟）、PORT_CONFLICT（不相關服務占用宣告 port，附證據，不終止對方）。

#### Scenario: 連續三次 ensure
- **WHEN** 同一請求連續執行三次 ensure
- **THEN** 第一次為 STARTED，後兩次為 REUSED_EXISTING，且只存在一個服務程序

#### Scenario: 既有服務不健康
- **WHEN** 既有同鍵服務身分有效但 readiness 失敗
- **THEN** 回傳 REUSED_UNHEALTHY 與 `started_new_process: false`，不重啟

#### Scenario: port 被不相關服務占用
- **WHEN** 宣告 port 被無專案證據的程序占用且無同鍵服務
- **THEN** 回傳 PORT_CONFLICT 並附占用者證據，不終止對方

### Requirement: 衝突與身分不足
同 ServiceKey 但命令語意不相容時 MUST 回傳 SERVICE_CONFLICT 並附既有與請求摘要；外部候選可能是衝突的啟動目標但身分證據不足時 MUST 回傳 IDENTITY_UNVERIFIED。兩者 MUST NOT 重用錯誤服務，也不得另開同鍵程序。

#### Scenario: 同名不同命令
- **WHEN** `web` 已以 `npm run dev` 運行，再請求 `ensure web -- npm run preview`
- **THEN** 回傳 SERVICE_CONFLICT，不啟動新程序

#### Scenario: 無法證明身分的候選
- **WHEN** 同專案疑似有相同命令的外部程序但無法讀取其 cwd
- **THEN** 回傳 IDENTITY_UNVERIFIED，不重用也不啟動

### Requirement: ensure 非阻塞且 detach
ensure MUST detach 服務且不串流服務輸出；readiness 等待預設上限 10 秒，逾時 SHALL 回傳 STARTED 並標示 `readiness_pending`。

#### Scenario: 慢啟動服務
- **WHEN** 服務需要 30 秒才就緒
- **THEN** ensure 在約 10 秒內回傳 STARTED 與 `readiness_pending: true`，服務繼續啟動

### Requirement: ensure 結果欄位
ensure 的 JSON 結果 SHALL 至少包含 result、scope_id、process_status、owner_status、host_surface、ownership、stoppable、declared_port、actual_port、port_drifted、started_new_process、last_verified。

#### Scenario: JSON 輸出
- **WHEN** 執行 `agent-proc ensure web --json -- npm run dev`
- **THEN** 輸出為單一 JSON 物件，包含上述所有欄位

### Requirement: 同鍵臨界區
daemon SHALL 以 ServiceKey 為單位序列化「探索、啟動、註冊」整段流程；後到請求等待並取得重用，等待 MUST 有上限，失敗 MUST 釋放鎖且不留下永久 STARTING 狀態。不同 ServiceKey MUST NOT 互相阻塞。所有啟動 MUST 經由 daemon，client 不得自行 spawn。

#### Scenario: 10 個並行 ensure
- **WHEN** 10 個不同 client 同時對同一 ServiceKey 執行 ensure
- **THEN** 只有一個結果為 STARTED，其餘為 REUSED_EXISTING 或 REUSED_UNHEALTHY

#### Scenario: 啟動失敗釋鎖
- **WHEN** 持有鎖的啟動流程失敗
- **THEN** 鎖被釋放，scope 標示 FAILED，後續 ensure 可重新嘗試

### Requirement: 啟動失敗 rollback 範圍
啟動失敗時系統 SHALL 只回收該次尚未交付、且持有有效 boundary 的新程序，MUST NOT 回收任何重用或外部服務。

#### Scenario: 部分啟動後失敗
- **WHEN** 新程序已建立 boundary 但註冊失敗
- **THEN** 系統終止該次新建的程序，既有服務不受影響

### Requirement: start 明確新啟動
`start` SHALL 略過 fingerprint 與外部 discovery 的重用比對直接啟動；若相同 ServiceKey 已有存活 scope，MUST 回傳 SERVICE_CONFLICT，不得建立第二個同鍵程序。

#### Scenario: 同鍵已存在
- **WHEN** `web` 已運行時執行 `agent-proc start web -- npm run dev`
- **THEN** 回傳 SERVICE_CONFLICT 與既有 scope_id，不啟動新程序

#### Scenario: 有相似外部服務
- **WHEN** 無同鍵 scope，但有相同 fingerprint 的 OBSERVED 服務
- **THEN** start 仍啟動新的 MANAGED 服務

### Requirement: run 前景串流
`run` SHALL 以前景模式執行命令並串流其輸出；它是唯一會串流服務輸出的啟動命令。

#### Scenario: 前景執行測試
- **WHEN** 執行 `agent-proc run -- npm test`
- **THEN** 輸出即時串流至終端機，命令結束後以其退出碼結束
