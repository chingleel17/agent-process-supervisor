# agent-proc

> AI Agent 幫你開的 dev server，不該變成沒人管的程序。

繁體中文 | [English](README.en.md)

<p>
  <a href="https://github.com/chingleel17/agent-process-supervisor/actions/workflows/rust.yml"><img src="https://img.shields.io/github/actions/workflow/status/chingleel17/agent-process-supervisor/rust.yml?branch=main&style=for-the-badge&label=CI" alt="CI status"></a>
  <img src="https://img.shields.io/badge/version-0.1.0-2563eb?style=for-the-badge" alt="Version 0.1.0">
  <img src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-475569?style=for-the-badge" alt="Platform Windows, Linux, macOS">
  <a href="#授權"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-16a34a?style=for-the-badge" alt="License MIT OR Apache-2.0"></a>
  <img src="https://img.shields.io/badge/stack-Rust%20%2B%20SQLite-f97316?style=for-the-badge" alt="Stack Rust and SQLite">
</p>

## 為什麼做這個專案

讓 AI Agent 協助開發時，它常會自己把 Vite、API 或 watcher 跑起來。單看一次沒有問題，但同時使用幾個 Agent、幾個專案之後，狀況就變了：

- 服務明明已經在執行，另一個 Agent 又開了一份，埠開始互相衝突。
- 服務的輸出混進 Agent 對話，真正重要的訊息反而被淹沒。
- Agent 結束後，留下一些程序，卻看不出是誰開的、屬於哪個專案。
- 想清理時只能從埠或程序名稱去猜，很容易關錯。

直覺的做法是「Agent 結束就把它開的服務一起關掉」。但那個服務可能正開在你的瀏覽器裡，也可能有另一個 Agent 正在使用。**Agent 的工作結束了，不代表服務可以停止。**

`agent-proc` 就是為此而生：把服務從 Agent 的生命週期中獨立出來，由一個本機的共用管理者記住它們，讓你和所有 Agent 看到同一份清單。

## 它解決了什麼

| 以前 | 有了 agent-proc |
| --- | --- |
| 每個 Agent 各開一份服務 | 先找既有的服務，已在執行就直接重用 |
| Agent 或終端機關閉，服務可能跟著消失 | 服務繼續執行，直到你要求停止 |
| 不知道哪些服務還在、是誰開的 | 一個清單查看所有專案的服務、狀態與日誌 |
| 憑埠或程序名稱猜測並強制終止 | 先預覽影響範圍，核對程序身分後才停止 |

## 實際用起來

第一個 Agent 啟動前端：

```text
agent-proc ensure frontend --port 5173 -- npm run dev
結果：STARTED
```

之後另一個 Agent 在同一個專案提出相同要求，會拿到同一個服務，而不是第二份：

```text
agent-proc ensure frontend --port 5173 -- npm run dev
結果：REUSED_EXISTING
```

兩個 Agent 都結束後，服務仍在執行。等你真的不需要了，再自己停止它：

```text
agent-proc stop frontend
```

平常不需要自己輸入這些命令。安裝附帶的 Skill 後，OpenCode 與 Claude Code 就知道要先查詢、再重用或啟動。

## 堅持的原則

- **停止永遠由人決定**：Agent 離線、逾時或服務不健康，都不會觸發自動停止或重啟。
- **不確定就不動手**：無法確認程序身分時拒絕停止，不會退回用埠或名稱猜測。
- **不是我開的，只看不碰**：你手動啟動的服務可以被發現與重用，但不會被接管或停止。
- **裝一次就能用**：不必逐一設定專案，也不必預先登記服務。
- **資料留在本機**：沒有遙測、遠端管理或 HTTP 介面。

它不是正式環境的程序管理器，也不做容器編排；它只專注在你與 AI Agent 共用的本機開發環境。

## 開始使用

需要 [rustup](https://rustup.rs/) 與 C 編譯器：

```text
git clone https://github.com/chingleel17/agent-process-supervisor.git
cd agent-process-supervisor
cargo install --path crates/cli --locked
agent-proc init
```

`agent-proc init` 會開啟選單，讓你選擇要把 Skill 安裝到哪些 Agent。完整命令、Herdr App 面板與設定方式見[使用指南](docs/usage.md)。

## 目前進度

專案仍在開發中，尚未發布正式版本，命令與資料格式可能變動。目前以 Windows 11 為主要驗收平台；Linux 的基本流程已驗證，macOS 可建置但最新版本尚未完整驗收，詳見[平台驗收矩陣](docs/platform-matrix.md)。

## 了解更多

- [使用指南](docs/usage.md)：命令、Agent Skill、Herdr App 面板、資料位置與環境變數
- [專案規格](docs/planning/agent-process-supervisor-project-spec.md)：設計決策、安全模型與後續階段
- [貢獻指南](CONTRIBUTING.md)：開發環境、專案結構與品質檢查
- [安全政策](SECURITY.md)：私下回報安全性弱點

如果你也遇過類似的困擾，歡迎到 [GitHub Issues](https://github.com/chingleel17/agent-process-supervisor/issues) 分享使用情境或回報問題。

## 授權

採 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE) 雙重授權，可任選其一。
