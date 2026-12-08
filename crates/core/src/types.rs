//! 服務識別、ownership、狀態與 ensure 結果等共用型別。

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};

/// 已由呼叫端解析為 canonical 路徑的專案識別；路徑解析見 `project` 模組。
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
    ReleasedUnverified,
}

/// 寫入 Herdr 前的持久階段；只有 InputMaybeSubmitted 與 LegacyUnverified 不能證明未送命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HerdrPendingPhase {
    CreateMaybeSubmitted,
    SplitMaybeSubmitted,
    CreatedNoInput,
    InputMaybeSubmitted,
    LegacyUnverified,
}

impl HerdrPendingPhase {
    pub fn no_input_proven(self) -> bool {
        matches!(
            self,
            Self::CreateMaybeSubmitted | Self::SplitMaybeSubmitted | Self::CreatedNoInput
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrPending {
    pub service_key: ServiceKey,
    pub scope_id: ScopeId,
    pub phase: HerdrPendingPhase,
    pub surface: crate::surface::SurfaceReference,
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

/// readiness 與程序存活分開判定；無 port 的服務為 Unknown。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Readiness {
    Ready,
    Pending,
    Unhealthy,
    Unknown,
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
    WindowsJob {
        name: String,
    },
    ProcessGroup {
        pgid: i64,
        root_start_time: u64,
    },
    LinuxCgroup {
        path: String,
    },
    /// Herdr pane 只作候選定位，6.6 前不得據此取得停止權。
    HerdrPane {
        scope_id: String,
    },
    /// 暫代 backend 的識別，不對應任何作業系統邊界，不可用於取得停止權。
    Stub {
        root_start_time: u64,
    },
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
    pub readiness: Readiness,
    #[serde(default)]
    pub readiness_reason: Option<String>,
    pub host_surface: String,
    pub ownership: Ownership,
    pub boundary_quality: BoundaryQuality,
    pub boundary_reference: Option<BoundaryReference>,
    pub boundary_verified: bool,
    /// 僅供當次即時核對後的回應，不從 wire 或 registry 恢復為停止授權。
    #[serde(default, skip_deserializing)]
    pub herdr_stop_verified: bool,
    pub declared_port: Option<u16>,
    pub actual_port: Option<u16>,
    pub port_drifted: bool,
    pub started_by_session_id: Option<String>,
    pub last_verified: Option<String>,
    /// 只由 daemon 的 list 查詢即時填入；不儲存於 registry。
    #[serde(default)]
    pub log_size_warning: Option<LogSizeWarning>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogSizeWarning {
    pub size_bytes: u64,
    pub threshold_bytes: u64,
}

impl ScopeSummary {
    /// 尚未恢復的他域 scope 不可用本機相同 PID 重新取得控制權。
    pub fn needs_remote_verification(&self) -> bool {
        self.service_key.domain.0 != "local"
            && self.process_status == ProcessStatus::Unknown
            && !self.boundary_verified
    }

    pub fn persistence_warning(&self) -> Option<&'static str> {
        (self.host_surface == "managed"
            && self.ownership == Ownership::Managed
            && self.boundary_quality == BoundaryQuality::Unverified
            && self.boundary_reference.is_some())
        .then_some("PERSISTENCE_UNVERIFIED")
    }

    pub fn stoppable(&self) -> bool {
        matches!(self.ownership, Ownership::Managed | Ownership::Descendant)
            && (if self.host_surface == "herdr" {
                self.herdr_stop_verified
            } else {
                self.boundary_verified
                    && self.boundary_reference.as_ref().is_some_and(|reference| {
                        !matches!(
                            reference,
                            BoundaryReference::HerdrPane { .. } | BoundaryReference::Stub { .. }
                        )
                    })
            })
    }
}

impl Serialize for ScopeSummary {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct(
            "ScopeSummary",
            20 + usize::from(self.log_size_warning.is_some())
                + usize::from(self.persistence_warning().is_some()),
        )?;
        state.serialize_field("scope_id", &self.scope_id)?;
        state.serialize_field("service_key", &self.service_key)?;
        state.serialize_field("execution_domain", &self.service_key.domain)?;
        state.serialize_field("process_status", &self.process_status)?;
        state.serialize_field("owner_status", &self.owner_status)?;
        state.serialize_field("surface_status", &self.surface_status)?;
        state.serialize_field("readiness", &self.readiness)?;
        state.serialize_field("readiness_reason", &self.readiness_reason)?;
        state.serialize_field("host_surface", &self.host_surface)?;
        state.serialize_field("ownership", &self.ownership)?;
        state.serialize_field("boundary_quality", &self.boundary_quality)?;
        if let Some(warning) = self.persistence_warning() {
            state.serialize_field("persistence_warning", warning)?;
        }
        state.serialize_field("boundary_reference", &self.boundary_reference)?;
        state.serialize_field("boundary_verified", &self.boundary_verified)?;
        state.serialize_field("stoppable", &self.stoppable())?;
        state.serialize_field("declared_port", &self.declared_port)?;
        state.serialize_field("actual_port", &self.actual_port)?;
        state.serialize_field("port_drifted", &self.port_drifted)?;
        state.serialize_field("started_by_session_id", &self.started_by_session_id)?;
        state.serialize_field("last_verified", &self.last_verified)?;
        if let Some(warning) = self.log_size_warning {
            state.serialize_field("log_size_warning", &warning)?;
        }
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

/// 當次監聽埠盤點的結果，不構成程序身分或停止授權。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortConflictEvidence {
    pub execution_domain: ExecutionDomain,
    pub port: u16,
    pub listener_pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureResponse {
    pub result: EnsureResult,
    #[serde(flatten)]
    pub scope: ScopeSummary,
    pub started_new_process: bool,
    pub readiness_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface_fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_conflict: Option<PortConflictEvidence>,
}

/// 完整 scope 資料；`ScopeSummary` 之外的欄位供程序身分驗證使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRecord {
    pub summary: ScopeSummary,
    pub argv_fingerprint: String,
    pub pid_start_time: Option<u64>,
}

/// scope 啟動時的補充資料，供 inspect、logs 與衝突摘要使用；argv 必須先遮罩機密。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeLaunch {
    pub scope_id: ScopeId,
    pub argv_redacted: Vec<String>,
    pub cwd: String,
    pub log_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_file_id: Option<String>,
    pub root_pid: Option<u32>,
    pub surface: crate::surface::SurfaceReference,
}

/// 稽核與診斷事件；details 必須先遮罩機密。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeEvent {
    pub scope_id: ScopeId,
    /// 例如 `started`、`reused`、`stop_requested`、`stopped`、`exited`。
    pub kind: String,
    /// 呼叫入口，例如 `cli`、`tui`、`daemon`。
    pub source: String,
    pub details: String,
}
