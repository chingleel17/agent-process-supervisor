# M0-S7 Windows managed spike 交接

## 完成項目

- `spikes/m0-s7/` 獨立 Cargo 專案（`windows-sys 0.61.2`）；根 `Cargo.toml` 以 `exclude` 排除。自建 Job、actor、daemon、三層 fixture，測試停止時只回收本次建立並核對過身分的程序。
- `docs/spikes/m0-s7.md` 記錄環境、命令、逐項證據、官方來源、限制與建議；`tasks.md`、proposal、design、specs 未更動。
- 本機觀測：無 kill-on-close 下，daemon 正常／強制退出後三層（或 root 先退出後兩層）存活且 stdout／stderr 日誌繼續增長；但**最後 Job handle 關閉後，即使成員仍活，依名稱重新開啟回 `ERROR_FILE_NOT_FOUND (2)`**。`DETACHED_PROCESS` 的後代會彈可見 console；`CREATE_NO_WINDOW` 的本次 fixture 不會。外層 Job 允許 breakaway 才可脫離，禁止時要求 breakaway 回存取拒絕，fallback 則服務受外層 Job 終止。

## 驗證命令與結果

- 根目錄：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`：全通過。
- `spikes/m0-s7`：同三項命令：全通過（此 spike 無單元測試；實際 Windows 情境由以下可執行 harness 驗證）。
- `spikes/m0-s7`：`cargo run -- run target/run-evidence-7`：五個情境均執行完成；四個建立 fixture 的情境回報 `post_cleanup_remaining=[] post_cleanup_job_open=false`。`Get-CimInstance Win32_Process -Filter "Name = 'm0-s7-spike.exe'"` 無殘留。`target/run-evidence-7/` 為未提交的原始日誌；摘要數值見 spike 文件。

## 未解決問題

1. 零 Job handle 的具名重連失敗；若要在 daemon 重啟後維持停止權，需另驗證持久 Job handle 保管方案，或落實唯讀降級。
2. 對自建 actor console 發送 `WM_CLOSE` 後 actor 仍運行；真正關閉終端機視窗、Claude Code／OpenCode 真實外層 Job 仍待手動驗證。
3. 受限 DACL 已設定 OW／SY，同 owner 可依名稱開啟，但未使用第二帳戶驗證拒絕；測試日誌沿用目錄 ACL，正式實作需獨立設權限並測試。

## 對 spec／design D7 的建議

- 修正 `process-boundary` 的重連保證：無法驗證 Job 時 `stoppable: false`，不能以 PID 追殺；Windows L03／L04 完整保證在取得可靠持久 handle 方法前視為 blocker。
- D7 將 daemon 自身的 breakaway／外層 Job 偵測列為必要條件；拒絕後若不帶 breakaway 降級，回報 `PERSISTENCE_UNVERIFIED`。選用 `CREATE_NO_WINDOW` 作候選，但對其他 runtime 的後代視窗行為須另驗證。
- Job 名稱須含使用者識別與 scope_id，ACL 要有明確使用者 SID 與最小權限；詳見 `docs/spikes/m0-s7.md`。
