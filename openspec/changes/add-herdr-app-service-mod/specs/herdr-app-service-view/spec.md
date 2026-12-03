# Spec Delta

## Purpose
在 herdr-app 提供唯讀的本機專案服務面板與跨專案總覽，讓使用者依服務身分查閱 supervisor 的狀態與日誌，不必啟動舊版終端多工器，也不改變服務的生命週期。

## ADDED Requirements

### Requirement: 依專案查詢服務
面板 SHALL 預設只顯示所選本機專案，保留實際 process_status、readiness、actual_port 與 ownership。無法判定專案時 MUST NOT 自動改查全部。

#### Scenario: 切換專案
- **WHEN** 使用者從 A 切換到 B，且 A 的查詢較晚回覆
- **THEN** 只顯示 B 的結果；B 無紀錄時顯示空清單

### Requirement: 全域總覽與唯讀操作
總覽 SHALL 依專案與 domain 區分同名服務，使用 scope_id 查閱詳情與有界日誌。重新整理或關閉面板 MUST NOT 啟動、停止或接管任何受管服務。

#### Scenario: 兩個專案皆有同名服務
- **WHEN** 使用者在總覽選取其中一個服務
- **THEN** 顯示該 scope 的詳情，並如實區分 FAILED 與 RUNNING
