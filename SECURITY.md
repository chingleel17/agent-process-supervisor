# 安全政策 / Security Policy

## 支援版本

專案尚未發布正式版本，安全性修正只提供給 `main` 分支的最新內容。

## 回報弱點

請勿以公開 Issue 回報安全性弱點。請到本專案的 [Security 頁面](https://github.com/chingleel17/agent-process-supervisor/security/advisories/new)，使用 GitHub 私密弱點回報（Private vulnerability reporting）提交以下資訊：

- 受影響的 commit 與作業系統
- 重現步驟與可能的影響
- 已知的緩解方式（如果有）

`agent-proc` 會啟動與停止本機程序，以下類型的問題特別值得回報：誤停非目標程序、其他使用者可存取 daemon 或日誌、機密未遮罩而寫入資料庫。

## Reporting a vulnerability

Please do not open a public issue. Report vulnerabilities privately through [GitHub private vulnerability reporting](https://github.com/chingleel17/agent-process-supervisor/security/advisories/new), including the affected commit, operating system, reproduction steps, and impact. Only the latest `main` branch receives security fixes.
