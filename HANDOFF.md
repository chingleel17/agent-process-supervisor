# Windows Job backend 交接（tasks 5.1）

## 完成項目

- `crates/platform-windows/src/job_backend.rs` 實作 `ProcessBackend`；Job 名稱包含目前使用者 SID 與 scope 識別，使用受保護 DACL 授權該 SID 與 SYSTEM，拒絕沿用已存在的名稱，不設定 kill-on-close。
- root 與每個 scope 的持有程序以 suspended、new process group、no window 啟動，加入 Job 後才 resume；分別嘗試 breakaway，存取被拒時降級重試。持有程序繼承 Job handle、加入 Job，daemon 隨即清除 Job handle 的繼承旗標；stdout／stderr 直寫新建的受限日誌檔，stdin 指向 NUL。
- `inspect_boundary` 重新開啟 Job，列出成員並驗證 Job membership、PID 與建立時間；root 退出而後代仍在時仍可控制。無法開啟 Job 或找不到持有程序時提供 `stoppable: false` 與原因，停止不會退回以 PID 終止。
- `terminate` 在送出 CTRL_BREAK 前複驗身分及 Job，依注入的 grace period 等候，重新驗證後以 `TerminateJobObject` 收尾並盤點殘留。`persistence_warning` 可從 `boundary_quality: Unverified` 取得 `PERSISTENCE_UNVERIFIED` 原因。
- `crates/platform-windows/src/bin/job-holder.rs` 為可獨立執行的持有程序；整合測試驗證三層後代保留／重連、root 先退出、持有程序失效降級、明確停止、拒絕優雅停止後強制收尾、PID 建立時間不符拒絕、撞名拒絕與無可見視窗。測試以已記錄的 PID 與建立時間回收自行建立的程序；Job 中額外的 console host 不在補救回收名單內。

## 驗證

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：連續三輪通過；每輪包含 Windows Job 整合測試 6 項。

## 主控端接線與未解決問題

- 目前 `WindowsJobBackend::new(holder_executable, grace)` 需要注入獨立的 `job-holder.exe` 路徑。最終單一 `agent-proc` 可用隱藏子命令呼叫 `job_backend::run_holder(&args)`；子命令參數依序是繼承的 Job handle 十進位值與具名 Job 名稱。**同執行檔接線時需修改持有程序辨識方式**：目前重連以獨立 holder executable 的 image path 辨識，若 root 也使用 `agent-proc.exe`，單靠 image path 無法區分，須保留獨立 binary，或由主控端擴充可信的持有程序身分證據。接線前不要宣稱單檔打包已完成。
- core 的 `SpawnRequest` 沒有 `ScopeId`；公開的 `spawn_scope(request, scope_id)` 可直接注入 registry scope ID，但 trait `spawn` 只能產生隨機 scope 識別。建議由主控端調整 `crates/core/src/traits.rs` 的請求欄位及 daemon 接線；本分支沒有修改 core。
- core 的 `ProcessBackend::inspect` 只能回傳 `ProcessStatus`，`SpawnedProcess` 也沒有警告／成員欄位；主控端需將 `inspect_boundary` 的 `JobInspection { members, stoppable, reason }` 及 `persistence_warning` 接到 registry、ensure／inspect／doctor，避免把 `Unknown` 誤當成可停止、把 `Unverified` 誤當完整保留保證。core 型別與主控端程式均未在本分支修改。
- `CREATE_NO_WINDOW` 的 fixture 沒有可見視窗；此旗標也使 `GenerateConsoleCtrlEvent` 在沒有共享 console 時可能無法送達 CTRL_BREAK，流程仍等候注入的 grace period 並強制停止。真正終端機視窗關閉、第二 Windows 使用者對 Job／日誌 ACL 的拒絕驗收，以及跨不同 runtime 的 console 行為，仍屬 tasks 2.1c／2.1d 與平台矩陣的後續實測。
- 偵測到 breakaway 拒絕後 `SpawnedProcess.boundary_quality` 為 `Unverified`；重啟後只有已持久化的 quality 才能維持此診斷。主控端應保存 quality 及原因，不應僅憑可重開 Job 就升級為 `Verified`。

## 對 spec／設計的建議

- `process-boundary` 與 D7 可明定「持有程序須脫離外層 Job；持有者或 root 任一無法 breakaway 都屬 PERSISTENCE_UNVERIFIED」，並註明 `CREATE_NO_WINDOW` 下 CTRL_BREAK 的 console 條件與未送達時的 grace／強制停止語意。
- 現有 D7 的「同一執行檔隱藏子命令」應增加可重連驗證的持有程序專屬身分證據（或選擇保留獨立 holder binary）。

## 官方文件來源

- [Microsoft：CreateProcessW](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessw)、[Process Creation Flags](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags)：suspended、breakaway、process group 與 no-window。
- [Microsoft：Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)、[Job Object Security and Access Rights](https://learn.microsoft.com/en-us/windows/win32/procthread/job-object-security-and-access-rights)、[AssignProcessToJobObject](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-assignprocesstojobobject)、[QueryInformationJobObject](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-queryinformationjobobject)、[TerminateJobObject](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-terminatejobobject)：Job 授權、成員與停止。
- [Microsoft：Handle Inheritance](https://learn.microsoft.com/en-us/windows/win32/sysinfo/handle-inheritance)、[GenerateConsoleCtrlEvent](https://learn.microsoft.com/en-us/windows/console/generateconsolectrlevent)、[GetProcessTimes](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocesstimes)：繼承、console 訊號與建立時間。
- [Microsoft：ConvertStringSecurityDescriptorToSecurityDescriptorW](https://learn.microsoft.com/en-us/windows/win32/api/sddl/nf-sddl-convertstringsecuritydescriptortosecuritydescriptorw)、[CreateFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew)、[windows-sys 0.61.2](https://docs.rs/crate/windows-sys/0.61.2)：DACL、日誌 handle 與 Rust FFI feature／版本。
