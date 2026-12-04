# cli-interface Specification

## Purpose

定義使用者與 Agent 透過本機命令列操作 supervisor 的契約，包含哪些命令可使用前景旗標、互斥選項如何回報錯誤，以及互動操作和腳本使用方式的區別。

## Requirements

### Requirement: 前景旗標選項
`ensure` 與 `start` SHALL 另外接受 `--foreground` 及其短旗標 `-f`；其他命令 MUST 拒絕此旗標。CLI 說明 MUST 列出此選項並註明 Agent 與腳本不應使用。

#### Scenario: 其他命令拒絕前景旗標
- **WHEN** 執行 `agent-proc list --foreground`
- **THEN** 命令以 INVALID_REQUEST 與非零退出碼結束

#### Scenario: 說明列出前景旗標
- **WHEN** 執行 `agent-proc --help`
- **THEN** ensure／start 的用法包含 `--foreground`／`-f`

### Requirement: managed 日誌持續追蹤
`logs <scope> --follow` SHALL 支援 managed 服務：先輸出有界的最後一段，之後只輸出新增內容，不漏行、不重複，直到使用者中斷或服務結束。`logs --follow` 被中斷時 MUST NOT 停止服務。

#### Scenario: 追蹤 managed 日誌
- **WHEN** 對執行中的 managed 服務執行 `agent-proc logs <scope> --follow` 後服務再輸出三行
- **THEN** 三行各出現一次，按 Ctrl+C 後命令結束且服務仍在執行

#### Scenario: 日誌檔被截斷
- **WHEN** 追蹤期間 managed 日誌檔長度變得比已讀位置還短
- **THEN** CLI 提示日誌已重設並從新內容開頭繼續輸出，不中止追蹤
