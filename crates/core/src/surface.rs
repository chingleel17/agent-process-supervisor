//! Host surface 的共用契約與可保存識別。

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::traits::{SpawnRequest, SpawnedProcess};
use crate::types::{BoundaryQuality, BoundaryReference, ProcessIdentity, ProcessStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SurfaceKind {
    Managed,
    Herdr,
}

/// Registry 可保存的 surface 定位資訊；邊界品質不代表已驗證停止權。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceReference {
    pub kind: SurfaceKind,
    pub workspace_id: Option<String>,
    pub pane_id: Option<String>,
    pub boundary_quality: BoundaryQuality,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceAvailability {
    pub available: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceSpawn {
    pub process: SpawnedProcess,
    pub surface: SurfaceReference,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputLimits {
    pub max_lines: usize,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSnapshot {
    pub text: String,
    pub truncated: bool,
}

/// 存活與停止由 backend 驗證程序身分及邊界；此介面不授予停止權。
pub trait HostSurfaceProvider {
    fn availability(&self) -> Result<SurfaceAvailability, CoreError>;
    fn spawn(&self, request: &SpawnRequest) -> Result<SurfaceSpawn, CoreError>;
    fn read_output(
        &self,
        request: &SpawnRequest,
        limits: OutputLimits,
    ) -> Result<OutputSnapshot, CoreError>;
    fn liveness(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError>;
    fn terminate(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_reference_round_trips_without_stoppable_claim() {
        let reference = SurfaceReference {
            kind: SurfaceKind::Managed,
            workspace_id: None,
            pane_id: None,
            boundary_quality: BoundaryQuality::Unverified,
        };
        let json = serde_json::to_value(&reference).unwrap();
        assert_eq!(json["kind"], "MANAGED");
        assert!(json.get("stoppable").is_none());
        assert_eq!(
            serde_json::from_value::<SurfaceReference>(json).unwrap(),
            reference
        );
    }
}
