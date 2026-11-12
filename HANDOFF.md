# M0-S7 後續 2.1a／2.1b 交接

## 完成項目

- `spikes/m0-s7` 新增 `probe`：輸出目前程序 Job membership、目前 Job 的 LimitFlags 三項判定、父程序鏈及每個祖先是否在 Job。
- `spikes/m0-s7` 新增 `holders`：實測候選 A（每 scope Job 成員 helper 繼承持有 handle）及候選 B（`DuplicateHandle` 至 root），涵蓋 daemon 強殺後重開、root 先退出、明確停止、持有者外部強制終止、是否彈窗、禁止 breakaway 的外層 Job、working set 與 process handle 數。
- 2.1a 及 probe 結論補入 `docs/spikes/m0-s7.md`；完整 A／B 證據、取捨及未選定立場記於 `docs/spikes/m0-s7-handle-holder.md`。
- Claude Code probe 值採主控端提供：`flags=0x800`、breakaway allowed、kill-on-close false。OpenCode Cargo 啟動路徑實測 `flags=0x2000`、kill-on-close true；直接 exe 啟動及本次 `aps-spike` 空白 pane probe 為 `in_job=false`。Herdr session 已停止並刪除；session list 僅剩原有 default，未控制 default。
- 結論較支持外層 Job 由 Agent／Agent 啟動鏈套用，而非 herdr 普遍建立，但這是推論，Windows API 不回報 Job 建立者。Candidate A 可在 root 先退出後重連；B 不能。兩者都不能對抗禁止 breakaway 的外層 Job 終止。採用哪種方案仍待使用者決定；spec／D7 未修改。

## 驗證命令與結果

- `spikes/m0-s7`：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全通過。
- Windows 情境：`cargo run -- holders target/holders-run10` 完成全部 A／B 情境。外部終止 helper/root 後，本次 worker 後代仍存活；明確停止時持有者 process handle 皆 signaled；外層 Job 終止後追蹤的本次程序皆 signaled。
- Probe：`cargo run -- probe` 與直接執行 `./target/debug/m0-s7-spike.exe probe` 均已執行；herdr pane 使用版本 `0.9.4-preview.2026-10-14-fbd2ae23927f`、protocol 22。
- `target/holders-run10/` 是未提交原始證據。每個 case 使用新 Job 名稱；完成後確認無 `m0-s7-spike.exe` 殘留。
- 根目錄與 `spikes/m0-s7` 專案分別執行 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`：全部通過。根 workspace 測試含 core 7 tests、fixture 12 tests；spike binary 目前 0 個單元測試，情境驗證由 holders harness 完成。

## 未解決問題

1. OpenCode Cargo 執行路徑與直接啟動 exe 的 membership 不同；正式 daemon spawn 實際路徑需再用 probe 驗證，不能把 Cargo child 結果直接套用。
2. Job membership／父鏈不能證明 Job 建立者；Claude 值由主控端提供，Herdr pane 只測空白 shell。
3. A 有 per-scope 常駐程序成本（約 6.7MB working set、約 77–78 process handles）；B 對 root 生命週期敏感。持有者外部失效後需要重啟 reconcile 降級 `stoppable: false`。
4. 兩方案在禁止 breakaway 的外層 Job 下都會隨外層 Job termination 結束，不能保證跨 Agent Job 關閉保留。

## 對 spec／design 的建議

- Candidate A/B 都應明訂「持有者 handle 失效／無法重開 Job → 唯讀觀測、`stoppable: false`，不得 PID 追殺」。Candidate B 若要採用，需明確接受 root 先退出後無法重連的限制。
- 外層 Job 不允許 breakaway 時標示 `PERSISTENCE_UNVERIFIED`；不能把持有 Job handle 說成可脫離祖先 Job。
- 在使用者決定 A 或 B 前，維持規格原狀；本分支未修改 tasks、specs、design 或 proposal。
