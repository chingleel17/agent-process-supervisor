//! Host surface 的共用契約與可保存識別。

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::protocol::HerdrTarget;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub herdr_target: Option<HerdrTarget>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub created_workspace: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub created_pane: bool,
    /// terminal 一旦變更即不可逆；舊資料缺 terminal_id 也不能取得停止權。
    #[serde(default, skip_serializing_if = "is_false")]
    pub stop_authority_lost: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

impl Default for SurfaceReference {
    fn default() -> Self {
        Self {
            kind: SurfaceKind::Managed,
            workspace_id: None,
            pane_id: None,
            boundary_quality: BoundaryQuality::Unverified,
            tab_id: None,
            terminal_id: None,
            herdr_target: None,
            created_workspace: false,
            created_pane: false,
            stop_authority_lost: false,
        }
    }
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
            ..SurfaceReference::default()
        };
        let json = serde_json::to_value(&reference).unwrap();
        assert_eq!(json["kind"], "MANAGED");
        assert!(json.get("stoppable").is_none());
        assert_eq!(
            serde_json::from_value::<SurfaceReference>(json).unwrap(),
            reference
        );
    }

    #[test]
    fn old_surface_reference_defaults_new_herdr_metadata() {
        #[derive(Deserialize)]
        struct LegacySurfaceReference {
            kind: SurfaceKind,
            workspace_id: Option<String>,
            pane_id: Option<String>,
            boundary_quality: BoundaryQuality,
        }
        let old = serde_json::json!({"kind":"HERDR","workspace_id":"w1","pane_id":"w1:p1","boundary_quality":"DEGRADED"});
        let reference: SurfaceReference = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(reference.tab_id, None);
        assert_eq!(reference.terminal_id, None);
        assert_eq!(reference.herdr_target, None);
        assert!(!reference.stop_authority_lost);
        assert!(!reference.created_workspace && !reference.created_pane);
        let mut updated = reference;
        updated.tab_id = Some("w1:t1".into());
        updated.terminal_id = Some("term-test".into());
        updated.herdr_target = Some(HerdrTarget::Endpoint("private-endpoint".into()));
        updated.created_pane = true;
        updated.stop_authority_lost = true;
        let wire = serde_json::to_value(&updated).unwrap();
        assert_eq!(
            wire["herdr_target"],
            serde_json::json!({"endpoint":"private-endpoint"})
        );
        let legacy: LegacySurfaceReference = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(legacy.kind, SurfaceKind::Herdr);
        assert_eq!(legacy.workspace_id.as_deref(), Some("w1"));
        assert_eq!(legacy.pane_id.as_deref(), Some("w1:p1"));
        assert_eq!(legacy.boundary_quality, BoundaryQuality::Degraded);
        assert_eq!(wire["stop_authority_lost"], true);
        assert_eq!(
            serde_json::from_value::<SurfaceReference>(wire).unwrap(),
            updated
        );
        assert_eq!(
            serde_json::from_value::<SurfaceReference>(old)
                .unwrap()
                .tab_id,
            None
        );
    }

    #[test]
    fn herdr_boundary_never_grants_stop_authority() {
        let reference = crate::types::BoundaryReference::HerdrPane {
            scope_id: "scope-1".into(),
        };
        assert_eq!(
            serde_json::to_value(reference).unwrap()["kind"],
            "HERDR_PANE"
        );
    }
}
