# Design

## Context
CLI 已有範圍解析、list、inspect、logs、stop 與 dry-run。TUI 採 ratatui／crossterm，在終端機內呼叫同一 daemon。

## Decisions
保留 `scope_id` 作為選取與確認目標；更新清單不可改變待確認的目標。實際停止由 daemon 複驗，稽核來源為 TUI。離開時還原終端狀態，不停止 daemon 或服務。

## Risks / Trade-offs
刷新期間服務可能退出；以已失效狀態提示並取消操作，不改選其他服務。此方案不依賴 herdr-app 的 mod API。
