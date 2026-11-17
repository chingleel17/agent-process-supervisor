//! Unix domain socket 探測；所有讀寫均沿用唯一剩餘期限。

use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::Instant;

use crate::{Clock, MAX_HERDR_LINE_BYTES, ProbeError, classify_io};

pub(super) fn exchange(
    endpoint: &str,
    request: &[u8],
    deadline: Instant,
    clock: &dyn Clock,
) -> Result<Vec<u8>, ProbeError> {
    if clock.now() >= deadline {
        return Err(ProbeError::Timeout);
    }
    let mut stream = connect(endpoint, deadline, clock)?;
    let remaining = deadline.saturating_duration_since(clock.now());
    if remaining.is_zero() {
        return Err(ProbeError::Timeout);
    }
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|error| classify_io(&error))?;
    stream
        .write_all(request)
        .map_err(|error| classify_io(&error))?;
    let mut bytes = Vec::new();
    while bytes.len() <= MAX_HERDR_LINE_BYTES {
        let remaining = deadline.saturating_duration_since(clock.now());
        if remaining.is_zero() {
            return Err(ProbeError::Timeout);
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| classify_io(&error))?;
        let mut chunk = [0u8; 4096];
        let size = stream
            .read(&mut chunk)
            .map_err(|error| classify_io(&error))?;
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

fn connect(endpoint: &str, deadline: Instant, clock: &dyn Clock) -> Result<UnixStream, ProbeError> {
    let bytes = endpoint.as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(ProbeError::NotFound);
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (destination, source) in address.sun_path.iter_mut().zip(bytes) {
        *destination = *source as libc::c_char;
    }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(classify_io(&std::io::Error::last_os_error()));
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(classify_io(&std::io::Error::last_os_error()));
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    let status = unsafe { libc::connect(fd, (&raw const address).cast(), length) };
    if status < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(classify_io(&error));
        }
        loop {
            let timeout = deadline.saturating_duration_since(clock.now());
            if timeout.is_zero() {
                return Err(ProbeError::Timeout);
            }
            let mut pollfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            let ready = unsafe {
                libc::poll(
                    &mut pollfd,
                    1,
                    timeout.as_millis().max(1).min(i32::MAX as u128) as i32,
                )
            };
            if ready == 0 {
                return Err(ProbeError::Timeout);
            }
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(ProbeError::Io);
            }
            let mut socket_error: libc::c_int = 0;
            let mut size = std::mem::size_of_val(&socket_error) as libc::socklen_t;
            if unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&raw mut socket_error).cast(),
                    &mut size,
                )
            } < 0
            {
                return Err(classify_io(&std::io::Error::last_os_error()));
            }
            if socket_error != 0 {
                return Err(classify_io(&std::io::Error::from_raw_os_error(
                    socket_error,
                )));
            }
            break;
        }
    }
    if clock.now() >= deadline {
        return Err(ProbeError::Timeout);
    }
    let stream = UnixStream::from(owned);
    stream
        .set_nonblocking(false)
        .map_err(|error| classify_io(&error))?;
    Ok(stream)
}
