//! POSIX 程序證據；Linux 讀取 /proc，macOS 以 libproc 取得可用欄位。

use agent_proc_core::CoreError;
use agent_proc_core::evidence::{Evidence, MissingReason, ProcessEvidence};
use agent_proc_core::traits::ProcessObserver;
use agent_proc_core::types::{ExecutionDomain, ProcessIdentity};

pub struct PosixObserver;

impl PosixObserver {
    pub fn observe(&self, pid: u32) -> ProcessEvidence {
        platform::observe(pid, true)
    }
}

impl ProcessObserver for PosixObserver {
    fn inspect(
        &self,
        domain: &ExecutionDomain,
        pid: u32,
    ) -> Result<Option<ProcessIdentity>, CoreError> {
        Ok(match platform::start_time(pid) {
            Evidence::Present(start_time) => Some(ProcessIdentity {
                domain: domain.clone(),
                pid,
                start_time,
            }),
            Evidence::Missing(_) => None,
        })
    }

    fn observe(&self, _domain: &ExecutionDomain, pid: u32) -> ProcessEvidence {
        PosixObserver::observe(self, pid)
    }

    fn observe_process(&self, _domain: &ExecutionDomain, pid: u32) -> ProcessEvidence {
        platform::observe(pid, false)
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod inventory_tests {
    use super::*;

    #[test]
    fn inventory_keeps_identity_without_collecting_live_listeners() {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        let pid = std::process::id();
        let domain = ExecutionDomain("local".into());
        let full = PosixObserver.observe(pid);
        assert!(
            matches!(full.listeners, Evidence::Present(ref items) if items.iter().any(|item| item.address == address))
        );
        let brief = PosixObserver.observe_process(&domain, pid);
        assert_eq!(
            brief.listeners,
            Evidence::Missing(MissingReason::Unsupported)
        );
        assert_eq!(brief.argv, full.argv);
        assert_eq!(brief.cwd, full.cwd);
        let identity = PosixObserver.inspect(&domain, pid).unwrap().unwrap();
        assert_eq!(brief.start_time, Evidence::Present(identity.start_time));
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use agent_proc_core::evidence::Listener;
    use std::collections::HashSet;
    use std::fs;
    use std::io;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::path::Path;

    fn reason(error: io::Error) -> MissingReason {
        match error.kind() {
            io::ErrorKind::PermissionDenied => MissingReason::AccessDenied,
            io::ErrorKind::NotFound => MissingReason::ProcessExited,
            _ => MissingReason::Unavailable(error.to_string()),
        }
    }

    fn parse_start_time(stat: &str) -> Evidence<u64> {
        // comm 可含空白及右括號，從最後一個右括號之後才開始分欄。
        let fields = stat.rsplit_once(')').map(|(_, suffix)| suffix);
        if fields.is_some_and(|suffix| matches!(suffix.split_whitespace().next(), Some("Z" | "X")))
        {
            // /proc 仍保留殭屍 PID 與 starttime，但它已不是存活的服務程序。
            return Evidence::Missing(MissingReason::ProcessExited);
        }
        fields
            .and_then(|suffix| suffix.split_whitespace().nth(19))
            .and_then(|value| value.parse().ok())
            .map_or_else(
                || Evidence::Missing(MissingReason::Unavailable("stat starttime 格式錯誤".into())),
                Evidence::Present,
            )
    }

    pub(super) fn start_time(pid: u32) -> Evidence<u64> {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => parse_start_time(&stat),
            Err(error) => Evidence::Missing(reason(error)),
        }
    }

    fn argv(pid: u32) -> Evidence<Vec<String>> {
        match fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(bytes) if bytes.is_empty() => Evidence::Missing(MissingReason::Unavailable(
                "cmdline 空白或程序已退出".into(),
            )),
            Ok(bytes) => Evidence::Present(
                bytes
                    .split(|byte| *byte == 0)
                    .filter(|arg| !arg.is_empty())
                    .map(|arg| String::from_utf8_lossy(arg).into_owned())
                    .collect(),
            ),
            Err(error) => Evidence::Missing(reason(error)),
        }
    }

    fn socket_address(value: &str, ipv6: bool) -> Option<SocketAddr> {
        let (address, port) = value.split_once(':')?;
        let port = u16::from_str_radix(port, 16).ok()?;
        if ipv6 {
            let raw = (0..4)
                .map(|index| {
                    let word =
                        u32::from_str_radix(address.get(index * 8..index * 8 + 8)?, 16).ok()?;
                    Some(word.to_le_bytes())
                })
                .collect::<Option<Vec<_>>>()?;
            Some(SocketAddr::from((
                Ipv6Addr::from(<[u8; 16]>::try_from(raw.concat()).ok()?),
                port,
            )))
        } else {
            let raw = u32::from_str_radix(address, 16).ok()?;
            Some(SocketAddr::from((Ipv4Addr::from(raw.to_le_bytes()), port)))
        }
    }

    fn listeners(pid: u32) -> Evidence<Vec<Listener>> {
        let mut inodes = HashSet::new();
        let fds = match fs::read_dir(format!("/proc/{pid}/fd")) {
            Ok(fds) => fds,
            Err(error) => return Evidence::Missing(reason(error)),
        };
        for fd in fds {
            let fd = match fd {
                Ok(fd) => fd,
                Err(error) => return Evidence::Missing(reason(error)),
            };
            match fs::read_link(fd.path()) {
                Ok(target) => {
                    if let Some(inode) = target
                        .to_string_lossy()
                        .strip_prefix("socket:[")
                        .and_then(|s| s.strip_suffix(']'))
                    {
                        inodes.insert(inode.to_owned());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Evidence::Missing(reason(error)),
            }
        }
        let mut found = Vec::new();
        for (file, ipv6) in [("tcp", false), ("tcp6", true)] {
            let table = match fs::read_to_string(format!("/proc/{pid}/net/{file}")) {
                Ok(table) => table,
                Err(error) => return Evidence::Missing(reason(error)),
            };
            for line in table.lines().skip(1) {
                let fields = line.split_whitespace().collect::<Vec<_>>();
                if fields.len() < 10 {
                    return Evidence::Missing(MissingReason::Unavailable("TCP 表格式錯誤".into()));
                }
                if fields[3] == "0A" && inodes.contains(fields[9]) {
                    match socket_address(fields[1], ipv6) {
                        Some(address) => found.push(Listener { pid, address }),
                        None => {
                            return Evidence::Missing(MissingReason::Unavailable(
                                "TCP 位址格式錯誤".into(),
                            ));
                        }
                    }
                }
            }
        }
        Evidence::Present(found)
    }

    pub fn observe(pid: u32, include_listeners: bool) -> ProcessEvidence {
        ProcessEvidence {
            pid: Evidence::Present(pid),
            start_time: start_time(pid),
            argv: argv(pid),
            cwd: match fs::read_link(Path::new(&format!("/proc/{pid}/cwd"))) {
                Ok(path) => Evidence::Present(path.to_string_lossy().into_owned()),
                Err(error) => Evidence::Missing(reason(error)),
            },
            listeners: if include_listeners {
                listeners(pid)
            } else {
                Evidence::Missing(MissingReason::Unsupported)
            },
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn parses_ipv4_and_ipv6_proc_addresses() {
            assert_eq!(socket_address("0100007F:1435", false).unwrap().port(), 5173);
            assert_eq!(
                socket_address("00000000000000000000000001000000:1435", true)
                    .unwrap()
                    .ip()
                    .to_string(),
                "::1"
            );
        }

        #[test]
        fn zombie_and_dead_proc_stat_are_not_live_process_identity() {
            let stat = |state| {
                let mut fields = vec!["0"; 20];
                fields[0] = state;
                fields[19] = "456";
                format!("123 (shell ) with spaces) {}", fields.join(" "))
            };
            assert_eq!(parse_start_time(&stat("S")), Evidence::Present(456));
            for state in ["Z", "X"] {
                assert_eq!(
                    parse_start_time(&stat(state)),
                    Evidence::Missing(MissingReason::ProcessExited)
                );
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use agent_proc_core::evidence::Listener;
    use std::ffi::{c_int, c_void};
    use std::io;
    use std::mem::size_of;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::ptr;

    // 來源：Apple XNU bsd/sys/proc_info.h、bsd/sys/sysctl.h。
    const KERN_PROCARGS2: c_int = 49;
    const PROC_PIDLISTFDS: c_int = 1;
    const PROC_PIDTBSDINFO: c_int = 3;
    /// LP64 的 sizeof(struct proc_bsdinfo)，最後欄位為 pbi_start_tvusec。
    const PROC_BSDINFO_SIZE: usize = 136;
    /// bsd/sys/proc.h 的 SZOMB。
    const SZOMB: u32 = 5;
    const PROC_PIDFDSOCKETINFO: c_int = 3;
    const PROX_FDTYPE_SOCKET: u32 = 2;
    const SOCKINFO_TCP: c_int = 2;
    const TSI_S_LISTEN: c_int = 1;
    const INI_IPV4: u8 = 1;
    const INI_IPV6: u8 = 2;
    const MAX_FD_BYTES: usize = 1024 * 1024;

    // XNU proc_info.h 的 in_sockinfo：兩種位址共用 16 位元組 union，
    // IPv4 位址位於 in4in6_addr 最後四個位元組。
    #[repr(C)]
    #[derive(Clone, Copy)]
    union InAddress {
        bytes: [u8; 16],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V6Fields {
        hop_limit: u8,
        checksum: c_int,
        interface: u16,
        hops: i16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct InSockInfo {
        foreign_port: c_int,
        local_port: c_int,
        generation: u64,
        flags: u32,
        flow: u32,
        version: u8,
        ttl: u8,
        reserved: u32,
        foreign_address: InAddress,
        local_address: InAddress,
        v4_tos: u8,
        v6: V6Fields,
    }

    // 來源：Apple XNU bsd/sys/proc_info.h 的 tcp_sockinfo 與 socket_info.soi_proto。
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct TcpSockInfo {
        ip: InSockInfo,
        state: c_int,
        timers: [c_int; 4],
        mss: c_int,
        flags: u32,
        reserved: u32,
        control_block: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union SocketProtocol {
        tcp: TcpSockInfo,
        ip: InSockInfo,
        // 其餘 union 分支可能更大；只讀取 TCP 前綴，不以此型別的大小配置輸出。
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockBufInfo {
        count: u32,
        high_water: u32,
        memory_count: u32,
        memory_max: u32,
        low_water: u32,
        flags: i16,
        timeout: i16,
    }

    // 來源：Apple XNU bsd/sys/proc_info.h 的 proc_fileinfo、socket_info、socket_fdinfo。
    // libc 0.2.191 沒有 socket_fdinfo；這只描述到 TCP union 的可讀前綴。
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ProcFileInfo {
        open_flags: u32,
        status: u32,
        offset: i64,
        file_type: c_int,
        guard_flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SocketInfo {
        stat: libc::vinfo_stat,
        socket: u64,
        control_block: u64,
        socket_type: c_int,
        protocol: c_int,
        family: c_int,
        options: i16,
        linger: i16,
        state: i16,
        queue_length: i16,
        incomplete_queue_length: i16,
        queue_limit: i16,
        timeout: i16,
        error: u16,
        out_of_band: u32,
        receive: SockBufInfo,
        send: SockBufInfo,
        kind: c_int,
        reserved: u32,
        detail: SocketProtocol,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SocketFdPrefix {
        file: ProcFileInfo,
        socket: SocketInfo,
    }

    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            size: c_int,
        ) -> c_int;
        fn proc_pidfdinfo(
            pid: c_int,
            fd: c_int,
            flavor: c_int,
            buffer: *mut c_void,
            size: c_int,
        ) -> c_int;
    }

    fn reason(error: io::Error) -> MissingReason {
        match error.raw_os_error() {
            Some(libc::EPERM | libc::EACCES) => MissingReason::AccessDenied,
            Some(libc::ESRCH | libc::ENOENT) => MissingReason::ProcessExited,
            _ => MissingReason::Unavailable(error.to_string()),
        }
    }

    fn parse_argv(bytes: &[u8]) -> Result<Vec<String>, MissingReason> {
        let (count, rest) = bytes
            .split_at_checked(size_of::<c_int>())
            .ok_or_else(|| MissingReason::Unavailable("KERN_PROCARGS2 未包含 argc".into()))?;
        let argc = c_int::from_ne_bytes(count.try_into().unwrap());
        if argc <= 0 || argc as usize > rest.len() {
            return Err(MissingReason::Unavailable(
                "KERN_PROCARGS2 argc 無效".into(),
            ));
        }
        let path_end = rest
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| MissingReason::Unavailable("KERN_PROCARGS2 執行檔路徑不完整".into()))?;
        let mut rest = &rest[path_end + 1..];
        while rest.first() == Some(&0) {
            rest = &rest[1..];
        }
        let mut args = Vec::with_capacity(argc as usize);
        for _ in 0..argc {
            let end = rest
                .iter()
                .position(|byte| *byte == 0)
                .ok_or_else(|| MissingReason::Unavailable("KERN_PROCARGS2 argv 不完整".into()))?;
            args.push(String::from_utf8_lossy(&rest[..end]).into_owned());
            rest = &rest[end + 1..];
        }
        // 讀完 argc 即停止；其餘位元組是環境變數，不複製或回傳。
        Ok(args)
    }

    fn argv(pid: c_int) -> Evidence<Vec<String>> {
        let mut mib = [libc::CTL_KERN, KERN_PROCARGS2, pid];
        for _ in 0..3 {
            let mut size = 0;
            if unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    3,
                    ptr::null_mut(),
                    &mut size,
                    ptr::null_mut(),
                    0,
                )
            } != 0
            {
                return Evidence::Missing(reason(io::Error::last_os_error()));
            }
            if size < size_of::<c_int>() || size > c_int::MAX as usize {
                return Evidence::Missing(MissingReason::Unavailable(
                    "KERN_PROCARGS2 長度無效".into(),
                ));
            }
            let mut bytes = vec![0u8; size];
            let result = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    3,
                    bytes.as_mut_ptr().cast(),
                    &mut size,
                    ptr::null_mut(),
                    0,
                )
            };
            if result == 0 {
                return match parse_argv(&bytes[..size]) {
                    Ok(args) => Evidence::Present(args),
                    Err(why) => Evidence::Missing(why),
                };
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ENOMEM) {
                return Evidence::Missing(reason(error));
            }
        }
        Evidence::Missing(MissingReason::Unavailable(
            "KERN_PROCARGS2 大小持續變動".into(),
        ))
    }

    fn tcp_address(info: &SocketFdPrefix) -> Option<SocketAddr> {
        let socket = &info.socket;
        if socket.kind != SOCKINFO_TCP || socket.protocol != libc::IPPROTO_TCP {
            return None;
        }
        let tcp = unsafe { socket.detail.tcp };
        if tcp.state != TSI_S_LISTEN {
            return None;
        }
        let port = u16::try_from(tcp.ip.local_port).ok().map(u16::from_be)?;
        let raw = unsafe { tcp.ip.local_address.bytes };
        match socket.family {
            libc::AF_INET if tcp.ip.version & INI_IPV4 != 0 => Some(SocketAddr::from((
                Ipv4Addr::new(raw[12], raw[13], raw[14], raw[15]),
                port,
            ))),
            libc::AF_INET6 if tcp.ip.version & INI_IPV6 != 0 => {
                Some(SocketAddr::from((Ipv6Addr::from(raw), port)))
            }
            _ => None,
        }
    }

    fn listeners(pid: c_int) -> Evidence<Vec<Listener>> {
        let entry_size = size_of::<libc::proc_fdinfo>();
        for _ in 0..3 {
            let estimate = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
            if estimate <= 0 {
                return Evidence::Missing(reason(io::Error::last_os_error()));
            }
            let size = (estimate as usize).saturating_add(32 * entry_size);
            if size > MAX_FD_BYTES {
                return Evidence::Missing(MissingReason::Unavailable("fd 清單超過上限".into()));
            }
            let mut buffer = vec![0u8; size];
            let read = unsafe {
                proc_pidinfo(
                    pid,
                    PROC_PIDLISTFDS,
                    0,
                    buffer.as_mut_ptr().cast(),
                    size as c_int,
                )
            };
            if read == 0 && read_info(pid as u32, 3, 136).is_ok() {
                return Evidence::Present(Vec::new());
            }
            if read <= 0 {
                return Evidence::Missing(reason(io::Error::last_os_error()));
            }
            if read as usize == size {
                continue;
            }
            if !(read as usize).is_multiple_of(entry_size) {
                return Evidence::Missing(MissingReason::Unavailable("fd 清單長度不完整".into()));
            }
            let mut found = Vec::new();
            for entry in buffer[..read as usize].chunks_exact(entry_size) {
                let fd = unsafe { ptr::read_unaligned(entry.as_ptr().cast::<libc::proc_fdinfo>()) };
                if fd.proc_fdtype != PROX_FDTYPE_SOCKET {
                    continue;
                }
                // 真正的 socket_fdinfo union 可能大於 TCP 前綴，配置充足的緩衝區。
                let mut socket_bytes = vec![0u8; 4096];
                let length = unsafe {
                    proc_pidfdinfo(
                        pid,
                        fd.proc_fd,
                        PROC_PIDFDSOCKETINFO,
                        socket_bytes.as_mut_ptr().cast(),
                        socket_bytes.len() as c_int,
                    )
                };
                if length <= 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() == Some(libc::EBADF)
                        || error.raw_os_error() == Some(libc::ENOENT)
                    {
                        continue; // 快照後關閉的 fd。
                    }
                    return Evidence::Missing(reason(error));
                }
                if (length as usize) < size_of::<SocketFdPrefix>() {
                    return Evidence::Missing(MissingReason::Unavailable(
                        "socket 資料不完整".into(),
                    ));
                }
                let info =
                    unsafe { ptr::read_unaligned(socket_bytes.as_ptr().cast::<SocketFdPrefix>()) };
                if let Some(address) = tcp_address(&info) {
                    found.push(Listener {
                        pid: pid as u32,
                        address,
                    });
                }
            }
            return Evidence::Present(found);
        }
        Evidence::Missing(MissingReason::Unavailable("fd 清單持續變動".into()))
    }

    fn read_info(pid: u32, flavor: i32, size: usize) -> Result<Vec<u8>, MissingReason> {
        let mut buffer = vec![0u8; size];
        let read = unsafe {
            proc_pidinfo(
                pid as i32,
                flavor,
                0,
                buffer.as_mut_ptr().cast(),
                size as i32,
            )
        };
        if read < size as i32 {
            // ESRCH 在 Rust 不屬於 ErrorKind::NotFound，須依 errno 判斷程序已結束。
            let error = io::Error::last_os_error();
            return Err(match error.raw_os_error() {
                Some(libc::EPERM | libc::EACCES | libc::ESRCH | libc::ENOENT) => reason(error),
                _ => MissingReason::Unavailable("libproc 查詢失敗或資料不完整".into()),
            });
        }
        Ok(buffer)
    }

    /// proc_bsdinfo 的 pbi_status 位於 offset 4；SZOMB 表示程序已結束、僅待回收。
    fn bsd_start_time(info: &[u8]) -> Evidence<u64> {
        if u32::from_ne_bytes(info[4..8].try_into().unwrap()) == SZOMB {
            return Evidence::Missing(MissingReason::ProcessExited);
        }
        // proc_bsdinfo: pbi_start_tvsec/usec 在 LP64 的 offset 120/128。
        let seconds = u64::from_ne_bytes(info[120..128].try_into().unwrap());
        let micros = u64::from_ne_bytes(info[128..136].try_into().unwrap());
        seconds
            .checked_mul(1_000_000)
            .and_then(|time| time.checked_add(micros))
            .map_or(
                Evidence::Missing(MissingReason::Unavailable("啟動時間無效".into())),
                Evidence::Present,
            )
    }

    pub(super) fn start_time(pid: u32) -> Evidence<u64> {
        match read_info(pid, PROC_PIDTBSDINFO, PROC_BSDINFO_SIZE) {
            Ok(info) => bsd_start_time(&info),
            Err(why) => Evidence::Missing(why),
        }
    }

    pub fn observe(pid: u32, include_listeners: bool) -> ProcessEvidence {
        let start_time = start_time(pid);
        // proc_vnodepathinfo.pvi_cdir.vip_path：offset 152，MAXPATHLEN 1024。
        let cwd = match read_info(pid, 9, 2352) {
            Ok(info) => {
                let path = &info[152..1176];
                let end = path
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(path.len());
                if end == 0 {
                    Evidence::Missing(MissingReason::Unavailable("cwd 未回傳".into()))
                } else {
                    Evidence::Present(String::from_utf8_lossy(&path[..end]).into_owned())
                }
            }
            Err(why) => Evidence::Missing(why),
        };
        ProcessEvidence {
            pid: Evidence::Present(pid),
            start_time,
            cwd,
            argv: c_int::try_from(pid)
                .map_or_else(|_| Evidence::Missing(MissingReason::ProcessExited), argv),
            listeners: if include_listeners {
                c_int::try_from(pid).map_or_else(
                    |_| Evidence::Missing(MissingReason::ProcessExited),
                    listeners,
                )
            } else {
                Evidence::Missing(MissingReason::Unsupported)
            },
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn zombie_bsdinfo_is_exited_and_live_bsdinfo_keeps_start_time() {
            let mut info = vec![0u8; PROC_BSDINFO_SIZE];
            info[120..128].copy_from_slice(&7u64.to_ne_bytes());
            info[128..136].copy_from_slice(&5u64.to_ne_bytes());
            info[4..8].copy_from_slice(&2u32.to_ne_bytes());
            assert_eq!(bsd_start_time(&info), Evidence::Present(7_000_005));
            info[4..8].copy_from_slice(&SZOMB.to_ne_bytes());
            assert_eq!(
                bsd_start_time(&info),
                Evidence::Missing(MissingReason::ProcessExited)
            );
        }

        #[test]
        fn vanished_pid_is_reported_as_exited() {
            // 子程序結束並由 wait 回收後，該 PID 對 libproc 回 ESRCH。
            let mut child = std::process::Command::new("true").spawn().unwrap();
            let pid = child.id();
            child.wait().unwrap();
            assert_eq!(
                start_time(pid),
                Evidence::Missing(MissingReason::ProcessExited)
            );
        }

        #[test]
        fn argv_stops_before_environment_and_preserves_empty_argument() {
            let argc: c_int = 3;
            let mut bytes = argc.to_ne_bytes().to_vec();
            bytes
                .extend_from_slice(b"/bin/app\0\0app\0\0\xe4\xb8\xad\xe6\x96\x87\0SECRET=hidden\0");
            assert_eq!(parse_argv(&bytes).unwrap(), ["app", "", "中文"]);
        }

        #[test]
        fn socket_prefix_matches_xnu_offsets() {
            assert_eq!(size_of::<InAddress>(), 16);
            assert_eq!(std::mem::offset_of!(InSockInfo, local_address), 48);
            assert_eq!(std::mem::offset_of!(TcpSockInfo, state), 80);
            assert_eq!(std::mem::offset_of!(SocketInfo, detail), 240);
            assert_eq!(std::mem::offset_of!(SocketFdPrefix, socket), 24);
        }

        #[test]
        fn tcp_prefix_decodes_network_order_port_and_both_address_families() {
            let mut info: SocketFdPrefix = unsafe { std::mem::zeroed() };
            info.socket.kind = SOCKINFO_TCP;
            info.socket.protocol = libc::IPPROTO_TCP;
            let mut tcp: TcpSockInfo = unsafe { std::mem::zeroed() };
            tcp.state = TSI_S_LISTEN;
            tcp.ip.local_port = i32::from(5173u16.to_be());
            tcp.ip.version = INI_IPV4;
            tcp.ip.local_address = InAddress {
                bytes: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 127, 0, 0, 1],
            };
            info.socket.family = libc::AF_INET;
            info.socket.detail = SocketProtocol { tcp };
            assert_eq!(
                tcp_address(&info),
                Some(SocketAddr::from(([127, 0, 0, 1], 5173)))
            );

            tcp.ip.version = INI_IPV6;
            tcp.ip.local_address = InAddress {
                bytes: Ipv6Addr::LOCALHOST.octets(),
            };
            info.socket.family = libc::AF_INET6;
            info.socket.detail = SocketProtocol { tcp };
            assert_eq!(
                tcp_address(&info),
                Some(SocketAddr::from((Ipv6Addr::LOCALHOST, 5173)))
            );
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;
    pub(super) fn start_time(_: u32) -> Evidence<u64> {
        Evidence::Missing(MissingReason::Unsupported)
    }

    pub fn observe(pid: u32, _: bool) -> ProcessEvidence {
        ProcessEvidence {
            pid: Evidence::Present(pid),
            start_time: Evidence::Missing(MissingReason::Unsupported),
            argv: Evidence::Missing(MissingReason::Unsupported),
            cwd: Evidence::Missing(MissingReason::Unsupported),
            listeners: Evidence::Missing(MissingReason::Unsupported),
        }
    }
}
