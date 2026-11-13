# Spec Delta

## Purpose

提供同專案外部程序的最小探索、程序身分驗證與 port 探測，讓 ensure 能唯讀重用手動啟動的服務，同時保證「有 listener」或「registry 記載 RUNNING」都不足以判定服務存活。

## ADDED Requirements

### Requirement: Discovery 來源與保守降級
discovery SHALL 依序使用 herdr（可用時）、系統程序資訊、listener 輔助；欄位因權限不可讀時 MUST 回傳缺失證據並保守降級，不得視為相符。

#### Scenario: 無法讀取程序 cwd
- **WHEN** 候選程序的 cwd 因權限無法讀取
- **THEN** 該候選標示缺少 cwd 證據，不列為 OBSERVED

### Requirement: 外部服務分類
具備專案與命令證據的外部程序 SHALL 列為 OBSERVED；只有名稱或 port 等不足證據者 MUST 列為 SUSPECTED。port 相鄰 MUST NOT 構成同一服務的證據。

#### Scenario: 手動啟動的 Vite
- **WHEN** 使用者已在專案目錄手動執行 `npm run dev`，ensure 收到相同命令
- **THEN** 該程序列為 OBSERVED 並被唯讀重用，結果為 REUSED_EXISTING 且 `stoppable: false`

#### Scenario: 相鄰 port 但命令不符
- **WHEN** 5174 上有其他專案的程序，請求宣告 port 5173
- **THEN** 該程序不被重用

### Requirement: 證據可查詢
discovery 與重用判定 SHALL 記錄 `matched_by` 與所用證據，並可由 inspect 查詢。

#### Scenario: inspect 重用來源
- **WHEN** 使用者 inspect 一個被重用的 OBSERVED scope
- **THEN** 輸出列出 matched_by（例如 cwd + argv）與證據值

### Requirement: 按需探索
外部程序探索 SHALL 只在 `discover --project <path>` 或 ensure 的最小探索時觸發，範圍限於該專案，MUST NOT 接管所探索到的程序。

#### Scenario: 執行 discover
- **WHEN** 使用者執行 `agent-proc discover --project .`
- **THEN** 系統列出該專案相關的外部候選與分類，不改變它們的 ownership 或狀態

### Requirement: 程序身分驗證
判定既有服務存活前 MUST 先核對程序身分（domain、PID、start time、argv 或 boundary）；pane 存在、cwd 相符、registry 記載 RUNNING 或 port 可連線，皆 MUST NOT 單獨作為存活證據。

#### Scenario: 原程序退出後 port 被接手
- **WHEN** 原服務已退出，另一個程序開始監聽相同 port
- **THEN** 系統不重用該 port 上的程序，判定原服務已停止

#### Scenario: PID 重用
- **WHEN** 原 PID 被新程序重用但 start time 不同
- **THEN** 系統判定原服務不存在

### Requirement: Port 探測與漂移
系統 SHALL 分別記錄 `declared_port` 與 `actual_port`；可探索 declared 至 declared + 10 範圍並正確處理 u16 上限，IPv4／IPv6 分別記錄。port 探測 MUST 有界。

#### Scenario: port 漂移
- **WHEN** 宣告 5173 被占用，服務實際監聽 5174
- **THEN** `actual_port` 為 5174、`port_drifted` 為 true，且後續 ensure 仍可重用

#### Scenario: 接近 u16 上限
- **WHEN** 宣告 port 為 65530
- **THEN** 探測範圍止於 65535，不溢位

### Requirement: Readiness 判定
readiness SHALL 在身分驗證通過後，先以實際 port 的 TCP 連線、再以有界的 HTTP 請求判定：收到 HTTP 回應且狀態碼為 5xx 時 MUST 判為不健康，其他狀態碼判為就緒；連線成功但對方不回應 HTTP 時以 TCP 連線結果為準，並標示判定依據。無 port 的服務 MUST 標示 `readiness_unknown`，不得解析終端機文字判定存活。

#### Scenario: 服務回應 503
- **WHEN** 既有服務身分有效、port 可連線，但 HTTP 回應 503
- **THEN** readiness 為不健康，ensure 回傳 REUSED_UNHEALTHY

#### Scenario: 服務回應 404
- **WHEN** 服務對探測請求回應 404
- **THEN** readiness 為就緒

#### Scenario: 非 HTTP 服務
- **WHEN** port 可連線，但對方在時限內沒有回應有效的 HTTP 訊息
- **THEN** readiness 為就緒，判定依據標示為 TCP

#### Scenario: port 無法連線
- **WHEN** 身分有效的服務其 port 在時限內無法連線
- **THEN** readiness 為不健康或 pending，不視為服務已停止

#### Scenario: 無 port 的 watcher
- **WHEN** ensure 一個未宣告 port 的 watcher
- **THEN** 結果的 readiness 為 unknown，程序身分已驗證
