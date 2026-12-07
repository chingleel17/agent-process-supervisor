# herdr-app-service-view Specification

## Purpose
在 herdr-app 提供本機專案服務面板與跨專案總覽，讓使用者依服務身分查閱 supervisor 的狀態與日誌，在來源目錄啟動服務，並預覽及確認停止單一服務。瀏覽、重新整理與關閉面板不改變服務的生命週期。

## Requirements

### Requirement: 依專案查詢服務
面板 SHALL 只提供「目前專案」與「全部專案」兩種查詢範圍，預設顯示來源終端的本機專案，保留實際 process_status、readiness、actual_port 與 ownership。無法判定專案時 MUST NOT 自動改查全部。

#### Scenario: 切換專案
- **WHEN** 使用者從 A 切換到 B，且 A 的查詢較晚回覆
- **THEN** 只顯示 B 的結果；B 無紀錄時顯示空清單

### Requirement: 全域總覽與唯讀操作
總覽 SHALL 依專案與 domain 區分同名服務，使用 scope_id 查閱詳情與有界日誌。重新整理或關閉面板 MUST NOT 啟動、停止或接管任何受管服務。

#### Scenario: 兩個專案皆有同名服務
- **WHEN** 使用者在總覽選取其中一個服務
- **THEN** 顯示該 scope 的詳情，並如實區分 FAILED 與 RUNNING

### Requirement: 在終端右側並排查看
命令面板與 `agent-proc mod open --split` SHALL 直接在來源本機終端右側開啟服務檢視。服務清單只在分割窗格呈現，窗格不提供再次分割的按鈕。沒有可分割的來源或建立失敗時 MUST 顯示原因。分割檢視 SHALL 提供專案與全部專案查詢、快取、唯讀詳情與有界日誌，窄欄仍可使用。

#### Scenario: 兩個分頁各有一個分割檢視
- **WHEN** 使用者分別從 A 和 B 的終端開啟分割檢視，並將焦點移到服務窗格或其他終端
- **THEN** A 和 B 的檢視仍各自使用來源終端判定專案，不會跟著其他窗格的焦點切換

#### Scenario: 來源終端已關閉
- **WHEN** 分割檢視已無法辨識原本的來源終端
- **THEN** 提示可切至「全部專案」，不會借用其他終端或自動改查全部

#### Scenario: 關閉分割檢視
- **WHEN** 使用者關閉服務窗格
- **THEN** 只關閉該檢視，原終端及 supervisor 受管服務繼續執行
