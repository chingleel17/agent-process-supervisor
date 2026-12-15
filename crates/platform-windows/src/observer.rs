//! Windows 程序快照。PEB 不是穩定公開 ABI；讀取失敗時只回報缺失。

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ptr;

use agent_proc_core::CoreError;
use agent_proc_core::evidence::{Evidence, Listener, MissingReason, ProcessEvidence};
use agent_proc_core::traits::ProcessObserver;
use agent_proc_core::types::{ExecutionDomain, ProcessIdentity};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, FILETIME, HANDLE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP_STATE_LISTEN, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
    TCP_TABLE_OWNER_PID_ALL,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, IsWow64Process, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_VM_READ, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationProcess(
        process: HANDLE,
        class: u32,
        information: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

#[repr(C)]
#[derive(Default)]
struct ProcessBasicInformation {
    exit_status: i32,
    peb: usize,
    affinity: usize,
    base_priority: i32,
    pid: usize,
    parent_pid: usize,
}

struct ProcessHandle(HANDLE);

impl ProcessHandle {
    fn open_for_query(pid: u32) -> Result<Self, MissingReason> {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if handle.is_null() {
            return Err(reason(io::Error::last_os_error()));
        }
        Ok(Self(handle))
    }

    fn check_live(&self) -> Result<(), MissingReason> {
        match unsafe { WaitForSingleObject(self.0, 0) } {
            WAIT_TIMEOUT => Ok(()),
            WAIT_OBJECT_0 => Err(MissingReason::ProcessExited),
            _ => Err(reason(io::Error::last_os_error())),
        }
    }

    fn start_time(&self) -> Evidence<u64> {
        let mut created: FILETIME = unsafe { zeroed() };
        let mut exited: FILETIME = unsafe { zeroed() };
        let mut kernel: FILETIME = unsafe { zeroed() };
        let mut user: FILETIME = unsafe { zeroed() };
        if unsafe { GetProcessTimes(self.0, &mut created, &mut exited, &mut kernel, &mut user) }
            != 0
        {
            Evidence::Present(
                (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
            )
        } else {
            Evidence::Missing(reason(io::Error::last_os_error()))
        }
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub struct WindowsObserver;

impl WindowsObserver {
    /// 重新核對 Toolhelp 直接子程序的現時 parent PID；PEB 資訊不可讀時不推論關係。
    pub fn parent_pid(&self, pid: u32) -> Result<u32, MissingReason> {
        let handle = ProcessHandle::open_for_query(pid)?;
        handle.check_live()?;
        let mut basic = ProcessBasicInformation::default();
        if unsafe {
            NtQueryInformationProcess(
                handle.0,
                0,
                (&mut basic as *mut ProcessBasicInformation).cast(),
                size_of::<ProcessBasicInformation>() as u32,
                ptr::null_mut(),
            )
        } < 0
            || basic.pid != pid as usize
        {
            return Err(MissingReason::Unavailable(
                "無法核對子程序 parent PID".into(),
            ));
        }
        u32::try_from(basic.parent_pid)
            .ok()
            .filter(|parent| *parent > 0)
            .ok_or_else(|| MissingReason::Unavailable("無效的 parent PID".into()))
    }

    /// 列出當下 TCP listener 與 PID 的快照；呼叫端仍須獨立驗證程序身分。
    pub fn listeners(&self) -> Evidence<Vec<Listener>> {
        tcp_listeners()
    }

    pub fn observe(&self, pid: u32) -> ProcessEvidence {
        self.observe_with_listeners(pid, true)
    }

    fn observe_with_listeners(&self, pid: u32, include_listeners: bool) -> ProcessEvidence {
        let listeners = || {
            if include_listeners {
                listeners_for_pid(pid)
            } else {
                Evidence::Missing(MissingReason::Unsupported)
            }
        };
        let missing = |reason: MissingReason| ProcessEvidence {
            pid: Evidence::Present(pid),
            start_time: Evidence::Missing(reason.clone()),
            argv: Evidence::Missing(reason.clone()),
            cwd: Evidence::Missing(reason.clone()),
            listeners: Evidence::Missing(reason),
        };
        let handle = match ProcessHandle::open_for_query(pid) {
            Ok(handle) => handle,
            Err(why) => {
                let mut result = missing(why);
                result.listeners = listeners();
                return result;
            }
        };
        // 已退出的程序物件可能仍被其他 handle 保留；建立時間不等於仍在執行。
        if let Err(why) = handle.check_live() {
            return missing(why);
        }
        let start_time = handle.start_time();
        let memory_handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
        let parameters = match (!memory_handle.is_null()).then(|| ProcessHandle(memory_handle)) {
            Some(memory_handle) => read_parameters(memory_handle.0),
            None => Err(reason(io::Error::last_os_error())),
        };
        let (argv, cwd) = match parameters {
            Ok((command_line, directory)) => (
                match command_line {
                    Evidence::Present(line) => parse_argv(&line),
                    Evidence::Missing(why) => Evidence::Missing(why),
                },
                directory,
            ),
            Err(why) => (Evidence::Missing(why.clone()), Evidence::Missing(why)),
        };
        ProcessEvidence {
            pid: Evidence::Present(pid),
            start_time,
            argv,
            cwd,
            listeners: listeners(),
        }
    }
}

impl ProcessObserver for WindowsObserver {
    fn inspect(
        &self,
        domain: &ExecutionDomain,
        pid: u32,
    ) -> Result<Option<ProcessIdentity>, CoreError> {
        let Ok(handle) = ProcessHandle::open_for_query(pid) else {
            return Ok(None);
        };
        if handle.check_live().is_err() {
            return Ok(None);
        }
        Ok(match handle.start_time() {
            Evidence::Present(start_time) => Some(ProcessIdentity {
                domain: domain.clone(),
                pid,
                start_time,
            }),
            Evidence::Missing(_) => None,
        })
    }

    fn observe(&self, _domain: &ExecutionDomain, pid: u32) -> ProcessEvidence {
        WindowsObserver::observe(self, pid)
    }

    fn observe_process(&self, _domain: &ExecutionDomain, pid: u32) -> ProcessEvidence {
        self.observe_with_listeners(pid, false)
    }
}

fn reason(error: io::Error) -> MissingReason {
    match error.raw_os_error() {
        Some(code) if code as u32 == ERROR_ACCESS_DENIED => MissingReason::AccessDenied,
        Some(87 | 1168) => MissingReason::ProcessExited,
        _ => MissingReason::Unavailable(error.to_string()),
    }
}

fn tcp_table(family: u32) -> Result<Vec<u32>, MissingReason> {
    let mut bytes = 0u32;
    let status = unsafe {
        GetExtendedTcpTable(
            ptr::null_mut(),
            &mut bytes,
            0,
            family,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    };
    if status != ERROR_INSUFFICIENT_BUFFER {
        return Err(MissingReason::Unavailable(format!(
            "TCP 表長度查詢失敗：{status}"
        )));
    }
    // 使用 u32 對齊的儲存空間，以便 Windows 寫入 MIB row。
    for _ in 0..3 {
        let mut table = vec![0u32; (bytes as usize).div_ceil(4)];
        let mut capacity = (table.len() * 4) as u32;
        let status = unsafe {
            GetExtendedTcpTable(
                table.as_mut_ptr().cast(),
                &mut capacity,
                0,
                family,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if status == 0 {
            return Ok(table);
        }
        if status != ERROR_INSUFFICIENT_BUFFER {
            return Err(MissingReason::Unavailable(format!(
                "TCP 表讀取失敗：{status}"
            )));
        }
        bytes = capacity;
    }
    Err(MissingReason::Unavailable("TCP 表持續變動".into()))
}

fn listeners_for_pid(pid: u32) -> Evidence<Vec<Listener>> {
    match tcp_listeners() {
        Evidence::Present(listeners) => Evidence::Present(
            listeners
                .into_iter()
                .filter(|listener| listener.pid == pid)
                .collect(),
        ),
        Evidence::Missing(why) => Evidence::Missing(why),
    }
}

fn tcp_listeners() -> Evidence<Vec<Listener>> {
    let ipv4 = tcp_table(AF_INET as u32);
    let ipv6 = tcp_table(AF_INET6 as u32);
    match (ipv4, ipv6) {
        (Ok(v4), Ok(v6)) => {
            let mut found = Vec::new();
            let count4 = v4[0] as usize;
            let row4 = size_of::<MIB_TCPROW_OWNER_PID>();
            if count4 > (v4.len() * 4 - 4) / row4 {
                return Evidence::Missing(MissingReason::Unavailable("IPv4 表長度錯誤".into()));
            }
            for index in 0..count4 {
                let row: MIB_TCPROW_OWNER_PID = unsafe {
                    ptr::read_unaligned(v4.as_ptr().cast::<u8>().add(4 + index * row4).cast())
                };
                if row.dwState == MIB_TCP_STATE_LISTEN as u32 {
                    found.push(Listener {
                        pid: row.dwOwningPid,
                        address: SocketAddr::from((
                            Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes()),
                            u16::from_be(row.dwLocalPort as u16),
                        )),
                    });
                }
            }
            let count6 = v6[0] as usize;
            let row6 = size_of::<MIB_TCP6ROW_OWNER_PID>();
            if count6 > (v6.len() * 4 - 4) / row6 {
                return Evidence::Missing(MissingReason::Unavailable("IPv6 表長度錯誤".into()));
            }
            for index in 0..count6 {
                let row: MIB_TCP6ROW_OWNER_PID = unsafe {
                    ptr::read_unaligned(v6.as_ptr().cast::<u8>().add(4 + index * row6).cast())
                };
                if row.dwState == MIB_TCP_STATE_LISTEN as u32 {
                    found.push(Listener {
                        pid: row.dwOwningPid,
                        address: SocketAddr::V6(std::net::SocketAddrV6::new(
                            Ipv6Addr::from(row.ucLocalAddr),
                            u16::from_be(row.dwLocalPort as u16),
                            0,
                            row.dwLocalScopeId,
                        )),
                    });
                }
            }
            Evidence::Present(found)
        }
        (Err(why), _) | (_, Err(why)) => Evidence::Missing(why),
    }
}

fn read_memory(handle: HANDLE, address: usize, length: usize) -> Result<Vec<u8>, MissingReason> {
    if address == 0 || length > 65536 {
        return Err(MissingReason::Unavailable("PEB 指標或長度無效".into()));
    }
    let mut buffer = vec![0u8; length];
    let mut read = 0usize;
    if unsafe {
        ReadProcessMemory(
            handle,
            address as *const c_void,
            buffer.as_mut_ptr().cast(),
            length,
            &mut read,
        )
    } == 0
        || read != length
    {
        return Err(reason(io::Error::last_os_error()));
    }
    Ok(buffer)
}

fn pointer(bytes: &[u8], offset: usize) -> usize {
    let mut data = [0u8; size_of::<usize>()];
    data.copy_from_slice(&bytes[offset..offset + size_of::<usize>()]);
    usize::from_ne_bytes(data)
}

fn wide_string(handle: HANDLE, params: &[u8], offset: usize) -> Result<String, MissingReason> {
    let length = u16::from_ne_bytes([params[offset], params[offset + 1]]) as usize;
    if !length.is_multiple_of(2) {
        return Err(MissingReason::Unavailable("UNICODE_STRING 長度無效".into()));
    }
    let address = pointer(
        params,
        offset
            + if cfg!(target_pointer_width = "64") {
                8
            } else {
                4
            },
    );
    if length == 0 {
        return Ok(String::new());
    }
    let bytes = read_memory(handle, address, length)?;
    let wide = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_ne_bytes(*pair))
        .collect::<Vec<_>>();
    String::from_utf16(&wide).map_err(|_| MissingReason::Unavailable("UTF-16 資料無效".into()))
}

fn read_parameters(handle: HANDLE) -> Result<(Evidence<String>, Evidence<String>), MissingReason> {
    let mut target_wow = 0;
    let mut self_wow = 0;
    if unsafe { IsWow64Process(handle, &mut target_wow) } == 0
        || unsafe { IsWow64Process(GetCurrentProcess(), &mut self_wow) } == 0
    {
        return Err(reason(io::Error::last_os_error()));
    }
    if target_wow != self_wow {
        return Err(MissingReason::Unsupported);
    }
    let mut basic = ProcessBasicInformation::default();
    if unsafe {
        NtQueryInformationProcess(
            handle,
            0,
            (&mut basic as *mut ProcessBasicInformation).cast(),
            size_of::<ProcessBasicInformation>() as u32,
            ptr::null_mut(),
        )
    } < 0
    {
        return Err(MissingReason::Unavailable(
            "NtQueryInformationProcess 失敗".into(),
        ));
    }
    let peb_offset = if cfg!(target_pointer_width = "64") {
        0x20
    } else {
        0x10
    };
    let peb = read_memory(handle, basic.peb, peb_offset + size_of::<usize>())?;
    let params_address = pointer(&peb, peb_offset);
    let (cwd_offset, cmd_offset) = if cfg!(target_pointer_width = "64") {
        (0x38, 0x70)
    } else {
        (0x24, 0x40)
    };
    let params = read_memory(handle, params_address, cmd_offset + 2 * size_of::<usize>())?;
    Ok((
        wide_string(handle, &params, cmd_offset).map_or_else(Evidence::Missing, Evidence::Present),
        wide_string(handle, &params, cwd_offset)
            .and_then(|cwd| {
                if cwd.is_empty() {
                    Err(MissingReason::Unavailable("PEB cwd 為空".into()))
                } else {
                    Ok(cwd)
                }
            })
            .map_or_else(Evidence::Missing, Evidence::Present),
    ))
}

pub(crate) fn parse_argv(command_line: &str) -> Evidence<Vec<String>> {
    if command_line.is_empty() {
        return Evidence::Missing(MissingReason::Unavailable("PEB command line 為空".into()));
    }
    let wide = command_line
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut count = 0;
    let argv = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut count) };
    if argv.is_null() {
        return Evidence::Missing(reason(io::Error::last_os_error()));
    }
    let args = (0..count as usize)
        .map(|index| {
            let start = unsafe { *argv.add(index) };
            let len = unsafe { (0..).take_while(|&offset| *start.add(offset) != 0).count() };
            String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(start, len) })
        })
        .collect();
    unsafe { LocalFree(argv.cast()) };
    Evidence::Present(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_denied_is_not_a_default_value() {
        assert_eq!(
            reason(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)),
            MissingReason::AccessDenied
        );
        assert_ne!(
            Evidence::<u64>::Missing(MissingReason::AccessDenied),
            Evidence::Present(0)
        );
    }
}
