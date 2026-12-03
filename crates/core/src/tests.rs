//! core 型別序列化與 stoppable 推導的單元測試。
use super::*;
use serde::Deserialize;
use serde_json::{json, to_value};

#[derive(Deserialize)]
struct LegacyEnsureResponse {
    result: EnsureResult,
    #[serde(flatten)]
    scope: ScopeSummary,
    started_new_process: bool,
    readiness_pending: bool,
}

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
        readiness: Readiness::Ready,
        host_surface: "managed".into(),
        ownership,
        boundary_quality: BoundaryQuality::Verified,
        boundary_reference: Some(BoundaryReference::WindowsJob {
            name: "job-1".into(),
        }),
        boundary_verified: true,
        herdr_stop_verified: false,
        declared_port: Some(5173),
        actual_port: Some(5174),
        port_drifted: true,
        started_by_session_id: None,
        last_verified: Some("2026-11-12T00:00:00Z".into()),
        log_size_warning: None,
        readiness_reason: None,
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
fn herdr_stoppable_requires_ephemeral_verification_and_cannot_be_restored_from_json() {
    let mut scope = summary(Ownership::Managed);
    scope.host_surface = "herdr".into();
    scope.boundary_reference = Some(BoundaryReference::HerdrPane {
        scope_id: scope.scope_id.0.clone(),
    });
    assert!(!scope.stoppable());
    scope.herdr_stop_verified = true;
    assert!(scope.stoppable());
    let wire = to_value(&scope).unwrap();
    assert_eq!(wire["stoppable"], true);
    let restored: ScopeSummary = serde_json::from_value(wire).unwrap();
    assert!(!restored.herdr_stop_verified);
    assert!(!restored.stoppable());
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
        surface_fallback_reason: None,
        port_conflict: None,
    };
    let value = to_value(&response).unwrap();
    assert_eq!(value["result"], "REUSED_EXISTING");
    assert_eq!(value["process_status"], "RUNNING");
    assert_eq!(value["owner_status"], "ENDED");
    assert_eq!(value["readiness"], "READY");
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
fn herdr_boundary_cannot_become_stoppable_even_if_marked_verified() {
    let mut scope = summary(Ownership::Managed);
    scope.boundary_reference = Some(BoundaryReference::HerdrPane {
        scope_id: scope.scope_id.0.clone(),
    });
    scope.boundary_quality = BoundaryQuality::Degraded;
    scope.boundary_verified = true;
    assert!(!scope.stoppable());
    assert_eq!(to_value(scope).unwrap()["stoppable"], false);
}

#[test]
fn ensure_response_fields_are_backward_compatible() {
    let response = EnsureResponse {
        result: EnsureResult::ReusedExisting,
        scope: summary(Ownership::Observed),
        started_new_process: false,
        readiness_pending: false,
        surface_fallback_reason: None,
        port_conflict: None,
    };
    let legacy = to_value(&response).unwrap();
    assert!(legacy.get("surface_fallback_reason").is_none());
    assert!(legacy.get("port_conflict").is_none());
    let parsed: EnsureResponse = serde_json::from_value(legacy).unwrap();
    assert_eq!(parsed, response);
    assert_eq!(parsed.surface_fallback_reason, None);
    assert_eq!(parsed.port_conflict, None);

    let mut updated = response;
    updated.surface_fallback_reason = Some("provider_not_ready".into());
    updated.result = EnsureResult::PortConflict;
    updated.port_conflict = Some(PortConflictEvidence {
        execution_domain: updated.scope.service_key.domain.clone(),
        port: 5173,
        listener_pid: 42,
    });
    let wire = to_value(&updated).unwrap();
    assert_eq!(wire["surface_fallback_reason"], "provider_not_ready");
    assert_eq!(
        wire["port_conflict"],
        json!({"execution_domain": "native", "port": 5173, "listener_pid": 42})
    );
    assert_eq!(
        serde_json::from_value::<EnsureResponse>(wire.clone()).unwrap(),
        updated
    );
    let old: LegacyEnsureResponse = serde_json::from_value(wire).unwrap();
    assert_eq!(old.result, EnsureResult::PortConflict);
    assert_eq!(old.scope, updated.scope);
    assert!(!old.started_new_process);
    assert!(!old.readiness_pending);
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
fn readiness_reason_defaults_for_old_scope_json_and_is_visible_when_present() {
    let mut old = to_value(summary(Ownership::Managed)).unwrap();
    old.as_object_mut().unwrap().remove("readiness_reason");
    let parsed: ScopeSummary = serde_json::from_value(old).unwrap();
    assert_eq!(parsed.readiness_reason, None);
    let mut updated = parsed;
    updated.readiness_reason = Some("port_ownership_unverified".into());
    assert_eq!(
        to_value(updated).unwrap()["readiness_reason"],
        "port_ownership_unverified"
    );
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
