use std::io;
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use agent_proc_daemon::ipc::{self, Endpoint, Operation, ResultKind};
use agent_proc_daemon::server::{BindResult, Listener};
use serde_json::{Value, json};

const START_TIMEOUT: Duration = Duration::from_secs(5);

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let json_output = args.iter().any(|arg| arg == "--json");
    if let Err(error) = execute(&args, json_output) {
        if json_output {
            let code = if error.to_string().contains("PROTOCOL_VERSION_MISMATCH") {
                "PROTOCOL_VERSION_MISMATCH"
            } else if error.kind() == io::ErrorKind::AddrInUse {
                "ENDPOINT_OCCUPIED"
            } else {
                "DAEMON_UNAVAILABLE"
            };
            println!(
                "{}",
                json!({"error": {"code": code, "message": error.to_string()}})
            );
        } else {
            eprintln!("agent-proc: {error}");
        }
        std::process::exit(1);
    }
}

fn execute(args: &[String], json_output: bool) -> io::Result<()> {
    if args == ["--help"] || args == ["-h"] {
        println!("用法：agent-proc daemon start|stop|status [--json]");
        return Ok(());
    }
    let [daemon, command, options @ ..] = args else {
        return Err(invalid("預期 daemon start|stop|status"));
    };
    if daemon != "daemon"
        || options.iter().any(|option| option != "--json")
        || (command == "run" && !options.is_empty())
    {
        return Err(invalid("預期 daemon start|stop|status [--json]"));
    }
    let endpoint = Endpoint::for_user()?;
    match command.as_str() {
        "run" => match Listener::bind(endpoint)? {
            BindResult::Acquired(listener) => listener.run(),
            BindResult::AlreadyRunning => Ok(()),
        },
        "status" => {
            let status = query(&endpoint)?;
            output(status_document(&endpoint, status), json_output);
            Ok(())
        }
        "start" => {
            let status = start(&endpoint)?;
            output(status_document(&endpoint, Some(status)), json_output);
            Ok(())
        }
        "stop" => {
            if query(&endpoint)?.is_some() {
                ipc::call(&endpoint, ipc::PROTOCOL_VERSION, Operation::Shutdown)?;
                let deadline = Instant::now() + START_TIMEOUT;
                while query(&endpoint)?.is_some() {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "daemon 停止逾時"));
                    }
                    thread::sleep(Duration::from_millis(30));
                }
            }
            output(status_document(&endpoint, None), json_output);
            Ok(())
        }
        _ => Err(invalid("未知的 daemon 子命令")),
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn query(endpoint: &Endpoint) -> io::Result<Option<u32>> {
    match ipc::call(endpoint, ipc::PROTOCOL_VERSION, Operation::Status) {
        Ok(ResultKind::Status { pid, .. }) => Ok(Some(pid)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
        _ => Err(invalid("daemon 回傳非預期狀態")),
    }
}

fn start(endpoint: &Endpoint) -> io::Result<u32> {
    let initial = query(endpoint).map_err(|error| {
        if error.to_string().contains("PROTOCOL_VERSION_MISMATCH") {
            error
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
fn start_windows(endpoint: &Endpoint, executable: &std::path::Path) -> io::Result<u32> {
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
        // SAFETY: 所有字串 NUL 結尾，命令列在此呼叫中可寫；不繼承任何呼叫端 handle。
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
            // SAFETY: 只停止這次 CreateProcessW 所建立的子程序。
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

fn status_document(endpoint: &Endpoint, pid: Option<u32>) -> Value {
    json!({ "running": pid.is_some(), "pid": pid, "endpoint": endpoint.address,
        "version": ipc::PROTOCOL_VERSION, "state_directory": endpoint.state_dir })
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
