# agent-proc

> 跨專案共用的本機 Agent 服務程序管理工具，目標是避免重複啟動服務，並讓服務的落點、狀態與停止操作有明確依據。

## 目前狀態

開發中。目前僅有 Cargo workspace 與可建置的空骨架；CLI 與 fixture 尚未提供實際功能，請勿將它們用於管理服務。

## 平台範圍

Windows 是 MVP 的驗收基準；macOS 與 Linux 規劃提供基本功能。現階段尚未完成各平台的服務管理與驗收。

## 建置與驗證

先安裝 Rust 工具鏈（含 Cargo、rustfmt、Clippy），在專案根目錄執行以下命令；目前不需安裝第三方相依套件：

```text
cargo build --workspace
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

建置後，`agent-proc` 與 `agent-proc-fixture` 會位於 `target/debug/`（Windows 的執行檔副檔名為 `.exe`）。目前這兩個執行檔都是空骨架，尚無可用的安裝或執行流程。

## 規劃中的基本命令

以下命令尚未實作，現階段不可執行：

- `agent-proc ensure`／`start`／`run`：啟動或重用服務。
- `agent-proc list`／`inspect`／`logs`：查看服務及輸出。
- `agent-proc stop`：依使用者明確要求停止單一服務。
- `agent-proc discover`／`doctor`／`surfaces`：探索及診斷服務與落點。
- `agent-proc daemon`／`tui`／`init`：控制背景程序、使用文字介面與安裝 Agent Skill。

## 非目標

第一階段不提供 MCP、Web UI、HTTP gateway、WSL runner、桌面圖形介面、遠端管理，也不提供自動停止、自動重啟或批次停止服務。
