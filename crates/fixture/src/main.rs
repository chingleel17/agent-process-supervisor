use std::env;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::{self, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
static CTRL_BREAK_RECEIVED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[derive(Default)]
struct Options {
    port: Option<u16>,
    ipv6: bool,
    drift: bool,
    readiness_fail: bool,
    delay_secs: u64,
    exit_after_secs: Option<u64>,
    exit_code: i32,
    descendants: u8,
    generation: u8,
    root_exits: bool,
    descendant_listens: bool,
    ignore_stop: bool,
    continuous_output: bool,
    argv: Vec<String>,
}

fn parse_options() -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = match arg.as_str() {
            "--" => {
                options.argv.extend(args);
                break;
            }
            "--port" | "--ip" | "--delay-secs" | "--exit-after-secs" | "--exit-code"
            | "--descendants" | "--generation" => {
                Some(args.next().ok_or_else(|| format!("缺少 {arg} 的值"))?)
            }
            "--drift" => {
                options.drift = true;
                None
            }
            "--readiness-fail" => {
                options.readiness_fail = true;
                None
            }
            "--root-exits" => {
                options.root_exits = true;
                None
            }
            "--descendant-listens" => {
                options.descendant_listens = true;
                None
            }
            "--ignore-stop" => {
                options.ignore_stop = true;
                None
            }
            "--continuous-output" => {
                options.continuous_output = true;
                None
            }
            _ => return Err(format!("未知參數：{arg}")),
        };
        if let Some(value) = value {
            match arg.as_str() {
                "--port" => options.port = Some(parse_value(&arg, &value)?),
                "--ip" => match value.as_str() {
                    "4" => options.ipv6 = false,
                    "6" => options.ipv6 = true,
                    _ => return Err("--ip 只能是 4 或 6".into()),
                },
                "--delay-secs" => options.delay_secs = parse_value(&arg, &value)?,
                "--exit-after-secs" => options.exit_after_secs = Some(parse_value(&arg, &value)?),
                "--exit-code" => options.exit_code = parse_value(&arg, &value)?,
                "--descendants" => options.descendants = parse_value(&arg, &value)?,
                "--generation" => options.generation = parse_value(&arg, &value)?,
                _ => unreachable!(),
            }
        }
    }
    if options.drift && options.port.is_none() {
        return Err("--drift 需要 --port".into());
    }
    if options.root_exits && options.descendants == 0 {
        return Err("--root-exits 需要 --descendants".into());
    }
    if options.descendant_listens && (options.port.is_none() || options.descendants == 0) {
        return Err("--descendant-listens 需要 --port 與 --descendants".into());
    }
    Ok(options)
}

fn parse_value<T: std::str::FromStr>(name: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("{name} 的值無效：{value}"))
}

fn json_string(value: &str) -> String {
    let mut result = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c if c <= '\u{001f}' => result.push_str(&format!("\\u{:04x}", c as u32)),
            c => result.push(c),
        }
    }
    result.push('"');
    result
}

fn mode(options: &Options) -> String {
    let mut modes = Vec::new();
    if options.generation > 0 {
        modes.push("descendant");
    }
    if options.port.is_some() {
        modes.push("listen");
    }
    if options.drift {
        modes.push("drift");
    }
    if options.readiness_fail {
        modes.push("readiness_fail");
    }
    if options.delay_secs > 0 {
        modes.push("delayed");
    }
    if options.exit_after_secs.is_some() {
        modes.push("timed_exit");
    }
    if options.descendants > 0 {
        modes.push("descendants");
    }
    if options.root_exits {
        modes.push("root_exits");
    }
    if options.descendant_listens {
        modes.push("descendant_listens");
    }
    if options.ignore_stop {
        modes.push("ignore_stop");
    }
    if options.continuous_output {
        modes.push("continuous_output");
    }
    if !options.argv.is_empty() {
        modes.push("argv");
    }
    if modes.is_empty() {
        modes.push("idle");
    }
    modes.join(",")
}

fn bind_listener(options: &Options) -> io::Result<Option<TcpListener>> {
    let Some(port) = options.port else {
        return Ok(None);
    };
    let ip = if options.ipv6 {
        IpAddr::V6(Ipv6Addr::LOCALHOST)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    };
    let last = if options.drift {
        port.saturating_add(10)
    } else {
        port
    };
    let mut last_error = None;
    for candidate in port..=last {
        match TcpListener::bind(SocketAddr::new(ip, candidate)) {
            Ok(listener) => {
                listener.set_nonblocking(true)?;
                return Ok(Some(listener));
            }
            Err(error) if options.drift && error.kind() == io::ErrorKind::AddrInUse => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.expect("至少嘗試一個 port"))
}

fn spawn_descendant(options: &Options) -> io::Result<Option<process::Child>> {
    if options.descendants == 0 {
        return Ok(None);
    }
    let mut command = Command::new(env::current_exe()?);
    command
        .args([
            "--descendants",
            &(options.descendants - 1).to_string(),
            "--generation",
            &(options.generation + 1).to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if options.descendant_listens {
        command.args(["--port", &options.port.expect("已驗證 port").to_string()]);
    }
    if options.descendant_listens
        && let Some(seconds) = options.exit_after_secs
    {
        command.args(["--exit-after-secs", &seconds.to_string()]);
    }
    if options.ignore_stop {
        command.arg("--ignore-stop");
    }
    command.spawn().map(Some)
}

#[cfg(unix)]
fn ignore_graceful_stop() -> io::Result<()> {
    // SIG_IGN 可跨 exec 繼承；每一層也會自行設定，避免脫離父程序後失效。
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = libc::SIG_IGN;
    if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0
        || unsafe { libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn ignore_graceful_stop() -> io::Result<()> {
    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    unsafe extern "system" fn handler(event: u32) -> i32 {
        if event == 1 {
            CTRL_BREAK_RECEIVED.store(true, std::sync::atomic::Ordering::Relaxed);
            1
        } else {
            0
        }
    }
    if unsafe { SetConsoleCtrlHandler(Some(handler), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn run(options: Options) -> io::Result<i32> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis();
    if options.ignore_stop {
        ignore_graceful_stop()?;
    }
    if options.delay_secs > 0 {
        thread::sleep(Duration::from_secs(options.delay_secs));
    }
    let listener = if options.descendant_listens {
        None
    } else {
        bind_listener(&options)?
    };
    let actual_port = listener
        .as_ref()
        .map(|listener| listener.local_addr().map(|address| address.port()))
        .transpose()?;
    let argv = options
        .argv
        .iter()
        .map(|arg| json_string(arg))
        .collect::<Vec<_>>()
        .join(",");
    println!(
        "{{\"pid\":{},\"start_timestamp_ms\":{},\"actual_port\":{},\"mode\":{},\"generation\":{},\"argv\":[{}]}}",
        process::id(),
        timestamp,
        actual_port.map_or_else(|| "null".into(), |port| port.to_string()),
        json_string(&mode(&options)),
        options.generation,
        argv
    );
    io::stdout().flush()?;
    let mut child = spawn_descendant(&options)?;
    if options.root_exits && options.generation == 0 {
        return Ok(options.exit_code);
    }
    let start = Instant::now();
    let mut next_output = start;
    loop {
        if let Some(child) = &mut child {
            child.try_wait()?;
        }
        #[cfg(windows)]
        if CTRL_BREAK_RECEIVED.swap(false, std::sync::atomic::Ordering::Relaxed) {
            println!("ctrl_break_received {}", process::id());
            io::stdout().flush()?;
        }
        if let Some(listener) = &listener {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    // Port 探測可能只建立 TCP 連線就關閉，單次連線錯誤不能結束 fixture。
                    let _ = respond(&mut stream, options.readiness_fail);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        if options.continuous_output && Instant::now() >= next_output {
            println!("tick {}", process::id());
            io::stdout().flush()?;
            next_output = Instant::now() + Duration::from_millis(100);
        }
        if options
            .exit_after_secs
            .is_some_and(|seconds| start.elapsed() >= Duration::from_secs(seconds))
        {
            if options.descendant_listens
                && let Some(child) = &mut child
            {
                let _ = child.kill();
                let _ = child.wait();
            }
            return Ok(options.exit_code);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn respond(stream: &mut TcpStream, fail: bool) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(100)))?;
    let mut request = [0; 1024];
    let mut received = 0;
    loop {
        let count = stream.read(&mut request[received..])?;
        if count == 0 {
            // Port 探測只連線就關閉；沒有 HTTP 請求就不寫入回應。
            return Ok(());
        }
        received += count;
        if request[..received].ends_with(b"\r\n\r\n") {
            break;
        }
        if received == request.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "測試請求標頭過長",
            ));
        }
    }
    let response = if fail {
        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .as_slice()
    } else {
        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice()
    };
    stream.write_all(response)?;
    stream.shutdown(Shutdown::Write)
}

fn main() {
    let result =
        parse_options().and_then(|options| run(options).map_err(|error| error.to_string()));
    match result {
        Ok(code) => process::exit(code),
        Err(error) => {
            eprintln!("fixture 錯誤：{error}");
            process::exit(1);
        }
    }
}
