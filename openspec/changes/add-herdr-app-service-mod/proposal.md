# Proposal

## Why
使用 herdr-app 的人在專案間切換時，需要分辨目前專案與其他專案的服務，不必另外開啟 TUI。

## What Changes
新增唯讀 mod，以專案面板及跨專案總覽呈現 supervisor 已登記的服務。從命令面板或 CLI 直接在目前終端右側開啟。第一版不啟停服務，也不負責把服務放入 `hc` 終端。

## Capabilities
### New Capabilities
- `herdr-app-service-view`：在 herdr-app 檢視服務與診斷資訊。

## Impact
使用新版 herdr-app 的 mod 與本機 `agent-proc` JSON 命令，不使用舊 Herdr TUI 的 socket、workspace 或 pane ID。
