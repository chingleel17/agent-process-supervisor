# Tasks

> 依賴順序：1 →（2 M0 ∥ 3 M3）→ 4（M5）∥ 5（M2）∥ 6（M4）→ 7（M6）→ 8。括號內為原工單編號。M3 以 fixture 與 stub backend 推進，不等待 M0；只有標註「依 M0-Sx」的任務（5.1、6.3–6.5）須等該 spike 結論，2.9 須在這些任務開工前完成。

## 1. 專案骨架

- [x] 1.1 建立 Cargo workspace 與 `core`、`registry-sqlite`、`platform-windows`、`platform-posix`、`surface-herdr`、`daemon`、`cli`、`fixture` crate（design D1），驗證 `cargo build --workspace` 與 `cargo test --workspace` 在 Windows 通過
- [x] 1.2 設定 `cargo fmt`、`cargo clippy -D warnings` 與 CI（Windows、Linux、macOS 三平台皆須建置與單元測試通過；Windows 另跑完整整合測試，Linux／macOS 跑基本功能整合測試），驗證空專案三平台 CI 綠燈
- [x] 1.3 建立 `.gitignore` 與標準格式 `README.md`（目的、安裝、基本命令、非目標），驗證 README 中的建置命令可照抄執行

## 2. M0 技術驗證

- [x] 2.1 (M0-S7) Windows managed 保留與具名 Job 重連 spike：不設 kill-on-close，涵蓋 daemon 由 Agent shell 按需啟動時自身能否脫離 Agent 的 Job／console、候選 CreateProcess 旗標組合（含服務再產生 console 子程序是否彈出視窗）、Agent／console／daemon 正常與強制退出、root／child／grandchild、外層 Job 與 breakaway、root 先退出、ACL、handle 釋放、持續輸出到日誌檔跨 daemon 重啟；於 `docs/spikes/m0-s7.md` 記錄版本、命令、證據與對 `process-boundary` spec 的影響
- [x] 2.1a (M0-S7 後續) 實際 Agent 環境外層 Job 探測：分別在 Claude Code、OpenCode 的 shell 與空白 herdr pane 中，記錄目前程序是否位於 Job、該 Job 是否允許 breakaway／silent breakaway、是否設 kill-on-close，補入 `docs/spikes/m0-s7.md`
- [x] 2.1b (M0-S7 後續) Job handle 持有方案 spike：比較候選方案在 daemon 被強殺後能否依名稱重開、root 先退出、明確停止時持有者是否一併清除、持有者被外部終止時是否正確降級、是否彈窗、外層 Job 禁止 breakaway 時是否成立；結論須經使用者確認後才修改 `process-boundary` spec
- [x] 2.1c (M0-S7 後續) 手動驗證真正關閉終端機視窗（含 Windows Terminal 與 herdr pane）後 daemon 與服務是否存活，記錄於 `docs/spikes/m0-s7.md`
- [ ] 2.1d (M0-S7 後續) 以第二個 Windows 帳號驗證 Job 與日誌 ACL 的拒絕行為，記錄於 `docs/spikes/m0-s7.md`
- [x] 2.2 (M0-S1) herdr workspace／pane ID 跨 server 重啟穩定性，記錄重新對應策略於 `docs/spikes/m0-s1.md`
- [x] 2.3 (M0-S2) 忙碌 pane、Ctrl+C 與關閉 pane 行為，記錄身分不符時拒絕停止的判定方式於 `docs/spikes/m0-s2.md`
- [x] 2.4 (M0-S3) PowerShell／cmd pane.run quoting：空白、引號、反引號、`$`、中文、argv；產出安全轉換規則表與必須退回 managed 的案例於 `docs/spikes/m0-s3.md`
- [x] 2.5 (M0-S4) 命令退出後 pane 與 foreground process 的判定證據、exit code 可得性，記錄於 `docs/spikes/m0-s4.md`
- [x] 2.6 (M0-S5) events.subscribe 斷線與補送 payload，結論是否需定期 snapshot reconcile，記錄於 `docs/spikes/m0-s5.md`
- [x] 2.7 (M0-S6) herdr 最低版本、Windows named pipe 端點與 500ms 降級策略，記錄於 `docs/spikes/m0-s6.md`
- [ ] 2.8 POSIX 基本功能 spike（非 Windows gate，可並行）：Linux cgroup v2 委派可寫性、systemd-logind `KillUserProcesses`／linger 偵測、macOS 程序 cwd／argv／start time 與 listener PID 取得權限、daemon setsid 脫離終端機、關閉終端機視窗後服務存活、Unix socket 路徑長度；記錄於 `docs/spikes/m0-posix.md`
- [x] 2.9 依 M0 結論更新 `process-boundary`、`host-surface` delta spec 與 design.md 受影響段落，並重估各里程碑工期，驗證 `openspec validate add-supervisor-mvp --strict` 通過

## 3. M3 核心、daemon 與 CLI

- [x] 3.1 (M3-01) 在 `core` 定義 ProjectId、ExecutionDomain、ServiceKey、ScopeId、Ownership、三類狀態、ScopeSummary、錯誤碼列舉與 `ProcessBackend`／`BoundaryReference` trait；單元測試驗證 ServiceKey 不含 port、OBSERVED 的 stoppable 為 false、JSON 為 snake_case
- [x] 3.2 (M3-01) 實作 ProjectResolver（`--project` → Git worktree root〔含 `.git` 檔〕→ cwd，canonical 化），單元測試涵蓋大小寫／分隔符、symlink、linked worktree 隔離、非 Git 子目錄、解析不改變程序 cwd
- [x] 3.3 (M3-02) 實作 argv 正規化與 fingerprint，以表格測試驗證 dev／加 port 相同、build／test 不同、未知命令位置數字不移除、Windows 路徑正規化
- [x] 3.4 (M3-03) 實作 SQLite registry（WAL、migration 版本表、六類資料、存活 ServiceKey 唯一索引），測試 ServiceKey 查詢、交易 rollback、schema 升級與重開機後舊記錄不被誤認
- [x] 3.5 (M3-04) 實作跨平台 `fixture` binary（port、漂移、readiness 失敗、慢啟動、定時退出、多層後代、root 先退、忽略優雅停止、特殊 argv），驗證每種模式皆有整合測試且測試結束自行回收
- [x] 3.6 (M3-03b) 實作 daemon IPC：單一實例端點（named pipe／UDS、同使用者權限）與版本化 JSON 協定，整合測試驗證端點不依 cwd 改變、端點被占用時有界失敗、版本不相容回錯、無 TCP listener
- [x] 3.6a (M3-03b) 實作按需啟動與 `daemon start|stop|status`，整合測試驗證兩專案 10 個並行 client 只有一個 daemon、啟動等待有上限、無 herdr 可運作、client 離開 daemon 持續運行
- [x] 3.6b 實作 stub ProcessBackend（一般子程序啟動、無保留保證、標示 PERSISTENCE_UNVERIFIED），供 3.10–3.15 測試使用，第 5 組完成後由真實 backend 取代並驗證 3.15 重跑通過
- [x] 3.7 (M3-05) 實作 PortProbe（IPv4／IPv6 有界連線、declared～+10、u16 上限）與 ProcessObserver（PID、start time、argv、cwd、缺失證據），測試 5173→5174、無 listener、不健康服務、權限缺值
- [x] 3.8 (M3-06) 實作 discovery 與候選分類（registry → fingerprint → 外部候選，OBSERVED／SUSPECTED、matched_by），測試手動服務為 OBSERVED、相鄰 port 不重用、不同 project／worktree／domain 不合併
- [x] 3.9 (M3-07) 實作存活與 readiness 驗證（身分先於 readiness，無 port 為 readiness_unknown），測試 port 被接手不重用、PID 重用不判活、身分有效但不健康為 REUSED_UNHEALTHY
- [x] 3.10 (M3-08) 實作 EnsureCoordinator 與 `start`（design D5），測試四種結果與 started_new_process、三次 ensure 一個程序、重用不改 started_by_session_id、SERVICE_CONFLICT、IDENTITY_UNVERIFIED、`start` 同鍵回 SERVICE_CONFLICT、啟動失敗只 rollback 該次新程序
- [x] 3.11 (M3-09) 實作 per-ServiceKey 臨界區與等待上限，測試 10 個跨 client ensure 只一個 STARTED、不同鍵不互阻塞、失敗釋鎖不留 STARTING
  - 原驗證只在 coordinator 層成立；真實 daemon 逐連線同步處理，慢 ensure 期間其他 client 2 秒後即因 pipe 忙碌失敗。已改為逐連線執行緒（Windows 先建立下一個 pipe instance 再交接），`list --refresh` 遇到操作中的鍵保留現況不等待；停止監督先回應，拒絕新業務請求（DAEMON_STOPPING），收尾進行中請求（上限 30 秒）後才離開。Windows 真實 IPC 回歸測試涵蓋：慢請求不阻塞其他 client、慢 ensure 期間他鍵 ensure／list／status 有界完成、5 個不同鍵同時 ensure 各自啟動且可完整停止、同鍵 10 個並行 CLI ensure 只一個 STARTED、stop／ensure 同鍵競態有界且至多一個存活服務、慢 ensure 進行中 `daemon stop` 等待收尾且服務保留。並行後發現 Windows spawn 以 bInheritHandles 建立子程序，會讓服務繼承其他 scope 的 Job／日誌 handle，已序列化 spawn 並以 backend 回歸測試證明。`cargo test` 的外層 Job 禁止 breakaway，自動化測試的邊界品質改與同環境依序啟動比較；可脫離環境下 5 個並行 ensure 皆 VERIFIED 為人工驗證。Unix accept 迴圈的同等修改尚未在 POSIX 編譯或執行。
- [x] 3.12 (M3-10) 實作 CLI `ensure`、`start`、`run` 與其選項、JSON 輸出、錯誤碼退出碼、拒絕 `--stop-on-session-end`；測試引號／中文路徑、10 秒 readiness 回 pending、無專案設定可用、OBSERVED 明示不可停止、關閉 CLI 不關服務
- [x] 3.12a (M3-10) 實作 CLI `list`、`inspect`、`logs`（有界輸出、`--follow`、`--since`）；測試 `--all` 與 `--project` 互斥、兩專案同名服務在 `--all` 可區分且預設只顯示目前專案、inspect 顯示程序樹與 matched_by
- [x] 3.13 實作 CLI `discover --project` 與 `surfaces`（主規格 §8 有列、原工單未明列），測試 discover 不改變候選 ownership、surfaces 在無 herdr 時顯示原因
  - [PR #2](https://github.com/chingleel17/agent-process-supervisor/pull/2) 已合併；Windows／Linux CI 均通過。`discover_is_project_scoped_and_does_not_register_or_change_external_services` 以外部 fixture 驗證唯讀探索、跨專案隔離與後續重用，也是 3.15 的部分證據。
- [x] 3.14 實作機密遮罩（argv、日誌、事件、錯誤），測試 `--token=` 與常見 key 樣式在 list／inspect／logs 中皆被遮罩
- [x] 3.15 (M3-11) 以 fixture 執行 L05–L08、L15 整合驗收：手動先開服務可重用、port 漂移、外部退出／PID 重用／port 接手、同鍵不同命令、身分不足、並行去重、不同專案隔離、慢啟動不阻塞
  - `crates/daemon/tests/ipc_daemon.rs`：以真實 CLI／daemon 驗證外部服務唯讀重用與拒停、並行去重、專案隔離與慢啟動；`fixture_acceptance_*` 涵蓋宣告埠被占用及釋放後的漂移重用、外部退出／埠遭接手、PID 與舊啟動時間不符、同鍵不同命令、身分不足與不健康服務不重啟。PID 重用以隔離 registry 的舊時間戳重現，不依賴 OS 剛好重新分配 PID。
  - Windows 完整 `sh scripts/check.sh` 通過（26 項 IPC 測試）；Linux 容器執行 `cargo test --locked -p agent-proc-daemon --test ipc_daemon fixture_acceptance -- --test-threads=1`，7 項通過、無略過。此處為本工單列出的 fixture 情境；Herdr 還原與完整跨平台矩陣仍由 6.7、8.3–8.5 追蹤。

## 4. M5 Skill 與 init（依 3.12、3.12a）

- [x] 4.1 (M5-01) 撰寫通用 `agent-proc` SKILL.md 模板（frontmatter name／description／template version，流程依 `skill-installation` spec），以測試比對模板內每個命令範例與 CLI `--help`／JSON 欄位一致，並檢查無 Bash 專屬語法、無自動清理指示
- [x] 4.2 (M5-02) 實作平台 adapter 與範圍選擇（六組合路徑、依鎖定版本文件解析平台自訂設定根目錄並於 dry-run 顯示、全域安裝不需管理員權限、TTY 互動推薦／複選／取消、非 TTY 與 `--json` 必填、互斥旗標、未知平台寫入前拒絕），以暫存 home fixture 測試
- [x] 4.3 (M5-03) 實作雙範圍路徑解析與邊界檢查（canonical、不要求 Git、不向上安裝、symlink／junction 逃逸），測試空白／中文路徑、嵌套專案、不存在 project、全域不污染專案
- [x] 4.4 (M5-04) 實作獨立 manifest、per-file atomic replace、冪等、雜湊比對更新、INIT_CONFLICT、`--force` 備份、部分失敗恢復，兩範圍各測新裝、重跑、升級、手改、無 manifest、權限失敗、中斷重跑
  - Windows 安裝整合測試涵蓋兩範圍的 OS 拒絕取代、manifest 未提交的中斷狀態復原、備份／重跑與 OS lock 釋放；macOS／Linux 實機與 Agent 載入端到端驗收仍由整體平台驗收追蹤。
- [x] 4.5 (M5-05) 完成 `init` CLI 輸出（`--dry-run`、`--json`、摘要分類、同名來源提示、平台重新載入提示、非零退出碼），測試 dry-run 不建立檔案且不啟動 daemon、init 不修改 CLAUDE.md／AGENTS.md／settings
- [x] 4.6 更新 README 的安裝與 init 章節，驗證文件中的 init 命令可照抄執行

## 5. M2 平台邊界（5.1 依 2.1–2.1d 與 2.9；其餘依 3.1、3.5）

- [x] 5.1 (M2-01) 依 M0-S7 實作 Windows Job backend（suspended 啟動、具名受限 ACL Job、無 kill-on-close、breakaway、`CREATE_NO_WINDOW`、每個 scope 的 Job handle 持有輔助程序及其失效降級、日誌 handle 直寫、重開 Job 驗證 membership、`TerminateJobObject` 停止、降級回報），整合測試驗證 L02、L03
- [x] 5.2 (M2-02) 實作 POSIX 共用 backend（setsid、process group、SIGTERM → grace → SIGKILL、pgid + start time 重連驗證、degraded 標示），在 Linux 與 macOS 整合測試 client／daemon 退出後保留與明確停止
- [ ] 5.2a (M2-02，依 2.8) 實作 Linux 專屬部分：cgroup v2 委派偵測與 fallback、systemd-logind 偵測回報 PERSISTENCE_UNVERIFIED，在 Linux CI 測試有／無委派兩種情況
  - `scripts/test-linux-delegation.py` 以真實 daemon 驗證 WSL2 的兩種邊界與明確停止；Docker 另驗無 logind 時保守降級。Ubuntu CI 已接上有／無委派的 systemd unit，此分支仍待遠端執行。
- [x] 5.2b (M2-02，依 2.8) 實作 macOS 專屬部分：libproc 取得 cwd／argv／listener PID、boundary 品質標示、Unix socket 路徑長度處理，在 macOS CI 測試欄位不可讀時保守降級
- [x] 5.3 (M2-03) 實作 managed 明確停止協調（重新核對身分與 boundary、grace／強制、重新盤點、冪等、CLEANUP_INCOMPLETE 報告、POLICY_DENIED），測試 L04、L05 與 PID 重用拒絕
  - 已通過 Windows 真實程序樹停止、其他專案同名服務保留、預覽與重複停止；PID 重用、控制權失效、存活證據缺失及部分清理以注入測試覆蓋。Windows 正常退出（持有程序結束證明）與持有程序失效但服務仍活（維持 UNKNOWN）已以真實 Job 測試；重開機以 registry 開機識別清除舊 reference。POSIX `validate_stop` 錯誤碼與群組清空後 PID 重用的修正尚未在 POSIX 環境編譯或執行，實機驗收仍由 8.4 追蹤。
- [x] 5.4 實作執行中日誌容量提示與已停止服務日誌輪替，測試執行中檔案不被輪替、舊檔依容量與天數清除
  - Windows 與 Linux 的 `production_log_retention_warns_and_prunes_only_owned_stopped_files` 已通過。`list` 提供容量提示；`doctor` 的顯示由 7.3 追蹤。門檻與清理啟用條件見 `specs/process-boundary/spec.md` 的「日誌保留政策」。
- [ ] 5.5 (M2-04) 執行平台矩陣：單程序、多層後代、shell wrapper、root 先退、拒絕優雅停止、PID 重用、daemon 正常／異常退出、重連與失去控制；Windows 必過 L02–L05；macOS／Linux 必過主規格 §14 的基本功能項目，其餘結果與限制記錄於 `docs/platform-matrix.md`

## 6. M4 Host surface 與 herdr（依 3.1、3.7；真實 herdr 依 M0）

- [x] 6.1 (M4-01) 實作 `HostSurfaceProvider` 與 managed provider（委派 ProcessBackend），測試 drop／client 離線不清理程序、stoppable 由 boundary 決定
- [x] 6.2 (M4-02) 實作 surface 資料與 PlacementEngine（herdr unavailable stub），測試 auto 降級、`--surface herdr` 不可用回 SURFACE_UNAVAILABLE、`--surface managed` 不探測、CI 預設 managed、非 TTY 不視為 CI、不彈窗
  - Windows／Linux 證據見 `docs/handoffs/6.2-6.3-placement-detection.md` §8。該紀錄之後，[macOS CI（`b1eaf1a`）](https://github.com/chingleel17/agent-process-supervisor/actions/runs/44009110295/job/133791531442) 也通過 workspace 建置與測試，含 managed／CI 不探測、非 CI 非 TTY 仍探測，以及明確 Herdr 不可用時不啟動服務。此為 stub／降級路徑；實際建立 pane 時的視覺驗收見 6.7。
- [x] 6.3 (M4-03，依 M0-S6) 實作 herdr 偵測與 socket 解析順序、500ms probe、版本相容，測試未裝／未啟動／權限失敗／逾時皆降級且不阻塞 ensure
  - 同一 macOS CI 已通過原生 Unix socket 的分段回應、端點不存在、無回應逾時後恢復，以及 placement 的逾時／忙碌測試。Windows named pipe 與注入的權限／協定錯誤案例見同工作包 §8。真實 `herdr session list` 子程序逾時仍僅以替身驗證；探測成功不表示正式 provider 已開放。
- [x] 6.4 (M4-04，依 M0-S1／S2／S3) 實作 workspace 匹配、明確 pane_id split、`--no-focus`、建立帶 label workspace、`--no-create-workspace`、quoting 規則與退回 managed，測試空白／中文路徑、從其他 workspace 呼叫、建立失敗降級
- [x] 6.5 (M4-05，依 M0-S4) 接入 herdr readiness、pane 日誌讀取與 herdr discovery 來源，測試只剩 shell 判停止、不可讀 pane、讀日誌不搶焦點
- [x] 6.6 (M4-06) 實作失聯／重連（UNREACHABLE、server 重啟判外部 STOPPED、snapshot 校正）與 herdr 明確停止（驗身分 → Ctrl+C → grace → close 專用 pane → 複驗、pane 換工作拒絕），測試 L09、L10
  - 6.4–6.6 的範圍是隔離 adapter／provider。已核對三份實作交接、Windows 原生隔離驗收 §9 的 placement、日誌與 stop 結果，並重跑 workspace 與 `herdr-acceptance` feature 測試。使用者實際 detach 與目視焦點屬下一項 6.7；這三項實作結案不啟用正式 provider。
- [ ] 6.7 (M4-07) 整合驗收：Windows 原生 herdr 與無 herdr 對照組，涵蓋 placement、日誌、外部服務唯讀重用、detach／server restart、pane 換工作、手動停止
  - 6.4–6.6 的實作與驗收修正已併入 `main`。`docs/handoffs/6.7-herdr-integration-acceptance.md` §9–10 記錄 Windows 隔離 session 的結果：workspace 選擇與 split、readiness／日誌、外部唯讀重用、冷重啟、socket 斷線重連、換工作後不誤停及明確停止均通過。正式 provider 仍未開放。
  - 待補兩項人工驗收：使用者 attach 測試 session 後實際 detach；目視確認建立 pane 不搶焦點、不彈窗。已驗證 `focused_pane_id` 不變，不能取代目視驗收。

## 7. M6 健康檢查、停止 CLI、reconcile（依 5、6）

- [ ] 7.1 (M6-01) 實作背景健康監看（預設 15 秒、可設 0、異常深度驗證、按需 refresh）與 owner 狀態更新（無事件為 UNKNOWN、不續約），測試 L01、L14
  - 本機 managed scope 使用 `AGENT_PROC_HEALTH_INTERVAL_SECONDS`（daemon 啟動時讀取，預設 15，`0` 關閉），獨立於 Herdr 校正。輕量檢查只比對 PID 與建立時間，異常時重新驗證 boundary；不以結果更新 owner。`managed_health_poll_and_explicit_refresh_detect_exit_independently` 涵蓋無 refresh 的背景偵測與停用後的明確 refresh。可信 session 結束事件的接入仍待確認。
- [x] 7.2 (M6-02) 實作 CLI `stop <scope> [--dry-run]`（名稱唯一解析、歧義拒絕、預覽程序樹、執行前重新核對、單一 scope、稽核事件），測試無 session 可停止、OBSERVED 拒絕、他專案同名不受影響
  - IPC 協定升至 2，stop 回傳 preview／cleanup／error；Skill 範例合約測試包含預覽與正式停止，CLI／TUI 稽核來源不作為授權依據。新版 CLI 的 `daemon status|stop` 可辨識並停止協定 1 的舊 daemon，業務命令不降級送出。
- [x] 7.3 (M6-03) 實作 daemon 啟動 reconcile 與 `doctor`（唯讀診斷、疑似殘留提示、日誌容量提示），測試 L03、L10、重開機與跨 domain 相同 PID 不誤殺、doctor 不終止程序
  - `ensure_reuses_service_and_reconnects_after_daemon_is_killed` 在兩種輪詢都停用時驗證開機後自動校正、同 PID 他域記錄保持 UNKNOWN，以及 doctor 唯讀診斷。跨 boot 撤回邊界見 registry 的 `previous_boot_cannot_be_mistaken_for_live_process`；Herdr L10 的原生斷線／冷重啟證據見 6.7 交接紀錄。
- [x] 7.5 更新 README 的命令參考（list、inspect、logs、stop、doctor、surfaces、daemon），驗證與 `--help` 輸出一致

## 8. MVP 整體驗收（M6-05、M5-06）

- [x] 8.1 (M5-06) 真實 OpenCode／Claude Code 分別載入全域與專案 Skill，記錄同名來源的實際載入結果；全域安裝一次後在兩個未 init 專案經 Skill 執行 list／ensure／logs，驗證共用同一 daemon 且 project／cwd／scope 不串錯（L11、L12）
  - 兩個真實 client、三個隔離專案、來源標記與同 daemon 驗證見 `docs/platform-matrix.md`。
- [x] 8.2 (M6-05) 端到端流程：手動先開服務 → ensure 唯讀重用 → 任務結束不影響服務；Agent／CLI 關閉 → 服務保留 → daemon 重啟 reconcile → 使用者明確停止
  - Windows 真實 CLI／daemon：`discover_is_project_scoped_and_does_not_register_or_change_external_services` 驗證外部 fixture 被唯讀重用、拒絕停止且仍存活；`ensure_reuses_service_and_reconnects_after_daemon_is_killed` 驗證 CLI 退出與 daemon 強制重啟後，scope 與 root PID 不變，再以該 scope 明確停止並確認清理完成。
- [x] 8.3 (M6-05) herdr 可用／不可用對照、socket 斷線與 server 重啟分別處置；多 Agent／多專案並行去重、同鍵不同命令、身分不足、PID／port 重用負面案例
  - 原生 Herdr 測試 session 與無 Herdr 對照、兩專案並行同名請求、PID／port 接手等證據索引見 `docs/platform-matrix.md`。此項不開放正式 Herdr provider。
- [ ] 8.4 macOS 與 Linux 基本功能驗收：daemon 單一實例與 IPC 權限、managed ensure 去重、list／inspect／logs、client 與 daemon 結束後服務保留、明確停止、daemon 重啟 reconcile、init，並確認 herdr 降級為 managed、doctor 列出平台限制；結果記錄於 `docs/platform-matrix.md`
  - Linux 基本流程、PTY 及 wrapper 已實測，見矩陣；本版 macOS 尚未執行。
- [ ] 8.5 (M6-05) 在 Windows 執行 L01–L12、L14–L16 的核心驗收並確認無已知 P0／P1、CLI help／Skill／JSON schema 一致、平台限制與證據完整、測試 fixture 無殘留

## Workflow follow-up

- 完成審查後以 `openspec-archive-change` 封存本變更，並確認 `openspec/specs/` 產生 11 個 capability。
- 第二階段（M7 MCP、M8 discovery／WSL）與第三階段（M9 Web UI）另立 change。
- macOS／Linux 完整 L01–L16 驗收與 herdr POSIX shell 支援，於下一版另立 change。
