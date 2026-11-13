//! POSIX 程序證據；Linux 讀取 /proc，macOS 以 libproc 取得可用欄位。

use agent_proc_core::CoreError;
use agent_proc_core::evidence::{Evidence, MissingReason, ProcessEvidence};
use agent_proc_core::traits::ProcessObserver;
use agent_proc_core::types::{ExecutionDomain, ProcessIdentity};

pub struct PosixObserver;

impl PosixObserver {
    pub fn observe(&self, pid: u32) -> ProcessEvidence {
        platform::observe(pid)
    }
}

impl ProcessObserver for PosixObserver {
    fn inspect(
        &self,
        domain: &ExecutionDomain,
        pid: u32,
    ) -> Result<Option<ProcessIdentity>, CoreError> {
        Ok(match self.observe(pid).start_time {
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

    fn start_time(pid: u32) -> Evidence<u64> {
        let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(error) => return Evidence::Missing(reason(error)),
        };
        // comm 可含空白及右括號，從最後一個右括號之後才開始分欄。
        stat.rsplit_once(')')
            .and_then(|(_, suffix)| suffix.split_whitespace().nth(19))
            .and_then(|value| value.parse().ok())
            .map_or_else(
                || Evidence::Missing(MissingReason::Unavailable("stat starttime 格式錯誤".into())),
                Evidence::Present,
            )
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

    pub fn observe(pid: u32) -> ProcessEvidence {
        ProcessEvidence {
            pid: Evidence::Present(pid),
            start_time: start_time(pid),
            argv: argv(pid),
            cwd: match fs::read_link(Path::new(&format!("/proc/{pid}/cwd"))) {
                Ok(path) => Evidence::Present(path.to_string_lossy().into_owned()),
                Err(error) => Evidence::Missing(reason(error)),
            },
            listeners: listeners(pid),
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
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::{c_int, c_void};
    use std::io;

    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            size: c_int,
        ) -> c_int;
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
            return Err(match io::Error::last_os_error().kind() {
                io::ErrorKind::PermissionDenied => MissingReason::AccessDenied,
                io::ErrorKind::NotFound => MissingReason::ProcessExited,
                _ => MissingReason::Unavailable("libproc 查詢失敗或資料不完整".into()),
            });
        }
        Ok(buffer)
    }

    pub fn observe(pid: u32) -> ProcessEvidence {
        // proc_bsdinfo: pbi_start_tvsec/usec 在 LP64 的 offset 120/128。
        let start_time = match read_info(pid, 3, 136) {
            Ok(info) => {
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
            Err(why) => Evidence::Missing(why),
        };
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
            // libproc 無通用 argv API；socket_fdinfo 的 union 布局需依目標 SDK 驗證。
            argv: Evidence::Missing(MissingReason::Unsupported),
            listeners: Evidence::Missing(MissingReason::Unsupported),
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;
    pub fn observe(pid: u32) -> ProcessEvidence {
        ProcessEvidence {
            pid: Evidence::Present(pid),
            start_time: Evidence::Missing(MissingReason::Unsupported),
            argv: Evidence::Missing(MissingReason::Unsupported),
            cwd: Evidence::Missing(MissingReason::Unsupported),
            listeners: Evidence::Missing(MissingReason::Unsupported),
        }
    }
}
