//! Windows 開機識別與 Toolhelp 程序快照。

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

// 此資訊類別未公開於 Win32 SDK；不支援時直接失敗，不能以推估時間取代。
const SYSTEM_BOOT_ENVIRONMENT_INFORMATION: u32 = 90;
type NtQuerySystemInformation = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;

/// 直接讀取核心的 BootIdentifier；不做時間計算，也不以程序內快取掩蓋不穩定值。
pub fn boot_id() -> io::Result<String> {
    let module = unsafe { GetModuleHandleW(windows_sys::w!("ntdll.dll")) };
    if module.is_null() {
        return Err(io::Error::last_os_error());
    }
    let address = unsafe { GetProcAddress(module, c"NtQuerySystemInformation".as_ptr().cast()) }
        .ok_or_else(io::Error::last_os_error)?;
    let query: NtQuerySystemInformation = unsafe { std::mem::transmute(address) };
    let mut buffer = [0_u64; 8];
    let mut length = 0;
    let status = unsafe {
        query(
            SYSTEM_BOOT_ENVIRONMENT_INFORMATION,
            buffer.as_mut_ptr().cast(),
            size_of::<[u64; 8]>() as u32,
            &mut length,
        )
    };
    if status < 0 || length < 16 {
        return Err(io::Error::other(format!(
            "無法取得開機識別：NTSTATUS {status:#x}，長度 {length}"
        )));
    }
    let identifier = buffer[..2]
        .iter()
        .flat_map(|word| word.to_ne_bytes())
        .collect::<Vec<_>>();
    if identifier.iter().all(|&byte| byte == 0) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "開機識別為零"));
    }
    Ok(format!(
        "windows-boot-{}",
        identifier
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ))
}

struct Snapshot(windows_sys::Win32::Foundation::HANDLE);

impl Drop for Snapshot {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// 只回傳能以目前權杖開啟查詢權限的 PID；列舉結果不代表身分驗證。
pub fn process_ids() -> io::Result<Vec<(u32, Option<String>)>> {
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Snapshot(raw);
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    if unsafe { Process32FirstW(snapshot.0, &mut entry) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut result = Vec::new();
    loop {
        let process =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID) };
        if !process.is_null() {
            unsafe { CloseHandle(process) };
            let len = entry
                .szExeFile
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(entry.szExeFile.len());
            result.push((
                entry.th32ProcessID,
                Some(String::from_utf16_lossy(&entry.szExeFile[..len])),
            ));
        }
        if unsafe { Process32NextW(snapshot.0, &mut entry) } == 0 {
            break;
        }
    }
    Ok(result)
}

/// Toolhelp 的 parent PID 只是瞬間的直接親子候選，呼叫者須再核對 parent 與 child 建立時間。
pub fn direct_child_ids(parent_pid: u32) -> io::Result<Vec<u32>> {
    Ok(process_parent_ids()?
        .into_iter()
        .filter_map(|(pid, parent)| (parent == parent_pid).then_some(pid))
        .collect())
}

/// 一次 Toolhelp 快照的 PID／parent PID；關係只作候選，消費端必須重驗身分。
pub fn process_parent_ids() -> io::Result<Vec<(u32, u32)>> {
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Snapshot(raw);
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    if unsafe { Process32FirstW(snapshot.0, &mut entry) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut result = Vec::new();
    loop {
        if entry.th32ProcessID != entry.th32ParentProcessID {
            result.push((entry.th32ProcessID, entry.th32ParentProcessID));
        }
        if unsafe { Process32NextW(snapshot.0, &mut entry) } == 0 {
            break;
        }
    }
    Ok(result)
}
