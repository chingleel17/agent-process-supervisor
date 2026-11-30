# foreground-session Specification

## Purpose

定義 `ensure`／`start` 前景模式的生命週期：讓人類在目前終端機看到受監督服務的輸出，並以 Ctrl+C 或關閉視窗結束服務，同時保留去重、狀態與停止驗證等監督能力。

## Requirements

### Requirement: 明確啟用前景模式
前景模式 SHALL 只在 `ensure` 或 `start` 明確帶 `--foreground` 或 `-f` 時啟用；未帶旗標時 MUST 維持背景執行並在 ensure 完成後立即返回。

#### Scenario: 預設仍為背景
- **WHEN** 執行 `agent-proc ensure web --port 18080 -- php artisan serve --port=18080`
- **THEN** 命令在服務 READY 或逾時後輸出摘要並結束，服務繼續在背景執行

#### Scenario: 以短旗標啟用
- **WHEN** 執行 `agent-proc ensure web -f --port 18080 -- php artisan serve --port=18080`
- **THEN** 命令輸出摘要後不結束，開始持續輸出該服務的日誌

### Requirement: 前景模式與 JSON 互斥
`--foreground` 與 `--json` 同時指定時，CLI MUST 在送出任何 ensure 請求前以 INVALID_REQUEST 拒絕，且不得啟動或重用任何服務。

#### Scenario: 同時指定 JSON
- **WHEN** 執行 `agent-proc ensure web --foreground --json -- node server.js`
- **THEN** 命令以非零退出碼回報參數錯誤，registry 沒有新增或變更任何 scope

### Requirement: 先完成 ensure 再進入前景
前景模式 SHALL 先以與背景模式相同的規則完成 ensure／start（去重、重用、readiness 與 surface 選擇），印出相同摘要後才開始串流日誌。ensure／start 失敗時 MUST 直接以該錯誤的退出碼結束，不進入前景。

#### Scenario: 重用既有服務
- **WHEN** 同一服務已由其他終端機以 managed 啟動且仍在執行，再以 `--foreground` 執行同一 ensure
- **THEN** 結果為 REUSED_EXISTING，不啟動第二份，並開始串流該既有 scope 的日誌

#### Scenario: 啟動失敗
- **WHEN** 以 `--foreground` 執行 ensure 但命令不存在而回 START_FAILED
- **THEN** CLI 印出錯誤並以非零退出碼結束，不等待日誌

### Requirement: 外部服務不進入前景
ensure 結果為唯讀重用外部（OBSERVED）服務時，CLI MUST 印出摘要並說明外部服務無法由前景模式接管，以非零退出碼結束，且 MUST NOT 對該服務送出 stop。

#### Scenario: 重用外部服務
- **WHEN** 目標 port 上已有使用者自行啟動的同一服務，以 `--foreground` 執行 ensure 得到 OBSERVED 重用
- **THEN** CLI 說明無法接管外部服務並以非零退出碼結束，該服務持續執行

### Requirement: 持續輸出日誌
進入前景後，CLI SHALL 持續將該 scope 的日誌依序寫到 stdout，直到前景結束。managed 服務的輸出 MUST 不漏行、不重複；Herdr 服務沿用既有 best-effort 追蹤語意並在開始時提示。

#### Scenario: managed 服務持續輸出
- **WHEN** 前景中的 managed 服務每秒輸出一行
- **THEN** 每一行都恰好出現在終端機一次，順序與服務輸出一致

### Requirement: 使用者中斷時一律停止
前景期間收到使用者中斷（Ctrl+C、Ctrl+Break、關閉終端機視窗、終端機斷線或終止訊號）時，CLI SHALL 對該 scope 送出一次正式 stop，不論本次是新啟動或重用；停止規則與 `agent-proc stop` 相同。

#### Scenario: Ctrl+C 停止新啟動的服務
- **WHEN** 以 `--foreground` 新啟動服務後按 Ctrl+C
- **THEN** CLI 停止串流、送出 stop、印出停止結果，服務與其程序樹已退出

#### Scenario: Ctrl+C 停止重用的服務
- **WHEN** 以 `--foreground` 重用其他終端機啟動的 managed 服務後按 Ctrl+C
- **THEN** 該服務同樣被停止，其他終端機後續 inspect 顯示 STOPPED

### Requirement: 停止只送一次且不被重複中斷打斷
停止進行中再次收到中斷時，CLI MUST NOT 送出第二次 stop，也 MUST NOT 在停止結果確定前結束；應提示停止進行中。stop 請求一旦送達 daemon，即使 CLI 程序隨後被終止，daemon MUST 完成該次停止。

#### Scenario: 連按兩次 Ctrl+C
- **WHEN** 按下 Ctrl+C 後在停止完成前再按一次
- **THEN** 只有一次 stop 請求，CLI 提示停止進行中並在結果確定後結束

#### Scenario: 關閉視窗
- **WHEN** 前景期間直接關閉終端機視窗
- **THEN** daemon 完成該 scope 的停止，之後 list 顯示 STOPPED

### Requirement: 服務自行結束
前景期間服務非因本次中斷而結束時，CLI SHALL 印出服務已結束的訊息與最後狀態，並以非零退出碼結束，不送出 stop。

#### Scenario: 服務崩潰
- **WHEN** 前景中的服務程序自行退出
- **THEN** CLI 在有界時間內偵測到並印出結束訊息，以非零退出碼結束

### Requirement: daemon 中斷
前景期間與 daemon 的連線無法恢復時，CLI SHALL 印出錯誤並以非零退出碼結束，MUST NOT 自行終止服務程序或改用其他方式停止。

#### Scenario: daemon 被停止
- **WHEN** 前景期間另一個終端機執行 `agent-proc daemon stop`
- **THEN** CLI 回報與 daemon 中斷並結束，服務依 daemon stop 規則繼續執行

### Requirement: 前景退出碼
前景模式 SHALL 使用固定退出碼：使用者中斷且停止完整確認為 0；停止失敗或未完整確認時沿用 stop 的錯誤退出碼；服務自行結束、外部服務拒絕接管與 daemon 中斷為非零。

#### Scenario: 正常結束
- **WHEN** 使用者按 Ctrl+C 且停止結果 cleanup.complete 為 true
- **THEN** CLI 以退出碼 0 結束
