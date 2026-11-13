# 3.6／3.6a daemon IPC 交接

## 完成項目

- `agent-proc daemon start|stop|status [--json]` 與隱藏的 `daemon run` 使用同一執行檔；`status` 不啟動 daemon，`start` 會按需啟動並在 5 秒上限內等待就緒，`stop` 只傳送 daemon 的 shutdown 請求。服務管理尚未接線，這一輪只處理 ping／status／shutdown。
- IPC 使用標準函式庫同步 I/O 與執行緒，沒有引入 Tokio：目前的控制請求短小且不需要 async runtime；JSON 以 serde／serde_json 編解碼，4 bytes big-endian 長度前綴、64 KiB 上限，第一則訊息交換協定版本。版本不相容回 `PROTOCOL_VERSION_MISMATCH` 與雙方版本。
- Windows 以 `FILE_FLAG_FIRST_PIPE_INSTANCE` 獨占建立 named pipe，DACL 明確限制目前權杖的使用者 SID 與 SYSTEM。daemon 啟動以 `CreateProcessW`、`bInheritHandles=FALSE`、`CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB` 脫離呼叫端；外層 Job 拒絕 breakaway 時降級重試並向 client 的 stderr 回報 `PERSISTENCE_UNVERIFIED`。不繼承 stdout／stderr，避免 client 等待輸出管線永不結束。
- POSIX 使用 Unix domain socket（0600）、專用端點目錄（0700）及 state 目錄中的 lock 檔（0600）。lock 內容記錄 socket 的 device／inode；重新啟動時只有在無法連線且身分相符時才移除自己的殘留 socket。Linux 優先使用現存的 `XDG_RUNTIME_DIR`，否則退回 state 目錄；macOS 路徑過長時在 `/tmp` 建立使用者專屬、以 state 目錄雜湊區分的短路徑。state／runtime 皆可由建構函式注入，與 cwd 無關。
- 整合測試涵蓋兩個 cwd 的十個並行 client 共用一個 daemon、client 離開後仍能查詢、版本不相容、外部端點占用且有界失敗、Windows daemon 無 TCP／UDP listener、程序與測試目錄回收。POSIX 另有 socket／目錄／lock 權限測試；尚未在 POSIX 主機執行。

## 驗證（Windows 11，2026-11-13）

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：連續三次通過；新增 daemon 2 項單元測試、3 項 Windows 整合測試。測後查詢沒有殘留 `agent-proc.exe`。

## 未解決問題與主控端介面需求

- 目前尚無服務管理協調器與服務存活清單；`daemon stop` 在無管理服務的此階段只停止 daemon。後續接入 managed service 前，必須在 shutdown 前檢查是否能保留所有服務／後代；無法證明時依 `supervisor-daemon` spec 拒絕停止，不能把暫代 StubBackend 視為已驗證的保留邊界。
- 其他 daemon-dependent CLI 命令（例如 `list`）尚未實作；後續在 `crates/cli/` 接線時應呼叫共用的 `Endpoint` 與按需啟動流程。若需要跨 crate 共用完整結構化錯誤碼，主控端需評估在 `crates/core/src/error.rs` 增列 IPC 版本不相容與端點占用的錯誤碼，並同步調整 `service-registry` 錯誤碼契約；本輪遵守檔案限制，先在 IPC／CLI 層輸出專用代碼。
- Windows 在 Cargo 的 kill-on-close Job 中可能無法 breakaway，此時 daemon 回報 `PERSISTENCE_UNVERIFIED`，不能保證呼叫端／Job 結束後保留；實際終端機關閉與第二使用者拒絕連線的手動驗證尚未完成。macOS／Linux 分支與 macOS 路徑長度降級仍需在對應 CI／實機跑整合測試。
- 目前同步 Windows pipe 以一個實例循序處理請求；一般連線有界，但已取得 pipe 連線且持續不讀／不寫的同使用者 client 可能暫時佔住服務端同步 I/O。後續有長連線或不受信任的同使用者 client 情境時，應加入可取消的每連線逾時處理；此項不影響本輪外部端點占用時 client 的有界等待。

## 對規格的影響建議

- D3 可明記同步標準函式庫 I/O 是此控制面 MVP 的實作選擇，4-byte 大端長度／64 KiB 限制及 IPC 錯誤代碼應在未來多 client 版本共存時成為正式協定契約。
- `supervisor-daemon` 的 daemon stop「服務保留」情境應在服務管理與正式平台 boundary 接線後做端到端驗證；本輪只有無服務時的 daemon 停止。依本任務限制未修改 OpenSpec 檔案或 tasks 核取方塊。

## 官方文件來源

- Rust [UnixListener／UnixStream](https://doc.rust-lang.org/std/os/unix/net/struct.UnixListener.html)、[File::try_lock](https://doc.rust-lang.org/std/fs/struct.File.html#method.try_lock)、[CommandExt::pre_exec](https://doc.rust-lang.org/std/os/unix/process/trait.CommandExt.html)、[OwnedHandle](https://doc.rust-lang.org/std/os/windows/io/struct.OwnedHandle.html)。
- POSIX [setsid()](https://pubs.opengroup.org/onlinepubs/9799919799/functions/setsid.html)；JSON [RFC 8259](https://www.rfc-editor.org/rfc/rfc8259)。
- Microsoft [CreateNamedPipeW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-createnamedpipew)、[Named Pipe Security](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)、[DisconnectNamedPipe](https://learn.microsoft.com/en-us/windows/win32/api/namedpipeapi/nf-namedpipeapi-disconnectnamedpipe)、[CreateProcessW](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessw)、[Process Creation Flags](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags)、[netstat](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/netstat)。
- [windows-sys 0.61.2 CreateNamedPipeW](https://docs.rs/windows-sys/0.61.2/windows_sys/Win32/System/Pipes/fn.CreateNamedPipeW.html)、[FILE_FLAG_FIRST_PIPE_INSTANCE](https://docs.rs/windows-sys/0.61.2/windows_sys/Win32/Storage/FileSystem/constant.FILE_FLAG_FIRST_PIPE_INSTANCE.html)、[GetTokenInformation](https://docs.rs/windows-sys/0.61.2/windows_sys/Win32/Security/fn.GetTokenInformation.html)、[ConvertSidToStringSidW](https://docs.rs/windows-sys/0.61.2/windows_sys/Win32/Security/Authorization/fn.ConvertSidToStringSidW.html)、[CreateProcessW](https://docs.rs/windows-sys/0.61.2/windows_sys/Win32/System/Threading/fn.CreateProcessW.html)。
