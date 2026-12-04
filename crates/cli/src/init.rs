//! Skill 的雙範圍安裝器；不連線 daemon，也不讀取專案服務設定。

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dialoguer::{MultiSelect, Select, theme::SimpleTheme};
use serde::{Deserialize, Serialize};
use serde_json::json;

use agent_proc_daemon::ipc::Endpoint;

const TEMPLATE: &str = include_str!("../assets/agent-proc/SKILL.md");
const TEMPLATE_VERSION: &str = "1.1.0";
const MAX_FILE_BYTES: u64 = 1024 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);
const HELP: &str = "安裝通用 agent-proc Skill（不啟動 daemon）：\n  agent-proc init\n  agent-proc init --global --platform opencode,claudecode\n  agent-proc init --project . --platform opencode\n互動操作：方向鍵移動、空白鍵勾選平台、Enter 確認、Esc 或 q 取消。\n選項：--dry-run 僅預覽；--force 備份後取代選取目標；--json 結構化輸出。\n平台：opencode、claudecode、agents（共用路徑）。\n--global 與 --project 互斥；非互動／--json 必須指定範圍與平台。\n互動時推薦目前使用者全域安裝；其他平台的同名 Skill 不會被刪除。";

#[derive(Debug)]
pub(super) struct InitError {
    pub(super) code: &'static str,
    pub(super) message: String,
}

impl InitError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: "INVALID_REQUEST",
            message: message.into(),
        }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self {
            code: "INIT_CONFLICT",
            message: message.into(),
        }
    }
}

impl From<io::Error> for InitError {
    fn from(error: io::Error) -> Self {
        Self {
            code: "INIT_FAILED",
            message: error.to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    OpenCode,
    ClaudeCode,
    Agents,
}

impl Platform {
    fn name(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode",
            Self::ClaudeCode => "claudecode",
            Self::Agents => "agents",
        }
    }
}

#[derive(Default)]
struct Options {
    global: bool,
    project: Option<PathBuf>,
    platforms: Vec<Platform>,
    dry_run: bool,
    force: bool,
    json: bool,
    help: bool,
}

fn platforms(value: &str) -> Result<Vec<Platform>, InitError> {
    let mut result = Vec::new();
    for name in value.split(',').map(str::trim) {
        let platform = match name {
            "opencode" => Platform::OpenCode,
            "claudecode" => Platform::ClaudeCode,
            "agents" => Platform::Agents,
            _ => return Err(InitError::invalid(format!("未知平台：{name}"))),
        };
        if !result.contains(&platform) {
            result.push(platform);
        }
    }
    Ok(result)
}

fn parse(args: &[String]) -> Result<Options, InitError> {
    let mut options = Options::default();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--global" if !options.global => options.global = true,
            "--project" | "--platform" => {
                let flag = &args[index];
                index += 1;
                let value = args
                    .get(index)
                    .filter(|value| !value.starts_with('-') && !value.is_empty())
                    .ok_or_else(|| InitError::invalid(format!("{flag} 缺少值")))?;
                if flag == "--project" {
                    if options.project.replace(PathBuf::from(value)).is_some() {
                        return Err(InitError::invalid("重複 --project"));
                    }
                } else {
                    if !options.platforms.is_empty() {
                        return Err(InitError::invalid("重複 --platform"));
                    }
                    options.platforms = platforms(value)?;
                }
            }
            "--dry-run" => options.dry_run = true,
            "--force" => options.force = true,
            "--json" => options.json = true,
            "--help" | "-h" => options.help = true,
            flag => return Err(InitError::invalid(format!("未知旗標或參數：{flag}"))),
        }
        index += 1;
    }
    if options.global && options.project.is_some() {
        return Err(InitError::invalid("--global 與 --project 互斥"));
    }
    Ok(options)
}

#[derive(Clone, Copy, Debug)]
enum ScopeChoice {
    Global,
    Project,
}

trait InitPrompts {
    fn scope(&mut self) -> Result<Option<ScopeChoice>, InitError>;
    fn platforms(&mut self) -> Result<Option<Vec<Platform>>, InitError>;
}

struct TerminalPrompts;

impl From<dialoguer::Error> for InitError {
    fn from(error: dialoguer::Error) -> Self {
        Self {
            code: "INIT_FAILED",
            message: format!("終端機互動失敗：{error}"),
        }
    }
}

impl InitPrompts for TerminalPrompts {
    fn scope(&mut self) -> Result<Option<ScopeChoice>, InitError> {
        let project_label = format!("目前專案（{}）", std::env::current_dir()?.display());
        let selection = Select::with_theme(&SimpleTheme)
            .with_prompt("安裝範圍（方向鍵移動，Enter 確認，Esc 取消）")
            .items(["目前使用者全域（推薦，跨專案共用）", project_label.as_str()])
            .default(0)
            .interact_opt()?;
        Ok(selection.map(|index| {
            if index == 0 {
                ScopeChoice::Global
            } else {
                ScopeChoice::Project
            }
        }))
    }

    fn platforms(&mut self) -> Result<Option<Vec<Platform>>, InitError> {
        loop {
            let selection = MultiSelect::with_theme(&SimpleTheme)
                .with_prompt("安裝平台（方向鍵移動，空白鍵勾選，Enter 確認，Esc 取消）")
                .items([
                    "OpenCode",
                    "Claude Code",
                    "Agent Skills 共用路徑（.agents）",
                ])
                .defaults(&[false, false, false])
                .interact_opt()?;
            let Some(indices) = selection else {
                return Ok(None);
            };
            if indices.is_empty() {
                eprintln!("請先用空白鍵勾選至少一個平台，或按 Esc 取消。");
                continue;
            }
            return selected_platforms(&indices).map(Some);
        }
    }
}

fn selected_platforms(indices: &[usize]) -> Result<Vec<Platform>, InitError> {
    const ALL: [Platform; 3] = [Platform::OpenCode, Platform::ClaudeCode, Platform::Agents];
    indices
        .iter()
        .map(|index| {
            ALL.get(*index)
                .copied()
                .ok_or_else(|| InitError::invalid("平台選取索引無效"))
        })
        .collect()
}

fn complete_options(options: &mut Options) -> Result<(), InitError> {
    let interactive = !options.json && io::stdin().is_terminal() && io::stdout().is_terminal();
    select_options(options, interactive, &mut TerminalPrompts)
}

fn select_options(
    options: &mut Options,
    interactive: bool,
    prompts: &mut impl InitPrompts,
) -> Result<(), InitError> {
    if !options.global && options.project.is_none() {
        if !interactive {
            return Err(InitError::invalid("請指定 --global 或 --project <path>"));
        }
        match prompts.scope()? {
            Some(ScopeChoice::Global) => options.global = true,
            Some(ScopeChoice::Project) => options.project = Some(std::env::current_dir()?),
            None => return Err(InitError::invalid("已取消安裝，未修改任何 Skill")),
        }
    }
    if options.platforms.is_empty() {
        if !interactive {
            return Err(InitError::invalid(
                "請指定 --platform opencode,claudecode 或 agents",
            ));
        }
        options.platforms = prompts
            .platforms()?
            .filter(|selection| !selection.is_empty())
            .ok_or_else(|| InitError::invalid("未選取平台或已取消安裝，未修改任何 Skill"))?;
    }
    Ok(())
}

fn home() -> Option<PathBuf> {
    #[cfg(windows)]
    let value = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let value = std::env::var_os("HOME");
    value.map(PathBuf::from)
}

pub(super) fn absolute(path: PathBuf) -> Result<PathBuf, InitError> {
    if !path.is_absolute() {
        return Err(InitError::invalid(format!(
            "安裝根目錄必須是絕對路徑：{}",
            path.display()
        )));
    }
    if path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(InitError::invalid("安裝根目錄不能包含 .."));
    }
    Ok(path)
}

fn global_root(platform: Platform) -> Result<PathBuf, InitError> {
    let home = home().ok_or_else(|| InitError::invalid("無法取得目前使用者家目錄"))?;
    let root = match platform {
        Platform::OpenCode => std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("opencode"),
        Platform::ClaudeCode => std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude")),
        Platform::Agents => home.join(".agents"),
    };
    absolute(root)
}

fn project_root(project: &Path, platform: Platform) -> PathBuf {
    project.join(match platform {
        Platform::OpenCode => ".opencode",
        Platform::ClaudeCode => ".claude",
        Platform::Agents => ".agents",
    })
}

/// 不追蹤安裝路徑的符號連結或 Windows junction，避免覆寫範圍逃逸。
fn check_path(path: &Path) -> Result<(), InitError> {
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                let linked = metadata.file_type().is_symlink();
                #[cfg(windows)]
                let linked = {
                    use std::os::windows::fs::MetadataExt;
                    linked || metadata.file_attributes() & 0x400 != 0
                };
                if linked {
                    return Err(InitError::conflict(format!(
                        "安裝路徑包含連結／reparse point：{}",
                        ancestor.display()
                    )));
                }
                if ancestor != path && !metadata.is_dir() {
                    return Err(InitError::conflict(format!(
                        "路徑的父層不是目錄：{}",
                        ancestor.display()
                    )));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(super) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, InitError> {
    check_path(path)?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(InitError::conflict(format!(
            "目標不是一般檔案：{}",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(InitError::conflict(format!(
            "安裝檔案超過容量上限：{}",
            path.display()
        )));
    }
    Ok(Some(bytes))
}

/// 與專案既有 fingerprint 一樣使用固定 FNV；只偵測手動修改，不作認證用途。
fn digest(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("fnv1a64:{hash:016x}")
}

fn source_version(path: &Path) -> String {
    let Some(bytes) = read_optional(path).ok().flatten() else {
        return "無法判讀".into();
    };
    let text = String::from_utf8_lossy(&bytes);
    let Some((_, suffix)) = text.split_once("template-version:") else {
        return "未知".into();
    };
    let version = suffix
        .trim_start()
        .trim_start_matches(['\'', '"'])
        .split(['\'', '"', '}', '\n', '\r', ' '])
        .next()
        .unwrap_or_default();
    if !version.is_empty()
        && version.len() <= 32
        && version
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | '-' | 'v'))
    {
        version.into()
    } else {
        "未知".into()
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    scope: String,
    entries: BTreeMap<String, ManifestEntry>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ManifestEntry {
    root: PathBuf,
    relative_path: String,
    template_version: String,
    hash: String,
}

#[derive(Serialize)]
struct Entry {
    platform: String,
    root: PathBuf,
    path: PathBuf,
    status: String,
    code: Option<String>,
    message: Option<String>,
    backup: Option<PathBuf>,
    #[serde(skip)]
    original: Option<Vec<u8>>,
}

#[derive(Serialize)]
struct Report {
    scope: String,
    dry_run: bool,
    template_version: &'static str,
    manifest_path: PathBuf,
    entries: Vec<Entry>,
    warnings: Vec<String>,
    reload: &'static str,
}

fn manifest(path: &Path, scope: &str) -> Result<Manifest, InitError> {
    let Some(bytes) = read_optional(path)? else {
        return Ok(Manifest {
            version: 1,
            scope: scope.into(),
            entries: BTreeMap::new(),
        });
    };
    let value: Manifest = serde_json::from_slice(&bytes)
        .map_err(|_| InitError::conflict("安裝 manifest 格式無效；未修改目標檔案"))?;
    if value.version != 1 || value.scope != scope {
        return Err(InitError::conflict("安裝 manifest 版本或範圍不符"));
    }
    Ok(value)
}

fn plan(options: &Options) -> Result<(Report, Manifest), InitError> {
    let project = options.project.as_ref().map(fs::canonicalize).transpose()?;
    if project.as_ref().is_some_and(|path| !path.is_dir()) {
        return Err(InitError::invalid("專案根目錄必須是目錄"));
    }
    let scope = if options.global { "global" } else { "project" };
    let manifest_path = if let Some(project) = &project {
        project.join(".agent-proc/install-manifest.json")
    } else {
        Endpoint::for_user()?
            .state_dir
            .join("install-manifest.json")
    };
    check_path(&manifest_path)?;
    let manifest = manifest(&manifest_path, scope)?;
    let mut entries = Vec::new();
    for platform in &options.platforms {
        let root = match &project {
            Some(project) => project_root(project, *platform),
            None => global_root(*platform)?,
        };
        let path = root.join("skills/agent-proc/SKILL.md");
        let original = read_optional(&path)?;
        let old = manifest.entries.get(platform.name());
        let owned = original.as_ref().is_some_and(|bytes| {
            old.is_some_and(|entry| {
                entry.root == root
                    && entry.relative_path == "skills/agent-proc/SKILL.md"
                    && entry.hash == digest(bytes)
            })
        });
        let (status, message) = match &original {
            None => ("created", None),
            Some(bytes) if bytes == TEMPLATE.as_bytes() => ("unchanged", None),
            Some(_) if owned || options.force => ("updated", None),
            Some(_) => (
                "conflict",
                Some("同名檔案非本工具建立或已手動修改；使用 --force 可先備份再取代".into()),
            ),
        };
        entries.push(Entry {
            platform: platform.name().into(),
            root,
            path,
            status: status.into(),
            code: (status == "conflict").then(|| "INIT_CONFLICT".into()),
            message,
            backup: None,
            original,
        });
    }
    let mut warnings = Vec::new();
    if options.platforms.len() > 1 {
        warnings.push("所選平台可能探索相容來源的同名 Skill；不假設各平台的覆蓋順序一致。".into());
    }
    let context = project.clone().or_else(|| std::env::current_dir().ok());
    for platform in [Platform::OpenCode, Platform::ClaudeCode, Platform::Agents] {
        let mut roots = Vec::new();
        if let Ok(root) = global_root(platform) {
            roots.push(root);
        }
        if let Some(context) = &context {
            roots.push(project_root(context, platform));
        }
        for root in roots {
            let source = root.join("skills/agent-proc/SKILL.md");
            if entries.iter().any(|entry| entry.path == source) {
                continue;
            }
            if fs::symlink_metadata(&source).is_ok() {
                warnings.push(format!(
                    "另有同名 Skill：{}（模板版本：{}）；本次不修改此來源，實際載入順序依平台／版本而異。",
                    source.display(), source_version(&source)
                ));
            }
        }
    }
    Ok((
        Report {
            scope: scope.into(),
            dry_run: options.dry_run,
            template_version: TEMPLATE_VERSION,
            manifest_path,
            entries,
            warnings,
            reload: "請重新啟動 OpenCode session；Claude Code 可重新載入 skills 或重啟 session。",
        },
        manifest,
    ))
}

fn make_parent(path: &Path) -> Result<(), InitError> {
    check_path(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| InitError::invalid("安裝路徑沒有父目錄"))?;
    fs::create_dir_all(parent)?;
    check_path(path)
}

struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn unique_path(path: &Path, kind: &str) -> PathBuf {
    path.with_file_name(format!(
        ".agent-proc-{}-{}-{kind}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), InitError> {
    make_parent(path)?;
    let temp = unique_path(path, "tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let _cleanup = Cleanup(temp.clone());
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    check_path(path)?;
    // 同目錄 rename；失敗時保留舊檔，不先刪除目標造成空窗。
    fs::rename(&temp, path)?;
    Ok(())
}

pub(super) fn backup(path: &Path, bytes: &[u8]) -> Result<PathBuf, InitError> {
    let destination = unique_path(path, "backup");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&destination)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(destination)
}

pub(super) fn installation_lock(lock_path: &Path) -> Result<File, InitError> {
    make_parent(lock_path)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    lock.try_lock().map_err(|error| {
        InitError::conflict(format!(
            "無法取得安裝鎖 {}：{error}；請確認沒有其他安裝正在執行。",
            lock_path.display()
        ))
    })?;
    // 不刪除鎖檔，避免不同程序同時鎖在不同的檔案。
    Ok(lock)
}

fn install(
    options: &Options,
    report: &mut Report,
    manifest: &mut Manifest,
) -> Result<(), InitError> {
    if options.dry_run
        || report
            .entries
            .iter()
            .all(|entry| entry.status == "conflict")
    {
        return Ok(());
    }
    make_parent(&report.manifest_path)?;
    let lock_path = report.manifest_path.with_extension("lock");
    let _lock = installation_lock(&lock_path)?;
    // 取得鎖之後重新確認 manifest，避免較早的 plan 覆蓋其他安裝結果。
    let current = self::manifest(&report.manifest_path, &report.scope)?;
    if serde_json::to_vec(&current).ok() != serde_json::to_vec(manifest).ok() {
        return Err(InitError::conflict("安裝狀態已改變，請重跑 init"));
    }
    for entry in &mut report.entries {
        if entry.status == "conflict" {
            continue;
        }
        let result = (|| -> Result<(), InitError> {
            if read_optional(&entry.path)? != entry.original {
                return Err(InitError::conflict("目標內容在規劃後已改變，請重跑 init"));
            }
            if entry.status != "unchanged" {
                make_parent(&entry.path)?;
                if options.force
                    && let Some(bytes) = &entry.original
                {
                    entry.backup = Some(backup(&entry.path, bytes)?);
                }
                atomic_write(&entry.path, TEMPLATE.as_bytes())?;
            }
            let previous = manifest.entries.insert(
                entry.platform.clone(),
                ManifestEntry {
                    root: entry.root.clone(),
                    relative_path: "skills/agent-proc/SKILL.md".into(),
                    template_version: TEMPLATE_VERSION.into(),
                    hash: digest(TEMPLATE.as_bytes()),
                },
            );
            let data = serde_json::to_vec_pretty(manifest).map_err(io::Error::other)?;
            if read_optional(&report.manifest_path)?.as_deref() != Some(&data)
                && let Err(error) = atomic_write(&report.manifest_path, &data)
            {
                if let Some(previous) = previous {
                    manifest.entries.insert(entry.platform.clone(), previous);
                } else {
                    manifest.entries.remove(&entry.platform);
                }
                return Err(error);
            }
            Ok(())
        })();
        if let Err(error) = result {
            entry.status = if error.code == "INIT_CONFLICT" {
                "conflict"
            } else {
                "failed"
            }
            .into();
            entry.message = Some(error.message);
            entry.code = Some(error.code.into());
        }
    }
    Ok(())
}

fn execute(args: &[String]) -> Result<i32, InitError> {
    let mut options = parse(args)?;
    if options.help {
        println!("{HELP}");
        return Ok(0);
    }
    complete_options(&mut options)?;
    let (mut report, mut manifest) = plan(&options)?;
    install(&options, &mut report, &mut manifest)?;
    let failed = report
        .entries
        .iter()
        .any(|entry| matches!(entry.status.as_str(), "conflict" | "failed"));
    if options.json {
        println!(
            "{}",
            serde_json::to_string(&report).map_err(io::Error::other)?
        );
    } else {
        println!(
            "Skill 安裝範圍：{}{}",
            report.scope,
            if report.dry_run {
                "（僅預覽，未寫入）"
            } else {
                ""
            }
        );
        for entry in &report.entries {
            println!(
                "{}  {}  {}",
                entry.status,
                entry.platform,
                entry.path.display()
            );
            if let Some(message) = &entry.message {
                println!("    {message}");
            }
            if let Some(path) = &entry.backup {
                println!("    備份：{}", path.display());
            }
        }
        for warning in &report.warnings {
            println!("提示：{warning}");
        }
        println!("{}", report.reload);
    }
    Ok(i32::from(failed))
}

pub fn run(args: &[String]) -> i32 {
    match execute(args) {
        Ok(code) => code,
        Err(error) => {
            if args.iter().any(|arg| arg == "--json") {
                println!(
                    "{}",
                    json!({"error": {"code": error.code, "message": error.message}})
                );
            } else {
                eprintln!("agent-proc [{}]: {}", error.code, error.message);
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakePrompts {
        scope: Option<ScopeChoice>,
        platforms: Option<Vec<Platform>>,
        scope_calls: usize,
        platform_calls: usize,
    }

    impl FakePrompts {
        fn new(scope: Option<ScopeChoice>, platforms: Option<Vec<Platform>>) -> Self {
            Self {
                scope,
                platforms,
                scope_calls: 0,
                platform_calls: 0,
            }
        }
    }

    impl InitPrompts for FakePrompts {
        fn scope(&mut self) -> Result<Option<ScopeChoice>, InitError> {
            self.scope_calls += 1;
            Ok(self.scope.take())
        }

        fn platforms(&mut self) -> Result<Option<Vec<Platform>>, InitError> {
            self.platform_calls += 1;
            Ok(self.platforms.take())
        }
    }

    #[test]
    fn interactive_scope_recommendation_and_platform_selection() {
        for (selection, global) in [(ScopeChoice::Global, true), (ScopeChoice::Project, false)] {
            let mut options = Options::default();
            let mut prompts =
                FakePrompts::new(Some(selection), Some(selected_platforms(&[0, 1]).unwrap()));
            select_options(&mut options, true, &mut prompts).unwrap();
            assert_eq!(options.global, global);
            assert_eq!(options.project.is_some(), !global);
            assert_eq!(
                options.platforms,
                [Platform::OpenCode, Platform::ClaudeCode]
            );
            assert_eq!((prompts.scope_calls, prompts.platform_calls), (1, 1));
        }
    }

    #[test]
    fn cancelled_and_noninteractive_selections_do_not_guess_scope() {
        let mut options = Options::default();
        let mut prompts = FakePrompts::new(None, None);
        assert!(select_options(&mut options, true, &mut prompts).is_err());
        assert!(!options.global && options.project.is_none());
        assert_eq!((prompts.scope_calls, prompts.platform_calls), (1, 0));
        let mut options = Options::default();
        let mut prompts = FakePrompts::new(None, None);
        assert!(select_options(&mut options, false, &mut prompts).is_err());
        assert_eq!((prompts.scope_calls, prompts.platform_calls), (0, 0));
        assert!(platforms("").is_err());
        assert!(platforms("opencode,unknown").is_err());
    }

    #[test]
    fn checkbox_indices_support_every_platform_and_non_contiguous_selection() {
        assert_eq!(
            selected_platforms(&[0, 1, 2]).unwrap(),
            [Platform::OpenCode, Platform::ClaudeCode, Platform::Agents]
        );
        assert_eq!(
            selected_platforms(&[0, 2]).unwrap(),
            [Platform::OpenCode, Platform::Agents]
        );
        assert!(selected_platforms(&[3]).is_err());
    }

    #[test]
    fn explicit_options_skip_menus_and_cancelled_platforms_do_not_complete() {
        let mut prompts = FakePrompts::new(None, None);
        let mut options = Options {
            global: true,
            platforms: vec![Platform::Agents],
            ..Options::default()
        };
        select_options(&mut options, false, &mut prompts).unwrap();
        assert_eq!((prompts.scope_calls, prompts.platform_calls), (0, 0));

        for selected in [None, Some(Vec::new())] {
            let mut prompts = FakePrompts::new(None, selected);
            let mut options = Options {
                global: true,
                ..Options::default()
            };
            assert!(select_options(&mut options, true, &mut prompts).is_err());
            assert!(options.platforms.is_empty());
            assert_eq!((prompts.scope_calls, prompts.platform_calls), (0, 1));
        }
    }
}
