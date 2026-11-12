//! 服務識別、狀態與平台實作共用的契約。

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

/// 已由呼叫端解析為 canonical 路徑的專案識別；路徑解析屬於後續任務。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectId(pub String);

/// 執行域識別，可表示本機或後續的 `wsl:<distro>` 執行域。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExecutionDomain(pub String);

/// 同一服務的識別鍵；port 與執行位置不參與比對。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ServiceKey {
    pub project: ProjectId,
    pub domain: ExecutionDomain,
    pub service_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ScopeId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Ownership {
    Managed,
    Descendant,
    Observed,
    Suspected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ProcessStatus {
    Created,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OwnerStatus {
    Active,
    Ended,
    Unreachable,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SurfaceStatus {
    Active,
    Unreachable,
    Gone,
}

/// 邊界品質不等同於目前是否已重新驗證停止權。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BoundaryQuality {
    Verified,
    Degraded,
    Unverified,
}

/// 可保存於 registry 的邊界識別，不包含任何作業系統 handle。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BoundaryReference {
    WindowsJob { name: String },
    ProcessGroup { pgid: i64, root_start_time: u64 },
    LinuxCgroup { path: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub domain: ExecutionDomain,
    pub pid: u32,
    pub start_time: u64,
}

/// 三種狀態彼此獨立；`stoppable` 由 ownership 與已驗證的邊界即時計算。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ScopeSummary {
    pub scope_id: ScopeId,
    pub service_key: ServiceKey,
    pub process_status: ProcessStatus,
    pub owner_status: OwnerStatus,
    pub surface_status: SurfaceStatus,
    pub host_surface: String,
    pub ownership: Ownership,
    pub boundary_quality: BoundaryQuality,
    pub boundary_reference: Option<BoundaryReference>,
    pub boundary_verified: bool,
    pub declared_port: Option<u16>,
    pub actual_port: Option<u16>,
    pub port_drifted: bool,
    pub started_by_session_id: Option<String>,
    pub last_verified: Option<String>,
}

impl ScopeSummary {
    pub fn stoppable(&self) -> bool {
        matches!(self.ownership, Ownership::Managed | Ownership::Descendant)
            && self.boundary_verified
            && self.boundary_reference.is_some()
    }
}

impl Serialize for ScopeSummary {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("ScopeSummary", 17)?;
        state.serialize_field("scope_id", &self.scope_id)?;
        state.serialize_field("service_key", &self.service_key)?;
        state.serialize_field("execution_domain", &self.service_key.domain)?;
        state.serialize_field("process_status", &self.process_status)?;
        state.serialize_field("owner_status", &self.owner_status)?;
        state.serialize_field("surface_status", &self.surface_status)?;
        state.serialize_field("host_surface", &self.host_surface)?;
        state.serialize_field("ownership", &self.ownership)?;
        state.serialize_field("boundary_quality", &self.boundary_quality)?;
        state.serialize_field("boundary_reference", &self.boundary_reference)?;
        state.serialize_field("boundary_verified", &self.boundary_verified)?;
        state.serialize_field("stoppable", &self.stoppable())?;
        state.serialize_field("declared_port", &self.declared_port)?;
        state.serialize_field("actual_port", &self.actual_port)?;
        state.serialize_field("port_drifted", &self.port_drifted)?;
        state.serialize_field("started_by_session_id", &self.started_by_session_id)?;
        state.serialize_field("last_verified", &self.last_verified)?;
        state.end()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EnsureResult {
    Started,
    ReusedExisting,
    ReusedUnhealthy,
    PortConflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureResponse {
    pub result: EnsureResult,
    #[serde(flatten)]
    pub scope: ScopeSummary,
    pub started_new_process: bool,
    pub readiness_pending: bool,
}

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

/// 平台 backend 僅接受具備明確識別的停止目標，不以 PID 或 port 猜測。
pub trait ProcessBackend {
    fn spawn(&self, request: &SpawnRequest) -> Result<SpawnedProcess, CoreError>;
    fn inspect(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<ProcessStatus, CoreError>;
    /// 實作須在停止前重新核對程序身分與邊界。
    fn terminate(
        &self,
        boundary: &BoundaryReference,
        identity: &ProcessIdentity,
    ) -> Result<(), CoreError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub service_key: ServiceKey,
    pub argv: Vec<String>,
    pub cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnedProcess {
    pub identity: ProcessIdentity,
    pub boundary: BoundaryReference,
    pub boundary_quality: BoundaryQuality,
}

/// 後續的持久化實作可依鍵查詢及寫入 scope。
pub trait Registry {
    fn get(&self, key: &ServiceKey) -> Result<Option<ScopeSummary>, CoreError>;
    fn save(&self, scope: &ScopeSummary) -> Result<(), CoreError>;
}

/// 後續的作業系統觀測實作應以 domain 與 PID 查詢程序身分。
pub trait ProcessObserver {
    fn inspect(
        &self,
        domain: &ExecutionDomain,
        pid: u32,
    ) -> Result<Option<ProcessIdentity>, CoreError>;
}

/// Surface 的啟動與停止協定留待後續任務補齊。
pub trait HostSurfaceProvider {
    fn available(&self) -> Result<bool, CoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

    fn summary(ownership: Ownership) -> ScopeSummary {
        ScopeSummary {
            scope_id: ScopeId("scope-1".into()),
            service_key: ServiceKey {
                project: ProjectId("C:/work/app".into()),
                domain: ExecutionDomain("native".into()),
                service_name: "web".into(),
            },
            process_status: ProcessStatus::Running,
            owner_status: OwnerStatus::Ended,
            surface_status: SurfaceStatus::Active,
            host_surface: "managed".into(),
            ownership,
            boundary_quality: BoundaryQuality::Verified,
            boundary_reference: Some(BoundaryReference::WindowsJob {
                name: "job-1".into(),
            }),
            boundary_verified: true,
            declared_port: Some(5173),
            actual_port: Some(5174),
            port_drifted: true,
            started_by_session_id: None,
            last_verified: Some("2026-11-12T00:00:00Z".into()),
        }
    }

    #[test]
    fn service_key_does_not_include_port() {
        let first = summary(Ownership::Managed);
        let mut second = first.clone();
        second.declared_port = Some(5180);
        assert_eq!(first.service_key, second.service_key);
        assert!(
            !to_value(&first.service_key)
                .unwrap()
                .to_string()
                .contains("port")
        );
    }

    #[test]
    fn only_verified_owned_boundaries_are_stoppable() {
        for ownership in [Ownership::Observed, Ownership::Suspected] {
            let scope = summary(ownership);
            assert!(!scope.stoppable());
            assert_eq!(to_value(&scope).unwrap()["stoppable"], false);
        }
        let mut scope = summary(Ownership::Managed);
        assert!(scope.stoppable());
        scope.boundary_verified = false;
        assert!(!scope.stoppable());
        scope.boundary_verified = true;
        scope.boundary_reference = None;
        assert!(!scope.stoppable());
        scope.boundary_reference = summary(Ownership::Managed).boundary_reference;
        scope.ownership = Ownership::Descendant;
        assert!(scope.stoppable());
    }

    #[test]
    fn process_and_owner_status_remain_independent() {
        let scope = summary(Ownership::Managed);
        assert_eq!(scope.process_status, ProcessStatus::Running);
        assert_eq!(scope.owner_status, OwnerStatus::Ended);
    }

    #[test]
    fn ensure_json_has_snake_case_fields_and_uppercase_values() {
        let response = EnsureResponse {
            result: EnsureResult::ReusedExisting,
            scope: summary(Ownership::Observed),
            started_new_process: false,
            readiness_pending: false,
        };
        let value = to_value(&response).unwrap();
        assert_eq!(value["result"], "REUSED_EXISTING");
        assert_eq!(value["process_status"], "RUNNING");
        assert_eq!(value["owner_status"], "ENDED");
        assert_eq!(value["service_key"]["service_name"], "web");
        assert_eq!(value["execution_domain"], "native");
        assert_eq!(value["boundary_reference"]["kind"], "WINDOWS_JOB");
        assert_eq!(value["stoppable"], false);
        for field in [
            "scope_id",
            "host_surface",
            "ownership",
            "declared_port",
            "actual_port",
            "port_drifted",
            "started_new_process",
            "last_verified",
        ] {
            assert!(value.get(field).is_some(), "缺少欄位 {field}");
        }
        assert_eq!(
            serde_json::from_value::<EnsureResponse>(value).unwrap(),
            response
        );
    }

    #[test]
    fn received_stoppable_is_recomputed_from_ownership_and_boundary() {
        let mut value = to_value(summary(Ownership::Observed)).unwrap();
        value["stoppable"] = json!(true);
        let scope: ScopeSummary = serde_json::from_value(value).unwrap();
        assert!(!scope.stoppable());
        assert_eq!(to_value(scope).unwrap()["stoppable"], false);
    }

    #[test]
    fn ensure_results_match_spec() {
        for (result, expected) in [
            (EnsureResult::Started, "STARTED"),
            (EnsureResult::ReusedExisting, "REUSED_EXISTING"),
            (EnsureResult::ReusedUnhealthy, "REUSED_UNHEALTHY"),
            (EnsureResult::PortConflict, "PORT_CONFLICT"),
        ] {
            assert_eq!(to_value(result).unwrap(), json!(expected));
        }
    }

    #[test]
    fn error_codes_match_registry_spec() {
        let cases = [
            (ErrorCode::InvalidRequest, "INVALID_REQUEST"),
            (ErrorCode::InitConflict, "INIT_CONFLICT"),
            (ErrorCode::PolicyDenied, "POLICY_DENIED"),
            (ErrorCode::PortConflict, "PORT_CONFLICT"),
            (ErrorCode::ServiceConflict, "SERVICE_CONFLICT"),
            (ErrorCode::IdentityUnverified, "IDENTITY_UNVERIFIED"),
            (ErrorCode::BoundaryDegraded, "BOUNDARY_DEGRADED"),
            (ErrorCode::PersistenceUnverified, "PERSISTENCE_UNVERIFIED"),
            (ErrorCode::SurfaceUnavailable, "SURFACE_UNAVAILABLE"),
            (ErrorCode::SurfaceUnreachable, "SURFACE_UNREACHABLE"),
            (ErrorCode::StartFailed, "START_FAILED"),
            (ErrorCode::StopTimeout, "STOP_TIMEOUT"),
            (ErrorCode::CleanupIncomplete, "CLEANUP_INCOMPLETE"),
            (ErrorCode::Unauthorized, "UNAUTHORIZED"),
        ];
        for (code, expected) in cases {
            assert_eq!(to_value(code).unwrap(), json!(expected));
            assert_eq!(
                serde_json::from_value::<ErrorCode>(json!(expected)).unwrap(),
                code
            );
        }
        let error = CoreError {
            code: ErrorCode::PolicyDenied,
            message: "無停止權".into(),
        };
        assert_eq!(to_value(error).unwrap()["code"], "POLICY_DENIED");
    }
}
