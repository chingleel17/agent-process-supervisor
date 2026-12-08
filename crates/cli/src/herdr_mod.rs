//! 安裝編譯時內嵌的 Herdr App Mod，不依賴原始碼或 daemon。

use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

use crate::init::{InitError, absolute, atomic_write, backup, installation_lock, read_optional};
use crate::{Action, CliError, Parsed};

const NAME: &str = "agent-proc-services";
const FILES: [(&str, &[u8]); 2] = [
    (
        "main.js",
        include_bytes!("../../../mods/agent-proc-services/main.js"),
    ),
    (
        "mod.json",
        include_bytes!("../../../mods/agent-proc-services/mod.json"),
    ),
];
const OPEN_COMMAND: &str = "agent-proc mod open --split";
pub(super) const HELP: &str = "用法：agent-proc mod install [--force] [--json]\n      agent-proc mod open --split\n安裝內嵌的 Herdr App「agent-proc 服務」面板至 HERDR_APP_HOME/mods（預設 ~/.config/herdr-app/mods）。\n--force：備份後更新內容不同的檔案，更新後重新開啟面板；--json：輸出安裝結果。\nopen --split：在目前的本機終端右側開啟面板，可查看、啟動與確認停止服務。";

pub(super) fn parse(args: &[String]) -> Result<Parsed, CliError> {
    let help = |arg: &String| matches!(arg.as_str(), "--help" | "-h");
    if matches!(args, [arg] if help(arg))
        || matches!(args, [command, arg] if matches!(command.as_str(), "install" | "open") && help(arg))
    {
        return Ok(Parsed {
            action: Action::ModHelp,
            json_output: false,
        });
    }
    if matches!(args, [command, option] if command == "open" && option == "--split") {
        return Ok(Parsed {
            action: Action::ModOpenSplit,
            json_output: false,
        });
    }
    let [command, options @ ..] = args else {
        return Err(CliError::invalid(HELP));
    };
    if command != "install" {
        return Err(CliError::invalid(HELP));
    }
    let mut force = false;
    let mut json_output = false;
    for option in options {
        match option.as_str() {
            "--force" if !force => force = true,
            "--json" if !json_output => json_output = true,
            _ => return Err(CliError::invalid(HELP)),
        }
    }
    Ok(Parsed {
        action: Action::ModInstall { force },
        json_output,
    })
}

fn install_error(code: &str, message: impl Into<String>) -> CliError {
    CliError {
        code: code.into(),
        message: message.into(),
        existing: None,
        requested: None,
    }
}

impl From<InitError> for CliError {
    fn from(error: InitError) -> Self {
        let code = match error.code {
            "INIT_CONFLICT" => "MOD_CONFLICT",
            "INVALID_REQUEST" => "INVALID_REQUEST",
            _ => "MOD_INSTALL_FAILED",
        };
        install_error(code, error.message)
    }
}

fn app_home() -> Result<PathBuf, CliError> {
    let home = std::env::var_os("HERDR_APP_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".config").join("herdr-app")))
        .ok_or_else(|| CliError::invalid("無法取得 Herdr App 設定目錄"))?;
    Ok(absolute(home)?)
}

fn app_command(args: &[&str]) -> Result<Value, CliError> {
    let fail = |message| install_error("HERDR_APP_UNAVAILABLE", message);
    let output = Command::new("herdr-app")
        .args(args)
        .output()
        .map_err(|error| fail(format!("無法執行 herdr-app：{error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let reason = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(fail(format!("Herdr App 命令失敗：{reason}",)));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| fail(format!("Herdr App 未回傳有效 JSON：{error}")))
}

fn split_args(status: &Value, layout: &Value) -> Option<Value> {
    let pane = status["focused_pane"].as_str()?;
    let space = status["space"].as_str()?;
    let tab = status["tab"].as_str()?;
    let active = layout["spaces"].as_array()?.iter().find(|item| {
        item["id"] == space && item["active"] == true && item.get("machine") == Some(&Value::Null)
    })?;
    let tab_info = active["tabs"]
        .as_array()?
        .iter()
        .find(|item| item["id"] == tab && item["active"] == true)?;
    let terminal = tab_info["terminals"]
        .as_array()?
        .iter()
        .find(|item| item["pane"] == pane)?["terminal"]
        .as_str()
        .filter(|terminal| !terminal.is_empty() && !terminal.contains('/'))?;
    Some(json!({
        "pane": pane, "direction": "right", "mod": NAME,
        "props": {"source": {"space": space, "tab": tab, "terminal": terminal}},
    }))
}

pub(super) fn open_split() -> Result<i32, CliError> {
    let status = app_command(&["status"])?;
    let layout = app_command(&["ls"])?;
    let args = split_args(&status, &layout)
        .ok_or_else(|| CliError::invalid("請先聚焦 Herdr App 內的本機終端窗格，再執行此命令。"))?;
    let result = app_command(&["do", "pane.split", &args.to_string()])?;
    let pane = result["pane"]
        .as_str()
        .ok_or_else(|| install_error("HERDR_APP_UNAVAILABLE", "Herdr App 未確認新窗格。"))?;
    println!("已在右側開啟 agent-proc 服務：{pane}");
    Ok(0)
}

pub(super) fn install(force: bool, json_output: bool) -> Result<i32, CliError> {
    let mods = app_home()?.join("mods");
    let destination = mods.join(NAME);
    let _lock = installation_lock(&mods.join(".agent-proc-services.lock"))?;
    let mut changes = Vec::new();
    for (name, bytes) in FILES {
        let path = destination.join(name);
        let original = read_optional(&path)?;
        if original.as_deref() == Some(bytes) {
            continue;
        }
        if original.is_some() && !force {
            return Err(install_error(
                "MOD_CONFLICT",
                format!(
                    "{} 內容不同；若要備份並更新，請加上 --force。",
                    path.display()
                ),
            ));
        }
        changes.push((path, bytes, original));
    }

    let mut backups = Vec::new();
    // 先備份所有待取代的檔案，再逐一以同目錄的原子寫入更新。
    for (path, _, original) in &changes {
        if let Some(original) = original {
            backups.push((path, backup(path, original)?));
        }
    }
    for (path, bytes, original) in &changes {
        if read_optional(path)?.as_deref() != original.as_deref() {
            return Err(install_error(
                "MOD_CONFLICT",
                "Mod 檔案在安裝期間已變更，請重跑安裝。",
            ));
        }
        atomic_write(path, bytes)?;
    }
    if json_output {
        let backups: Vec<_> = backups
            .iter()
            .map(|(path, backup)| json!({"path": path, "backup": backup}))
            .collect();
        let status = if changes.is_empty() {
            "unchanged"
        } else {
            "installed"
        };
        println!(
            "{}",
            json!({
                "name": NAME, "path": destination, "status": status,
                "open_command": OPEN_COMMAND, "backups": backups,
            })
        );
    } else {
        let status = if changes.is_empty() {
            "已是相同版本"
        } else {
            "已安裝"
        };
        println!("{status}：{}", destination.display());
        for (path, backup) in backups {
            println!("已備份 {} 至 {}", path.display(), backup.display());
        }
        println!("開啟面板：{OPEN_COMMAND}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_targets_only_the_focused_local_terminal() {
        let mut status = json!({"space": "space", "tab": "tab", "focused_pane": "p1"});
        let mut layout = json!({"spaces": [{
            "id": "space", "active": true, "machine": null,
            "tabs": [{"id": "tab", "active": true, "terminals": [{"pane": "p1", "terminal": "t1"}]}],
        }]});
        assert_eq!(
            split_args(&status, &layout),
            Some(json!({
                "pane": "p1", "direction": "right", "mod": NAME,
                "props": {"source": {"space": "space", "tab": "tab", "terminal": "t1"}},
            }))
        );
        status["focused_pane"] = json!("mod-pane");
        assert!(split_args(&status, &layout).is_none());
        status["focused_pane"] = json!("p1");
        layout["spaces"][0]["machine"] = json!("remote");
        assert!(split_args(&status, &layout).is_none());
    }
}
