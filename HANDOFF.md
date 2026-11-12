# ProjectResolver 交付摘要（tasks 3.2）

## 完成項目

- `crates/core/src/project.rs` 新增 `ProjectResolver`、`ProjectFileSystem` 注入介面、作業系統實作與 `ResolvedProject`。優先使用明確 `--project`，否則辨識目前目錄所屬的有效 `.git` 目錄或 linked worktree gitfile，最後回退目前目錄；無效 `.git` 標記不往更上層猜測。
- project 與 cwd 分開解析；`--project`、`--cwd` 的相對路徑均以呼叫端目前目錄為基準。兩者各自 canonical 化；不存在或不是目錄時回傳 `INVALID_REQUEST`，過程不變更程序 cwd。
- ProjectId 在 Windows 正規化大小寫、斜線與 `\\?\` 路徑前綴；對外回傳的 Windows 路徑也移除該前綴。linked worktree 依其獨立工作樹路徑識別，不以共用 Git 管理目錄合併。
- 同檔內以注入的記憶體檔案系統測試解析規則；以會自行刪除的暫存目錄與真實 Git 測試主／linked worktree 隔離、非 Git 子目錄、symlink、Windows 大小寫與分隔符、錯誤及 cwd 不變。Windows symlink 若缺建立權限，測試會顯示跳過原因。
- 未新增第三方相依或修改 Cargo.toml。

## 驗證

- `cargo fmt --all -- --check`：通過。
- `cargo clippy --workspace --all-targets -- -D warnings`：通過。
- `cargo test --workspace`：通過；core 14 個測試與 workspace 其他測試皆通過，本機 Windows symlink 測試亦實際執行通過。
- `git diff --check`：通過。

## 未解決問題與主控端銜接

- 最新交辦限修改 `crates/core/src/project.rs`（必要時才修改 core Cargo.toml）與本交付檔，故真實 Git 測試置於 `project.rs` 的 `#[cfg(test)]`，未另建 `crates/core/tests/`；若需要嚴格依原任務拆出整合測試，請主控端授權或搬移。
- `lib.rs` 已公開 `project` 模組；後續 CLI 可直接呼叫 `ProjectResolver::new(OsProjectFileSystem).resolve(project, cwd)` 並使用 `ResolvedProject` 的 project_id、project_root、cwd。CLI 旗標與 registry 查詢範圍屬後續任務。

## 對 spec 的影響建議

- `project-resolution` 可明確記錄：相對 `--project` 與 `--cwd` 均以呼叫端目錄為基準；`.git` 標記損壞時回退目前目錄，不改採上層儲存庫；linked worktree gitfile 需驗證管理目錄、共用目錄及回指路徑。此處僅建議，不改規格檔。

## 官方文件來源

- Rust 標準函式庫 `std::fs::canonicalize`、`std::env::current_dir` 與 `std::path::Path`：https://doc.rust-lang.org/std/fs/fn.canonicalize.html 、https://doc.rust-lang.org/std/env/fn.current_dir.html 、https://doc.rust-lang.org/std/path/struct.Path.html （並透過 Context7 的 `/rust-lang/rust` 查證 Windows canonical 路徑與 symlink 行為）。
- Git worktree 命令與 linked worktree 管理方式：https://git-scm.com/docs/git-worktree
- Git repository 佈局與 `gitdir:` gitfile 格式：https://git-scm.com/docs/gitrepository-layout
