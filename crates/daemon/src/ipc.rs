//! 受限於目前使用者的本機 IPC 與版本化訊息框架。

#[cfg(any(windows, target_os = "macos"))]
use std::fs;
use std::io::{self, Read, Write};
#[cfg(any(windows, target_os = "macos"))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use agent_proc_core::protocol::{Request, RequestHandler, Response};
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 3;
pub const MAX_FRAME: usize = 1024 * 1024;
pub const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// 停止監督後等待進行中請求的上限；涵蓋同鍵等待、readiness 等待與停止序列。
pub const SHUTDOWN_DRAIN: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub state_dir: PathBuf,
    pub address: String,
    #[cfg(unix)]
    pub socket: PathBuf,
}

impl Endpoint {
    /// 注入 state 與 runtime 根目錄，避免依賴呼叫端的工作目錄。
    pub fn new(state_dir: PathBuf, runtime_dir: Option<PathBuf>) -> io::Result<Self> {
        if !state_dir.is_absolute() || runtime_dir.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPC 目錄必須是絕對路徑",
            ));
        }
        #[cfg(unix)]
        {
            #[allow(unused_mut)]
            let mut parent = runtime_dir
                .unwrap_or_else(|| state_dir.clone())
                .join("agent-proc-ipc");
            #[allow(unused_mut)]
            let mut socket = parent.join("daemon.sock");
            // macOS sockaddr_un.sun_path 只有 104 bytes（含結尾 NUL）。
            #[cfg(target_os = "macos")]
            if socket.as_os_str().as_encoded_bytes().len() >= 104 {
                use std::os::unix::fs::MetadataExt;
                let uid = fs::metadata(&state_dir)
                    .map(|m| m.uid())
                    .unwrap_or_else(|_| unsafe { getuid() });
                parent = PathBuf::from(format!(
                    "/tmp/agent-proc-{uid}-{:016x}",
                    path_hash(&state_dir)
                ));
                socket = parent.join("daemon.sock");
            }
            if socket.as_os_str().as_encoded_bytes().len() >= 104 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Unix socket 路徑過長",
                ));
            }
            Ok(Self {
                state_dir,
                address: socket.to_string_lossy().into_owned(),
                socket,
            })
        }
        #[cfg(windows)]
        {
            let _ = runtime_dir;
            let address = format!(r"\\.\pipe\agent-proc-{:016x}", path_hash(&state_dir));
            Ok(Self { state_dir, address })
        }
    }

    pub fn for_user() -> io::Result<Self> {
        let state = if let Some(value) = std::env::var_os("AGENT_PROC_STATE_DIR") {
            PathBuf::from(value)
        } else {
            #[cfg(windows)]
            {
                PathBuf::from(
                    std::env::var_os("LOCALAPPDATA").ok_or_else(|| missing("LOCALAPPDATA"))?,
                )
                .join("agent-proc")
            }
            #[cfg(target_os = "macos")]
            {
                PathBuf::from(std::env::var_os("HOME").ok_or_else(|| missing("HOME"))?)
                    .join("Library/Application Support/agent-proc")
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                let root = std::env::var_os("XDG_STATE_HOME")
                    .map(PathBuf::from)
                    .map(Ok)
                    .unwrap_or_else(|| {
                        std::env::var_os("HOME")
                            .map(PathBuf::from)
                            .ok_or_else(|| missing("HOME"))
                            .map(|home| home.join(".local/state"))
                    })?;
                root.join("agent-proc")
            }
        };
        let runtime = std::env::var_os("AGENT_PROC_RUNTIME_DIR").map(PathBuf::from);
        #[cfg(target_os = "linux")]
        let runtime = runtime.or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|path| path.is_dir())
        });
        Self::new(state, runtime)
    }
}

fn missing(name: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("缺少 {name} 環境變數"))
}

#[cfg(any(windows, target_os = "macos"))]
fn path_hash(path: &Path) -> u64 {
    // 固定演算法，避免重新編譯或 Rust 版本更新改變既有端點名稱。
    path.as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn getuid() -> u32;
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    Hello { version: u32 },
    Welcome { version: u32 },
    Request { request: Request },
    Reply { response: Response },
    Error { code: String, message: String },
}

pub fn send(stream: &mut impl Write, message: &Message) -> io::Result<()> {
    let data = serde_json::to_vec(message).map_err(io::Error::other)?;
    if data.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC 訊息過長"));
    }
    stream.write_all(&(data.len() as u32).to_be_bytes())?;
    stream.write_all(&data)?;
    stream.flush()
}

pub fn receive(stream: &mut impl Read) -> io::Result<Message> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC 訊息長度無效",
        ));
    }
    let mut data = vec![0; length];
    stream.read_exact(&mut data)?;
    serde_json::from_slice(&data).map_err(io::Error::other)
}

pub fn call(endpoint: &Endpoint, version: u32, request: Request) -> io::Result<Response> {
    // 外部端點即使接收連線但不回應，client 也必須有界結束。
    let timeout = if matches!(request, Request::Stop(_)) {
        // 同鍵等待最多 10 秒；平台 grace 與清理複驗亦有各自的有界等待。
        Duration::from_secs(30)
    } else if let Request::Ensure(ensure) = &request {
        use agent_proc_core::protocol::SurfacePreference;
        let herdr = match ensure.surface {
            SurfacePreference::Managed => Duration::ZERO,
            SurfacePreference::Auto if ensure.ci => Duration::ZERO,
            _ => {
                agent_proc_surface_herdr::HERDR_LAUNCH_TIMEOUT
                    + agent_proc_surface_herdr::HERDR_IDENTITY_CONFIRM_TIMEOUT
            }
        };
        Duration::from_millis(agent_proc_core::protocol::DEFAULT_READINESS_TIMEOUT_MS)
            + IO_TIMEOUT
            + Duration::from_secs(2)
            + herdr
    } else {
        IO_TIMEOUT + Duration::from_millis(500)
    };
    let endpoint = endpoint.clone();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = sender.send(call_inner(&endpoint, version, request, timeout));
    });
    receiver
        .recv_timeout(timeout)
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC 回應逾時"))?
}

fn call_inner(
    endpoint: &Endpoint,
    version: u32,
    request: Request,
    timeout: Duration,
) -> io::Result<Response> {
    let mut stream = connect(endpoint)?;
    #[cfg(unix)]
    stream.set_read_timeout(Some(timeout))?;
    #[cfg(windows)]
    let _ = timeout; // Windows 同步 named pipe 由外層有界等待。
    send(&mut stream, &Message::Hello { version })?;
    match receive(&mut stream)? {
        Message::Welcome { version: server } if server == version => {}
        Message::Error { code, message } => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{code}: {message}"),
            ));
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC 版本握手無效",
            ));
        }
    }
    let stop_preview = matches!(&request, Request::Stop(stop) if stop.dry_run);
    send(&mut stream, &Message::Request { request })?;
    match receive(&mut stream)? {
        Message::Reply { mut response } => {
            // 通用 ScopeSummary 不從 wire 還原授權；只為本次成功的停止預覽恢復顯示。
            if stop_preview && let Response::Stop(preview) = &mut response {
                preview.scope.herdr_stop_verified = preview.dry_run
                    && preview.scope.host_surface == "herdr"
                    && preview.scope.surface_status
                        == agent_proc_core::types::SurfaceStatus::Active
                    && preview.pane_candidate.is_some()
                    && preview.error.is_none()
                    && preview.unstoppable_reason.is_none()
                    && preview.cleanup.attempts == 0
                    && !preview.cleanup.complete;
            }
            Ok(response)
        }
        Message::Error { code, message } => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{code}: {message}"),
        )),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "IPC 回應無效")),
    }
}

#[cfg(unix)]
pub type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
pub type Stream = fs::File;

#[cfg(unix)]
pub fn connect(endpoint: &Endpoint) -> io::Result<Stream> {
    let stream = Stream::connect(&endpoint.socket)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(stream)
}

#[cfg(windows)]
pub fn connect(endpoint: &Endpoint) -> io::Result<Stream> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_GENERIC_READ, FILE_GENERIC_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
    let name: Vec<u16> = std::ffi::OsStr::new(&endpoint.address)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let until = Instant::now() + IO_TIMEOUT;
    loop {
        // SAFETY: name 為 NUL 結尾；成功時將 handle 唯一交由 File 管理。
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            return Ok(unsafe { fs::File::from_raw_handle(handle) });
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(231) || Instant::now() >= until {
            return Err(error);
        }
        unsafe {
            WaitNamedPipeW(name.as_ptr(), 50);
        }
    }
}

/// 首個回合先確認版本，否則絕不執行命令。
pub fn serve_connection(stream: &mut Stream, handler: &dyn RequestHandler) -> io::Result<bool> {
    serve_connection_as(stream, handler, PROTOCOL_VERSION)
}

/// 以指定協定版本服務單一連線；正式 daemon 一律使用 `PROTOCOL_VERSION`，其他版本僅供相容性測試模擬舊 daemon。
pub fn serve_connection_as(
    stream: &mut Stream,
    handler: &dyn RequestHandler,
    protocol: u32,
) -> io::Result<bool> {
    serve_connection_while(stream, handler, protocol, &AtomicBool::new(false))
}

/// `stopping` 為 true 時仍回應 Ping／Status／Shutdown，但拒絕業務請求，
/// 讓停止監督期間只收尾既有請求、不開始新的啟動或停止。
pub(crate) fn serve_connection_while(
    stream: &mut Stream,
    handler: &dyn RequestHandler,
    protocol: u32,
    stopping: &AtomicBool,
) -> io::Result<bool> {
    let Message::Hello { version } = receive(stream)? else {
        send(
            stream,
            &Message::Error {
                code: "INVALID_REQUEST".into(),
                message: "第一則訊息必須交換版本".into(),
            },
        )?;
        return Ok(false);
    };
    if version != protocol {
        send(
            stream,
            &Message::Error {
                code: "PROTOCOL_VERSION_MISMATCH".into(),
                message: format!("client 版本 {version}；daemon 版本 {protocol}"),
            },
        )?;
        return Ok(false);
    }
    send(stream, &Message::Welcome { version: protocol })?;
    let Message::Request { request } = receive(stream)? else {
        send(
            stream,
            &Message::Error {
                code: "INVALID_REQUEST".into(),
                message: "預期 IPC 請求".into(),
            },
        )?;
        return Ok(false);
    };
    let (response, shutdown) = match request {
        Request::Ping => (Response::Pong, false),
        Request::Status => (
            Response::Status {
                pid: std::process::id(),
                protocol_version: protocol,
                herdr_reconcile_interval_seconds: handler.herdr_reconcile_interval_seconds(),
            },
            false,
        ),
        Request::Shutdown => (Response::Shutdown, true),
        _ if stopping.load(Ordering::SeqCst) => {
            send(
                stream,
                &Message::Error {
                    code: "DAEMON_STOPPING".into(),
                    message: "daemon 正在停止監督，未執行此請求；請稍後重試".into(),
                },
            )?;
            return Ok(false);
        }
        business => (handler.handle(business), false),
    };
    send(stream, &Message::Reply { response })?;
    Ok(shutdown)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn framing_rejects_oversize_before_allocation() {
        let bytes = ((MAX_FRAME + 1) as u32).to_be_bytes();
        assert_eq!(
            receive(&mut bytes.as_slice()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
    #[test]
    fn framing_roundtrip() {
        let mut bytes = Vec::new();
        send(
            &mut bytes,
            &Message::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert!(matches!(
            receive(&mut bytes.as_slice()).unwrap(),
            Message::Hello {
                version: PROTOCOL_VERSION
            }
        ));
    }
}
