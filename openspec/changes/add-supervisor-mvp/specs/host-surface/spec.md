# Spec Delta

## Purpose

定義服務執行位置（host surface）的選擇與行為：herdr 可用時放進相符工作區的新 pane，否則由 daemon 背景管理；不彈視窗、不灌入 Agent 對話，並正確處理 herdr 失聯與重啟。

## ADDED Requirements

### Requirement: Execution domain 與 surface 正交
execution domain 與 host surface SHALL 為獨立欄位，任一合法 domain 可與任一 surface 組合。

#### Scenario: 查詢 surface 欄位
- **WHEN** 使用者 inspect 一個 scope
- **THEN** 輸出分別顯示 execution_domain 與 host_surface

### Requirement: auto 落點順序
`--surface auto`（預設）SHALL 依序：重用既有服務 → herdr 相符 workspace 的新 pane → 建立帶專案 label 的 workspace → managed 背景程序。`--no-create-workspace` SHALL 略過建立工作區。任何路徑 MUST NOT 開啟新視窗。

#### Scenario: herdr 有相符 workspace
- **WHEN** herdr 運行中且有 cwd 相符的 workspace
- **THEN** 服務在該 workspace 的新 pane 中啟動

#### Scenario: herdr 不可用
- **WHEN** herdr 未安裝或未啟動
- **THEN** 服務以 managed 背景程序啟動，不彈出視窗

#### Scenario: 不建立工作區
- **WHEN** 無相符 workspace 且指定 `--no-create-workspace`
- **THEN** 服務以 managed 啟動

### Requirement: 明確 surface
`--surface managed` MUST NOT 連線或探測 herdr；`--surface herdr` 不可用時 MUST 回傳 SURFACE_UNAVAILABLE，不得靜默改用其他位置。

#### Scenario: 指定 herdr 但不可用
- **WHEN** 執行 `ensure web --surface herdr` 而 herdr 未運行
- **THEN** 回傳 SURFACE_UNAVAILABLE，不啟動服務

### Requirement: herdr 偵測有界
herdr 偵測 SHALL 有時間上限（建議 500ms）；未安裝、未啟動、權限失敗、逾時或版本不相容時 auto MUST 降級且不阻塞 ensure。socket SHALL 依明確 herdr session 選項 → `HERDR_SOCKET_PATH` → `HERDR_SESSION` → 平台預設解析，Windows 不沿用 Unix socket 路徑。

#### Scenario: herdr 回應逾時
- **WHEN** herdr socket 未在上限內回應
- **THEN** auto 降級為 managed，ensure 正常完成

### Requirement: CI 與非 TTY 判定
`CI` 環境 SHALL 預設使用 managed；一般非 TTY 呼叫 MUST NOT 因此停用 herdr 偵測。

#### Scenario: Agent 以非 TTY 呼叫
- **WHEN** Agent 以非 TTY 執行 ensure 且非 CI 環境、herdr 可用
- **THEN** 服務仍可放進 herdr pane

#### Scenario: CI 環境
- **WHEN** 環境變數 `CI` 已設定
- **THEN** 服務以 managed 啟動

### Requirement: Pane 建立規則
系統 SHALL 先依 canonical cwd 選 workspace，再以明確 pane_id split 新 pane；MUST NOT 使用 current pane、向既有忙碌 pane 注入命令或搶走焦點。

#### Scenario: 從其他 workspace 呼叫
- **WHEN** Agent 位於 herdr 的 workspace X，為專案 Y 執行 ensure
- **THEN** 新 pane 建在專案 Y 相符的 workspace，焦點仍留在原處

### Requirement: 命令 quoting 安全
herdr pane 命令 MUST 依目標 shell（PowerShell／cmd／POSIX）驗證過的規則轉換；無法安全表示的 argv MUST 改走 managed，不得猜測跳脫。

#### Scenario: cmd 會展開的字元
- **WHEN** 目標 shell 為 cmd，argv 含有會被展開的 `%` 變數樣式
- **THEN** 服務改以 managed 啟動並說明原因

#### Scenario: 未驗證的 shell
- **WHEN** 目標 pane 的 shell 不在已驗證規則清單內（例如 MVP 中的 macOS／Linux shell）
- **THEN** 服務改以 managed 啟動並說明原因

#### Scenario: 無法安全表示的 argv
- **WHEN** argv 含有目標 shell 規則無法安全轉換的字元組合
- **THEN** 服務改以 managed 啟動並在結果中說明原因

### Requirement: herdr 服務的 boundary 與日誌
herdr surface 的 scope SHALL 標示 `boundary_quality: degraded`；日誌由 pane 讀取代理，readiness 以已驗證程序身分與 port 判定，MUST NOT 解析終端機文字判定存活。

#### Scenario: 服務退出只剩 shell
- **WHEN** pane 中的服務已退出、只剩 shell
- **THEN** 系統判定服務已停止，不因 pane 存在而視為存活

### Requirement: herdr 失聯與重啟
client detach 或 socket 斷線時 SHALL 只將 surface 標為 UNREACHABLE，不停止服務；herdr server 重啟後 MUST 依實際程序身分判定，還原的空 shell 不代表服務存活，原程序已死時記錄為外部終止並 MUST NOT 自動重啟。

#### Scenario: 斷線期間的變更
- **WHEN** 與 herdr 的連線中斷期間 pane 或 workspace 發生變更，之後重新連線
- **THEN** 系統以完整快照與程序身分重新核對，不依賴斷線期間遺失的事件

#### Scenario: 重啟後 pane ID 相同
- **WHEN** herdr server 重啟後 workspace 與 pane ID 不變，但 pane 內是新的 shell
- **THEN** 系統不因 ID 相同而視為原服務存活

#### Scenario: socket 斷線
- **WHEN** 與 herdr 的連線中斷
- **THEN** surface_status 為 UNREACHABLE，process_status 不變為 STOPPED

#### Scenario: herdr server 重啟
- **WHEN** herdr server 重啟後版面還原、原服務程序已不存在
- **THEN** scope 記錄為外部 STOPPED，不自動重啟，下次 ensure 正常啟動新服務

### Requirement: herdr pane 明確停止
停止 herdr scope 前 MUST 重新驗證 pane 內仍是預期服務，再依序 Ctrl+C → 等待 → 必要時關閉專用 pane，最後複驗；pane 已執行其他工作或不可達時 MUST 拒絕且不關閉 pane。

#### Scenario: pane 已換成其他工作
- **WHEN** 原服務已退出且使用者在同一 pane 執行了其他命令
- **THEN** stop 拒絕並回報身分不符，不送 Ctrl+C 也不關閉 pane

### Requirement: managed provider 不因 client 清理程序
managed surface SHALL 委派平台 boundary 啟動、讀取輸出、檢查存活與終止；provider 物件釋放或 client 離線 MUST NOT 清理程序，`stoppable` 由有效 boundary 決定。

#### Scenario: client 離線
- **WHEN** 發出 ensure 的 client 在服務啟動後離線
- **THEN** managed 服務持續運行
