//! CLI、TUI 與 daemon 共用的請求／回應契約。
//!
//! client 端負責解析專案與 cwd（以呼叫端的工作目錄為準），daemon 只接受
//! 已 canonical 化的識別，不自行猜測專案。

use serde::{Deserialize, Serialize};

use crate::discovery::{CandidateSourceDetail, MatchCriterion};
use crate::error::ErrorCode;
use crate::evidence::Evidence;
use crate::readiness::ReadinessBasis;
use crate::surface::SurfaceKind;
use crate::types::{
    EnsureResponse, ExecutionDomain, HerdrPendingPhase, Ownership, ProcessIdentity, ProcessStatus,
    ProjectId, ScopeId, ScopeSummary,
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

/// 本次請求指定的 Herdr 端點或 session；與 Agent 來源標籤分開。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HerdrTarget {
    Endpoint(String),
    Session(String),
    #[default]
    Default,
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
    #[serde(default)]
    pub ci: bool,
    #[serde(default)]
    pub herdr_target: HerdrTarget,
    pub mode: LaunchMode,
    pub readiness_timeout_ms: u64,
}

/// 同鍵衝突時顯示的本次請求；ServiceKey 由既有 scope 摘要提供。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRequestSummary {
    pub mode: LaunchMode,
    pub argv_redacted: Vec<String>,
    pub cwd: String,
    pub declared_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRequest {
    /// `None` 表示同一 daemon 已知的全部專案。
    pub project: Option<ProjectId>,
    pub refresh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoverRequest {
    /// 呼叫端解析出的絕對專案根目錄。
    pub project_root: String,
    #[serde(default)]
    pub herdr_target: HerdrTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfacesRequest {
    #[serde(default)]
    pub herdr_target: HerdrTarget,
}

/// 唯讀候選的顯示資料；不包含 scope_id 或可供重用的 fingerprint。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredProcess {
    pub pid: u32,
    pub ownership: Ownership,
    pub stoppable: bool,
    pub cwd: Evidence<String>,
    pub argv: Evidence<Vec<String>>,
    pub identity: Evidence<ProcessIdentity>,
    pub sources: Vec<CandidateSourceDetail>,
    pub matched_by: Vec<MatchCriterion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceReport {
    pub kind: SurfaceKind,
    pub available: bool,
    pub reason: Option<String>,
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
    /// 刷新程序狀態時略過 readiness 探測；僅在 `refresh` 為 true 時生效。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_readiness: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogsRequest {
    pub target: ScopeTarget,
    pub max_lines: usize,
    pub max_bytes: usize,
    /// 從這個原始檔案位移續讀 managed 日誌。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_offset: Option<u64>,
    /// 首次追蹤時讀取有界尾段，並回傳續讀位移。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub follow: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogSource {
    Managed,
    Herdr,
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
pub struct ResolvePendingRequest {
    pub scope_id: ScopeId,
    pub acknowledge_duplicate_risk: bool,
    pub source: CallerSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvePendingResponse {
    pub scope_id: ScopeId,
    pub resolution: String,
    pub previous_phase: HerdrPendingPhase,
    pub process_status: ProcessStatus,
    pub stoppable: bool,
    pub risk: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_candidate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unstoppable_reason: Option<String>,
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
    Discover(DiscoverRequest),
    Surfaces(SurfacesRequest),
    Inspect(InspectRequest),
    Logs(LogsRequest),
    Stop(StopRequest),
    ResolvePending(ResolvePendingRequest),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Pong,
    Status {
        pid: u32,
        protocol_version: u32,
        #[serde(default)]
        herdr_reconcile_interval_seconds: u64,
    },
    Shutdown,
    Ensure(Box<EnsureResponse>),
    List {
        scopes: Vec<ScopeSummary>,
    },
    Discover {
        project: ProjectId,
        candidates: Vec<DiscoveredProcess>,
        truncated: bool,
    },
    Surfaces {
        surfaces: Vec<SurfaceReport>,
    },
    Inspect(Box<ScopeDetail>),
    Logs {
        text: String,
        truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<LogSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reset: bool,
    },
    Stop(Box<StopResponse>),
    ResolvePending(ResolvePendingResponse),
    /// 業務錯誤；SERVICE_CONFLICT 附上既有 scope 與本次請求摘要。
    Error {
        code: ErrorCode,
        message: String,
        existing: Option<Box<ScopeSummary>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested: Option<Box<LaunchRequestSummary>>,
    },
}

impl Response {
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Error {
            code,
            message: message.into(),
            existing: None,
            requested: None,
        }
    }
}

/// daemon 端的請求處理介面；IPC 層只負責傳輸與版本握手。
pub trait RequestHandler: Send + Sync {
    fn handle(&self, request: Request) -> Response;
    fn start_background(self: std::sync::Arc<Self>) {}
    fn stop_background(&self) {}
    fn herdr_reconcile_interval_seconds(&self) -> u64 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

    #[test]
    fn diagnostic_requests_and_surface_results_have_stable_wire_fields() {
        let discover = json!({"operation":"discover", "project_root":"/work", "herdr_target":{"session":"dev"}});
        let surfaces = json!({"operation":"surfaces", "herdr_target":"default"});
        for wire in [discover, surfaces] {
            let request = serde_json::from_value::<Request>(wire.clone()).unwrap();
            assert_eq!(to_value(request).unwrap(), wire);
        }
        let report = json!({"kind":"surfaces", "surfaces":[
            {"kind":"MANAGED", "available":true, "reason":null},
            {"kind":"HERDR", "available":false, "reason":"endpoint_not_found"}
        ]});
        assert_eq!(
            to_value(serde_json::from_value::<Response>(report.clone()).unwrap()).unwrap(),
            report
        );
    }

    #[derive(Deserialize)]
    struct LegacyEnsureRequest {
        project: ProjectId,
        project_root: String,
        domain: ExecutionDomain,
        service_name: String,
        argv: Vec<String>,
        cwd: String,
        declared_port: Option<u16>,
        surface: SurfacePreference,
        create_workspace: bool,
        session_id: Option<String>,
        mode: LaunchMode,
        readiness_timeout_ms: u64,
    }

    #[test]
    fn herdr_target_has_stable_wire_values_and_default() {
        for (target, wire) in [
            (HerdrTarget::Default, json!("default")),
            (
                HerdrTarget::Session("dev".into()),
                json!({ "session": "dev" }),
            ),
            (
                HerdrTarget::Endpoint("local.sock".into()),
                json!({ "endpoint": "local.sock" }),
            ),
        ] {
            assert_eq!(to_value(&target).unwrap(), wire);
            assert_eq!(serde_json::from_value::<HerdrTarget>(wire).unwrap(), target);
        }
        assert_eq!(HerdrTarget::default(), HerdrTarget::Default);
    }

    #[test]
    fn ensure_request_fields_are_backward_compatible() {
        let legacy = json!({
            "project": "C:/work/app", "project_root": "C:/work/app",
            "domain": "local", "service_name": "web", "argv": ["vite"],
            "cwd": "C:/work/app", "declared_port": null, "surface": "auto",
            "create_workspace": false, "session_id": "agent-session",
            "mode": "ensure", "readiness_timeout_ms": 1000
        });
        let request: EnsureRequest = serde_json::from_value(legacy.clone()).unwrap();
        assert!(!request.ci);
        assert_eq!(request.herdr_target, HerdrTarget::Default);
        assert_eq!(request.session_id.as_deref(), Some("agent-session"));

        let mut updated = request;
        updated.ci = true;
        updated.herdr_target = HerdrTarget::Session("herdr-session".into());
        let wire = to_value(&updated).unwrap();
        assert_eq!(wire["ci"], true);
        assert_eq!(wire["herdr_target"], json!({ "session": "herdr-session" }));
        let old: LegacyEnsureRequest = serde_json::from_value(wire).unwrap();
        assert_eq!(old.project, ProjectId("C:/work/app".into()));
        assert_eq!(old.project_root, "C:/work/app");
        assert_eq!(old.domain, ExecutionDomain("local".into()));
        assert_eq!(old.service_name, "web");
        assert_eq!(old.argv, vec!["vite"]);
        assert_eq!(old.cwd, "C:/work/app");
        assert_eq!(old.declared_port, None);
        assert_eq!(old.surface, SurfacePreference::Auto);
        assert!(!old.create_workspace);
        assert_eq!(old.session_id.as_deref(), Some("agent-session"));
        assert_eq!(old.mode, LaunchMode::Ensure);
        assert_eq!(old.readiness_timeout_ms, 1000);
    }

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
    fn conflict_request_summary_is_backward_compatible() {
        #[derive(Debug, PartialEq, Eq, Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum LegacyResponse {
            Error {
                code: ErrorCode,
                message: String,
                existing: Option<Box<ScopeSummary>>,
            },
        }

        let legacy = json!({
            "kind": "error", "code": "SERVICE_CONFLICT",
            "message": "同鍵服務命令不同", "existing": null
        });
        let mut error: Response = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(to_value(&error).unwrap(), legacy);
        let Response::Error { requested, .. } = &mut error else {
            panic!("預期錯誤回應");
        };
        *requested = Some(Box::new(LaunchRequestSummary {
            mode: LaunchMode::Ensure,
            argv_redacted: vec!["preview".into()],
            cwd: "/work".into(),
            declared_port: Some(5173),
        }));
        let wire = to_value(&error).unwrap();
        assert_eq!(wire["requested"]["argv_redacted"], json!(["preview"]));
        assert_eq!(
            serde_json::from_value::<Response>(wire.clone()).unwrap(),
            error
        );
        assert_eq!(
            serde_json::from_value::<LegacyResponse>(wire).unwrap(),
            serde_json::from_value::<LegacyResponse>(legacy).unwrap()
        );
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

    #[test]
    fn pending_resolution_requires_explicit_flag_and_has_stable_wire_shape() {
        let request = Request::ResolvePending(ResolvePendingRequest {
            scope_id: ScopeId("scope-test".into()),
            acknowledge_duplicate_risk: true,
            source: CallerSource::Cli,
        });
        let value = to_value(&request).unwrap();
        assert_eq!(value["operation"], "resolve_pending");
        assert_eq!(value["acknowledge_duplicate_risk"], true);
        assert_eq!(serde_json::from_value::<Request>(value).unwrap(), request);
        let response = Response::ResolvePending(ResolvePendingResponse {
            scope_id: ScopeId("scope-test".into()),
            resolution: "released_unverified".into(),
            previous_phase: HerdrPendingPhase::InputMaybeSubmitted,
            process_status: ProcessStatus::ReleasedUnverified,
            stoppable: false,
            risk: "may_duplicate_launch".into(),
        });
        let wire = to_value(&response).unwrap();
        assert_eq!(wire["previous_phase"], "input_maybe_submitted");
        assert_eq!(wire["process_status"], "RELEASED_UNVERIFIED");
        assert_eq!(wire["risk"], "may_duplicate_launch");
    }

    #[test]
    fn inspect_skip_readiness_preserves_legacy_wire_format() {
        let legacy = json!({"operation":"inspect","target":{"by":"id","scope_id":"scope-test"},"refresh":true});
        let request: Request = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(to_value(request).unwrap(), legacy);

        let mut updated = legacy;
        updated["skip_readiness"] = json!(true);
        let request: Request = serde_json::from_value(updated.clone()).unwrap();
        assert_eq!(to_value(request).unwrap(), updated);
    }

    #[test]
    fn managed_log_cursor_fields_preserve_legacy_wire_format() {
        let legacy = json!({"operation":"logs","target":{"by":"id","scope_id":"scope-test"},
            "max_lines":10,"max_bytes":100});
        let request: Request = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(to_value(&request).unwrap(), legacy);
        let Request::Logs(mut request) = request else {
            panic!("預期日誌請求");
        };
        assert_eq!(request.after_offset, None);
        assert!(!request.follow);
        request.follow = true;
        request.after_offset = Some(42);
        let wire = to_value(Request::Logs(request.clone())).unwrap();
        assert_eq!(wire["after_offset"], 42);
        assert_eq!(wire["follow"], true);
        #[derive(Deserialize)]
        struct LegacyLogsRequest {
            target: ScopeTarget,
            max_lines: usize,
            max_bytes: usize,
        }
        let old: LegacyLogsRequest = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(old.target, request.target);
        assert_eq!((old.max_lines, old.max_bytes), (10, 100));
        assert_eq!(
            serde_json::from_value::<Request>(wire).unwrap(),
            Request::Logs(request)
        );

        let legacy = json!({"kind":"logs","text":"old","truncated":false,"source":"managed"});
        let response: Response = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(to_value(response).unwrap(), legacy);
        let mut updated = legacy;
        updated["next_offset"] = json!(3);
        updated["reset"] = json!(true);
        let response: Response = serde_json::from_value(updated.clone()).unwrap();
        assert_eq!(to_value(response).unwrap(), updated);
    }

    #[test]
    fn log_source_is_optional_and_protocol_two_response_remains_readable() {
        let old = json!({"kind":"logs","text":"old","truncated":false});
        assert_eq!(
            serde_json::from_value::<Response>(old).unwrap(),
            Response::Logs {
                text: "old".into(),
                truncated: false,
                source: None,
                next_offset: None,
                reset: false,
            }
        );
        let new = Response::Logs {
            text: "pane".into(),
            truncated: true,
            source: Some(LogSource::Herdr),
            next_offset: None,
            reset: false,
        };
        let json = to_value(new).unwrap();
        assert_eq!(json["source"], "herdr");
        #[derive(Deserialize)]
        struct OldLogs {
            text: String,
            truncated: bool,
        }
        let old: OldLogs = serde_json::from_value(json).unwrap();
        assert_eq!(old.text, "pane");
        assert!(old.truncated);
    }
}
