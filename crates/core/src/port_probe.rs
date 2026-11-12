//! 在明確的逾時內探測 IPv4／IPv6 TCP 連線；連線成功不是身分或健康證據。

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::Duration;

pub const DRIFT_RANGE: u16 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortResult {
    pub declared_port: u16,
    pub actual_port: u16,
    pub address: SocketAddr,
    pub port_drifted: bool,
}

pub trait TcpConnector {
    fn connect(&self, address: SocketAddr, timeout: Duration) -> io::Result<()>;
}

pub struct SystemTcpConnector;

impl TcpConnector for SystemTcpConnector {
    fn connect(&self, address: SocketAddr, timeout: Duration) -> io::Result<()> {
        TcpStream::connect_timeout(&address, timeout).map(|_| ())
    }
}

pub struct PortProbe<C = SystemTcpConnector> {
    connector: C,
    timeout: Duration,
}

impl PortProbe<SystemTcpConnector> {
    pub fn new(timeout: Duration) -> Self {
        Self::with_connector(SystemTcpConnector, timeout)
    }
}

impl<C: TcpConnector> PortProbe<C> {
    pub fn with_connector(connector: C, timeout: Duration) -> Self {
        Self { connector, timeout }
    }

    /// 每個位址最多連線一次，每次均受注入的逾時限制。
    pub fn scan(&self, declared_port: u16) -> Vec<PortResult> {
        let mut results = Vec::new();
        for port in declared_port..=declared_port.saturating_add(DRIFT_RANGE) {
            for address in [
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
            ] {
                if self.connector.connect(address, self.timeout).is_ok() {
                    results.push(PortResult {
                        declared_port,
                        actual_port: port,
                        address,
                        port_drifted: port != declared_port,
                    });
                }
            }
        }
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Connector {
        calls: RefCell<Vec<(SocketAddr, Duration)>>,
        open_port: Option<u16>,
    }

    impl TcpConnector for Connector {
        fn connect(&self, address: SocketAddr, timeout: Duration) -> io::Result<()> {
            self.calls.borrow_mut().push((address, timeout));
            if Some(address.port()) == self.open_port {
                Ok(())
            } else {
                Err(io::ErrorKind::ConnectionRefused.into())
            }
        }
    }

    #[test]
    fn drift_and_timeout_are_explicit() {
        let connector = Connector {
            calls: RefCell::new(Vec::new()),
            open_port: Some(5174),
        };
        let probe = PortProbe::with_connector(connector, Duration::from_millis(25));
        let found = probe.scan(5173);
        assert_eq!(found.len(), 2);
        assert!(
            found
                .iter()
                .all(|result| result.port_drifted && result.actual_port == 5174)
        );
        let calls = probe.connector.calls.borrow();
        assert_eq!(calls.len(), 22);
        assert!(
            calls
                .iter()
                .all(|(_, timeout)| *timeout == Duration::from_millis(25))
        );
    }

    #[test]
    fn upper_bound_and_absent_listener() {
        let connector = Connector {
            calls: RefCell::new(Vec::new()),
            open_port: None,
        };
        let probe = PortProbe::with_connector(connector, Duration::from_millis(1));
        assert!(probe.scan(65530).is_empty());
        let calls = probe.connector.calls.borrow();
        assert_eq!(calls.len(), 12);
        assert_eq!(calls.last().unwrap().0.port(), u16::MAX);
    }
}
