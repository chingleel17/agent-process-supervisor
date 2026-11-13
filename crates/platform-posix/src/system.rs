//! 作業系統開機識別與目前使用者可見的程序快照。

use std::io;

#[cfg(target_os = "linux")]
pub fn boot_id() -> io::Result<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let id = id.trim();
    if id.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "開機識別為空"));
    }
    Ok(id.to_owned())
}

#[cfg(target_os = "macos")]
pub fn boot_id() -> io::Result<String> {
    use std::mem::{size_of, zeroed};
    let mut boot: libc::timeval = unsafe { zeroed() };
    let mut length = size_of::<libc::timeval>();
    let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            (&raw mut boot).cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if length != size_of::<libc::timeval>() || boot.tv_sec <= 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "開機時間無效"));
    }
    Ok(format!("{}-{}", boot.tv_sec, boot.tv_usec))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn boot_id() -> io::Result<String> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "不支援取得開機識別",
    ))
}

#[cfg(target_os = "linux")]
pub fn process_ids() -> io::Result<Vec<u32>> {
    use std::os::unix::fs::MetadataExt;

    let user = unsafe { libc::geteuid() };
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        if let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>()
            && entry
                .metadata()
                .is_ok_and(|metadata| metadata.uid() == user)
        {
            pids.push(pid);
        }
    }
    Ok(pids)
}

#[cfg(target_os = "macos")]
#[link(name = "proc")]
unsafe extern "C" {
    fn proc_listallpids(buffer: *mut libc::c_void, size: libc::c_int) -> libc::c_int;
}

#[cfg(target_os = "macos")]
pub fn process_ids() -> io::Result<Vec<u32>> {
    let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    let mut pids = vec![0_i32; count as usize + 256];
    let size = (pids.len() * std::mem::size_of::<i32>()) as i32;
    let found = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), size) };
    if found < 0 {
        return Err(io::Error::last_os_error());
    }
    pids.truncate(found as usize);
    Ok(pids
        .into_iter()
        .filter_map(|pid| u32::try_from(pid).ok())
        .filter(|pid| unsafe { libc::kill(*pid as libc::pid_t, 0) } == 0)
        .collect())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_ids() -> io::Result<Vec<u32>> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "不支援列舉程序"))
}
