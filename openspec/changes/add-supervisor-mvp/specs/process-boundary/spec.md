# Spec Delta

## Purpose

定義 managed 服務的平台程序邊界與保留行為：服務在 Agent、client、console 或 daemon 結束後仍存活，daemon 重啟後能驗證並重新取得控制，無法證明時誠實降級為唯讀。

## ADDED Requirements

### Requirement: 預設保留服務
managed 服務及其後代 SHALL 在 Agent、CLI、TUI、console 結束，以及 daemon 正常停止或被強制終止後持續存活。系統 MUST NOT 依賴 kill-on-close、destructor 或 kill-on-drop 作為停止機制。

#### Scenario: 強制終止 daemon
- **WHEN** 有 root／child／grandchild 三層的 managed fixture 運行時，daemon 被強制終止
- **THEN** 三層程序皆持續運行

#### Scenario: 呼叫端 console 關閉
- **WHEN** 執行 ensure 的終端機視窗被關閉
- **THEN** 服務持續運行

### Requirement: Windows Job Object boundary
在 Windows 上每個 managed scope SHALL 使用具名、受限 ACL 的 Job Object，且 MUST NOT 設定 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`。root 程序 MUST 在 suspended 狀態下納入 Job 後才恢復執行，並脫離呼叫端 console／stdio。

#### Scenario: 後代無法先逃逸
- **WHEN** root 程序啟動後立即產生子程序
- **THEN** 子程序屬於同一 Job

#### Scenario: daemon handle 關閉
- **WHEN** daemon 關閉其持有的 Job handle
- **THEN** Job 內程序不受影響

### Requirement: Windows Job handle 持有程序
在 Windows 上每個 managed scope SHALL 有一個不顯示視窗的輔助程序，作為該 Job 的成員並持有 Job handle，使 daemon 結束後仍可依名稱重新開啟 Job。明確停止 scope 時該輔助程序 MUST 隨 Job 一併結束；系統 MUST NOT 讓它在 scope 停止後殘留。

#### Scenario: daemon 被強制終止後重連
- **WHEN** daemon 被強制終止後重新啟動，輔助程序仍存活
- **THEN** daemon 可依名稱開啟 Job、列出成員並恢復該 scope 的停止權

#### Scenario: root 先退出後重連
- **WHEN** 服務 root 已退出、後代與輔助程序仍存活，daemon 重新啟動
- **THEN** scope 仍可停止，停止時後代與輔助程序一併結束

#### Scenario: 輔助程序被外部終止
- **WHEN** 輔助程序被外部終止，之後 daemon 重新啟動
- **THEN** 服務持續運行，scope 標示 `stoppable: false` 並說明原因，系統不以記錄的 PID 終止程序

#### Scenario: 明確停止不留殘留
- **WHEN** 使用者明確停止 scope
- **THEN** 輔助程序與服務程序樹全部結束

### Requirement: POSIX process group boundary
在 macOS／Linux 上每個 managed scope SHALL 建立獨立 session／process group，避免呼叫端或 daemon 離開時以 SIGHUP 連帶終止；明確停止時 MUST 只對已驗證的 group 送出訊號。

#### Scenario: 呼叫端 shell 離開
- **WHEN** 執行 ensure 的 shell 結束並送出 SIGHUP
- **THEN** 服務不受影響

#### Scenario: 關閉終端機視窗
- **WHEN** 在 macOS Terminal 或 Linux 終端機執行 ensure 後關閉該視窗
- **THEN** 服務持續運行

### Requirement: Linux cgroup 與登出行為
Linux 上使用者具 cgroup v2 委派權限時 SHALL 為每個 scope 建立 cgroup，否則 MUST 退回 process group 並標示 boundary 品質。偵測到 systemd-logind 會在登出時終止使用者程序（`KillUserProcesses`）時，MUST 回報 PERSISTENCE_UNVERIFIED。

#### Scenario: 無 cgroup 委派
- **WHEN** 目前使用者無法寫入 cgroup v2 子樹
- **THEN** scope 以 process group 為 boundary，inspect 顯示 boundary 品質與原因

#### Scenario: logind 會在登出時終止程序
- **WHEN** 系統啟用 `KillUserProcesses` 且未為使用者啟用 linger
- **THEN** ensure 結果與 doctor 標示 PERSISTENCE_UNVERIFIED 並說明登出後服務可能被終止

### Requirement: macOS boundary 限制
macOS 上 managed scope SHALL 只以 process group 作為 boundary，boundary 品質 MUST 標示為低於 Windows Job 的等級；程序 cwd、argv 或 listener PID 無法讀取時 MUST 保守降級，不得視為相符。

#### Scenario: 查詢 macOS scope
- **WHEN** 使用者在 macOS inspect 一個 managed scope
- **THEN** 輸出顯示 boundary 為 process group 及其品質等級

### Requirement: 平台驗收層級
Windows SHALL 為 MVP 完整保留、重連與停止保證的驗收基準。macOS／Linux 在 MVP SHALL 提供基本功能；未經完整驗收的保證 MUST 以 boundary 品質或 PERSISTENCE_UNVERIFIED 如實標示，不得宣稱與 Windows 同等。

#### Scenario: doctor 顯示平台限制
- **WHEN** 使用者在 Linux 或 macOS 執行 `agent-proc doctor`
- **THEN** 輸出列出目前平台的 boundary 機制與已知限制

### Requirement: Boundary 品質與降級
系統 SHALL 記錄每個 scope 的 boundary quality。無法脫離外層 Job、無法開啟 Job、權限不足、偵測到 double-fork／setsid 脫離或無法確認保留能力時，MUST 回報 `BOUNDARY_DEGRADED` 或 `PERSISTENCE_UNVERIFIED`，不得宣稱完整保證。

#### Scenario: 外層 Job 不允許 breakaway
- **WHEN** 呼叫端位於不允許 breakaway 的 Job 中
- **THEN** ensure 結果標示 PERSISTENCE_UNVERIFIED 並說明原因

#### Scenario: 後代自行 setsid
- **WHEN** 服務的後代以 setsid 脫離 process group
- **THEN** scope 的 boundary quality 標示 degraded

### Requirement: 重新取得控制需驗證
daemon 重啟後 SHALL 重新開啟 boundary（Job 或 group）並驗證 membership、PID 與 start time，驗證通過才恢復停止權；無法驗證時 MUST 只保留觀測並標示 `stoppable: false`。

#### Scenario: 重啟後成功重連
- **WHEN** daemon 重啟且具名 Job 可依名稱開啟、membership 相符
- **THEN** scope 恢復為可停止

#### Scenario: root 已退出但後代存活
- **WHEN** daemon 重啟時 root 已退出但後代仍在 Job 中
- **THEN** 系統仍可辨識後代並維持該 scope 的控制

#### Scenario: Job 無法開啟
- **WHEN** daemon 重啟後無法開啟記錄中的 Job
- **THEN** scope 標示 `stoppable: false`，不以 PID 追殺代替

### Requirement: 服務日誌檔
managed 服務的 stdout／stderr SHALL 直接寫入受限權限、每次啟動獨立的日誌檔，MUST NOT 只接到 daemon 持有的 pipe，以免 daemon 結束造成 broken pipe。

#### Scenario: 持續輸出跨 daemon 重啟
- **WHEN** 持續輸出的服務在 daemon 停止期間繼續寫日誌
- **THEN** 服務不因寫入失敗而結束，daemon 重啟後可讀到期間的輸出

### Requirement: 日誌保留政策
系統 SHALL 只對已停止服務的舊日誌依容量與天數輪替或清除；執行中服務的日誌超過門檻時 MUST 只提示，不得截斷或輪替，也不宣稱有硬性容量上限。

執行中的本機 managed 日誌預設在單檔超過 100 MiB 時提示；可用 `AGENT_PROC_LOG_WARN_BYTES` 調整門檻。自動清理預設關閉。只有在 daemon 啟動時同時設定正整數 `AGENT_PROC_STOPPED_LOG_MAX_AGE_DAYS` 與 `AGENT_PROC_STOPPED_LOG_MAX_TOTAL_BYTES` 才啟用。只計入已確認停止且可核對檔案身分的本機 managed 日誌；先依最後修改時間清除超齡檔案，再由舊到新清除，直到符合總容量預算。

#### Scenario: 執行中日誌過大
- **WHEN** 執行中服務的日誌超過容量門檻
- **THEN** list／doctor 顯示提示，日誌檔不被輪替
