# M0：POSIX 平台基本功能驗證

## Linux：cgroup 委派、登入策略與 socket 路徑

2026-12-08，Ubuntu（WSL2，`6.18.33.2-microsoft-standard-WSL2`），UID 1000，PID 1 為 systemd 259。以下是從 Linux 內呼叫得到的觀測，不代表原生 Linux 登出或關閉 Windows Terminal 的驗收結果。

| 項目 | 操作與觀測 |
| --- | --- |
| 未委派 | `/proc/self/cgroup` 為 `0::/init.scope`。`/sys/fs/cgroup` 雖以 `cgroup2 rw,nsdelegate` 掛載，一般使用者在自己的 `init.scope` 下建立測試子群組仍收到 `EACCES`。掛載為可寫不足以判定已獲委派。 |
| 已委派 | 透過 `systemd-run --user --scope -p Delegate=yes` 以同一 UID 重新執行探測，從 `/proc/self/cgroup` 取得本次暫時 scope 的實際路徑，在其中建立子群組成功，隨即移除。只驗證建立子群組，未測試遷移服務程序。 |
| 登入策略 | 查詢 login1 Manager 的 `KillUserProcesses` 屬性得到 `false`；`loginctl show-user 1000 -p Linger -p State` 回報 `Linger=no`、`State=active`。這是執行中策略的讀值，並未讓使用者登出。 |
| Unix socket | 在 `/tmp` 的獨立暫存目錄，以 Python `AF_UNIX` socket 綁定 ASCII 檔案路徑：總長 107 bytes 成功；108 bytes 得到 `AF_UNIX path too long`。路徑長度包含目錄與分隔符，不含結尾 NUL。 |

## Linux：關閉控制終端後的服務存活

在同一 WSL2 Ubuntu 以 `pty.fork()` 建立有獨立控制終端的 shell，從 shell 啟動隔離 state/runtime 的正式 CLI 與 managed fixture。shell、daemon、服務的 PID 分別為 457、461、469，各自的 SID 等於自己的 PID。從外部關閉 PTY master 並等待 shell 退出後，daemon 與 fixture 的 `/proc/<pid>/stat` 建立時間仍與原值相同；原 daemon 回應 `status`、原 scope 經 `inspect --refresh` 回報 `RUNNING`。Unix socket 權限為 `0600`。最後以 scope 明確停止，`cleanup.complete=true`，再停止測試 daemon。

這驗證了 kernel PTY hangup；沒有在原生 Linux 桌面點選關閉視窗，也沒有測試整個使用者登出。2.8 的 macOS 執行環境與程序觀測權限實測仍待補。

## macOS 可沿用的實測證據

已核對 [macOS CI（`b1eaf1a`）的測試日誌](https://github.com/chingleel17/agent-process-supervisor/actions/runs/44009110295/job/133791531442)：`own_tcp_listeners_resolve_to_pid_and_local_address`、`fixture_argv_keeps_unicode_and_spaces_without_environment`、`nonexistent_pid_reports_missing_evidence` 均通過。這證明同使用者程序的 listener 與 argv 可讀，以及已不存在的 PID 會回報缺失；不是受權限限制程序的實測，也不能代替在 macOS 上執行本版 CLI。
