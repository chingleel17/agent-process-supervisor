//! Readiness 判定：有界 TCP 連線後以 HTTP 回應碼判定（tasks 3.9 的探測部分，design D17）。

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::types::Readiness;

const MAX_STATUS_LINE_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReadinessBasis {
    Http,
    Tcp,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadinessResult {
    pub readiness: Readiness,
    pub basis: ReadinessBasis,
    pub http_status: Option<u16>,
}

impl ReadinessResult {
    /// 供未宣告 port 的服務使用；無須嘗試連線。
    pub fn unknown() -> Self {
        Self {
            readiness: Readiness::Unknown,
            basis: ReadinessBasis::None,
            http_status: None,
        }
    }

    fn pending() -> Self {
        Self {
            readiness: Readiness::Pending,
            basis: ReadinessBasis::None,
            http_status: None,
        }
    }

    fn tcp() -> Self {
        Self {
            readiness: Readiness::Ready,
            basis: ReadinessBasis::Tcp,
            http_status: None,
        }
    }

    fn http(status: u16) -> Self {
        Self {
            readiness: if status >= 500 {
                Readiness::Unhealthy
            } else {
                Readiness::Ready
            },
            basis: ReadinessBasis::Http,
            http_status: Some(status),
        }
    }
}

/// 由實際 TCP stream 或測試替身實作讀寫逾時。
pub trait ReadinessConnection: Read + Write {
    fn set_read_timeout(&self, timeout: Duration) -> io::Result<()>;
    fn set_write_timeout(&self, timeout: Duration) -> io::Result<()>;
}

impl ReadinessConnection for TcpStream {
    fn set_read_timeout(&self, timeout: Duration) -> io::Result<()> {
        TcpStream::set_read_timeout(self, Some(timeout))
    }

    fn set_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        TcpStream::set_write_timeout(self, Some(timeout))
    }
}

pub trait ReadinessConnector {
    type Connection: ReadinessConnection;

    fn connect(&self, address: SocketAddr, timeout: Duration) -> io::Result<Self::Connection>;
}

pub struct SystemReadinessConnector;

impl ReadinessConnector for SystemReadinessConnector {
    type Connection = TcpStream;

    fn connect(&self, address: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
        TcpStream::connect_timeout(&address, timeout)
    }
}

pub struct ReadinessProbe<C = SystemReadinessConnector> {
    connector: C,
}

impl Default for ReadinessProbe<SystemReadinessConnector> {
    fn default() -> Self {
        Self::new()
    }
}

impl ReadinessProbe<SystemReadinessConnector> {
    pub fn new() -> Self {
        Self::with_connector(SystemReadinessConnector)
    }
}

impl<C: ReadinessConnector> ReadinessProbe<C> {
    pub fn with_connector(connector: C) -> Self {
        Self { connector }
    }

    /// 整體時限包含連線、送出要求與讀取狀態列；連線成功後讀寫失敗退回 TCP 判定。
    pub fn probe(&self, address: SocketAddr, timeout: Duration) -> ReadinessResult {
        let start = Instant::now();
        let Some(connect_timeout) = remaining(start, timeout) else {
            return ReadinessResult::pending();
        };
        let Ok(mut connection) = self.connector.connect(address, connect_timeout) else {
            return ReadinessResult::pending();
        };

        let request = format!("GET / HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
        let mut unwritten = request.as_bytes();
        while !unwritten.is_empty() {
            let Some(left) = remaining(start, timeout) else {
                return ReadinessResult::tcp();
            };
            if connection.set_write_timeout(left).is_err() {
                return ReadinessResult::tcp();
            }
            match connection.write(unwritten) {
                Ok(0) | Err(_) => return ReadinessResult::tcp(),
                Ok(written) => unwritten = &unwritten[written..],
            }
        }

        let mut line = [0_u8; MAX_STATUS_LINE_BYTES];
        let mut length = 0;
        loop {
            let Some(left) = remaining(start, timeout) else {
                return ReadinessResult::tcp();
            };
            if connection.set_read_timeout(left).is_err() {
                return ReadinessResult::tcp();
            }
            match connection.read(&mut line[length..]) {
                Ok(0) | Err(_) => return ReadinessResult::tcp(),
                Ok(count) => {
                    if remaining(start, timeout).is_none() {
                        return ReadinessResult::tcp();
                    }
                    length += count;
                    if let Some(end) = line[..length].windows(2).position(|bytes| bytes == b"\r\n")
                    {
                        return parse_status_line(&line[..end])
                            .map_or_else(ReadinessResult::tcp, ReadinessResult::http);
                    }
                    if length == line.len() {
                        return ReadinessResult::tcp();
                    }
                }
            }
        }
    }
}

fn remaining(start: Instant, timeout: Duration) -> Option<Duration> {
    timeout
        .checked_sub(start.elapsed())
        .filter(|left| !left.is_zero())
}

fn parse_status_line(line: &[u8]) -> Option<u16> {
    let version_end = line.iter().position(|byte| *byte == b' ')?;
    let (version, rest) = line.split_at(version_end);
    if !matches!(version, b"HTTP/1.0" | b"HTTP/1.1") {
        return None;
    }
    let rest = &rest[1..];
    let code_end = rest.iter().position(|byte| *byte == b' ')?;
    let (code, reason) = rest.split_at(code_end);
    if code.len() != 3 || !code.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if reason[1..]
        .iter()
        .any(|byte| (*byte < b' ' && *byte != b'\t') || *byte == 0x7f)
    {
        return None;
    }
    let code = std::str::from_utf8(code).ok()?.parse::<u16>().ok()?;
    (100..=599).contains(&code).then_some(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::net::{Ipv4Addr, TcpListener};
    use std::thread;

    struct FakeConnector {
        timeouts: RefCell<Vec<Duration>>,
        connection: Option<FakeConnection>,
    }

    impl ReadinessConnector for FakeConnector {
        type Connection = FakeConnection;

        fn connect(&self, _: SocketAddr, timeout: Duration) -> io::Result<FakeConnection> {
            self.timeouts.borrow_mut().push(timeout);
            self.connection
                .clone()
                .ok_or_else(|| io::ErrorKind::ConnectionRefused.into())
        }
    }

    #[derive(Clone)]
    struct FakeConnection {
        data: &'static [u8],
        infinite: bool,
        reads: std::rc::Rc<RefCell<usize>>,
        writes: std::rc::Rc<RefCell<Vec<u8>>>,
    }

    impl Read for FakeConnection {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            *self.reads.borrow_mut() += 1;
            if self.infinite {
                buf.fill(b'x');
                return Ok(buf.len());
            }
            let count = self.data.len().min(buf.len());
            buf[..count].copy_from_slice(&self.data[..count]);
            self.data = &self.data[count..];
            Ok(count)
        }
    }

    impl Write for FakeConnection {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writes.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl ReadinessConnection for FakeConnection {
        fn set_read_timeout(&self, timeout: Duration) -> io::Result<()> {
            assert!(!timeout.is_zero());
            Ok(())
        }

        fn set_write_timeout(&self, timeout: Duration) -> io::Result<()> {
            assert!(!timeout.is_zero());
            Ok(())
        }
    }

    fn address() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, 12345))
    }

    #[test]
    fn refused_connection_and_unknown_have_no_evidence() {
        let connector = FakeConnector {
            timeouts: RefCell::new(Vec::new()),
            connection: None,
        };
        let probe = ReadinessProbe::with_connector(connector);
        assert_eq!(
            probe.probe(address(), Duration::ZERO),
            ReadinessResult::pending()
        );
        assert!(probe.connector.timeouts.borrow().is_empty());
        assert_eq!(
            probe.probe(address(), Duration::from_secs(1)),
            ReadinessResult::pending()
        );
        assert_eq!(probe.connector.timeouts.borrow().len(), 1);
        assert_eq!(
            serde_json::to_string(&ReadinessResult::unknown()).unwrap(),
            r#"{"readiness":"UNKNOWN","basis":"none","http_status":null}"#
        );
        assert_eq!(
            serde_json::to_string(&ReadinessResult::http(503)).unwrap(),
            r#"{"readiness":"UNHEALTHY","basis":"http","http_status":503}"#
        );
    }

    #[test]
    fn request_and_bounded_non_http_stream() {
        let connection = FakeConnection {
            data: b"",
            infinite: true,
            reads: Default::default(),
            writes: Default::default(),
        };
        let connector = FakeConnector {
            timeouts: RefCell::new(Vec::new()),
            connection: Some(connection.clone()),
        };
        let result =
            ReadinessProbe::with_connector(connector).probe(address(), Duration::from_secs(1));
        assert_eq!(result, ReadinessResult::tcp());
        assert_eq!(*connection.reads.borrow(), 1);
        assert_eq!(
            connection.writes.borrow().as_slice(),
            b"GET / HTTP/1.1\r\nHost: 127.0.0.1:12345\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn status_line_requires_valid_http_and_complete_code() {
        for line in [
            b"HTTP/1.1 100 Continue".as_slice(),
            b"HTTP/1.1 200 OK",
            b"HTTP/1.0 404 ",
            b"HTTP/1.1 503 ",
            b"HTTP/1.1 599 Error",
        ] {
            assert!(parse_status_line(line).is_some());
        }
        for line in [
            b"HTTP/2 200 OK".as_slice(),
            b"HTTP/1.1 2000 OK",
            b"HTTP/1.1 600 OK",
            b"HTTP/1.1 200\nOK",
            b"TLS DATA",
        ] {
            assert_eq!(parse_status_line(line), None);
        }
    }

    fn serve(
        response: &'static [u8],
        delay: Duration,
    ) -> (SocketAddr, thread::JoinHandle<Vec<u8>>) {
        serve_parts(b"", response, delay)
    }

    fn serve_parts(
        first: &'static [u8],
        second: &'static [u8],
        delay: Duration,
    ) -> (SocketAddr, thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut request = [0; 256];
            let size = stream.read(&mut request).unwrap();
            let _ = stream.write_all(first);
            thread::sleep(delay);
            let _ = stream.write_all(second);
            request[..size].to_vec()
        });
        (address, server)
    }

    #[test]
    fn local_http_statuses_and_non_http_fallback() {
        for (response, expected) in [
            (
                b"HTTP/1.1 200 OK\r\n\r\n".as_slice(),
                ReadinessResult::http(200),
            ),
            (
                b"HTTP/1.1 404 Not Found\r\n\r\n",
                ReadinessResult::http(404),
            ),
            (
                b"HTTP/1.1 503 Unavailable\r\n\r\n",
                ReadinessResult::http(503),
            ),
            (b"\x16\x03\x01 TLS", ReadinessResult::tcp()),
        ] {
            let (address, server) = serve(response, Duration::ZERO);
            assert_eq!(
                ReadinessProbe::new().probe(address, Duration::from_secs(1)),
                expected
            );
            let request = server.join().unwrap();
            assert!(request.starts_with(b"GET / HTTP/1.1\r\nHost: "));
            assert!(request.ends_with(b"Connection: close\r\n\r\n"));
        }
    }

    #[test]
    fn silent_peer_and_partial_status_obey_total_deadline() {
        for response in [b"".as_slice(), b"HTTP/1.1 200 OK\r\n"] {
            let (address, server) = serve(response, Duration::from_millis(200));
            let start = Instant::now();
            assert_eq!(
                ReadinessProbe::new().probe(address, Duration::from_millis(40)),
                ReadinessResult::tcp()
            );
            assert!(start.elapsed() < Duration::from_millis(500));
            server.join().unwrap();
        }

        let (address, server) = serve_parts(b"HTTP/1.1 2", b"00 OK\r\n", Duration::from_millis(80));
        let start = Instant::now();
        assert_eq!(
            ReadinessProbe::new().probe(address, Duration::from_millis(20)),
            ReadinessResult::tcp()
        );
        assert!(start.elapsed() < Duration::from_millis(500));
        server.join().unwrap();
    }

    #[test]
    fn split_http_status_is_recognized_before_deadline() {
        let (address, server) = serve_parts(b"HTTP/1.1 20", b"0 OK\r\n", Duration::from_millis(1));
        assert_eq!(
            ReadinessProbe::new().probe(address, Duration::from_secs(1)),
            ReadinessResult::http(200)
        );
        server.join().unwrap();
    }
}
