# MVP 平台驗收矩陣

本表記錄實際執行的平台與證據。2026-12-08 的 Windows、Linux 結果來自 `feature/complete-supervisor-mvp` 工作區；macOS 欄引用[較早的 CI 工作](https://github.com/chingleel17/agent-process-supervisor/actions/runs/44009110295/job/133791531442)（`b1eaf1a`），並非此分支的 macOS 驗收。

| 案例 | Windows 11 | Linux | macOS |
| --- | --- | --- | --- |
| managed client 退出、程序樹、根程序先退 | Job 邊界、三代 fixture、根先退出與後代保留測試通過；[人工關窗](spikes/m0-s7.md)後原 daemon 與 root 均存活 | `detached_backend_keeps_three_generations_and_stops_them`、`exited_root_still_has_stoppable_descendants` 通過；[WSL2 PTY hangup](spikes/m0-posix.md) 後原程序身分不變 | 既有 CI 通過相同兩項 backend 測試；process group 為 degraded |
| 拒絕優雅停止、PID 重用、失去控制 | Job holder 消失後保守降級；已驗證精確停止、跨專案隔離、重用 PID 不誤認 | `ignores_term_then_is_killed_after_grace`、`rejects_reused_root_and_invalid_group_without_signaling`、`setsid_escape_never_claims_verified_group` 通過 | 既有 CI 有 process group 證據；本版未重跑 |
| daemon 正常／強制退出、重啟 | 關閉兩種週期檢查後重啟，無須 ensure 或 refresh 即可找回原 scope；相同 PID 的其他 domain 記錄不因本機程序取得停止權 | Docker 的 workspace IPC 測試涵蓋停止 daemon 保留服務、強制退出後重用與明確停止；WSL2 另驗 socket `0600` | 舊 CI 通過跨目錄共用 daemon、私有 socket 與鎖、強制退出後重用及精確停止 |
| shell wrapper／啟動 | `managed_batch_wrapper_from_pathext_starts_reuses_and_stops` 在重啟時以原 PATH/PATHEXT 重建並比對批次檔命令列，重用同 scope；bare executable 案例也通過 | WSL2 使用 `/bin/sh -c` 啟動子 fixture 並等待；兩次 ensure 同 scope，停止及重啟 daemon 後仍是原 shell PID，最後依 scope 完整清理 | 本版未實測 |
| 診斷、平台限制與日誌 | `doctor` 不啟動離線 daemon；線上唯讀查詢可疑記錄、來源、最後驗證與容量提示 | WSL2 無委派：`PROCESS_GROUP`；`systemd-run --user --scope -p Delegate=yes`：`LINUX_CGROUP` 且 root 列於 `cgroup.procs`。兩者均以 scope 停止並確認清理完成。無 logind 的 Docker 回報 `PERSISTENCE_UNVERIFIED`，WSL2 讀取實際策略 | 本版新增的 `doctor` 尚待 macOS 執行 |

Linux 基本流程另在 WSL2 的同一個隔離專案串接驗證：`init` 安裝兩個 project Skill 後 daemon 仍未啟動；三個並行 `daemon start` 取得相同 PID。未設定 CI 時，指定不存在的 Herdr socket，auto 回報 `endpoint_not_found` 並使用 managed。`list`、`inspect`、`logs` 指向同一服務；停用週期輪詢後重啟 daemon，未 refresh 的 `list` 仍能看到已校正的 `RUNNING`。`doctor` 回報 Linux 的 cgroup／process group 差異。

## Agent 與跨專案驗收（Windows）

- OpenCode `2.4.5` 和 Claude Code `2.1.339` 各從一個**未 init** 的暫存專案載入全域 `agent-proc` Skill，並執行 `list → ensure → logs`。兩個 client 都連上隔離 daemon PID `67528`，以同一服務名及同一 fixture 命令取得不同 scope；外部 `inspect --refresh` 確認 A、B 的 cwd 各屬其專案，root PID 分別為 `28884`、`93556`，日誌來源均為 `managed`。兩個 scope 與專用 daemon 已清理。
- A 載入 `~/.config/opencode/skills/agent-proc`，B 載入 `~/.claude/skills/agent-proc`。第三個專案 C 安裝兩套 project Skill，為測試副本加上不同來源標記：同名並存時，OpenCode 載入 C 的 `.opencode` 標記，Claude Code 預設載入全域版；Claude Code 僅啟用 project settings 時讀到 C 的 `.claude` 標記。這是上述版本與設定的觀測，不承諾平台覆蓋順序。
- 第一次使用未加路徑的 fixture 名稱，原 daemon 的 PATH 找不到它，兩個 client 皆回報 `START_FAILED`。成功案例使用相同絕對執行檔路徑；未以新 daemon 規避解析失敗。
- 另以真實並行 CLI 驗證同一專案的 10 個請求僅啟動一次；同一波在另一個專案由兩個不同 session 標記請求同名同命令，也只啟動一次，兩個專案不合併。不同命令、身分不足與 PID／port 接手的負面案例見 `crates/daemon/tests/ipc_daemon.rs` 的 `fixture_acceptance_*`。Herdr 的原生 socket 故障、server 重啟及無 Herdr 對照見[隔離驗收第 9–10 節](handoffs/6.7-herdr-integration-acceptance.md)；人工 detach 和視覺觀測仍獨立追蹤。

## 未取得的證據

- Windows 第二帳號對 Job／日誌的實際拒絕，以及 Herdr 使用者 detach、建立 pane 時無彈窗的目視結果。
- 這一版在 macOS 的基本功能、關窗與受權限限制的程序觀測。舊 CI 確認同使用者的 IPv4／IPv6 listener PID、含空白與中文的 argv、以及不存在的 PID 回傳缺失；不能取代跨使用者權限或當前版本的測試。
- `scripts/test-posix-terminal.py` 已接入 POSIX CI，透過真實控制 PTY hangup 核對原 daemon PID、原 root PID 與建立時間；macOS job 依專案政策僅在手動觸發時執行。相同測試未操控任何使用者的桌面終端機視窗。
- 本機 Linux 委派與無委派案例均已執行。新增的 Ubuntu CI 工作步驟仍需在含這些修改的版本上執行。
