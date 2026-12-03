# Spec Delta

## Purpose

提供獨立於核心 MVP 與 herdr-app mod 的終端機介面：連線至同一 daemon，查看服務列表、詳情與日誌，切換目前專案與全部專案，並安全地停止單一選定服務。

## ADDED Requirements

### Requirement: 服務列表與詳情
TUI SHALL 顯示單一服務列表與詳情／最近日誌區，欄位包含 project、name、process_status、owner_status、actual_port、ownership、surface、last_verified、stoppable。

#### Scenario: 開啟 TUI
- **WHEN** 使用者在專案目錄執行 `agent-proc tui`
- **THEN** 顯示該專案的服務列表及上述欄位

### Requirement: 範圍切換
TUI SHALL 預設顯示目前專案，可在介面中切換為全部已知專案或以 `--all` 啟動；全部專案模式 MUST 依 project 分組並顯示 root 與 domain。切換只是同一 daemon 的查詢篩選。

#### Scenario: 兩專案同名服務
- **WHEN** 在全部專案模式下 A 與 B 都有 `web`
- **THEN** 兩者分列於各自 project 分組，並綁定各自的 scope_id

### Requirement: 操作集合
TUI SHALL 提供 refresh、inspect、logs、停止選定服務與 quit；MUST NOT 提供批次停止或自動清理。

#### Scenario: 查看日誌
- **WHEN** 使用者選取服務並開啟日誌
- **THEN** 顯示有界、已遮罩機密的最近日誌

### Requirement: 安全停止確認
停止前 TUI MUST 顯示精確 scope、命令摘要、專案與預期程序樹，使用者確認送出才執行；停止目標 MUST 綁定 scope_id 而非列位置，列表刷新或重排 MUST NOT 讓操作套到另一列。

#### Scenario: 確認期間列表重排
- **WHEN** 使用者開啟停止確認後列表因 refresh 重新排序
- **THEN** 確認送出時停止的仍是原先顯示的 scope

#### Scenario: OBSERVED 停止停用
- **WHEN** 使用者選取 OBSERVED 或 boundary 無效的服務
- **THEN** 停止操作停用並顯示原因

### Requirement: TUI 不持有狀態
TUI SHALL 透過與 CLI 相同的 daemon API 取得資料，MUST NOT 另存 registry 或啟動額外健康檢查排程；關閉 TUI MUST NOT 停止 daemon 或服務。

#### Scenario: 關閉後重開
- **WHEN** 使用者離開 TUI 後再次開啟
- **THEN** 原服務仍在列表中且狀態一致

### Requirement: 終端機相容
TUI SHALL 可在 Windows 終端機與 herdr pane 中操作。

#### Scenario: 在 herdr pane 中開啟
- **WHEN** 使用者在 herdr pane 中執行 `agent-proc tui`
- **THEN** 列表、詳情與停止確認皆可正常操作
