//! 所有介面共用的錯誤碼與 typed error。

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidRequest,
    InitConflict,
    PolicyDenied,
    PortConflict,
    ServiceConflict,
    IdentityUnverified,
    BoundaryDegraded,
    PersistenceUnverified,
    SurfaceUnavailable,
    SurfaceUnreachable,
    StartFailed,
    StopTimeout,
    CleanupIncomplete,
    Unauthorized,
}

#[derive(Debug, Error, Serialize, Deserialize)]
#[error("{code:?}: {message}")]
pub struct CoreError {
    pub code: ErrorCode,
    pub message: String,
}
