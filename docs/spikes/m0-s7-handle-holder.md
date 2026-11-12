# M0-S7 後續：具名 Job handle 持有方案 spike

日期：2026-11-12（台北）

## 環境與重現

- Windows 11 `10.0.26200`、x86_64-pc-windows-msvc；rustc／Cargo `1.97.1`；`windows-sys 0.61.2`。完整 API／feature 來源見本文件末尾。
- harness 位於獨立 Cargo 專案 `spikes/m0-s7/`；Job 名稱每 case 使用 `Local\m0-s7-<controller-pid>-<nonce>`，與前次相同 SDDL，明確不設 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`。
- 執行命令（在 `spikes/m0-s7`）：

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -- holders target/holders-run10
```

- 每個 case 由 harness 建立自己的 daemon、具名 Job、root／child／grandchild；A 另建立 helper，B 將 Job handle duplicate 至 root。daemon 強殺前已記錄本次 worker PID 與建立時間、Job membership；程序退出／明確停止結果以預先開啟的 process handle 等待確認。外層 Job case 也是 harness 新建、flags 為 0 的 Job，沒有使用現有外層 Job。
- harness 的 `Drop` 清理會終止本次 Job／外層 Job；具名 Job 無法開啟時，只對本次記錄且建立時間相符的 worker 補救終止。完成後查詢 `m0-s7-spike.exe` 無殘留。原始資料為未提交的 `spikes/m0-s7/target/holders-run10/`。

## 候選 A：每個 scope 一個 Job 成員 helper

**做法：**建立可繼承 Job handle；以 `CREATE_SUSPENDED | CREATE_NO_WINDOW` 建立 helper，繼承 handle、加入 scope Job 後 resume；隨即清除 daemon 自己 Job handle 的 inherit flag，避免 root 意外再繼承。helper 是 Job 成員並持有 Job handle，等待 daemon 關閉／強殺。這使 Job 命名物件在 daemon handle 關閉後仍可依名稱開啟。

| 驗證 | 證據 | 結論 |
| --- | --- | --- |
| daemon 強殺後重開 | `A-normal`：Job reopen 成功，列出 helper、root 與後代等 members。 | 成功。 |
| root 先退出 | `root_first_root_exit_observed=true`；root PID `60576` 不在 Job 的目前成員清單；helper `12896` 與 child `72060`、grandchild `96504` 仍在且存活。daemon 強殺後 reopen 成功。 | root 退出不影響 helper 持有的 Job boundary。 |
| 明確停止 | `TerminateJobObject` 成功；預先開啟的 helper handle `holder_wait=0`、`holder_signaled=true`。 | helper 是 Job 成員，與整個 scope 一併退出。 |
| helper 被外部強制終止 | helper PID `87208` 被本測試 controller 終止；建立時間相符的 root `78588` 與後代 `98212`、`106792` 仍存活；daemon 尚存時 Job 仍可開並列出剩餘 members；daemon 結束後重開回 `ERROR_FILE_NOT_FOUND (2)`。 | 重啟 daemon 後只能偵測 Job 不可開並降級 `stoppable: false`。不可用記錄 PID 取代 Job boundary。 |
| 視窗 | `holder-info`: `visible=false`。 | 本次 `CREATE_NO_WINDOW` helper 未顯示視窗。 |
| 禁止 breakaway 的外層 Job | 外層成員清單含 daemon、helper、root／後代；daemon 結束後 inner Job 可重開。終止外層 Job 後，本次已核對 process handles 全 signaled。 | helper 不會脫離外層 Job；不能抵抗外層 Job 結束。 |
| 資源 | helper working set 約 `6.7 MB`，`GetProcessHandleCount` 約 `77–78`；A 的 root 約 `6.9 MB`／81 handles。 | 每個 scope 額外一個常駐程序與其 OS／runtime 資源。handle 計數含 runtime／stdio，不等於 Job handle 數。 |

## 候選 B：DuplicateHandle 至服務 root

**做法：**root 以 suspended 建立；daemon 用 `DuplicateHandle` 把 Job handle 複製到 root 的 process handle table；將 root 指派 Job 後再 resume。daemon 關閉／強殺後，存活的 root 保有 Job handle；root 自身仍是 scope 的 root，不額外啟動 helper。

| 驗證 | 證據 | 結論 |
| --- | --- | --- |
| daemon 強殺後重開 | `B-normal`：Job reopen 成功，members 包含 root 與後代。 | root 存活期間有效。 |
| root 先退出 | `root_first_root_exit_observed=true`；root PID `106792` 已退出，`pids.txt` 記錄 root／child `99932`／grandchild `103688`；active Job snapshot 不含 root，但仍有 child／grandchild。daemon 強殺後 reopen 回錯誤 2。 | 不能涵蓋「root 先退、後代存活」情境。 |
| 明確停止 | `TerminateJobObject` 成功；root process handle `holder_wait=0`、`holder_signaled=true`。 | root 與 Job 成員一併退出。 |
| root 被外部強制終止 | root PID `59276` 被本測試 controller 終止；child／grandchild `59060`、`64408` 仍存活；daemon 尚存時 Job 仍可開並列出剩餘 members，daemon 結束後重開回錯誤 2。 | 只能將根程序持有 handle 視為存活期間的控制權；root 不在時降級唯讀。 |
| 視窗 | root 以 `CREATE_NO_WINDOW` 建立，`pids.txt` 記錄 root／後代 `console_hwnd=0 visible=0`。 | 本次 fixture 未顯示視窗。 |
| 禁止 breakaway 的外層 Job | 外層成員包含 daemon、root／後代；daemon 結束後 inner Job 可重開。終止外層 Job 後所有已核對程序 handle signaled。 | duplicated handle 不會脫離外層 Job；外層結束仍終止整個樹。 |
| 資源 | 無額外 process；root 約 `6.9 MB`、82 handles，與 A 的 root 比多一個 duplicated handle。 | 資源最少，但控制權綁定 root 生命周期。 |

### 共同限制及候選 C

- A／B 持有 handle 只能確保 Job object 可被命名重開，不能保證其持有者永不被外部終止，也不能對抗禁止 breakaway 的祖先 Job。持有者外部終止後，如果 daemon 已不在，沒有存活監督者可即時發通知；重啟 reconcile 必須嘗試開 Job，失敗便回報 `stoppable: false`，不以 PID 追殺。
- 可設計 C：每使用者一個長存 handle broker 集中持有多個 Job，減少 per-scope helper，但增加單點故障、IPC／授權、scope 對應和 broker 外層 Job 生命週期問題。此候選未實作／實測，若使用者要評估應另開 spike。
- 「daemon 重啟後依記錄 PID 再 Assign 到新 Job」不算 boundary 重連；PID 可重用，也不能證明原 descendants 的完整 membership，**違反 M0 工單原則**，不建議採用。

## 建議與決策界線

- 若產品需求必須涵蓋 root 先退出且仍可在 daemon 重啟後停止後代，A 是兩個實測候選中符合此條件者，但須接受每 scope 額外常駐程序成本與 helper 失效降級流程。
- 若產品能保證 root 至重連／明確停止完成前不退出，B 較精簡；這個生命週期前提必須由實測與產品契約保證，不能只靠正常案例推斷。
- A 與 B 在本次受限外層 Job 中都不能承諾跨外層 Job 終止保留。正式 spawn 若無法 breakaway，需明確回報 `PERSISTENCE_UNVERIFIED`。
- **本文件不替使用者選定 A 或 B**；使用者確認之前不修改 `process-boundary` spec、D7 或其他規格文件。

## 官方文件

- Microsoft [Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)、[CreateJobObjectA/W](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-createjobobjecta)、[OpenJobObjectA/W](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-openjobobjecta)：具名 Job、handle 存續、成員與 Job termination 語意。
- Microsoft [CreateProcessW](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessw)、[Process Creation Flags](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags)：suspended 建立、繼承 handle、breakaway 與 no-window flags。
- Microsoft [DuplicateHandle](https://learn.microsoft.com/en-us/windows/win32/api/handleapi/nf-handleapi-duplicatehandle)：跨 process 複製 kernel object handle。
- Microsoft [AssignProcessToJobObject](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-assignprocesstojobobject)、[TerminateJobObject](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-terminatejobobject)、[QueryInformationJobObject](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-queryinformationjobobject)：指派、明確停止及 membership 查詢。
- Microsoft [GetProcessMemoryInfo](https://learn.microsoft.com/en-us/windows/win32/api/psapi/nf-psapi-getprocessmemoryinfo)、[GetProcessHandleCount](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocesshandlecount)：working set 與程序 handle 數觀測 API。
- [windows-sys 0.61.2](https://docs.rs/crate/windows-sys/0.61.2)：Win32 FFI features 與版本鎖定見 `spikes/m0-s7/Cargo.toml`、`Cargo.lock`。
