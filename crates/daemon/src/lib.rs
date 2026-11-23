//! daemon 功能；未來由 agent-proc 執行檔啟動。

#[cfg(feature = "herdr-acceptance")]
pub mod acceptance;
pub mod coordinator;
pub mod ipc;
pub mod managed_surface;
pub mod placement;
pub mod platform;
pub mod server;
pub mod stub_backend;
