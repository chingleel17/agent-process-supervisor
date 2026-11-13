//! Windows 開機時間與 Toolhelp 程序快照。

use std::io;
use std::mem::{size_of, zeroed};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetTickCount64() -> u64;
}

/// 以 UTC 與開機後經過時間推估開機時間；一次 daemon 執行固定同一個結果。
pub fn boot_id() -> io::Result<String> {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(id) = ID.get() {
        return Ok(id.clone());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis();
    let uptime = u128::from(unsafe { GetTickCount64() });
    let boot = now
        .checked_sub(uptime)
        .ok_or_else(|| io::Error::other("開機時間無效"))?;
    // GetTickCount64 與 UTC 非原子取樣，取分鐘精度避免毫秒抖動。
    let id = format!("windows-boot-{}", boot / 60_000);
    Ok(ID.get_or_init(|| id).clone())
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
