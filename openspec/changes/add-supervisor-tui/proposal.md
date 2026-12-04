# Proposal

## Why
終端機互動操作可獨立交付，不應阻擋 CLI、Skill 與 daemon 的核心驗收。

## What Changes
承接原 MVP 7.4 與 L13、L02／L16 中的 TUI 情境；提供 `agent-proc tui [--project <path> | --all]`。不要求安裝 Herdr。

## Capabilities
### New Capabilities
- `supervisor-tui`：專案與全域檢視、日誌及明確停止單一服務。

## Impact
新增 CLI 互動入口；沿用 daemon、registry、IPC 與停止授權，不另建服務清單。
