//! CLI、TUI 與 daemon 共用的請求／回應契約。
//!
//! client 端負責解析專案與 cwd（以呼叫端的工作目錄為準），daemon 只接受
//! 已 canonical 化的識別，不自行猜測專案。

use serde::{Deserialize, Serialize};

use crate::discovery::MatchCriterion;
use crate::error::ErrorCode;
use crate::readiness::ReadinessBasis;
use crate::types::{
    EnsureResponse, ExecutionDomain, ProcessIdentity, ProjectId, ScopeId, ScopeSummary,
};

/// readiness 等待上限的預設值（毫秒）。
pub const DEFAULT_READINESS_TIMEOUT_MS: u64 = 10_000;
/// logs 未指定時的預設行數上限。
pub const DEFAULT_LOG_LINES: usize = 200;
/// logs 未指定時的預設位元組上限。
pub const DEFAULT_LOG_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfacePreference {
    Auto,
    Managed,
    Herdr,
}

/// `Ensure` 走完整去重流程；`Start` 略過 fingerprint 與外部 discovery，
/// 但同 ServiceKey 已有存活 scope 時仍回 SERVICE_CONFLICT。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchMode {
    Ensure,
    Start,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureRequest {
    pub project: ProjectId,
    /// canonical 的專案根目錄，供 discovery 比對候選程序的 cwd。
    pub project_root: String,
    pub domain: ExecutionDomain,
    pub service_name: String,
    /// 原樣傳遞的啟動命令，不得為空。
    pub argv: Vec<String>,
    /// 服務程序的工作目錄，與專案身分分開。
    pub cwd: String,
    pub declared_port: Option<u16>,
    pub surface: SurfacePreference,
    pub create_workspace: bool,
    pub session_id: Option<String>,
    pub mode: LaunchMode,
    pub readiness_timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRequest {
    /// `None` 表示同一 daemon 已知的全部專案。
    pub project: Option<ProjectId>,
    pub refresh: bool,
}

/// 以名稱指定時必須限定 project 與 domain，且須唯一解析。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum ScopeTarget {
    Id {
        scope_id: ScopeId,
    },
    Name {
        project: ProjectId,
        domain: ExecutionDomain,
        service_name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectRequest {
    pub target: ScopeTarget,
    pub refresh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogsRequest {
    pub target: ScopeTarget,
    pub max_lines: usize,
    pub max_bytes: usize,
}

/// 僅供稽核分類，不構成停止授權。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerSource {
    Cli,
    Tui,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopRequest {
    pub target: ScopeTarget,
    pub dry_run: bool,
    pub source: CallerSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopFailure {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupReport {
    /// 呼叫 backend 停止序列的次數；優雅／強制階段由各平台 backend 執行。
    pub attempts: u32,
    pub complete: bool,
    pub remaining: Vec<ProcessIdentity>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopResponse {
    #[serde(flatten)]
    pub scope: ScopeSummary,
    pub dry_run: bool,
    pub source: CallerSource,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub root_pid: Option<u32>,
    pub members: Vec<ProcessMember>,
    pub cleanup: CleanupReport,
    pub error: Option<StopFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMember {
    pub pid: u32,
    pub start_time: Option<u64>,
    /// 已遮罩機密的命令摘要。
    pub command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeDetail {
    #[serde(flatten)]
    pub summary: ScopeSummary,
    /// 已遮罩機密的啟動命令。
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub log_path: Option<String>,
    pub root_pid: Option<u32>,
    pub members: Vec<ProcessMember>,
    pub matched_by: Vec<MatchCriterion>,
    /// `stoppable` 為 false 時的原因。
    pub unstoppable_reason: Option<String>,
    pub readiness_basis: ReadinessBasis,
    pub http_status: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Status,
    Shutdown,
    Ensure(Box<EnsureRequest>),
    List(ListRequest),
    Inspect(InspectRequest),
    Logs(LogsRequest),
    Stop(StopRequest),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Pong,
    Status {
        pid: u32,
        protocol_version: u32,
    },
    Shutdown,
    Ensure(Box<EnsureResponse>),
    List {
        scopes: Vec<ScopeSummary>,
    },
    Inspect(Box<ScopeDetail>),
    Logs {
        text: String,
        truncated: bool,
    },
    Stop(Box<StopResponse>),
    /// 業務錯誤；`existing` 供 SERVICE_CONFLICT、PORT_CONFLICT 等附上既有 scope 摘要。
    Error {
        code: ErrorCode,
        message: String,
        existing: Option<Box<ScopeSummary>>,
    },
}

impl Response {
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Error {
            code,
            message: message.into(),
            existing: None,
        }
    }
}

/// daemon 端的請求處理介面；IPC 層只負責傳輸與版本握手。
pub trait RequestHandler: Send + Sync {
    fn handle(&self, request: Request) -> Response;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_error_use_stable_tags() {
        let request = Request::List(ListRequest {
            project: None,
            refresh: true,
        });
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["operation"], "list");
        assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request);

        let error = Response::error(ErrorCode::ServiceConflict, "同鍵服務命令不同");
        let json = serde_json::to_value(&error).unwrap();
        assert_eq!(json["kind"], "error");
        assert_eq!(json["code"], "SERVICE_CONFLICT");
    }

    #[test]
    fn scope_target_distinguishes_id_and_name() {
        let target = ScopeTarget::Name {
            project: ProjectId("C:/work/app".into()),
            domain: ExecutionDomain("local".into()),
            service_name: "web".into(),
        };
        let json = serde_json::to_value(&target).unwrap();
        assert_eq!(json["by"], "name");
        assert_eq!(serde_json::from_value::<ScopeTarget>(json).unwrap(), target);
    }

    #[test]
    fn stop_request_keeps_preview_and_audit_source_explicit() {
        let request = Request::Stop(StopRequest {
            target: ScopeTarget::Id {
                scope_id: ScopeId("scope-test".into()),
            },
            dry_run: true,
            source: CallerSource::Cli,
        });
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["operation"], "stop");
        assert_eq!(value["dry_run"], true);
        assert_eq!(value["source"], "cli");
        assert_eq!(value["target"]["scope_id"], "scope-test");
        assert_eq!(serde_json::from_value::<Request>(value).unwrap(), request);
    }
}
