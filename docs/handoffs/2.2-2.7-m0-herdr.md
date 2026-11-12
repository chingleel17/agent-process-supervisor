# M0 Herdr 行為 spike 交付

## 完成項目

- 完成 tasks.md 2.2–2.7（M0-S1～S6）的實測與六份報告：`docs/spikes/m0-s1.md`～`m0-s6.md`。這是技術驗證，未修改 Rust 產品程式碼、OpenSpec proposal／design／tasks／specs 或根目錄既有規格。
- S1：冷重啟保留公開 workspace／pane ID，但原程序消失，terminal ID 與 shell PID 改變。
- S2：忙碌 pane 接受 run／send-text；Ctrl+C 中斷目前工作；關閉自行建立的 pane 後 pane／測試程序消失。換工作時以原服務 PID + start time 不符拒絕停止。
- S3：PowerShell 與 cmd 實測空白、引號、反引號、`$`、中文與多個 argv；cmd `%CD%` 會展開，未驗證的組合退回 managed。測試工具位於 `spikes/herdr/argv-echo.cjs`。
- S4：pane／shell 仍在不能判服務存活；`pane.process-info` 在 Windows 忙碌時也可能只列 shell。exit code 37 僅由測試 shell 的 `$LASTEXITCODE` 取得，herdr pane 回應未見原生可靠欄位。
- S5：`events.subscribe` 在 client 斷線後沒有補送期間事件，重連後新事件正常；snapshot 含漏掉的 tab。測試工具位於 `spikes/herdr/events-subscribe.ps1`。
- S6：最低**已實測**版本 `0.9.4-preview.2026-10-14-fbd2ae23927f`（protocol 22）；Windows named pipe 以 status 提供的 `aps-spike` socket 名稱連線成功；停止後 CLI 28ms 回 `server_not_running`，`Connect(500)` 實測約 522ms。`aps-spike` 已停止並刪除，最後 session 清單僅顯示原有 default，未對它執行任何控制操作。

## 驗證命令與結果

```text
cargo fmt --all -- --check                 通過
cargo clippy --workspace --all-targets -- -D warnings   通過
cargo test --workspace                    通過（既有 1 個 placeholder 單元測試，其餘 crate 為 0；不是 spike 自動測試）
herdr --session aps-spike session list --json   aps-spike 不存在，僅 default 存在
```

## 未解決問題／限制

- 尚未確認比目前預覽 build 更舊的最低相容版本，也未測不同版本 client/server、權限失敗或真正 ensure 的 500ms 端到端降級。
- PowerShell quoting 的目標程序與 cmd 的 `%`、`!`、`^` 等組合未完成通用矩陣；目前不能承諾任意 argv 都可安全使用 herdr pane。
- Windows `pane.process-info` 的 shell-only 輸出不足以辨識所有忙碌子程序；exit code 需另外設計結構化記錄或維持 unknown。
- S5 僅實測訂閱 client 斷線後重連；未壓測 `events_lost`、server 崩潰時的事件序列。沒有修改規格，待主控端合併後處理。

## 對 host-surface spec 的建議

1. ID 只作候選定位；重啟後 snapshot + canonical cwd／label 重新對應，再用原服務 `(domain, pid, start_time)`、argv／cwd 驗身分；歧義拒絕，原服務死掉不自動重啟。
2. 停止時先驗身分，Ctrl+C 後再驗；pane 已換工作、不可達或證據不足時不送鍵、不 close；只關閉專用且自行建立的 pane。
3. quoting 僅針對實測 shell／目標 argv parser 採白名單；cmd `%` 等不安全組合 managed fallback。
4. 不用 pane 存在、`foreground_processes` 僅列 shell 或終端機文字推定服務身分／exit code；用獨立 OS 程序證據。
5. 訂閱事件僅供快取失效；斷線／`events_lost` 重新訂閱後以 snapshot + 程序驗證 reconcile，並定期校正。
6. Windows 端點使用原生 named pipe，依明確 session／環境／平台順序解析；500ms 為整體操作 deadline，auto 失敗降級、明確 herdr 回 SURFACE_UNAVAILABLE。

官方來源與實際 JSON payload 詳見各 `docs/spikes/m0-s*.md`。
