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
命令面板與 `agent-proc mod open --split` SHALL 直接在來源本機終端右側開啟服務檢視。服務清單只在分割窗格呈現，窗格不提供再次分割的按鈕。沒有可分割的來源或建立失敗時 MUST 顯示原因。分割檢視 SHALL 提供專案與全部專案查詢、快取、詳情與有界日誌，以及明確的服務操作，窄欄仍可使用。

#### Scenario: 兩個分頁各有一個分割檢視
- **WHEN** 使用者分別從 A 和 B 的終端開啟分割檢視，並將焦點移到服務窗格或其他終端
- **THEN** A 和 B 的檢視仍各自使用來源終端判定專案，不會跟著其他窗格的焦點切換

#### Scenario: 來源終端已關閉
- **WHEN** 分割檢視已無法辨識原本的來源終端
- **THEN** 提示可切至「全部專案」，不會借用其他終端或自動改查全部

#### Scenario: 關閉分割檢視
- **WHEN** 使用者關閉服務窗格
- **THEN** 只關閉該檢視，原終端及 supervisor 受管服務繼續執行

### Requirement: 在來源工作目錄啟動服務
面板 SHALL 讓使用者在「目前專案」看到實際工作目錄，輸入單一程式與引數後按「啟動服務」，不須填服務名稱或先登記。在全部專案、來源不明、遠端或輸入無效時 MUST NOT 送出啟動。

#### Scenario: 空清單首次執行
- **WHEN** 在專案的 frontend 子目錄輸入 `npm run dev` 並送出，服務成功啟動
- **THEN** supervisor 在 frontend 執行該命令，面板顯示已啟動及此次 scope 的詳情與最近日誌

#### Scenario: 切換來源
- **WHEN** 輸入後來源 cwd 改變或來源消失
- **THEN** 不得將原輸入直接套用至其他目錄，需在可確認的目錄重新送出

#### Scenario: 非單一命令
- **WHEN** 輸入空白、未閉合引號或未引用的管線、重新導向、串接運算子
- **THEN** 就地說明不接受的輸入，不執行任何部分

### Requirement: 啟動與執行結果
同一工作目錄與等價引數的重複提交 SHALL 以同一服務身分查找；不同工作目錄 MUST NOT 因同名命令合併。面板 SHALL 區分已啟動、已在執行、不健康、衝突與無法確認；不得因失敗或逾時自行重送。

#### Scenario: 相同指令已執行
- **WHEN** 再次送出相同指令，daemon 找到相符且健康的服務
- **THEN** 顯示「已在執行」與既有 scope，不啟動另一份

#### Scenario: 命令自然退出
- **WHEN** 送出的 `npm run build` 在回覆前或之後退出，使用者查看或刷新本次結果
- **THEN** 依 supervisor 可取得的狀態顯示結束或失敗；不杜撰退出碼、不自動重啟，亦不因一般列表過濾已停止項目而誤報仍在執行

### Requirement: 預覽並停止單一服務
目前專案與全部專案的詳情 SHALL 以選定 scope 預覽停止目標、專案、命令摘要與受影響程序；只有使用者確認且 daemon 即時核對成功才可停止。外部服務、無權限或身分無法驗證時 MUST 說明原因，不得改用其他終止方式。

#### Scenario: 確認或取消
- **WHEN** 使用者預覽 A 專案的 web，而 B 有同名服務或清單重排
- **THEN** 取消不停止任何服務；確認只對預覽的 scope 送出停止。若目標已改變或停止驗證失敗，不改停另一筆

#### Scenario: 外部程序
- **WHEN** 詳情為 OBSERVED 或 daemon 拒絕預覽
- **THEN** 顯示不可停止原因，不提供可送出正式停止的確認
