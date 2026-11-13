//! Host surface 抽象（tasks 6.1）。

use crate::error::CoreError;

/// Surface 的啟動與停止協定由 tasks 6.1 補齊。
pub trait HostSurfaceProvider {
    fn available(&self) -> Result<bool, CoreError>;
}
