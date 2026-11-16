# 接線設計：ensure 到 daemon 的完整路徑

本文件說明已完成的模組如何組成一條可執行的路徑，是第五波任務（tasks 3.9–3.12a）的共同依據。行為契約以 `openspec/changes/add-supervisor-mvp/specs/` 為準，本文件只定義模組邊界與資料流。

## 資料流

```text
agent-proc <command>                     （crates/cli）
  1. 解析參數
  2. ProjectResolver 以呼叫端 cwd 解析 project／cwd（client 端執行）
  3. 連線 daemon（未運行時按需啟動）
  4. 送出 agent_proc_core::protocol::Request
        |
        v  本機 IPC：長度前綴 JSON，先交換版本
Listener::run(handler)                   （crates/daemon/src/server.rs、ipc.rs）
        |
        v  RequestHandler::handle(Request) -> Response
Coordinator                              （crates/daemon/src/coordinator.rs）
  ensure：ServiceKey 鎖 → registry → 身分驗證 → discovery → spawn → readiness → registry
  list／inspect／logs：registry 查詢，refresh 時重新驗證
        |
        +-- Registry            SqliteRegistry（crates/registry-sqlite）
        +-- ProcessBackend      Windows Job／POSIX group（平台 crate）
        +-- ProcessObserver     平台 observer
        +-- CandidateEnumerator 平台程序列舉
        +-- ReadinessProbe      crates/core/src/readiness.rs
```

## 共用契約（已定義，不得各自另訂）

- `crates/core/src/protocol.rs`：`Request`、`Response`、`EnsureRequest`、`ListRequest`、`InspectRequest`、`LogsRequest`、`ScopeTarget`、`ScopeDetail`、`RequestHandler`。
- `crates/core/src/traits.rs`：`Registry` 新增 `get_record`、`find`、`list`、`save_launch`、`get_launch`、`append_event`（目前為回傳錯誤的預設實作，由 registry 任務補上）。
- `crates/core/src/types.rs`：`ScopeLaunch`（已遮罩的 argv、cwd、日誌路徑、root PID、surface）、`ScopeEvent`。
- 業務錯誤一律以 `Response::Error { code, message, existing }` 回傳，`code` 使用 `ErrorCode`；IPC 傳輸層錯誤（版本不符、逾時）維持 `io::Error`。

## 模組責任

| 模組 | 責任 | 不負責 |
| --- | --- | --- |
| cli | 參數解析、專案解析、按需啟動 daemon、輸出（摘要或 `--json`）、退出碼 | 任何程序啟動或 registry 存取 |
| ipc／server | 傳輸、版本握手、把 `Request` 交給注入的 handler；`Ping`／`Status`／`Shutdown` 可由 IPC 層直接處理；每條連線獨立執行緒，停止監督時收尾進行中請求並拒絕新業務請求 | 業務邏輯 |
| coordinator | ensure／start 流程、同鍵臨界區、身分與 readiness 驗證、list／inspect／logs | 平台 API、SQL |
| registry-sqlite | 持久化與查詢 | 判定存活 |
| platform（daemon） | 依作業系統組裝真實相依、提供開機識別與程序列舉 | 流程決策 |

## ensure 流程（coordinator）

1. 驗證請求：argv 不得為空；`Herdr` surface 尚未實作，回 `SURFACE_UNAVAILABLE`；`Auto` 一律走 managed。
2. 取得該 ServiceKey 的鎖，等待有上限；逾時回 `START_FAILED` 並說明。
3. `registry.get_record(key)`：
   - 有存活記錄：以 observer 核對 `(domain, pid, start_time)`，再以 backend.inspect 核對 boundary。
     - 身分有效：比較 argv fingerprint，不同則回 `SERVICE_CONFLICT`（附 `existing`）；相同則做 readiness，回 `REUSED_EXISTING` 或 `REUSED_UNHEALTHY`。
     - 身分無效（程序不存在或 PID 被重用）：把舊記錄標為 STOPPED，繼續往下。
   - `Start` 模式下有存活記錄一律回 `SERVICE_CONFLICT`。
4. `Ensure` 模式：執行 discovery。
   - 有 OBSERVED 候選：建立 OBSERVED scope 並唯讀重用（`stoppable: false`、`started_new_process: false`）。
   - 只有 SUSPECTED 且可能是衝突的啟動目標：回 `IDENTITY_UNVERIFIED`。
5. 宣告 port 被不相關的 listener 占用且沒有可重用的服務：回 `PORT_CONFLICT`，不終止對方。
6. 啟動：在 state 目錄下建立該次啟動專屬的日誌檔路徑，`backend.spawn`；失敗時只回收該次新建且有有效 boundary 的程序，scope 標為 FAILED，釋放鎖。
7. 註冊：`registry.create`、`save_launch`、`append_event("started")`。
8. readiness：有宣告 port 時在 declared 到 declared+10 找實際 port，於 `readiness_timeout_ms` 內輪詢 `ReadinessProbe`；逾時回 `STARTED` 加 `readiness_pending: true`。無 port 為 `UNKNOWN`。
9. 回傳 `Response::Ensure`。

停止權：`boundary_verified` 只有在 backend 回報的 `boundary_quality` 不是 `Unverified` 且參照不是 `Stub` 時才可為 true。

## 尚未納入本波

`stop`（7.2）、背景健康監看（7.1）、reconcile 與 `doctor`（7.3）、herdr surface（6.2–6.6）、`discover`／`surfaces` 命令（3.13）、TUI（7.4）、init（4.x）。協調器的介面要讓這些之後能加入，但本波不實作。
