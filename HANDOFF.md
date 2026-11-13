# Coordinator 交付摘要

## 完成項目

- 實作 `Coordinator: RequestHandler + Send + Sync`，以建構子注入 Registry、ProcessBackend、ProcessObserver、CandidateEnumerator、ProjectPaths、readiness 探測、port 擁有者探測、日誌根目錄、時鐘及 scope_id 產生器。`Ping`、`Status`、`Shutdown` 回 `INVALID_REQUEST`。
- 依 `docs/wiring.md` 實作 ensure／start：先驗證同鍵完整記錄的 domain／PID／start time 與 boundary，再判 readiness；舊身分失效標 STOPPED；ensure 探索 OBSERVED／SUSPECTED、檢查 port、啟動並保存已遮罩的 argv、事件及日誌路徑。身分有效但 503 回 REUSED_UNHEALTHY，未就緒的新程序逾時回 STARTED／readiness_pending。外部 OBSERVED 唯讀重用；Stub／Unverified 永不授予停止權。
- 以 ServiceKey 對應的弱參照鎖序列化整段流程；同鍵有界等待、不同鍵獨立，失敗時釋放鎖。註冊失敗僅在具備已驗證 boundary 時回收該次新程序，並盡可能標 FAILED。
- list 依 project 篩選並支援 refresh；inspect 顯示 root 成員、啟動命令遮罩、停止限制、matched_by、readiness 依據；logs 有 64 KiB／1000 行硬上限，從尾端讀取後遮罩，略過位元組截斷的不完整第一行。名稱指定歧義回 INVALID_REQUEST。
- `crates/core/src/discovery.rs` 只放寬 `?Sized` 泛型界限，供注入的 trait object 使用，不改探索行為。新增 `crates/daemon/tests/coordinator_flow.rs`，包含記憶體 registry 完整 trait、假程序與 port／readiness 物件，以及 StubBackend 啟動 fixture 後由測試自身回收的案例。

## 驗證命令與結果

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：連續三次通過（coordinator 新增 10 個測試）。
- `git diff --check`：通過。

## 未解決問題與主控端接線需求

- 平台組裝須注入真正的 `PortProbe::owner(domain, port) -> Result<Option<pid>>`、`HealthProbe`、clock、id generator、log root 及實際 Registry；目前 core 的 `port_probe::PortProbe` 只確認 TCP 可連，無法辨識監聽者 PID，不能單獨用來判定接手。此分支不修改平台接線檔。
- `ScopeLaunch`／Registry 契約尚無 matched_by、readiness_basis、http_status 欄位；目前僅在同一 Coordinator 實例內暫存這些診斷資料，daemon 重新啟動後 inspect 的 matched_by 只能退回 RegistryServiceKey，readiness 依據／HTTP 狀態回 none。若需跨重啟保留，請擴充共用契約及 SQLite schema。
- `ProcessObserver` 沒有列出 boundary 成員及親子關係的介面；inspect 目前只能確定 root 成員，無法提供經驗證的完整後代樹。需另行擴充程序樹／boundary 成員查詢契約。
- `PORT_CONFLICT` 的現有 `EnsureResponse` 沒有獨立的佔用者證據欄位；協調器回傳 PORT_CONFLICT 且不啟動／終止對方，但無法附上佔用者 PID。`PERSISTENCE_UNVERIFIED` 目前記入 started 事件，回應以 `boundary_quality: UNVERIFIED`／`stoppable: false` 表示；若 CLI 必須顯示專用警示碼，請擴充回應欄位並由 CLI 顯示。
- 出現缺少 root 身分證據但仍有受管理後代的場景時，現有 observer／boundary 契約尚不足以證明後代仍屬同一 scope；協調器採保守策略，不憑 port 推定存活。`project_root` 目前要求與 canonical `ProjectId` 字串一致，平台接線應維持此約束。
- 新增依賴：無；未修改 `crates/daemon/Cargo.toml`。

## 對 spec 的影響建議

- 將「既有服務 PID 身分有效但 port 被他人接手」明確定義為 PORT_CONFLICT（不重用），並定義 `PORT_CONFLICT` 回應的佔用者證據欄位。
- 明確定義無 port 服務的 readiness UNKNOWN 可以回 REUSED_EXISTING；現有服務 port 未開時回 REUSED_UNHEALTHY；並定義 refresh 之後的 readiness 依據是否必須跨 daemon 重啟保存。
- 明定 OBSERVED 的 matched_by／程序樹證據應以何種共用型別持久化，才能在 inspect --refresh 及 daemon 重啟後如實還原。

## 官方文件來源

- Rust `Mutex::try_lock`、poisoned／WouldBlock 與 RAII guard：<https://doc.rust-lang.org/stable/std/sync/struct.Mutex.html>（Context7 `/websites/doc_rust-lang_stable_std` 核對）。
- Rust `Instant`、`thread::sleep`：<https://doc.rust-lang.org/stable/std/time/struct.Instant.html>、<https://doc.rust-lang.org/stable/std/thread/fn.sleep.html>。
- Rust `File`／`OpenOptions`、`Read`、`Seek`：<https://doc.rust-lang.org/stable/std/fs/struct.File.html>、<https://doc.rust-lang.org/stable/std/fs/struct.OpenOptions.html>、<https://doc.rust-lang.org/stable/std/io/trait.Read.html>、<https://doc.rust-lang.org/stable/std/io/trait.Seek.html>。
- Cargo `build -p` 官方命令參考：<https://doc.rust-lang.org/cargo/commands/cargo-build.html>。本次未新增第三方 crate 或直接使用系統 API。
