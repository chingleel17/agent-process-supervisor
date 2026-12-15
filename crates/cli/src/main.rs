use std::io::{self, Write};
use std::path::Path;
#[cfg(not(windows))]
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use agent_proc_core::error::ErrorCode;
use agent_proc_core::evidence::Evidence;
use agent_proc_core::project::{OsProjectFileSystem, ProjectResolver};
use agent_proc_core::protocol::{
    CallerSource, DEFAULT_LOG_BYTES, DEFAULT_LOG_LINES, DEFAULT_READINESS_TIMEOUT_MS,
    DiscoverRequest, EnsureRequest, HerdrTarget, InspectRequest, LaunchMode, LaunchRequestSummary,
    ListRequest, LogSource, LogsRequest, Request, RequestHandler, ResolvePendingRequest, Response,
    ScopeTarget, StopRequest, SurfacePreference, SurfacesRequest,
};
use agent_proc_core::redact::redact_text;
use agent_proc_core::types::{ExecutionDomain, Ownership, ProcessStatus, ScopeId, ScopeSummary};
use agent_proc_daemon::ipc::{self, Endpoint};
use agent_proc_daemon::server::{BindResult, Listener};
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

mod doctor;
mod foreground;
mod herdr_mod;
mod init;

const START_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LOG_BYTES: usize = 128 * 1024;
const MAX_LOG_LINES: usize = 10_000;
const FOLLOW_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug)]
struct CliError {
    code: String,
    message: String,
    existing: Option<Box<agent_proc_core::types::ScopeSummary>>,
    requested: Option<Box<LaunchRequestSummary>>,
}

impl CliError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: "INVALID_REQUEST".into(),
            message: message.into(),
            existing: None,
            requested: None,
        }
    }
}

impl From<io::Error> for CliError {
    fn from(error: io::Error) -> Self {
        let code = if error.to_string().contains("PROTOCOL_VERSION_MISMATCH") {
            "PROTOCOL_VERSION_MISMATCH"
        } else if error.kind() == io::ErrorKind::AddrInUse {
            "ENDPOINT_OCCUPIED"
        } else {
            "DAEMON_UNAVAILABLE"
        };
        Self {
            code: code.into(),
            message: error.to_string(),
            existing: None,
            requested: None,
        }
    }
}

impl From<agent_proc_core::error::CoreError> for CliError {
    fn from(error: agent_proc_core::error::CoreError) -> Self {
        Self {
            code: code_name(error.code),
            message: error.message,
            existing: None,
            requested: None,
        }
    }
}

fn code_name(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .expect("錯誤碼可序列化")
        .as_str()
        .expect("錯誤碼為字串")
        .to_owned()
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Help,
    ModHelp,
    ModOpenSplit,
    ModInstall {
        force: bool,
    },
    Daemon {
        command: String,
    },
    Launch {
        mode: LaunchMode,
        name: String,
        project: Option<String>,
        domain: String,
        cwd: Option<String>,
        port: Option<u16>,
        surface: SurfacePreference,
        create_workspace: bool,
        session: Option<String>,
        herdr_session: Option<String>,
        foreground: bool,
        argv: Vec<String>,
    },
    Run(Vec<String>),
    List {
        project: Option<String>,
        all: bool,
        refresh: bool,
        history: bool,
    },
    Discover {
        project: String,
    },
    Surfaces,
    Doctor,
    Inspect {
        scope: String,
        project: Option<String>,
        domain: String,
        refresh: bool,
    },
    Logs {
        scope: String,
        project: Option<String>,
        domain: String,
        lines: usize,
        bytes: usize,
        follow: bool,
        since: Option<String>,
    },
    Stop {
        scope: String,
        project: Option<String>,
        domain: String,
        dry_run: bool,
    },
    PendingResolve {
        scope_id: String,
    },
}

#[derive(Debug)]
struct Parsed {
    action: Action,
    json_output: bool,
}

fn parse(args: &[String]) -> Result<Parsed, CliError> {
    let Some(command) = args.first() else {
        return Err(CliError::invalid("缺少命令"));
    };
    if command == "--help" || command == "-h" {
        if args[1..]
            .iter()
            .any(|arg| matches!(arg.as_str(), "--foreground" | "-f"))
        {
            return Err(CliError::invalid(
                "--foreground／-f 僅供 ensure 與 start 使用",
            ));
        }
        return Ok(Parsed {
            action: Action::Help,
            json_output: false,
        });
    }
    if command == "mod" {
        return herdr_mod::parse(&args[1..]);
    }
    if command == "pending" {
        if args.get(1).map(String::as_str) != Some("resolve") {
            return Err(CliError::invalid(
                "預期 pending resolve <scope_id> --acknowledge-duplicate-risk [--json]",
            ));
        }
        let scope_id = args
            .get(2)
            .filter(|id| !id.is_empty() && !id.starts_with('-'))
            .ok_or_else(|| CliError::invalid("缺少精確 scope_id"))?;
        if !is_scope_id(scope_id) {
            return Err(CliError::invalid("pending resolve 僅接受精確 scope_id"));
        }
        if args[3..]
            .iter()
            .any(|arg| arg != "--acknowledge-duplicate-risk" && arg != "--json")
            || args[3..]
                .iter()
                .filter(|arg| *arg == "--acknowledge-duplicate-risk")
                .count()
                != 1
            || args[3..].iter().filter(|arg| *arg == "--json").count() > 1
        {
            return Err(CliError::invalid(
                "必須明確指定 --acknowledge-duplicate-risk，且只接受 --json",
            ));
        }
        return Ok(Parsed {
            action: Action::PendingResolve {
                scope_id: scope_id.clone(),
            },
            json_output: args[3..].iter().any(|arg| arg == "--json"),
        });
    }
    if matches!(command.as_str(), "discover" | "surfaces" | "doctor") {
        if matches!(&args[1..], [help] if help == "--help" || help == "-h") {
            return Ok(Parsed {
                action: Action::Help,
                json_output: false,
            });
        }
        let mut project = None;
        let mut json_output = false;
        let mut options = args[1..].iter();
        while let Some(option) = options.next() {
            match option.as_str() {
                "--json" if !json_output => json_output = true,
                "--project" if command == "discover" && project.is_none() => {
                    project = Some(
                        options
                            .next()
                            .filter(|path| !path.is_empty() && !path.starts_with("--"))
                            .ok_or_else(|| CliError::invalid("--project 缺少路徑"))?
                            .clone(),
                    );
                }
                _ => return Err(CliError::invalid("此命令不支援所指定的選項")),
            }
        }
        let action = if command == "discover" {
            Action::Discover {
                project: project
                    .ok_or_else(|| CliError::invalid("discover 需要 --project <path>"))?,
            }
        } else if command == "doctor" {
            Action::Doctor
        } else {
            Action::Surfaces
        };
        return Ok(Parsed {
            action,
            json_output,
        });
    }
    let (options, argv) = if let Some(index) = args.iter().position(|arg| arg == "--") {
        (&args[1..index], Some(args[index + 1..].to_vec()))
    } else {
        (&args[1..], None)
    };
    let requires_argv = matches!(command.as_str(), "ensure" | "start" | "run");
    if requires_argv && argv.as_ref().is_none_or(Vec::is_empty) {
        return Err(CliError::invalid("啟動命令需要 -- 與其後的 argv"));
    }
    if !requires_argv && argv.is_some() {
        return Err(CliError::invalid("此命令不接受 -- 後的 argv"));
    }
    let mut name = None;
    let mut project = None;
    let mut domain = "local".to_owned();
    let mut cwd = None;
    let mut port = None;
    let mut surface = SurfacePreference::Auto;
    let mut create_workspace = true;
    let mut session = None;
    let mut herdr_session = None;
    let mut all = false;
    let mut history = false;
    let mut refresh = false;
    let mut lines = DEFAULT_LOG_LINES;
    let mut bytes = DEFAULT_LOG_BYTES;
    let mut follow = false;
    let mut foreground = false;
    let mut since = None;
    let mut json_output = false;
    let mut dry_run = false;
    let mut index = 0;
    while index < options.len() {
        let option = options[index].as_str();
        if !option.starts_with('-') {
            if name.replace(option.to_owned()).is_some() {
                return Err(CliError::invalid("多餘的位置參數"));
            }
            index += 1;
            continue;
        }
        let takes_value = matches!(
            option,
            "--project"
                | "--domain"
                | "--cwd"
                | "--port"
                | "--surface"
                | "--session"
                | "--herdr-session"
                | "--lines"
                | "--bytes"
                | "--since"
        );
        let value = if takes_value {
            index += 1;
            Some(
                options
                    .get(index)
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(|| CliError::invalid(format!("{option} 缺少值")))?
                    .as_str(),
            )
        } else {
            None
        };
        match option {
            "--project" => project = value.map(str::to_owned),
            "--domain" => domain = value.expect("已驗證值").to_owned(),
            "--cwd" => cwd = value.map(str::to_owned),
            "--port" => {
                port = Some(
                    value
                        .expect("已驗證值")
                        .parse::<u16>()
                        .map_err(|_| CliError::invalid("--port 必須是有效埠號"))?,
                )
            }
            "--surface" => {
                surface = match value.expect("已驗證值") {
                    "auto" => SurfacePreference::Auto,
                    "managed" => SurfacePreference::Managed,
                    "herdr" => SurfacePreference::Herdr,
                    _ => return Err(CliError::invalid("--surface 須為 auto、managed 或 herdr")),
                }
            }
            "--no-create-workspace" => create_workspace = false,
            "--session" => session = value.map(str::to_owned),
            "--herdr-session" => {
                let name = value.expect("已驗證值");
                validate_herdr_session(name)?;
                herdr_session = Some(name.to_owned());
            }
            "--all" => all = true,
            "--history" => history = true,
            "--refresh" => refresh = true,
            "--lines" => {
                lines = value
                    .expect("已驗證值")
                    .parse()
                    .map_err(|_| CliError::invalid("--lines 必須是整數"))?
            }
            "--bytes" => {
                bytes = value
                    .expect("已驗證值")
                    .parse()
                    .map_err(|_| CliError::invalid("--bytes 必須是整數"))?
            }
            "--since" => since = value.map(str::to_owned),
            "--follow" => follow = true,
            "--foreground" | "-f" => foreground = true,
            "--json" => json_output = true,
            "--dry-run" => dry_run = true,
            "--stop-on-session-end" => {
                return Err(CliError::invalid(
                    "不支援自動停止旗標 --stop-on-session-end",
                ));
            }
            _ => return Err(CliError::invalid(format!("未知旗標：{option}"))),
        }
        index += 1;
    }
    let has_launch_options = cwd.is_some()
        || port.is_some()
        || surface != SurfacePreference::Auto
        || !create_workspace
        || session.is_some()
        || herdr_session.is_some();
    if foreground {
        if !matches!(command.as_str(), "ensure" | "start") {
            return Err(CliError::invalid(
                "--foreground／-f 僅供 ensure 與 start 使用",
            ));
        }
        if json_output {
            return Err(CliError::invalid("--foreground／-f 不可與 --json 併用"));
        }
    }
    if command != "logs" && (follow || since.is_some()) {
        return Err(CliError::invalid("--follow 與 --since 僅供 logs 使用"));
    }
    if command != "list" && history {
        return Err(CliError::invalid("--history 僅供 list 使用"));
    }
    if dry_run && command != "stop" {
        return Err(CliError::invalid("此命令不支援 --dry-run"));
    }
    let action = match command.as_str() {
        "ensure" | "start"
            if !all && !refresh && lines == DEFAULT_LOG_LINES && bytes == DEFAULT_LOG_BYTES =>
        {
            Action::Launch {
                mode: if command == "ensure" {
                    LaunchMode::Ensure
                } else {
                    LaunchMode::Start
                },
                name: name.ok_or_else(|| CliError::invalid("缺少服務名稱"))?,
                project,
                domain,
                cwd,
                port,
                surface,
                create_workspace,
                session,
                herdr_session,
                foreground,
                argv: argv.expect("已驗證 argv"),
            }
        }
        "run"
            if name.is_none()
                && project.is_none()
                && domain == "local"
                && !has_launch_options
                && !all
                && !refresh =>
        {
            Action::Run(argv.expect("已驗證 argv"))
        }
        "list"
            if name.is_none()
                && domain == "local"
                && !has_launch_options
                && lines == DEFAULT_LOG_LINES
                && bytes == DEFAULT_LOG_BYTES =>
        {
            if all && project.is_some() {
                return Err(CliError::invalid("--all 與 --project 互斥"));
            }
            Action::List {
                project,
                all,
                refresh,
                history,
            }
        }
        "inspect"
            if !all
                && !has_launch_options
                && lines == DEFAULT_LOG_LINES
                && bytes == DEFAULT_LOG_BYTES =>
        {
            Action::Inspect {
                scope: name.ok_or_else(|| CliError::invalid("缺少 scope"))?,
                project,
                domain,
                refresh,
            }
        }
        "stop"
            if !all
                && !refresh
                && !has_launch_options
                && lines == DEFAULT_LOG_LINES
                && bytes == DEFAULT_LOG_BYTES =>
        {
            Action::Stop {
                scope: name.ok_or_else(|| CliError::invalid("缺少 scope"))?,
                project,
                domain,
                dry_run,
            }
        }
        "logs" if !all && !refresh && !has_launch_options => {
            if lines == 0 || lines > MAX_LOG_LINES || bytes == 0 || bytes > MAX_LOG_BYTES {
                return Err(CliError::invalid("日誌行數或位元組數超出上限"));
            }
            Action::Logs {
                scope: name.ok_or_else(|| CliError::invalid("缺少 scope"))?,
                project,
                domain,
                lines,
                bytes,
                follow,
                since,
            }
        }
        "daemon"
            if project.is_none()
                && domain == "local"
                && !has_launch_options
                && !all
                && !refresh
                && lines == DEFAULT_LOG_LINES
                && bytes == DEFAULT_LOG_BYTES =>
        {
            let command = name.ok_or_else(|| CliError::invalid("缺少 daemon 子命令"))?;
            if !matches!(command.as_str(), "run" | "start" | "stop" | "status")
                || (command == "run" && json_output)
            {
                return Err(CliError::invalid("預期 daemon start|stop|status [--json]"));
            }
            Action::Daemon { command }
        }
        _ => return Err(CliError::invalid("未知命令或此命令不支援所指定的選項")),
    };
    Ok(Parsed {
        action,
        json_output,
    })
}

fn validate_herdr_session(name: &str) -> Result<(), CliError> {
    if name.is_empty()
        || name.len() > 64
        || matches!(name, "." | "..")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(CliError::invalid(
            "--herdr-session 須為 1–64 位元組，僅含英數字、點、底線或連字號，且不得為 . 或 ..",
        ));
    }
    Ok(())
}

fn herdr_target(
    explicit: Option<String>,
    socket: Option<String>,
    session: Option<String>,
) -> HerdrTarget {
    match explicit {
        Some(name) if name == "default" => HerdrTarget::Default,
        Some(name) => HerdrTarget::Session(name),
        None => match (socket, session) {
            (Some(path), _) => HerdrTarget::Endpoint(path),
            (None, Some(name)) if name != "default" => HerdrTarget::Session(name),
            _ => HerdrTarget::Default,
        },
    }
}

fn caller_herdr_target(explicit: Option<String>) -> HerdrTarget {
    herdr_target(
        explicit,
        std::env::var("HERDR_SOCKET_PATH").ok(),
        std::env::var("HERDR_SESSION").ok(),
    )
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("init") {
        std::process::exit(init::run(&args[1..]));
    }
    // Windows Job handle 持有程序：必須在一般命令解析之前處理。
    #[cfg(windows)]
    if args.first().map(String::as_str) == Some(agent_proc_daemon::platform::JOB_HOLDER_COMMAND) {
        // 與 daemon 相同的 state 目錄推導；無法取得時不寫證明，backend 會保守維持 UNKNOWN。
        let markers = Endpoint::for_user()
            .ok()
            .map(|endpoint| agent_proc_daemon::platform::job_exit_directory(&endpoint.state_dir));
        if let Err(error) =
            agent_proc_platform_windows::job_backend::run_holder(&args[1..], markers.as_deref())
        {
            eprintln!("agent-proc: Job 持有程序失敗：{error}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    // `--` 之後的字串屬於子程序，不得誤認為 CLI 的 --json。
    let json_output = args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json");
    match parse(&args).and_then(execute) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            let message = redact_text(&error.message);
            if json_output {
                let mut diagnostic =
                    json!({"code": error.code, "message": message, "existing": error.existing});
                if let Some(requested) = error.requested {
                    diagnostic["requested"] = json!(requested);
                }
                println!("{}", json!({"error": diagnostic}));
            } else {
                let mut notices = io::stderr().lock();
                let _ = writeln!(notices, "agent-proc [{}]: {}", error.code, message);
                if let Some(requested) = &error.requested {
                    if let Some(existing) = &error.existing {
                        let _ =
                            writeln!(notices, "既有服務：{}", terminal_text(&existing.scope_id.0));
                    }
                    let _ = writeln!(
                        notices,
                        "本次請求（{}）：{}",
                        enum_name(&requested.mode),
                        terminal_text(&requested.argv_redacted.join(" "))
                    );
                }
            }
            std::process::exit(1);
        }
    }
}

fn execute(parsed: Parsed) -> Result<i32, CliError> {
    let json_output = parsed.json_output;
    match parsed.action {
        Action::Help => {
            println!(
                "查詢：inspect <scope> [--refresh] [--json]；logs <scope> [--lines <n>] [--bytes <n>] [--follow]；daemon start|status|stop [--json]"
            );
            println!(
                "ensure／start 可加 --foreground／-f 持續顯示日誌並在中斷時停止服務；不可與 --json 併用，Agent 與腳本不應使用。"
            );
            println!(
                "唯讀診斷：discover --project <path> [--json]；surfaces [--json]；doctor [--json]"
            );
            println!(
                "日誌保留：daemon 啟動時同時設定 AGENT_PROC_STOPPED_LOG_MAX_AGE_DAYS 與 AGENT_PROC_STOPPED_LOG_MAX_TOTAL_BYTES（正整數），才啟用已停止日誌清除；AGENT_PROC_LOG_WARN_BYTES 只控制 list 提示（預設 100 MiB）。"
            );
            println!(
                "用法：agent-proc ensure|start <name> [--surface auto|managed|herdr] [--session <agent-label>] [--herdr-session <name>] [選項] -- <argv...>；run -- <argv...>；list [--project <path> | --all] [--history] [--refresh] [--json]；inspect <scope>；logs <scope> [--follow] [--since <time>]；stop <scope> [--project <path>] [--domain <domain>] [--dry-run] [--json]；pending resolve <scope_id> --acknowledge-duplicate-risk [--json]；daemon start|stop|status\nHerdr 日誌：--follow 為可能漏行或重複的 best-effort 追蹤；--since 不支援。\nHerdr 目標：--herdr-session > HERDR_SOCKET_PATH > HERDR_SESSION > default；CI 變數已設定時 auto 預設 managed。\n安裝 Skill：agent-proc init [--global | --project <path>] --platform opencode,claudecode,agents [--dry-run] [--force] [--json]\ninit 詳細說明：agent-proc init --help"
            );
            println!(
                "Herdr App Mod：agent-proc mod install [--force] [--json]；agent-proc mod open --split"
            );
            Ok(0)
        }
        Action::ModHelp => {
            println!("{}", herdr_mod::HELP);
            Ok(0)
        }
        Action::ModInstall { force } => herdr_mod::install(force, json_output),
        Action::ModOpenSplit => herdr_mod::open_split(),
        Action::Run(argv) => {
            #[cfg(windows)]
            let status = agent_proc_platform_windows::command_resolution::run_foreground(
                &argv[0],
                &argv[1..],
            );
            #[cfg(not(windows))]
            let status = Command::new(&argv[0]).args(&argv[1..]).status();
            let status =
                status.map_err(|error| CliError::invalid(format!("無法執行前景命令：{error}")))?;
            Ok(status.code().unwrap_or(1))
        }
        Action::Daemon { command } => daemon_command(&command, json_output),
        Action::Doctor => doctor::run(json_output),
        Action::Logs {
            scope,
            project,
            domain,
            lines,
            bytes,
            follow,
            since,
        } if follow || since.is_some() => {
            if follow && json_output {
                return Err(CliError::invalid("logs --follow 不支援 --json"));
            }
            let resolver = ProjectResolver::new(OsProjectFileSystem);
            let target = target(&resolver, &scope, project.as_deref(), &domain)?;
            let endpoint = Endpoint::for_user()?;
            start(&endpoint)?;
            let detail = ipc::call(
                &endpoint,
                ipc::PROTOCOL_VERSION,
                Request::Inspect(InspectRequest {
                    target: target.clone(),
                    refresh: false,
                    skip_readiness: false,
                }),
            )?;
            let Response::Inspect(detail) = detail else {
                return render(detail, json_output, ListOptions::default());
            };
            if let Some(_since) = since {
                return Err(CliError::invalid(
                    if detail.summary.host_surface == "herdr" {
                        "Herdr pane 日誌不支援 --since"
                    } else {
                        "此日誌來源尚未支援 --since"
                    },
                ));
            }
            if detail.summary.host_surface != "herdr" {
                return follow_managed_logs(
                    &endpoint,
                    LogsRequest {
                        target: ScopeTarget::Id {
                            scope_id: detail.summary.scope_id,
                        },
                        max_lines: lines,
                        max_bytes: bytes,
                        after_offset: None,
                        follow: true,
                    },
                    &mut io::stdout().lock(),
                );
            }
            eprintln!("Herdr pane 日誌 best-effort 追蹤；快照可能漏行或重複");
            let request = LogsRequest {
                target,
                max_lines: lines,
                max_bytes: bytes,
                after_offset: None,
                follow: false,
            };
            follow_logs(
                || {
                    ipc::call(
                        &endpoint,
                        ipc::PROTOCOL_VERSION,
                        Request::Logs(request.clone()),
                    )
                    .map_err(CliError::from)
                },
                || true,
                &mut io::stdout().lock(),
            )
        }
        action => {
            let resolver = ProjectResolver::new(OsProjectFileSystem);
            let foreground = matches!(
                &action,
                Action::Launch {
                    foreground: true,
                    ..
                }
            );
            let mut list_options = match &action {
                Action::List { history, all, .. } => ListOptions {
                    history: *history,
                    all: *all,
                    project: None,
                },
                _ => ListOptions::default(),
            };
            let request = match action {
                Action::Launch {
                    mode,
                    name,
                    project,
                    domain,
                    cwd,
                    port,
                    surface,
                    create_workspace,
                    session,
                    herdr_session,
                    argv,
                    ..
                } => {
                    let resolved = resolver.resolve(
                        project.as_deref().map(Path::new),
                        cwd.as_deref().map(Path::new),
                    )?;
                    Request::Ensure(Box::new(EnsureRequest {
                        project: resolved.project_id,
                        project_root: resolved.project_root.to_string_lossy().into_owned(),
                        domain: ExecutionDomain(domain),
                        service_name: name,
                        argv,
                        cwd: resolved.cwd.to_string_lossy().into_owned(),
                        declared_port: port,
                        surface,
                        create_workspace,
                        session_id: session,
                        ci: std::env::var_os("CI").is_some(),
                        herdr_target: caller_herdr_target(herdr_session),
                        mode,
                        readiness_timeout_ms: DEFAULT_READINESS_TIMEOUT_MS,
                    }))
                }
                Action::List {
                    project,
                    all,
                    refresh,
                    ..
                } => {
                    let project = if all {
                        None
                    } else {
                        let resolved = resolver.resolve(project.as_deref().map(Path::new), None)?;
                        let id = resolved.project_id;
                        list_options.project =
                            Some((id.clone(), resolved.project_root.display().to_string()));
                        Some(id)
                    };
                    Request::List(ListRequest { project, refresh })
                }
                Action::Discover { project } => {
                    let resolved = resolver.resolve(Some(Path::new(&project)), None)?;
                    Request::Discover(DiscoverRequest {
                        project_root: resolved.project_root.to_string_lossy().into_owned(),
                        herdr_target: caller_herdr_target(None),
                    })
                }
                Action::Surfaces => Request::Surfaces(SurfacesRequest {
                    herdr_target: caller_herdr_target(None),
                }),
                Action::Inspect {
                    scope,
                    project,
                    domain,
                    refresh,
                } => Request::Inspect(InspectRequest {
                    target: target(&resolver, &scope, project.as_deref(), domain.as_str())?,
                    refresh,
                    skip_readiness: false,
                }),
                Action::Logs {
                    scope,
                    project,
                    domain,
                    lines,
                    bytes,
                    follow: _,
                    since: _,
                } => Request::Logs(LogsRequest {
                    target: target(&resolver, &scope, project.as_deref(), domain.as_str())?,
                    max_lines: lines,
                    max_bytes: bytes,
                    after_offset: None,
                    follow: false,
                }),
                Action::Stop {
                    scope,
                    project,
                    domain,
                    dry_run,
                } => stop_request(
                    target(&resolver, &scope, project.as_deref(), domain.as_str())?,
                    dry_run,
                ),
                Action::PendingResolve { scope_id } => {
                    Request::ResolvePending(ResolvePendingRequest {
                        scope_id: ScopeId(scope_id),
                        acknowledge_duplicate_risk: true,
                        source: CallerSource::Cli,
                    })
                }
                _ => unreachable!(),
            };
            let endpoint = Endpoint::for_user()?;
            if foreground {
                return foreground::execute(endpoint, request);
            }
            start(&endpoint)?;
            let response = ipc::call(&endpoint, ipc::PROTOCOL_VERSION, request)?;
            render(response, json_output, list_options)
        }
    }
}

fn stop_request(target: ScopeTarget, dry_run: bool) -> Request {
    Request::Stop(StopRequest {
        target,
        dry_run,
        source: CallerSource::Cli,
    })
}

fn ended_status(status: ProcessStatus) -> bool {
    matches!(
        status,
        ProcessStatus::Stopped | ProcessStatus::Failed | ProcessStatus::ReleasedUnverified
    )
}

fn follow_managed_logs(
    endpoint: &Endpoint,
    mut request: LogsRequest,
    output: &mut impl Write,
) -> Result<i32, CliError> {
    let mut last_status_check = Instant::now();
    let mut ended = false;
    // 沿用作業系統的 Ctrl+C 預設行為：只結束此 CLI，不送出停止請求。
    loop {
        if !ended && last_status_check.elapsed() >= Duration::from_secs(1) {
            let response = ipc::call(
                endpoint,
                ipc::PROTOCOL_VERSION,
                Request::Inspect(InspectRequest {
                    target: request.target.clone(),
                    refresh: true,
                    skip_readiness: true,
                }),
            )?;
            let Response::Inspect(detail) = response else {
                return render(response, false, ListOptions::default());
            };
            ended = ended_status(detail.summary.process_status);
            last_status_check = Instant::now();
        }
        let response = ipc::call(
            endpoint,
            ipc::PROTOCOL_VERSION,
            Request::Logs(request.clone()),
        )?;
        let Response::Logs { .. } = response else {
            return render(response, false, ListOptions::default());
        };
        let Some(more) = managed_log_batch(response, &mut request, output, &mut io::stderr())?
        else {
            return Ok(0);
        };
        if ended && !more {
            return Ok(0);
        }
        thread::sleep(FOLLOW_INTERVAL);
    }
}

/// `None` 表示輸出已關閉；`Some(true)` 表示仍有日誌可續讀。
fn managed_log_batch(
    response: Response,
    request: &mut LogsRequest,
    output: &mut impl Write,
    notices: &mut impl Write,
) -> Result<Option<bool>, LogBatchError> {
    let Response::Logs {
        text,
        truncated,
        source,
        next_offset,
        reset,
    } = response
    else {
        return unexpected_reply(response).map_err(LogBatchError::Reply);
    };
    if source == Some(LogSource::Herdr) {
        return Err(LogBatchError::Reply(CliError::invalid(
            "追蹤來源已改變，不繼續讀取",
        )));
    }
    let next_offset = next_offset.ok_or_else(|| {
        LogBatchError::Reply(CliError::invalid(
            "daemon 版本過舊，不支援 managed 日誌追蹤",
        ))
    })?;
    if reset {
        writeln!(notices, "日誌已重設").map_err(LogBatchError::Output)?;
    } else if request.after_offset.is_none() && truncated {
        writeln!(notices, "日誌尾段已截斷").map_err(LogBatchError::Output)?;
    }
    let more = request.after_offset.is_some() && truncated;
    request.after_offset = Some(next_offset);
    request.follow = false;
    Ok(write_follow_output(output, &text)
        .map_err(LogBatchError::Output)?
        .then_some(more))
}

enum LogBatchError {
    Reply(CliError),
    Output(io::Error),
}

impl From<LogBatchError> for CliError {
    fn from(error: LogBatchError) -> Self {
        match error {
            LogBatchError::Reply(error) => error,
            LogBatchError::Output(error) => error.into(),
        }
    }
}

fn unexpected_reply<T>(response: Response) -> Result<T, CliError> {
    if let Response::Error {
        code,
        message,
        existing,
        requested,
    } = response
    {
        return Err(CliError {
            code: code_name(code),
            message,
            existing,
            requested,
        });
    }
    Err(CliError::invalid("daemon 回傳非預期回應"))
}

fn write_follow_output(output: &mut impl Write, text: &str) -> io::Result<bool> {
    match output
        .write_all(text.as_bytes())
        .and_then(|()| output.flush())
    {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(error) => Err(error),
    }
}

/// 每次呼叫使用既有 Logs operation；離線／取消時 client 不再發下一筆請求。
fn follow_logs<F, C, W>(mut fetch: F, mut active: C, output: &mut W) -> Result<i32, CliError>
where
    F: FnMut() -> Result<Response, CliError>,
    C: FnMut() -> bool,
    W: Write,
{
    let mut previous = String::new();
    while active() {
        let response = fetch()?;
        if !herdr_log_batch(response, &mut previous, output, &mut io::stderr())? {
            return Ok(0);
        }
        if active() {
            thread::sleep(FOLLOW_INTERVAL);
        }
    }
    Ok(0)
}

fn herdr_log_batch(
    response: Response,
    previous: &mut String,
    output: &mut impl Write,
    notices: &mut impl Write,
) -> Result<bool, LogBatchError> {
    let Response::Logs {
        text,
        truncated,
        source,
        ..
    } = response
    else {
        return unexpected_reply(response).map_err(LogBatchError::Reply);
    };
    if source != Some(LogSource::Herdr) {
        return Err(LogBatchError::Reply(CliError::invalid(
            "追蹤來源已改變，不繼續讀取",
        )));
    }
    if !write_follow_output(output, follow_delta(previous, &text)).map_err(LogBatchError::Output)? {
        return Ok(false);
    }
    if truncated {
        writeln!(notices, "Herdr pane 快照已截斷，追蹤可能漏行或重複")
            .map_err(LogBatchError::Output)?;
    }
    *previous = text;
    Ok(true)
}

fn follow_delta<'a>(previous: &str, current: &'a str) -> &'a str {
    if previous == current {
        return "";
    }
    current
        .char_indices()
        .map(|(at, _)| at)
        .chain(Some(current.len()))
        .rev()
        .find(|&at| previous.ends_with(&current[..at]))
        .map_or(current, |at| &current[at..])
}

fn target(
    resolver: &ProjectResolver<OsProjectFileSystem>,
    scope: &str,
    project: Option<&str>,
    domain: &str,
) -> Result<ScopeTarget, CliError> {
    // 具識別前綴或 UUID 外形的 scope 視為 ID；其他字串是服務名稱。
    if is_scope_id(scope) {
        Ok(ScopeTarget::Id {
            scope_id: ScopeId(scope.into()),
        })
    } else {
        let resolved = resolver.resolve(project.map(Path::new), None)?;
        Ok(ScopeTarget::Name {
            project: resolved.project_id,
            domain: ExecutionDomain(domain.into()),
            service_name: scope.into(),
        })
    }
}

fn is_scope_id(scope: &str) -> bool {
    let uuid = scope.len() == 36
        && [8, 13, 18, 23]
            .iter()
            .all(|&at| scope.as_bytes()[at] == b'-')
        && scope
            .bytes()
            .enumerate()
            .all(|(at, byte)| [8, 13, 18, 23].contains(&at) || byte.is_ascii_hexdigit());
    scope.starts_with("scope-") || uuid
}

#[derive(Default)]
struct ListOptions {
    history: bool,
    all: bool,
    project: Option<(agent_proc_core::types::ProjectId, String)>,
}

fn render(
    response: Response,
    json_output: bool,
    list_options: ListOptions,
) -> Result<i32, CliError> {
    match response {
        response @ Response::Error { .. } => unexpected_reply(response),
        Response::Ensure(result) => {
            if json_output {
                println!("{}", serde_json::to_string(&result).expect("回應可序列化"));
            } else {
                write_ensure(&mut io::stdout(), &result)?;
            }
            Ok(0)
        }
        Response::ResolvePending(result) => {
            if json_output {
                println!("{}", serde_json::to_string(&result).expect("回應可序列化"));
            } else {
                println!(
                    "{}：pending 已人工解除；原服務可能仍在執行；下次 ensure 可能重複啟動",
                    result.scope_id.0
                );
            }
            Ok(0)
        }
        Response::List { mut scopes } => {
            if !list_options.history {
                scopes.retain(|scope| scope.process_status != ProcessStatus::Stopped);
            }
            if json_output {
                let mut response = json!({"scopes": scopes});
                if let Some((id, root)) = list_options.project {
                    response["project"] = json!({"id": id, "root": root});
                }
                println!("{response}");
            } else {
                list_table(&scopes, list_options.all);
            }
            Ok(0)
        }
        Response::Discover {
            project,
            candidates,
            truncated,
        } => {
            if json_output {
                println!(
                    "{}",
                    json!({"project": project, "candidates": candidates, "truncated": truncated})
                );
            } else {
                println!(
                    "專案 {}：{} 個外部候選（僅供觀測）",
                    terminal_text(&project.0),
                    candidates.len()
                );
                for candidate in candidates {
                    let command = match candidate.argv {
                        Evidence::Present(argv) => terminal_text(&argv.join(" ")),
                        Evidence::Missing(_) => "命令證據不足".into(),
                    };
                    println!(
                        "PID {}  {}  不可停止  {}",
                        candidate.pid,
                        enum_name(&candidate.ownership),
                        command
                    );
                }
                if truncated {
                    println!("候選資料超出輸出上限，清單不完整");
                }
            }
            Ok(0)
        }
        Response::Surfaces { surfaces } => {
            if json_output {
                println!("{}", json!({"surfaces": surfaces}));
            } else {
                for surface in surfaces {
                    let kind = enum_name(&surface.kind).to_ascii_lowercase();
                    let status = if surface.available {
                        "可用"
                    } else {
                        "不可用"
                    };
                    if let Some(reason) = surface.reason {
                        println!("{kind}：{status}（{}）", terminal_text(&reason));
                    } else {
                        println!("{kind}：{status}");
                    }
                }
            }
            Ok(0)
        }
        Response::Inspect(detail) => {
            if json_output {
                println!("{}", serde_json::to_string(&detail).expect("回應可序列化"));
            } else {
                summary(&detail.summary);
                println!(
                    "    cwd {}  root PID {}",
                    detail.cwd.as_deref().unwrap_or("-"),
                    detail
                        .root_pid
                        .map_or_else(|| "-".to_owned(), |pid| pid.to_string()),
                );
                println!("    命令 {}", detail.argv.join(" "));
                for member in &detail.members {
                    println!(
                        "    成員 PID {}  {}",
                        member.pid,
                        member.command.as_deref().unwrap_or("-")
                    );
                }
                if let Some(reason) = &detail.unstoppable_reason {
                    println!("    不可停止原因 {reason}");
                }
            }
            Ok(0)
        }
        Response::Logs {
            text,
            truncated,
            source,
            ..
        } => {
            if json_output {
                println!(
                    "{}",
                    json!({"text": text, "truncated": truncated, "source": source})
                );
            } else {
                print!("{text}");
                if let Some(source) = source {
                    eprintln!(
                        "日誌來源：{}",
                        match source {
                            agent_proc_core::protocol::LogSource::Herdr => "herdr pane",
                            agent_proc_core::protocol::LogSource::Managed => "managed 檔案",
                        }
                    );
                }
                if truncated {
                    eprintln!("日誌已截斷");
                }
            }
            Ok(0)
        }
        Response::Stop(result) => {
            let exit = i32::from(result.error.is_some());
            if json_output {
                println!("{}", serde_json::to_string(&result).expect("回應可序列化"));
            } else {
                write_stop(&mut io::stdout(), &mut io::stderr(), &result)?;
            }
            Ok(exit)
        }
        _ => Err(CliError::invalid("daemon 回傳非預期回應")),
    }
}

fn terminal_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            result.extend(ch.escape_default());
        } else {
            result.push(ch);
        }
    }
    result
}

fn write_ensure(
    output: &mut impl Write,
    result: &agent_proc_core::types::EnsureResponse,
) -> io::Result<()> {
    write_summary(output, &result.scope)?;
    writeln!(
        output,
        "結果：{}{}",
        enum_name(&result.result),
        if result.readiness_pending {
            "（就緒檢查仍在等待）"
        } else {
            ""
        }
    )?;
    if let Some(reason) = &result.surface_fallback_reason {
        writeln!(output, "落點降級：{reason}")?;
    }
    if let Some(warning) = result.scope.persistence_warning() {
        writeln!(
            output,
            "{warning}：登出或外層監督環境結束後，無法保證服務保留。"
        )?;
    }
    if let Some(evidence) = &result.port_conflict {
        writeln!(
            output,
            "占用證據：{} 埠 {}，監聽 PID {}",
            terminal_text(&evidence.execution_domain.0),
            evidence.port,
            evidence.listener_pid
        )?;
    }
    output.flush()
}

fn write_stop(
    output: &mut impl Write,
    notices: &mut impl Write,
    result: &agent_proc_core::protocol::StopResponse,
) -> io::Result<()> {
    write_summary(output, &result.scope)?;
    writeln!(
        output,
        "{}  root PID {}  命令 {}",
        if result.dry_run {
            "停止預覽（未執行）"
        } else {
            "停止結果"
        },
        result
            .root_pid
            .map_or_else(|| "-".into(), |pid| pid.to_string()),
        result.argv.join(" ")
    )?;
    if let Some(pane) = &result.pane_candidate {
        writeln!(output, "    Herdr pane 候選 {pane}")?;
    }
    if let Some(reason) = &result.unstoppable_reason {
        writeln!(output, "    不可停止原因 {reason}")?;
    }
    for member in &result.members {
        writeln!(
            output,
            "    程序 PID {}  {}",
            member.pid,
            member.command.as_deref().unwrap_or("-")
        )?;
    }
    if let Some(error) = &result.error {
        writeln!(
            notices,
            "agent-proc [{}]: {}",
            code_name(error.code),
            error.message
        )?;
    }
    if !result.dry_run {
        writeln!(
            output,
            "清理完整={}；嘗試次數={}；殘留程序={}",
            result.cleanup.complete,
            result.cleanup.attempts,
            result.cleanup.remaining.len()
        )?;
    }
    for message in &result.cleanup.errors {
        writeln!(notices, "    {message}")?;
    }
    output.flush()?;
    notices.flush()
}

fn list_table(scopes: &[ScopeSummary], all: bool) {
    if scopes.is_empty() {
        println!("沒有執行中的服務（加 --history 顯示已停止紀錄）");
        return;
    }
    let headings = [
        "NAME", "STATUS", "READY", "PORT", "SURFACE", "OWNER", "SCOPE", "PROJECT",
    ];
    let columns = headings.len() - usize::from(!all);
    let mut rows = vec![headings.map(str::to_owned)];
    rows.extend(scopes.iter().map(|scope| {
        [
            scope.service_key.service_name.clone(),
            enum_name(&scope.process_status),
            enum_name(&scope.readiness),
            scope
                .actual_port
                .map_or_else(|| "-".into(), |port| port.to_string()),
            scope.host_surface.clone(),
            enum_name(&scope.ownership),
            scope.scope_id.0.clone(),
            scope.service_key.project.0.clone(),
        ]
        .map(|cell| cell.replace(char::is_control, " "))
    }));
    let mut widths = [0; 8];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    for row in rows {
        let mut line = String::new();
        for (index, cell) in row.iter().take(columns).enumerate() {
            line.push_str(cell);
            if index + 1 < columns {
                line.extend(std::iter::repeat_n(' ', widths[index] - cell.width() + 2));
            }
        }
        println!("{line}");
    }
    for scope in scopes {
        if let Some(warning) = scope.log_size_warning {
            println!(
                "注意：{} 執行中的日誌為 {} bytes，已超過提示門檻 {} bytes。",
                terminal_text(&scope.scope_id.0),
                warning.size_bytes,
                warning.threshold_bytes,
            );
        }
    }
}

fn summary(scope: &agent_proc_core::types::ScopeSummary) {
    write_summary(&mut io::stdout(), scope).expect("可寫入服務摘要");
}

fn write_summary(output: &mut impl Write, scope: &ScopeSummary) -> io::Result<()> {
    let port = scope
        .actual_port
        .map_or_else(|| "-".to_owned(), |port| port.to_string());
    let stop = if scope.stoppable() {
        "可停止"
    } else if scope.ownership == Ownership::Observed {
        "外部服務，不可由工具停止"
    } else {
        "不可由工具停止"
    };
    writeln!(
        output,
        "{}  {}  port={}  {}  {}  {}",
        scope.service_key.service_name,
        enum_name(&scope.process_status),
        port,
        enum_name(&scope.ownership),
        stop,
        scope.scope_id.0,
    )?;
    writeln!(
        output,
        "    專案 {}  surface {}  最後驗證 {}",
        scope.service_key.project.0,
        scope.host_surface,
        scope.last_verified.as_deref().unwrap_or("-"),
    )
}

/// 以 JSON 相同的大寫名稱顯示列舉值，讓文字與 JSON 輸出一致。
fn enum_name(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// 組裝失敗時仍讓 daemon 回應 client，避免 client 只看到逾時而不知原因。
struct FailedHandler(String);

impl RequestHandler for FailedHandler {
    fn handle(&self, _request: Request) -> Response {
        Response::error(
            ErrorCode::StartFailed,
            format!("daemon 初始化失敗：{}", self.0),
        )
    }
}

/// daemon 組裝點：以使用者 state 目錄建立協調器與平台相依。
fn daemon_handler(state_dir: &Path) -> Arc<dyn RequestHandler> {
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => return Arc::new(FailedHandler(format!("無法取得執行檔路徑：{error}"))),
    };
    match agent_proc_daemon::platform::build_handler(state_dir, executable) {
        Ok(handler) => handler,
        Err(error) => Arc::new(FailedHandler(error.message)),
    }
}

fn daemon_command(command: &str, json_output: bool) -> Result<i32, CliError> {
    let endpoint = Endpoint::for_user()?;
    match command {
        "run" => {
            agent_proc_daemon::coordinator::reconcile_interval_from_env()?;
            agent_proc_daemon::coordinator::health_interval_from_env()?;
            agent_proc_daemon::platform::validate_log_retention_from_env()?;
            let state_dir = endpoint.state_dir.clone();
            match Listener::bind(endpoint)? {
                BindResult::Acquired(listener) => listener.run(daemon_handler(&state_dir))?,
                BindResult::AlreadyRunning => {}
            }
        }
        "status" => output(
            status_document(&endpoint, query_status(&endpoint)?),
            json_output,
        ),
        "start" => {
            agent_proc_daemon::coordinator::reconcile_interval_from_env()?;
            agent_proc_daemon::coordinator::health_interval_from_env()?;
            start(&endpoint)?;
            output(
                status_document(&endpoint, query_status(&endpoint)?),
                json_output,
            );
        }
        "stop" => {
            if query(&endpoint)?.is_some() {
                ipc::call(&endpoint, ipc::PROTOCOL_VERSION, Request::Shutdown)?;
                // daemon 會先收尾進行中的 ensure／stop，等待上限須涵蓋其收尾時間。
                let deadline = Instant::now() + START_TIMEOUT + ipc::SHUTDOWN_DRAIN;
                // daemon 關閉期間新連線可能被重設或中斷，這正表示 daemon 正在離開。
                let still_running = |endpoint: &Endpoint| match query(endpoint) {
                    Ok(pid) => Ok(pid.is_some()),
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::BrokenPipe
                                | io::ErrorKind::UnexpectedEof
                        ) =>
                    {
                        Ok(true)
                    }
                    Err(error) => Err(error),
                };
                while still_running(&endpoint)? {
                    if Instant::now() >= deadline {
                        return Err(
                            io::Error::new(io::ErrorKind::TimedOut, "daemon 停止逾時").into()
                        );
                    }
                    thread::sleep(Duration::from_millis(30));
                }
            }
            output(status_document(&endpoint, None), json_output);
        }
        _ => unreachable!(),
    }
    Ok(0)
}

fn query(endpoint: &Endpoint) -> io::Result<Option<u32>> {
    query_status(endpoint).map(|result| result.map(|(pid, _, _)| pid))
}

fn query_status(endpoint: &Endpoint) -> io::Result<Option<(u32, u32, u64)>> {
    match ipc::call(endpoint, ipc::PROTOCOL_VERSION, Request::Status) {
        Ok(Response::Status {
            pid,
            protocol_version,
            herdr_reconcile_interval_seconds,
        }) => Ok(Some((
            pid,
            protocol_version,
            herdr_reconcile_interval_seconds,
        ))),
        // NotFound：端點不存在。ConnectionRefused：daemon 被強制終止後殘留的 Unix socket，
        // 沒有程序在監聽。兩者都視為 daemon 未運行；是否能安全接手殘留 socket 由 daemon
        // 啟動時以 lock 檔記錄的 socket 身分判斷，client 不自行刪除。
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "daemon 回傳非預期狀態",
        )),
    }
}

fn is_version_mismatch(error: &io::Error) -> bool {
    error.to_string().contains("PROTOCOL_VERSION_MISMATCH")
}

fn start(endpoint: &Endpoint) -> io::Result<u32> {
    let initial = query(endpoint).map_err(|error| {
        if is_version_mismatch(&error) {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{error}；請用與執行中 daemon 相容的 agent-proc 執行 daemon stop（只停止監督，服務保留）"
                ),
            )
        } else {
            io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("IPC 端點被占用或無法確認：{error}"),
            )
        }
    })?;
    if let Some(pid) = initial {
        return Ok(pid);
    }
    agent_proc_daemon::platform::validate_log_retention_from_env()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.message))?;
    let executable = std::env::current_exe()?;
    #[cfg(windows)]
    return start_windows(endpoint, &executable);
    #[cfg(unix)]
    {
        let mut command = Command::new(executable);
        command
            .args(["daemon", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(std::env::temp_dir());
        use std::os::unix::process::CommandExt;
        // SAFETY: 子程序尚未啟動；setsid 不存取 Rust 狀態。
        unsafe {
            command.pre_exec(|| {
                if setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = command.spawn()?;
        wait_for_ready(endpoint, &mut child)
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn setsid() -> i32;
}

#[cfg(windows)]
fn start_windows(endpoint: &Endpoint, executable: &Path) -> io::Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION,
        STARTUPINFOW, TerminateProcess, WaitForSingleObject,
    };

    let application: Vec<u16> = executable
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut line: Vec<u16> = format!("\"{}\" daemon run", executable.display())
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let directory: Vec<u16> = std::env::temp_dir()
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    let mut spawn = |flags| -> io::Result<OwnedHandle> {
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: 字串 NUL 結尾，命令列可寫；不繼承呼叫端 handle。
        if unsafe {
            CreateProcessW(
                application.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                flags,
                std::ptr::null(),
                directory.as_ptr(),
                &startup,
                &mut info,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: PROCESS_INFORMATION 成功提供兩個獨立 handle。
        unsafe {
            CloseHandle(info.hThread);
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(info.hProcess) })
    };
    let child = match spawn(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(handle) => handle,
        Err(error) if error.raw_os_error() == Some(5) => {
            eprintln!("PERSISTENCE_UNVERIFIED: 外層 Job 不允許 daemon 脫離");
            spawn(CREATE_NO_WINDOW)?
        }
        Err(error) => return Err(error),
    };
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Ok(Some(pid)) = query(endpoint) {
            return Ok(pid);
        }
        // SAFETY: child handle 由此呼叫建立且尚未關閉。
        if unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
            return Err(io::Error::other("daemon 啟動失敗（子程序已退出）"));
        }
        if Instant::now() >= deadline {
            // SAFETY: 只停止這次 CreateProcessW 建立的子程序。
            unsafe {
                TerminateProcess(child.as_raw_handle(), 1);
                WaitForSingleObject(child.as_raw_handle(), 1000);
            }
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "daemon 啟動等待逾時",
            ));
        }
        thread::sleep(Duration::from_millis(30));
    }
}

#[cfg(unix)]
fn wait_for_ready(endpoint: &Endpoint, child: &mut std::process::Child) -> io::Result<u32> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(pid) = query(endpoint).or_else(|error| {
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
            ) {
                Ok(None)
            } else {
                Err(error)
            }
        })? {
            return Ok(pid);
        }
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "daemon 啟動失敗（子程序退出：{status}）"
            )));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "daemon 啟動等待逾時",
            ));
        }
        thread::sleep(Duration::from_millis(30));
    }
}

/// `daemon` 為執行中 daemon 的 PID 與其協定版本；未執行時版本欄位為 client 版本。
fn status_document(endpoint: &Endpoint, daemon: Option<(u32, u32, u64)>) -> Value {
    json!({ "running": daemon.is_some(), "pid": daemon.map(|(pid, _, _)| pid),
        "endpoint": endpoint.address,
        "version": daemon.map_or(ipc::PROTOCOL_VERSION, |(_, version, _)| version),
        "herdr_reconcile_interval_seconds": daemon.map(|(_, _, seconds)| seconds),
        "client_version": ipc::PROTOCOL_VERSION, "state_directory": endpoint.state_dir })
}

fn output(document: Value, json_output: bool) {
    if json_output {
        println!("{document}");
    } else {
        println!(
            "daemon {}（{}）",
            if document["running"] == true {
                "運行中"
            } else {
                "未運行"
            },
            document["endpoint"].as_str().unwrap_or_default()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_words(words: &[&str]) -> Result<Parsed, CliError> {
        parse(
            &words
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn foreground_flag_is_launch_only_and_conflicts_with_json() {
        for command in ["ensure", "start"] {
            for flag in ["--foreground", "-f"] {
                let parsed = parse_words(&[command, "web", flag, "--", "node", "--json"]).unwrap();
                assert!(matches!(
                    parsed.action,
                    Action::Launch {
                        foreground: true,
                        ..
                    }
                ));
                assert!(!parsed.json_output);
                let error =
                    parse_words(&[command, "web", flag, "--json", "--", "node"]).unwrap_err();
                assert_eq!(error.code, "INVALID_REQUEST");
            }
        }
        for args in [
            &["list", "-f"][..],
            &["logs", "web", "--foreground"],
            &["run", "-f", "--", "node"],
            &["daemon", "status", "-f"],
            &["--help", "-f"],
        ] {
            assert_eq!(parse_words(args).unwrap_err().code, "INVALID_REQUEST");
        }
        assert!(matches!(
            parse_words(&["ensure", "web", "--", "node", "-f"])
                .unwrap()
                .action,
            Action::Launch {
                foreground: false,
                ..
            }
        ));
    }

    #[test]
    fn pending_resolve_requires_exact_arguments_and_acknowledgement() {
        let parsed = parse_words(&[
            "pending",
            "resolve",
            "scope-abc",
            "--acknowledge-duplicate-risk",
            "--json",
        ])
        .unwrap();
        assert!(parsed.json_output);
        assert_eq!(
            parsed.action,
            Action::PendingResolve {
                scope_id: "scope-abc".into()
            }
        );
        for args in [
            vec!["pending", "resolve", "scope-abc"],
            vec!["pending", "resolve", "scope-abc", "--json"],
            vec![
                "pending",
                "resolve",
                "scope-abc",
                "--acknowledge-duplicate-risk",
                "other",
            ],
            vec!["pending", "resolve", "--acknowledge-duplicate-risk"],
            vec![
                "pending",
                "resolve",
                "scope-abc",
                "--acknowledge-duplicate-risk",
                "--project",
                "x",
            ],
        ] {
            assert_eq!(parse_words(&args).unwrap_err().code, "INVALID_REQUEST");
        }
    }

    #[test]
    fn launch_preserves_quoted_spaces_and_chinese_paths() {
        let parsed = parse_words(&[
            "ensure",
            "網站",
            "--cwd",
            "D:\\專案 A\\web",
            "--project",
            "D:\\程式 B",
            "--json",
            "--",
            "a b",
            "\"引號\"",
            "--json",
        ])
        .unwrap();
        assert!(parsed.json_output);
        let Action::Launch {
            argv,
            cwd,
            project,
            mode,
            ..
        } = parsed.action
        else {
            panic!("預期 launch");
        };
        assert_eq!(mode, LaunchMode::Ensure);
        assert_eq!(argv, ["a b", "\"引號\"", "--json"]);
        assert_eq!(cwd.as_deref(), Some("D:\\專案 A\\web"));
        assert_eq!(project.as_deref(), Some("D:\\程式 B"));
    }

    #[test]
    fn rejects_missing_delimiter_argv_and_unknown_flags() {
        for args in [
            vec!["ensure", "web", "npm"],
            vec!["start", "web", "--"],
            vec!["run", "--"],
            vec!["ensure", "web", "--bad", "--", "npm"],
            vec!["ensure", "web", "--stop-on-session-end", "--", "npm"],
        ] {
            assert_eq!(parse_words(&args).unwrap_err().code, "INVALID_REQUEST");
        }
        assert!(parse_words(&["ensure", "web", "--", "npm"]).is_ok());
    }

    #[test]
    fn list_project_and_all_are_exclusive() {
        assert_eq!(
            parse_words(&["list", "--project", "a", "--all"])
                .unwrap_err()
                .code,
            "INVALID_REQUEST"
        );
        assert!(matches!(
            parse_words(&["list", "--all"]).unwrap().action,
            Action::List { all: true, .. }
        ));
    }

    #[test]
    fn logs_flags_are_scoped_to_logs_and_since_requires_value() {
        assert!(matches!(
            parse_words(&["logs", "scope-test", "--follow"])
                .unwrap()
                .action,
            Action::Logs {
                follow: true,
                since: None,
                ..
            }
        ));
        assert!(matches!(
            parse_words(&["logs", "scope-test", "--since", "2026-11-17T00:00:00Z"])
                .unwrap()
                .action,
            Action::Logs { since: Some(_), .. }
        ));
        for args in [
            vec!["logs", "scope-test", "--since"],
            vec!["list", "--follow"],
            vec!["ensure", "web", "--follow", "--", "vite"],
        ] {
            assert_eq!(parse_words(&args).unwrap_err().code, "INVALID_REQUEST");
        }
    }

    #[test]
    fn follow_uses_existing_snapshots_without_reprinting_overlap_and_stops_on_cancel() {
        use std::cell::Cell;
        let snapshots = ["前段\n", "前段\n新增\n"];
        let fetches = Cell::new(0);
        let checks = Cell::new(0);
        let mut output = Vec::new();
        let exit = follow_logs(
            || {
                let index = fetches.get();
                fetches.set(index + 1);
                Ok(Response::Logs {
                    text: snapshots[index].into(),
                    truncated: false,
                    source: Some(agent_proc_core::protocol::LogSource::Herdr),
                    next_offset: None,
                    reset: false,
                })
            },
            || {
                let index = checks.get();
                checks.set(index + 1);
                index < 4
            },
            &mut output,
        )
        .unwrap();
        assert_eq!(exit, 0);
        assert_eq!(fetches.get(), 2);
        assert_eq!(String::from_utf8(output).unwrap(), "前段\n新增\n");
        assert_eq!(follow_delta("abc\n", "bc\ndef\n"), "def\n");
    }

    #[test]
    fn follow_rejects_changed_source_and_broken_pipe_ends_client_polling() {
        let mut output = Vec::new();
        let error = follow_logs(
            || {
                Ok(Response::Logs {
                    text: "x".into(),
                    truncated: false,
                    source: Some(agent_proc_core::protocol::LogSource::Managed),
                    next_offset: None,
                    reset: false,
                })
            },
            || true,
            &mut output,
        )
        .unwrap_err();
        assert_eq!(error.code, "INVALID_REQUEST");
        struct ClosedPipe;
        impl Write for ClosedPipe {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut calls = 0;
        let exit = follow_logs(
            || {
                calls += 1;
                Ok(Response::Logs {
                    text: "x".into(),
                    truncated: false,
                    source: Some(agent_proc_core::protocol::LogSource::Herdr),
                    next_offset: None,
                    reset: false,
                })
            },
            || true,
            &mut ClosedPipe,
        )
        .unwrap();
        assert_eq!(exit, 0);
        assert_eq!(calls, 1);
    }
}
