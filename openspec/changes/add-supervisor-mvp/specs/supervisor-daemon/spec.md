# Spec Delta

## Purpose

提供每位使用者單一、按需啟動的本機 supervisor daemon，作為 CLI、TUI 與後續 client 共用的唯一服務真相來源，並確保 client 或 daemon 結束都不會連帶終止受管服務。

## ADDED Requirements

### Requirement: 每使用者單一 daemon 實例
系統 SHALL 對同一使用者、同一執行環境只運行一個 daemon。daemon 端點、registry 與日誌根目錄 MUST 由使用者層級位置解析，不得依目前工作目錄、專案或 Skill 安裝範圍改變。

#### Scenario: 多個專案並行連線
- **WHEN** 兩個不同專案同時有 10 個 client 呼叫需要 daemon 的命令
- **THEN** 系統只建立一個 daemon 與一份 registry，所有 client 連到同一端點

#### Scenario: 不同 cwd 解析相同端點
- **WHEN** 使用者分別在專案 A、專案 B 與家目錄執行 `agent-proc daemon status`
- **THEN** 三者回報相同的 daemon 端點與 state 目錄

### Requirement: 按需啟動 daemon
需要 daemon 的 client 命令在 daemon 未運行時 SHALL 自動啟動 daemon 並等待其就緒，等待時間 MUST 有上限。

#### Scenario: daemon 未運行時執行 list
- **WHEN** daemon 未運行且使用者執行 `agent-proc list`
- **THEN** 系統啟動 daemon 並回傳查詢結果

#### Scenario: daemon 啟動逾時
- **WHEN** daemon 在等待上限內未就緒
- **THEN** client 以非零退出碼結束並回報啟動失敗原因，不無限等待

### Requirement: 端點占用時有界失敗
當 IPC 端點已被非本工具的程序占用時，daemon MUST 有界失敗並回報原因，不得覆蓋或刪除該端點。

#### Scenario: 外部程序占用 named pipe
- **WHEN** 預期的 IPC 端點已被其他程式建立
- **THEN** daemon 啟動失敗並說明端點被占用，原有端點不受影響

### Requirement: 僅開放同使用者本機 IPC
第一階段 daemon SHALL 只提供本機 IPC（Windows named pipe、POSIX Unix domain socket），端點權限 MUST 限制為同一使用者，且 MUST NOT 開啟任何 HTTP 或網路 listener。

#### Scenario: 其他使用者嘗試連線
- **WHEN** 另一位作業系統使用者嘗試連線至該 daemon 端點
- **THEN** 連線被拒絕

#### Scenario: Unix socket 路徑長度
- **WHEN** 在 macOS 上使用者 home 路徑很長
- **THEN** daemon 的 socket 路徑仍在平台長度上限內，且權限僅限目前使用者

#### Scenario: 無網路 listener
- **WHEN** daemon 運行中
- **THEN** daemon 程序沒有任何 TCP／UDP listener

### Requirement: 版本化請求協定
client 與 daemon 之間的請求 SHALL 帶有協定版本；版本不相容時 MUST 回傳明確錯誤，不得以不相容格式執行操作。

#### Scenario: 舊版 client 連線新版 daemon
- **WHEN** client 送出 daemon 不支援的協定版本
- **THEN** daemon 回傳版本不相容錯誤並說明雙方版本

### Requirement: client 結束不影響 daemon 與服務
關閉 CLI、TUI 或 Agent session SHALL NOT 終止 daemon 或任何服務；daemon 預設 MUST NOT 因最後一個 client 離開而閒置退出。

#### Scenario: 最後一個 client 關閉
- **WHEN** 唯一連線的 client 被關閉
- **THEN** daemon 持續運行，所有服務狀態不變

### Requirement: daemon 控制命令
系統 SHALL 提供 `daemon start|stop|status`。`daemon stop` MUST 只停止監督，不得停止任何服務；若平台無法在 daemon 停止後保留服務，MUST 拒絕該操作並說明限制。

#### Scenario: 停止 daemon 後服務保留
- **WHEN** 有 managed 服務運行時使用者執行 `agent-proc daemon stop`
- **THEN** daemon 退出，服務及其後代持續運行，且下次 daemon 啟動時可由 reconcile 找回

#### Scenario: 查詢 daemon 狀態
- **WHEN** 使用者執行 `agent-proc daemon status --json`
- **THEN** 輸出包含是否運行、端點、版本與 state 目錄

### Requirement: 未安裝 herdr 仍可運作
daemon 與所有第一階段命令 SHALL 在未安裝或未啟動 herdr 時正常運作。

#### Scenario: 無 herdr 環境
- **WHEN** 系統上沒有 herdr
- **THEN** daemon 可啟動，ensure 以 managed surface 完成
