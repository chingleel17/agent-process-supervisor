# 貢獻指南

感謝你願意協助改善 `agent-proc`。Issue 與 Pull Request 可使用中文或英文。

## 回報問題

請在 [GitHub Issues](https://github.com/chingleel17/agent-process-supervisor/issues) 說明重現步驟、預期與實際結果、作業系統，以及 `agent-proc doctor --json` 的輸出。張貼輸出或日誌前，請先移除密碼、金鑰與個人路徑。

安全性弱點請勿公開回報，改依[安全政策](SECURITY.md)處理。

較大的功能或行為變更，請先開 Issue 討論範圍。專案目標與非目標見[專案規格](docs/planning/agent-process-supervisor-project-spec.md)，既有功能規格位於 `openspec/specs/`。

## 開發環境

1. 安裝 [rustup](https://rustup.rs/) 與 C 編譯器。Rust 版本由 `rust-toolchain.toml` 固定。
2. 安裝檢查工具，版本與 CI 相同：

   ```text
   cargo install --locked typos-cli@1.52.2 cargo-deny@0.21.0 cargo-machete@0.10.1
   ```

3. 啟用 pre-commit hook，提交前會自動檢查格式與 Clippy：

   ```text
   git config core.hooksPath .githooks
   ```

## 專案結構

| 路徑 | 內容 |
| --- | --- |
| `crates/core` | 共用型別、通訊協定、服務識別與探索邏輯 |
| `crates/cli`、`crates/daemon` | `agent-proc` 命令與背景 daemon |
| `crates/platform-windows`、`crates/platform-posix` | 各平台的程序邊界與觀測 |
| `crates/registry-sqlite` | 服務登錄資料庫 |
| `crates/surface-herdr` | Herdr 整合（尚未開放） |
| `crates/fixture` | 測試用服務 |
| `mods/agent-proc-services` | Herdr App 面板 |
| `docs/planning` | 專案規格與 M0–M6 工單 |
| `docs/handoffs`、`docs/spikes` | 實作交接紀錄與技術驗證報告 |
| `openspec` | 功能規格與變更提案 |

## 分支與提交

- 從最新的 `main` 建立 `feature/<功能名稱>` 或 `fix/<問題描述>` 分支，Pull Request 以 `main` 為目標。
- 一個分支只處理一項可驗證的變更，避免混入無關重構。
- 提交訊息沿用 `feat:`、`fix:`、`docs:` 等前綴。
- 不要提交 `.env`、金鑰或其他機密，也不要以 `--no-verify` 跳過 hook。

## 品質檢查

送出 Pull Request 前，請執行完整檢查並全部通過（Windows 請用 Git Bash）：

```text
sh scripts/check.sh        # 完整檢查
sh scripts/check.sh fast   # 僅格式與 Clippy
sh scripts/check.sh lint   # 僅文件、拼字與相依套件
```

- 行為變更需附上測試，並同步更新 `docs/usage.md` 與 `docs/usage.en.md`；影響專案定位時，也要更新中英文 README。
- 請勿為了通過檢查而加入 `#[allow(...)]`、放寬 `deny.toml` 或 `_typos.toml`，或刪除測試；確有必要時請在 Pull Request 說明原因。
- 本機 Clippy 只檢查目前平台的程式碼。CI 會在 Windows 與 Linux 執行；macOS 由維護者手動觸發。

修改 Herdr App 面板時，另需 Node.js 執行面板測試：

```text
cargo build --workspace
node --experimental-vm-modules --test scripts/test-herdr-app-service-mod.mjs
```

## 授權

除非你另行明確聲明，否則你提交的貢獻將以 [MIT](LICENSE-MIT) 與 [Apache-2.0](LICENSE-APACHE) 雙重授權釋出。
