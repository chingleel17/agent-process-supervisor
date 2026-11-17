//! Windows named pipe；每個未完成 I/O 的 buffer、event、OVERLAPPED 均保留至完成。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE, OPEN_EXISTING,
    ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::{Clock, MAX_HERDR_LINE_BYTES, ProbeError, classify_io};

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn remaining(deadline: Instant, clock: &dyn Clock) -> Result<u32, ProbeError> {
    let duration = deadline.saturating_duration_since(clock.now());
    if duration.is_zero() {
        return Err(ProbeError::Timeout);
    }
    Ok(duration.as_millis().max(1).min(u32::MAX as u128) as u32)
}

fn io(
    pipe: HANDLE,
    buffer: &mut [u8],
    write: bool,
    deadline: Instant,
    clock: &dyn Clock,
) -> Result<usize, ProbeError> {
    let event = unsafe { CreateEventW(null(), 1, 0, null()) };
    if event.is_null() {
        return Err(classify_io(&std::io::Error::last_os_error()));
    }
    let event = Handle(event);
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.hEvent = event.0;
    let mut count = 0u32;
    let issued = unsafe {
        if write {
            WriteFile(
                pipe,
                buffer.as_ptr(),
                buffer.len() as u32,
                &mut count,
                &mut overlapped,
            )
        } else {
            ReadFile(
                pipe,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut count,
                &mut overlapped,
            )
        }
    };
    if issued != 0 {
        return Ok(count as usize);
    }
    if unsafe { GetLastError() } != ERROR_IO_PENDING {
        return Err(classify_io(&std::io::Error::last_os_error()));
    }
    let wait = remaining(deadline, clock).and_then(|ms| {
        match unsafe { WaitForSingleObject(event.0, ms) } {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => Err(ProbeError::Timeout),
            _ => Err(ProbeError::Io),
        }
    });
    if let Err(error) = wait {
        unsafe {
            CancelIoEx(pipe, &overlapped);
            // CancelIoEx 僅提出取消；在完成通知前不可釋放 stack 與 buffer。
            WaitForSingleObject(event.0, u32::MAX);
            let mut cancelled = 0;
            GetOverlappedResult(pipe, &overlapped, &mut cancelled, 0);
        }
        return Err(error);
    }
    let ok = unsafe { GetOverlappedResult(pipe, &overlapped, &mut count, 0) };
    if ok == 0 {
        return Err(classify_io(&std::io::Error::last_os_error()));
    }
    if clock.now() >= deadline {
        return Err(ProbeError::Timeout);
    }
    Ok(count as usize)
}

pub(super) fn exchange(
    endpoint: &str,
    request: &[u8],
    deadline: Instant,
    clock: &dyn Clock,
) -> Result<Vec<u8>, ProbeError> {
    let path = if endpoint.starts_with(r"\\.\pipe\") {
        endpoint.to_owned()
    } else {
        format!(r"\\.\pipe\{endpoint}")
    };
    let wide: Vec<u16> = OsStr::new(&path).encode_wide().chain(Some(0)).collect();
    let pipe = loop {
        remaining(deadline, clock)?;
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            break Handle(handle);
        }
        let error = unsafe { GetLastError() };
        if error == ERROR_FILE_NOT_FOUND {
            return Err(ProbeError::NotFound);
        }
        if error != ERROR_PIPE_BUSY {
            return Err(classify_io(&std::io::Error::last_os_error()));
        }
        std::thread::sleep(
            Duration::from_millis(2).min(deadline.saturating_duration_since(clock.now())),
        );
    };
    let mut written = 0;
    while written < request.len() {
        let mut part = request[written..].to_vec();
        let size = io(pipe.0, &mut part, true, deadline, clock)?;
        if size == 0 {
            return Err(ProbeError::Io);
        }
        written += size;
    }
    let mut bytes = Vec::new();
    while bytes.len() <= MAX_HERDR_LINE_BYTES {
        let mut chunk = [0u8; 4096];
        let size = io(pipe.0, &mut chunk, false, deadline, clock)?;
        if size == 0 {
            return Err(ProbeError::InvalidResponse);
        }
        bytes.extend_from_slice(&chunk[..size]);
        if let Some(position) = bytes.iter().position(|byte| *byte == b'\n') {
            return if position < MAX_HERDR_LINE_BYTES {
                Ok(bytes[..=position].to_vec())
            } else {
                Err(ProbeError::ResponseTooLarge)
            };
        }
    }
    Err(ProbeError::ResponseTooLarge)
}
