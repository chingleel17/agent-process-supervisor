//! 服務識別、狀態與平台實作共用的契約。
//!
//! 各子模組由不同任務負責：`project`（3.2）、`fingerprint`（3.3）、
//! `port_probe`（3.7）、`redact`（3.14）。

pub mod discovery;
pub mod error;
pub mod evidence;
pub mod fingerprint;
pub mod port_probe;
pub mod project;
pub mod protocol;
pub mod readiness;
pub mod redact;
pub mod surface;
pub mod traits;
pub mod types;

pub use error::{CoreError, ErrorCode};
pub use surface::HostSurfaceProvider;
pub use traits::{ProcessBackend, ProcessObserver, Registry, SpawnRequest, SpawnedProcess};
pub use types::*;

#[cfg(test)]
mod tests;
