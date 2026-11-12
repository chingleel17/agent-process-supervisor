//! 程序觀測證據；不可讀欄位必須保留缺失原因。

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MissingReason {
    AccessDenied,
    ProcessExited,
    Unsupported,
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Evidence<T> {
    Present(T),
    Missing(MissingReason),
}

impl<T> Evidence<T> {
    pub fn as_ref(&self) -> Evidence<&T> {
        match self {
            Self::Present(value) => Evidence::Present(value),
            Self::Missing(reason) => Evidence::Missing(reason.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listener {
    pub address: SocketAddr,
    pub pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessEvidence {
    pub pid: Evidence<u32>,
    /// Windows 為 FILETIME tick；Linux 為 /proc stat tick；macOS 為 epoch 微秒。
    pub start_time: Evidence<u64>,
    pub argv: Evidence<Vec<String>>,
    pub cwd: Evidence<String>,
    /// 空列表表示已成功盤點且沒有 listener；缺失表示無法盤點。
    pub listeners: Evidence<Vec<Listener>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_is_not_an_empty_observation() {
        let missing: Evidence<Vec<Listener>> = Evidence::Missing(MissingReason::AccessDenied);
        assert_ne!(missing, Evidence::Present(Vec::new()));
    }
}
