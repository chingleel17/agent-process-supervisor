//! 以隔離的 home／state／project 驗證安裝流程，絕不寫入真實使用者目錄。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct Area {
    root: PathBuf,
    home: PathBuf,
    project: PathBuf,
    state: PathBuf,
}

impl Area {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "aps-init-{}-{stamp}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let home = root.join("home");
        let project = root.join("專案 with spaces");
        let state = root.join("state");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&project).unwrap();
        Self {
            root,
            home,
            project,
            state,
        }
    }

    fn command_for(&self, subcommand: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-proc"));
        command
            .arg(subcommand)
            .current_dir(&self.project)
            .stdin(Stdio::null())
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("LOCALAPPDATA", self.home.join("local"))
            .env("AGENT_PROC_STATE_DIR", &self.state)
            .env_remove("AGENT_PROC_RUNTIME_DIR")
            .env_remove("HERDR_APP_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("CLAUDE_CONFIG_DIR");
        command
    }

    fn command(&self) -> Command {
        self.command_for("init")
    }

    fn invoke(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn report(&self, args: &[&str]) -> Value {
        let output = self.invoke(args);
        assert!(
            output.status.success(),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn global(&self, name: &str) -> PathBuf {
        self.home
            .join(match name {
                "opencode" => ".config/opencode",
                "claudecode" => ".claude",
                "agents" => ".agents",
                _ => panic!("未知測試平台"),
            })
            .join("skills/agent-proc/SKILL.md")
    }
}

impl Drop for Area {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn hash(bytes: &[u8]) -> String {
    let value = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("fnv1a64:{value:016x}")
}

#[test]
fn installs_embedded_herdr_mod_from_empty_working_directory() {
    let area = Area::new();
    let install = || {
        let output = area
            .command_for("mod")
            .args(["install", "--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let path = area.home.join(".config/herdr-app/mods/agent-proc-services");
    let report = install();
    assert_eq!(report["status"], "installed");
    assert_eq!(report["path"], json!(&path));
    assert_eq!(
        fs::read(path.join("main.js")).unwrap(),
        include_bytes!("../../../mods/agent-proc-services/main.js")
    );
    assert_eq!(
        fs::read(path.join("mod.json")).unwrap(),
        include_bytes!("../../../mods/agent-proc-services/mod.json")
    );
    assert_eq!(install()["status"], "unchanged");
    assert!(!area.state.exists());
    assert!(fs::read_dir(&area.project).unwrap().next().is_none());
}

#[test]
fn herdr_mod_conflict_preserves_all_files_and_force_backs_up_edits() {
    let area = Area::new();
    let app_home = area.root.join("Herdr 測試設定");
    let path = app_home.join("mods/agent-proc-services");
    let metadata = path.join("mod.json");
    let script = path.join("main.js");
    let original_metadata = b"{\"place\":\"left\"}";
    let original_script = b"// previous version\n";
    fs::create_dir_all(&path).unwrap();
    fs::write(&metadata, original_metadata).unwrap();
    fs::write(&script, original_script).unwrap();
    let install = |extra: &[&str]| {
        area.command_for("mod")
            .env("HERDR_APP_HOME", &app_home)
            .args(["install", "--json"])
            .args(extra)
            .output()
            .unwrap()
    };

    let rejected = install(&[]);
    assert!(!rejected.status.success());
    let error: Value = serde_json::from_slice(&rejected.stdout).unwrap();
    assert_eq!(error["error"]["code"], "MOD_CONFLICT");
    assert_eq!(fs::read(&metadata).unwrap(), original_metadata);
    assert_eq!(fs::read(&script).unwrap(), original_script);
    assert_eq!(fs::read_dir(&path).unwrap().count(), 2);

    let updated = install(&["--force"]);
    assert!(updated.status.success(), "{updated:?}");
    let report: Value = serde_json::from_slice(&updated.stdout).unwrap();
    assert_eq!(report["status"], "installed");
    let backups = report["backups"].as_array().unwrap();
    assert_eq!(backups.len(), 2);
    for (path, original) in [
        (&script, original_script.as_slice()),
        (&metadata, original_metadata.as_slice()),
    ] {
        let backup = backups
            .iter()
            .find(|backup| backup["path"] == json!(path))
            .unwrap();
        assert_eq!(
            fs::read(backup["backup"].as_str().unwrap()).unwrap(),
            original
        );
    }
    assert_eq!(
        fs::read(&script).unwrap(),
        include_bytes!("../../../mods/agent-proc-services/main.js")
    );
    assert_eq!(
        fs::read(&metadata).unwrap(),
        include_bytes!("../../../mods/agent-proc-services/mod.json")
    );
    assert!(!area.home.join(".config/herdr-app").exists());
}

#[test]
fn installs_six_combinations_without_daemon_or_cross_scope_writes() {
    let area = Area::new();
    let report = area.report(&[
        "--global",
        "--platform",
        "opencode,claudecode,agents",
        "--json",
    ]);
    assert_eq!(report["scope"], "global");
    assert_eq!(report["entries"].as_array().unwrap().len(), 3);
    assert!(fs::read_dir(&area.project).unwrap().next().is_none());
    assert_eq!(
        fs::read_dir(&area.state).unwrap().count(),
        2,
        "state 只能有安裝 manifest 與 lock，不能有 daemon／registry"
    );
    let template = fs::read_to_string(area.global("opencode")).unwrap();
    for platform in ["opencode", "claudecode", "agents"] {
        assert_eq!(fs::read_to_string(area.global(platform)).unwrap(), template);
    }
    assert!(template.starts_with("---\nname: agent-proc\n"));
    assert!(template.contains("template-version: \"1.1.0\""));
    assert!(!template.contains(&area.project.to_string_lossy().to_string()));
    assert!(!template.contains(&area.home.to_string_lossy().to_string()));
    let global_manifest = fs::read(area.state.join("install-manifest.json")).unwrap();
    let report = area.report(&[
        "--project",
        ".",
        "--platform",
        "opencode,claudecode,agents",
        "--json",
    ]);
    assert_eq!(report["scope"], "project");
    for directory in [".opencode", ".claude", ".agents"] {
        assert_eq!(
            fs::read_to_string(
                area.project
                    .join(directory)
                    .join("skills/agent-proc/SKILL.md")
            )
            .unwrap(),
            template
        );
    }
    assert_eq!(
        fs::read(area.state.join("install-manifest.json")).unwrap(),
        global_manifest
    );
    assert!(
        area.project
            .join(".agent-proc/install-manifest.json")
            .is_file()
    );
}

#[test]
fn dry_run_and_invalid_inputs_never_create_files() {
    let area = Area::new();
    let report = area.report(&[
        "--global",
        "--platform",
        "opencode,claudecode",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(report["dry_run"], true);
    for args in [
        vec!["--platform", "opencode", "--json"],
        vec!["--global", "--json"],
        vec![
            "--global",
            "--project",
            ".",
            "--platform",
            "opencode",
            "--json",
        ],
        vec!["--global", "--platform", "unknown", "--json"],
        vec!["--project", "missing", "--platform", "opencode", "--json"],
        vec!["--project", "--json"],
    ] {
        let output = area.invoke(&args);
        assert!(!output.status.success(), "{args:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(value["error"]["code"].is_string());
    }
    assert!(!area.state.exists());
    assert!(fs::read_dir(&area.home).unwrap().next().is_none());
    assert!(fs::read_dir(&area.project).unwrap().next().is_none());
    let output = area.invoke(&[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--global"));
}

#[test]
fn repeat_install_is_unchanged_and_manual_edits_need_force_with_backup() {
    let area = Area::new();
    let args = ["--global", "--platform", "opencode", "--json"];
    area.report(&args);
    let manifest_file = area.state.join("install-manifest.json");
    let before = fs::metadata(&manifest_file).unwrap().modified().unwrap();
    let skill = area.global("opencode");
    let skill_before = fs::metadata(&skill).unwrap().modified().unwrap();
    let report = area.report(&args);
    assert_eq!(report["entries"][0]["status"], "unchanged");
    assert_eq!(
        fs::metadata(&manifest_file).unwrap().modified().unwrap(),
        before
    );
    assert_eq!(
        fs::metadata(&skill).unwrap().modified().unwrap(),
        skill_before
    );
    fs::write(&skill, "使用者自訂內容").unwrap();
    let output = area.invoke(&args);
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["entries"][0]["status"], "conflict");
    assert_eq!(report["entries"][0]["code"], "INIT_CONFLICT");
    assert_eq!(fs::read_to_string(&skill).unwrap(), "使用者自訂內容");
    let report = area.report(&["--global", "--platform", "opencode", "--force", "--json"]);
    let backup = report["entries"][0]["backup"].as_str().unwrap();
    assert_eq!(fs::read_to_string(backup).unwrap(), "使用者自訂內容");
    assert!(fs::read_to_string(skill).unwrap().starts_with("---"));
}

#[test]
fn unknown_existing_skill_is_preserved_and_other_platform_can_complete() {
    let area = Area::new();
    let skill = area.global("opencode");
    fs::create_dir_all(skill.parent().unwrap()).unwrap();
    fs::write(&skill, "既有 Skill").unwrap();
    let output = area.invoke(&["--global", "--platform", "opencode,claudecode", "--json"]);
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["entries"][0]["status"], "conflict");
    assert_eq!(report["entries"][1]["status"], "created");
    assert_eq!(fs::read_to_string(skill).unwrap(), "既有 Skill");
    let manifest: Value =
        serde_json::from_slice(&fs::read(area.state.join("install-manifest.json")).unwrap())
            .unwrap();
    assert!(manifest["entries"]["opencode"].is_null());
    assert!(manifest["entries"]["claudecode"].is_object());
    let report = area.report(&["--global", "--platform", "claudecode", "--json"]);
    assert_eq!(report["entries"][0]["status"], "unchanged");
    assert!(!report["warnings"].as_array().unwrap().is_empty());
}

#[test]
fn owned_old_template_updates_but_global_update_does_not_touch_project_copy() {
    let area = Area::new();
    area.report(&["--global", "--platform", "opencode", "--json"]);
    area.report(&["--project", ".", "--platform", "opencode", "--json"]);
    let project_skill = area.project.join(".opencode/skills/agent-proc/SKILL.md");
    let project_time = fs::metadata(&project_skill).unwrap().modified().unwrap();
    let skill = area.global("opencode");
    let file = area.state.join("install-manifest.json");
    fs::write(&skill, "older generated template").unwrap();
    let mut manifest: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    manifest["entries"]["opencode"]["hash"] = json!(hash(b"older generated template"));
    manifest["entries"]["opencode"]["template_version"] = json!("0.9.0");
    fs::write(file, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let report = area.report(&["--global", "--platform", "opencode", "--json"]);
    assert_eq!(report["entries"][0]["status"], "updated");
    assert_eq!(fs::read(skill).unwrap(), fs::read(&project_skill).unwrap());
    assert_eq!(
        fs::metadata(project_skill).unwrap().modified().unwrap(),
        project_time
    );
}

#[test]
fn custom_roots_are_respected_and_relative_roots_rejected() {
    let area = Area::new();
    let config = area.home.join("custom-config");
    let claude = area.home.join("custom-claude");
    let output = area
        .command()
        .env("XDG_CONFIG_HOME", &config)
        .env("CLAUDE_CONFIG_DIR", &claude)
        .args(["--global", "--platform", "opencode,claudecode", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(config.join("opencode/skills/agent-proc/SKILL.md").is_file());
    assert!(claude.join("skills/agent-proc/SKILL.md").is_file());
    assert!(!area.global("opencode").exists());
    let output = area
        .command()
        .env("XDG_CONFIG_HOME", "relative")
        .args(["--global", "--platform", "opencode", "--json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!area.project.join("relative").exists());
}

#[test]
fn global_targets_do_not_depend_on_cwd_and_project_install_stays_in_selected_directory() {
    let area = Area::new();
    area.report(&["--global", "--platform", "opencode", "--json"]);
    let child = area.project.join("nested");
    fs::create_dir(&child).unwrap();
    let output = area
        .command()
        .current_dir(&child)
        .args(["--global", "--platform", "opencode", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["entries"][0]["status"], "unchanged");
    assert!(!child.join(".opencode").exists());
    let output = area
        .command()
        .current_dir(&child)
        .args(["--project", ".", "--platform", "opencode", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        Path::new(report["entries"][0]["root"].as_str().unwrap()),
        fs::canonicalize(&child).unwrap().join(".opencode")
    );
    assert!(child.join(".opencode/skills/agent-proc/SKILL.md").is_file());
    assert!(!area.project.join(".opencode").exists());
    assert!(!area.project.join(".agent-proc").exists());
    assert!(
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("1.1.0"))
    );
}

#[test]
fn invalid_manifest_is_not_replaced_even_with_force() {
    let area = Area::new();
    fs::create_dir(&area.state).unwrap();
    let file = area.state.join("install-manifest.json");
    fs::write(&file, "not JSON").unwrap();
    let output = area.invoke(&["--global", "--platform", "opencode", "--force", "--json"]);
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(file).unwrap(), "not JSON");
    assert!(!area.global("opencode").exists());
}

#[test]
fn manifest_cannot_redirect_writes_to_a_different_target() {
    let area = Area::new();
    area.report(&["--global", "--platform", "opencode", "--json"]);
    let external = area.home.join("unrelated.txt");
    fs::write(&external, "保留原檔").unwrap();
    let file = area.state.join("install-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    manifest["entries"]["opencode"]["relative_path"] = json!("../../unrelated.txt");
    fs::write(file, serde_json::to_vec(&manifest).unwrap()).unwrap();
    area.report(&["--global", "--platform", "opencode", "--json"]);
    assert_eq!(fs::read_to_string(external).unwrap(), "保留原檔");
}

#[test]
fn rejects_linked_skill_directory_without_modifying_its_destination() {
    let area = Area::new();
    let external = area.root.join("external");
    fs::create_dir(&external).unwrap();
    fs::write(external.join("SKILL.md"), "不應改寫").unwrap();
    let parent = area.project.join(".opencode/skills");
    fs::create_dir_all(&parent).unwrap();
    let link = parent.join("agent-proc");
    make_link(&external, &link);
    let output = area.invoke(&[
        "--project",
        ".",
        "--platform",
        "opencode",
        "--force",
        "--json",
    ]);
    assert!(!output.status.success());
    assert_eq!(
        fs::read_to_string(external.join("SKILL.md")).unwrap(),
        "不應改寫"
    );
    assert!(!area.project.join(".agent-proc").exists());
    fs::remove_dir(link).unwrap_or_else(|_| fs::remove_file(parent.join("agent-proc")).unwrap());
}

#[cfg(unix)]
fn make_link(source: &Path, target: &Path) {
    std::os::unix::fs::symlink(source, target).unwrap();
}

#[cfg(windows)]
fn make_link(source: &Path, target: &Path) {
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(target)
        .arg(source)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn operating_system_lock_is_reusable_after_process_ends() {
    let area = Area::new();
    area.report(&["--global", "--platform", "opencode", "--json"]);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(area.state.join("install-manifest.lock"))
        .unwrap();
    file.try_lock().unwrap();
    let output = area.invoke(&["--global", "--platform", "opencode", "--json"]);
    assert!(!output.status.success());
    drop(file);
    area.report(&["--global", "--platform", "opencode", "--json"]);
}

#[test]
fn interrupted_skill_write_before_manifest_is_recoverable_in_both_scopes() {
    let area = Area::new();
    let template = include_str!("../assets/agent-proc/SKILL.md");
    for global in [true, false] {
        let skill = if global {
            area.global("opencode")
        } else {
            area.project.join(".opencode/skills/agent-proc/SKILL.md")
        };
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        // 模擬程序在 skill rename 成功、manifest 提交前退出；鎖檔仍在但 OS lock 已釋放。
        fs::write(&skill, template).unwrap();
        let state = if global {
            area.state.clone()
        } else {
            area.project.join(".agent-proc")
        };
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("install-manifest.lock"), "").unwrap();
        let args = if global {
            vec!["--global", "--platform", "opencode,claudecode", "--json"]
        } else {
            vec![
                "--project",
                ".",
                "--platform",
                "opencode,claudecode",
                "--json",
            ]
        };
        let report = area.report(&args);
        assert_eq!(report["entries"][0]["status"], "unchanged");
        assert_eq!(report["entries"][1]["status"], "created");
        let manifest: Value =
            serde_json::from_slice(&fs::read(state.join("install-manifest.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest["entries"]["opencode"]["hash"],
            hash(template.as_bytes())
        );
        assert_eq!(
            manifest["entries"]["claudecode"]["hash"],
            hash(template.as_bytes())
        );
    }
}

#[cfg(windows)]
#[test]
fn denied_replace_preserves_skill_and_manifest_then_recovers_in_both_scopes() {
    use std::os::windows::fs::OpenOptionsExt;

    let area = Area::new();
    for global in [true, false] {
        let base = if global {
            vec!["--global", "--platform", "opencode", "--json"]
        } else {
            vec!["--project", ".", "--platform", "opencode", "--json"]
        };
        area.report(&base);
        let skill = if global {
            area.global("opencode")
        } else {
            area.project.join(".opencode/skills/agent-proc/SKILL.md")
        };
        let manifest = if global {
            area.state.join("install-manifest.json")
        } else {
            area.project.join(".agent-proc/install-manifest.json")
        };
        fs::write(&skill, "使用者版本，禁止取代").unwrap();
        let original_manifest = fs::read(&manifest).unwrap();
        // FILE_SHARE_READ 允許規劃讀取，拒絕 rename／delete，以 Windows 真實 OS 錯誤測試提交失敗。
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&skill)
            .unwrap();
        let mut args = base.clone();
        args.push("--force");
        let output = area.invoke(&args);
        assert!(!output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["entries"][0]["status"], "failed");
        assert_eq!(fs::read_to_string(&skill).unwrap(), "使用者版本，禁止取代");
        assert_eq!(fs::read(&manifest).unwrap(), original_manifest);
        drop(held);
        let report = area.report(&args);
        assert_eq!(report["entries"][0]["status"], "updated");
        let backup = report["entries"][0]["backup"].as_str().unwrap();
        assert_eq!(fs::read_to_string(backup).unwrap(), "使用者版本，禁止取代");
        assert!(fs::read_to_string(skill).unwrap().starts_with("---"));
    }
}
