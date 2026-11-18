//! daemon 端點所有權、單一實例與請求迴圈。

use std::fs;
use std::io;
#[cfg(unix)]
use std::io::{Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Instant;

use agent_proc_core::protocol::{Request, RequestHandler, Response};

use crate::ipc::{self, Endpoint};

pub enum BindResult {
    Acquired(Listener),
    AlreadyRunning,
}

pub struct Listener {
    endpoint: Endpoint,
    #[cfg(unix)]
    socket: std::os::unix::net::UnixListener,
    #[cfg(unix)]
    _lock: fs::File,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(windows)]
    pipe: fs::File,
}

fn occupied() -> io::Error {
    io::Error::new(io::ErrorKind::AddrInUse, "IPC 端點被其他程序占用")
}

fn existing(endpoint: &Endpoint) -> io::Result<BindResult> {
    match ipc::call(endpoint, ipc::PROTOCOL_VERSION, Request::Ping) {
        Ok(Response::Pong) => Ok(BindResult::AlreadyRunning),
        _ => Err(occupied()),
    }
}

impl Listener {
    pub fn bind(endpoint: Endpoint) -> io::Result<BindResult> {
        #[cfg(unix)]
        {
            bind_unix(endpoint)
        }
        #[cfg(windows)]
        {
            bind_windows(endpoint)
        }
    }

    pub fn run(self, handler: Arc<dyn RequestHandler>) -> io::Result<()> {
        self.run_as_protocol(handler, ipc::PROTOCOL_VERSION)
    }

    /// 僅供相容性測試模擬舊版 daemon 的握手版本；正式入口一律使用 `run`。
    ///
    /// 每條連線由獨立執行緒處理，慢 ensure／stop 只佔用自己的連線，不同 ServiceKey
    /// 的序列化由 handler 的同鍵臨界區負責。收到 Shutdown 後先回應，再拒絕新的業務
    /// 請求並等待進行中的請求完成（上限 `SHUTDOWN_DRAIN`），避免中斷啟動或停止流程。
    #[doc(hidden)]
    pub fn run_as_protocol(
        mut self,
        handler: Arc<dyn RequestHandler>,
        protocol: u32,
    ) -> io::Result<()> {
        handler.clone().start_background();
        struct BackgroundGuard(Arc<dyn RequestHandler>);
        impl Drop for BackgroundGuard {
            fn drop(&mut self) {
                self.0.stop_background();
            }
        }
        let _background = BackgroundGuard(handler.clone());
        let shared = Arc::new(Shared {
            endpoint: self.endpoint.clone(),
            stopping: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            deadline: OnceLock::new(),
        });
        loop {
            let connection = self.accept()?;
            if shared.should_exit() {
                return Ok(());
            }
            match connection {
                Connection::Owned(mut stream) => {
                    #[cfg(unix)]
                    if stream
                        .set_read_timeout(Some(ipc::IO_TIMEOUT))
                        .and_then(|()| stream.set_write_timeout(Some(ipc::IO_TIMEOUT)))
                        .is_err()
                    {
                        // 對端已關閉時 macOS 的 setsockopt 可能回 EINVAL；只丟棄此連線。
                        continue;
                    }
                    let handler = handler.clone();
                    let shared = shared.clone();
                    shared.active.fetch_add(1, Ordering::SeqCst);
                    thread::spawn(move || {
                        let shutdown = serve(&mut stream, handler.as_ref(), protocol, &shared);
                        drop(stream);
                        shared.finish(shutdown);
                    });
                }
                #[cfg(windows)]
                Connection::Inline => {
                    use std::os::windows::io::{AsRawHandle, FromRawHandle};
                    let raw = self.pipe.as_raw_handle();
                    // SAFETY: 只借用 Listener 持有的 handle；ManuallyDrop 不會將其二次關閉。
                    let mut stream =
                        std::mem::ManuallyDrop::new(unsafe { fs::File::from_raw_handle(raw) });
                    shared.active.fetch_add(1, Ordering::SeqCst);
                    let shutdown = serve(&mut stream, handler.as_ref(), protocol, &shared);
                    shared.finish(shutdown);
                    // 此 instance 已中斷連線、尚未重新等待，喚醒連線無法送達，需在此直接檢查。
                    if shared.should_exit() {
                        return Ok(());
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    fn accept(&mut self) -> io::Result<Connection> {
        let (stream, _) = self.socket.accept()?;
        Ok(Connection::Owned(stream))
    }

    /// 等待 client 連線；成功後先建立下一個等待中的 instance，再交出已連線的 instance，
    /// 確保 pipe 名稱不會在交接空檔消失而讓其他 client 誤啟動第二個 daemon。
    #[cfg(windows)]
    fn accept(&mut self) -> io::Result<Connection> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED;
        use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, DisconnectNamedPipe};
        loop {
            let raw = self.pipe.as_raw_handle();
            // SAFETY: pipe 在 Listener 存活期間有效，連線為同步模式。
            if unsafe { ConnectNamedPipe(raw, std::ptr::null_mut()) } == 0
                && io::Error::last_os_error().raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32)
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(232) {
                    // client 在 accept 前離開，不可讓孤立連線終止 daemon。
                    unsafe {
                        DisconnectNamedPipe(raw);
                    }
                    continue;
                }
                return Err(error);
            }
            return Ok(match create_instance(&self.endpoint.address, false) {
                Ok(next) => Connection::Owned(std::mem::replace(&mut self.pipe, next)),
                Err(error) => {
                    // 無法建立新 instance 時退回同步處理，daemon 仍持續服務。
                    eprintln!("無法建立新的 IPC 連線 instance，改為逐一處理：{error}");
                    Connection::Inline
                }
            });
        }
    }
}

enum Connection {
    Owned(ipc::Stream),
    /// 直接使用 Listener 持有的 instance 處理，完成後中斷連線再重用。
    #[cfg(windows)]
    Inline,
}

/// 連線執行緒與 accept 迴圈共用的停止狀態。
struct Shared {
    endpoint: Endpoint,
    stopping: AtomicBool,
    active: AtomicUsize,
    deadline: OnceLock<Instant>,
}

impl Shared {
    fn should_exit(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
            && (self.active.load(Ordering::SeqCst) == 0
                || self
                    .deadline
                    .get()
                    .is_some_and(|deadline| Instant::now() >= *deadline))
    }

    fn finish(self: &Arc<Self>, shutdown: bool) {
        if shutdown && !self.stopping.swap(true, Ordering::SeqCst) {
            let _ = self.deadline.set(Instant::now() + ipc::SHUTDOWN_DRAIN);
            // 收尾逾時後仍喚醒 accept 迴圈，不無限等待卡住的連線。
            let endpoint = self.endpoint.clone();
            thread::spawn(move || {
                thread::sleep(ipc::SHUTDOWN_DRAIN);
                wake(&endpoint);
            });
        }
        if self.active.fetch_sub(1, Ordering::SeqCst) == 1 && self.stopping.load(Ordering::SeqCst) {
            wake(&self.endpoint);
        }
    }
}

/// 以一條空連線喚醒阻塞在 accept 的迴圈，讓它重新檢查是否該結束。
fn wake(endpoint: &Endpoint) {
    let _ = ipc::connect(endpoint);
}

fn serve(
    stream: &mut ipc::Stream,
    handler: &dyn RequestHandler,
    protocol: u32,
    shared: &Shared,
) -> bool {
    let response = ipc::serve_connection_while(stream, handler, protocol, &shared.stopping);
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::FlushFileBuffers;
        use windows_sys::Win32::System::Pipes::DisconnectNamedPipe;
        // DisconnectNamedPipe 會丟棄尚未讀取的回應，先等待 client 讀完。
        // SAFETY: handle 在本次連線期間有效。
        unsafe {
            if response.is_ok() {
                FlushFileBuffers(stream.as_raw_handle());
            }
            DisconnectNamedPipe(stream.as_raw_handle());
        }
    }
    response.unwrap_or(false)
}

#[cfg(unix)]
fn secure_directory(path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if !path.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)?;
    }
    let metadata = fs::symlink_metadata(path)?;
    // SAFETY: getuid 無參數且無副作用。
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != unsafe { getuid() }
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "IPC 目錄須由目前使用者擁有且權限為 0700",
        ));
    }
    Ok(())
}

#[cfg(unix)]
unsafe extern "C" {
    fn getuid() -> u32;
}

#[cfg(unix)]
fn bind_unix(endpoint: Endpoint) -> io::Result<BindResult> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    secure_directory(&endpoint.state_dir)?;
    secure_directory(endpoint.socket.parent().expect("socket 有父目錄"))?;
    let lock_path = endpoint.state_dir.join("daemon.lock");
    let mut lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        // lock 檔內容記錄既有 socket 的身分，開啟時不可清空。
        .truncate(false)
        .mode(0o600)
        .open(lock_path)?;
    if lock.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "IPC lock 權限須為 0600",
        ));
    }
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return existing(&endpoint),
        Err(error) => return Err(io::Error::other(error)),
    }
    let mut marker = String::new();
    lock.read_to_string(&mut marker)?;
    if let Ok(meta) = fs::symlink_metadata(&endpoint.socket) {
        if !meta.file_type().is_socket() {
            return Err(occupied());
        }
        if ipc::connect(&endpoint).is_ok() {
            return existing(&endpoint);
        }
        let previous = format!("{}:{}", meta.dev(), meta.ino());
        if marker.trim() != previous {
            return Err(occupied());
        }
        fs::remove_file(&endpoint.socket)?;
    }
    let socket = std::os::unix::net::UnixListener::bind(&endpoint.socket)?;
    fs::set_permissions(&endpoint.socket, fs::Permissions::from_mode(0o600))?;
    let meta = fs::symlink_metadata(&endpoint.socket)?;
    let identity = (meta.dev(), meta.ino());
    lock.set_len(0)?;
    lock.seek(SeekFrom::Start(0))?;
    write!(lock, "{}:{}", identity.0, identity.1)?;
    lock.sync_all()?;
    Ok(BindResult::Acquired(Listener {
        endpoint,
        socket,
        _lock: lock,
        identity,
    }))
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        if fs::symlink_metadata(&self.endpoint.socket)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity)
        {
            let _ = fs::remove_file(&self.endpoint.socket);
        }
    }
}

#[cfg(windows)]
fn bind_windows(endpoint: Endpoint) -> io::Result<BindResult> {
    match create_instance(&endpoint.address, true) {
        Ok(pipe) => Ok(BindResult::Acquired(Listener { endpoint, pipe })),
        Err(error) if matches!(error.raw_os_error(), Some(5 | 231)) => existing(&endpoint),
        Err(error) => Err(error),
    }
}

/// 建立 pipe instance；所有 instance 的存取模式、型別、instance 上限與逾時必須一致，
/// 僅首個 instance 帶 FILE_FLAG_FIRST_PIPE_INSTANCE 以保證單一 daemon。
#[cfg(windows)]
fn create_instance(address: &str, first: bool) -> io::Result<fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::{
        Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    let descriptor_string: Vec<u16> = format!("D:P(A;;GA;;;{})(A;;GA;;;SY)", current_user_sid()?)
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let name: Vec<u16> = address.encode_utf16().chain(Some(0)).collect();
    let first_flag = if first {
        FILE_FLAG_FIRST_PIPE_INSTANCE
    } else {
        0
    };
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: SDDL 字串及輸出指標有效；descriptor 由 LocalFree 釋放。
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor_string.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: 傳入 NUL 結尾的 pipe 名稱與有效安全描述元，首實例獨占建立。
    let raw = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | first_flag,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            &attributes,
        )
    };
    let error = io::Error::last_os_error();
    // SAFETY: 安全描述元不再被建立 API 使用。
    unsafe {
        LocalFree(descriptor);
    }
    if raw == INVALID_HANDLE_VALUE {
        return Err(error);
    }
    // SAFETY: CreateNamedPipeW 成功交付唯一有效 handle。
    Ok(unsafe { fs::File::from_raw_handle(raw) })
}

#[cfg(windows)]
fn current_user_sid() -> io::Result<String> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    // SAFETY: 查詢目前程序的權杖；成功時在函式結束前關閉 handle。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = (|| {
        let mut size = 0;
        // SAFETY: 第一次呼叫只查詢所需緩衝區大小。
        unsafe {
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut size);
        }
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        // SAFETY: buffer 具備 TOKEN_USER 對齊與足夠長度。
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        let mut sid = std::ptr::null_mut();
        // SAFETY: user.User.Sid 指向權杖資訊緩衝區內的有效 SID。
        if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let length = unsafe { (0..).take_while(|&index| *sid.add(index) != 0).count() };
        let text =
            std::ffi::OsString::from_wide(unsafe { std::slice::from_raw_parts(sid, length) })
                .to_string_lossy()
                .into_owned();
        // SAFETY: sid 由 ConvertSidToStringSidW 分配。
        unsafe {
            LocalFree(sid.cast());
        }
        Ok(text)
    })();
    // SAFETY: token 由 OpenProcessToken 成功建立。
    unsafe {
        CloseHandle(token);
    }
    result
}
