use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_proc_core::protocol::HerdrTarget;
use agent_proc_core::surface::{SurfaceKind, SurfaceReference};
use agent_proc_core::types::{HerdrPending, HerdrPendingPhase};
use agent_proc_core::{
    BoundaryQuality, BoundaryReference, ErrorCode, ExecutionDomain, OwnerStatus, Ownership,
    ProcessStatus, ProjectId, Readiness, Registry, ScopeEvent, ScopeId, ScopeLaunch, ScopeSummary,
    ServiceKey, SurfaceStatus,
};
use agent_proc_registry_sqlite::{ScopeRecord, SqliteRegistry};
use rusqlite::{Connection, params};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TestDatabase {
    directory: PathBuf,
    path: PathBuf,
}

impl TestDatabase {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "agent-proc-registry-test-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("registry.sqlite");
        Self { directory, path }
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.directory).unwrap();
    }
}

fn scope(id: &str, project: &str, name: &str) -> ScopeSummary {
    ScopeSummary {
        scope_id: ScopeId(id.to_owned()),
        service_key: ServiceKey {
            project: ProjectId(project.to_owned()),
            domain: ExecutionDomain("local".to_owned()),
            service_name: name.to_owned(),
        },
        process_status: ProcessStatus::Running,
        owner_status: OwnerStatus::Unknown,
        surface_status: SurfaceStatus::Active,
        readiness: Readiness::Ready,
        host_surface: "managed".to_owned(),
        ownership: Ownership::Managed,
        boundary_quality: BoundaryQuality::Verified,
        boundary_reference: Some(BoundaryReference::WindowsJob {
            name: "job".to_owned(),
        }),
        boundary_verified: true,
        herdr_stop_verified: false,
        declared_port: Some(5173),
        actual_port: Some(5174),
        port_drifted: true,
        started_by_session_id: Some("session-a".to_owned()),
        last_verified: Some("2026-11-12T00:00:00Z".to_owned()),
        log_size_warning: None,
        readiness_reason: None,
    }
}

fn record(id: &str, project: &str, name: &str) -> ScopeRecord {
    ScopeRecord {
        summary: scope(id, project, name),
        argv_fingerprint: "fingerprint".to_owned(),
        pid_start_time: Some(123456),
    }
}

fn pending_fixture(id: &str) -> (ScopeRecord, ScopeLaunch, HerdrPending) {
    let mut record = record(id, "project-a", "web");
    record.summary.process_status = ProcessStatus::Unknown;
    record.summary.host_surface = "herdr".into();
    record.summary.boundary_verified = false;
    record.summary.boundary_quality = BoundaryQuality::Degraded;
    record.summary.boundary_reference = Some(BoundaryReference::HerdrPane {
        scope_id: id.into(),
    });
    record.pid_start_time = None;
    let surface = SurfaceReference {
        kind: SurfaceKind::Herdr,
        boundary_quality: BoundaryQuality::Degraded,
        herdr_target: Some(HerdrTarget::Endpoint("isolated-endpoint".into())),
        ..SurfaceReference::default()
    };
    let launch = ScopeLaunch {
        scope_id: record.summary.scope_id.clone(),
        argv_redacted: vec!["service".into()],
        cwd: "project-a".into(),
        log_path: None,
        log_file_id: None,
        root_pid: None,
        surface: surface.clone(),
    };
    let pending = HerdrPending {
        service_key: record.summary.service_key.clone(),
        scope_id: record.summary.scope_id.clone(),
        phase: HerdrPendingPhase::CreateMaybeSubmitted,
        surface,
    };
    (record, launch, pending)
}

#[test]
fn pending_reservation_is_atomic_unique_and_survives_reopen() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let (record, launch, mut pending) = pending_fixture("scope-first");
    registry.reserve_herdr(&record, &launch, &pending).unwrap();
    let (second, second_launch, second_pending) = pending_fixture("scope-second");
    assert_eq!(
        registry
            .reserve_herdr(&second, &second_launch, &second_pending)
            .unwrap_err()
            .code,
        ErrorCode::ServiceConflict
    );
    assert!(registry.find(&second.summary.scope_id).unwrap().is_none());
    pending.phase = HerdrPendingPhase::InputMaybeSubmitted;
    pending.surface.pane_id = Some("pane-test".into());
    let mut updated_launch = launch.clone();
    updated_launch.surface = pending.surface.clone();
    registry
        .reserve_herdr(&record, &updated_launch, &pending)
        .unwrap();
    drop(registry);
    let reopened = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    assert_eq!(
        reopened.pending_for_key(&pending.service_key).unwrap(),
        Some(pending.clone())
    );
    assert_eq!(
        reopened.get_launch(&pending.scope_id).unwrap(),
        Some(updated_launch)
    );
    let event = ScopeEvent {
        scope_id: pending.scope_id.clone(),
        kind: "herdr_pending_manually_released".into(),
        source: "cli".into(),
        details: "已承認重複風險".into(),
    };
    assert_eq!(
        reopened
            .resolve_herdr(
                &pending.scope_id,
                HerdrPendingPhase::CreatedNoInput,
                ProcessStatus::ReleasedUnverified,
                &event
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidRequest
    );
    assert!(
        reopened
            .pending_for_key(&pending.service_key)
            .unwrap()
            .is_some()
    );
    reopened
        .resolve_herdr(
            &pending.scope_id,
            pending.phase,
            ProcessStatus::ReleasedUnverified,
            &event,
        )
        .unwrap();
    assert!(
        reopened
            .pending_for_key(&pending.service_key)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        reopened
            .find(&pending.scope_id)
            .unwrap()
            .unwrap()
            .summary
            .process_status,
        ProcessStatus::ReleasedUnverified
    );
    assert_eq!(
        reopened
            .resolve_herdr(
                &pending.scope_id,
                pending.phase,
                ProcessStatus::ReleasedUnverified,
                &event
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidRequest
    );
    reopened
        .reserve_herdr(&second, &second_launch, &second_pending)
        .unwrap();
}

#[test]
fn pending_release_audit_failure_rolls_back_gate_and_status() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let (record, launch, pending) = pending_fixture("scope-audit");
    registry.reserve_herdr(&record, &launch, &pending).unwrap();
    let connection = Connection::open(&database.path).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_pending_event BEFORE INSERT ON event
        WHEN NEW.event_kind = 'herdr_pending_manually_released'
        BEGIN SELECT RAISE(ABORT, 'audit failed'); END;",
        )
        .unwrap();
    let event = ScopeEvent {
        scope_id: pending.scope_id.clone(),
        kind: "herdr_pending_manually_released".into(),
        source: "cli".into(),
        details: "已承認風險".into(),
    };
    assert!(
        registry
            .resolve_herdr(
                &pending.scope_id,
                pending.phase,
                ProcessStatus::ReleasedUnverified,
                &event
            )
            .is_err()
    );
    assert_eq!(
        registry.pending_for_scope(&pending.scope_id).unwrap(),
        Some(pending)
    );
    assert_eq!(
        registry
            .find(&record.summary.scope_id)
            .unwrap()
            .unwrap()
            .summary
            .process_status,
        ProcessStatus::Unknown
    );
}

#[test]
fn reconcile_persists_irreversible_terminal_loss_across_reopen() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let (record, mut launch, pending) = pending_fixture("scope-terminal");
    registry.reserve_herdr(&record, &launch, &pending).unwrap();
    launch.surface.stop_authority_lost = true;
    registry.save_reconciled(&record, &launch, None).unwrap();
    drop(registry);
    let reopened = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    assert!(
        reopened
            .get_launch(&pending.scope_id)
            .unwrap()
            .unwrap()
            .surface
            .stop_authority_lost
    );
    assert!(
        reopened
            .pending_for_scope(&pending.scope_id)
            .unwrap()
            .is_some()
    );
}

#[test]
fn finds_by_service_key_and_preserves_detail_across_reopen() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let original = record("scope-1", "project-a", "web");
    registry.save_record(&original).unwrap();
    registry
        .record_process(&original.summary.scope_id, 123, 123456, None)
        .unwrap();
    registry
        .record_port(&original.summary.scope_id, "tcp", "127.0.0.1", 5174)
        .unwrap();
    registry
        .record_surface(&original.summary.scope_id, Some("pane-1"))
        .unwrap();
    registry
        .record_event(
            Some(&original.summary.scope_id),
            "2026-11-12T00:00:00Z",
            "started",
            &serde_json::json!({"result": "ok"}),
        )
        .unwrap();
    assert_eq!(
        registry.get(&original.summary.service_key).unwrap(),
        Some(original.summary.clone())
    );
    assert!(
        registry
            .get(&scope("other", "project-b", "web").service_key)
            .unwrap()
            .is_none()
    );
    drop(registry);

    let reopened = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let saved = reopened
        .get_record(&ScopeId("scope-1".to_owned()))
        .unwrap()
        .unwrap();
    assert_eq!(saved.argv_fingerprint, "fingerprint");
    assert_eq!(saved.pid_start_time, Some(123456));
    assert_eq!(
        saved.summary.started_by_session_id.as_deref(),
        Some("session-a")
    );
    assert_eq!(
        saved.summary.boundary_reference,
        original.summary.boundary_reference
    );
    assert_eq!(saved.summary.process_status, ProcessStatus::Unknown);
    assert!(!saved.summary.boundary_verified);
    let connection = Connection::open(&database.path).unwrap();
    for table in [
        "project",
        "scope",
        "process",
        "port",
        "host_surface",
        "event",
    ] {
        let count: i64 = connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1, "{table}");
    }
}

#[test]
fn transaction_error_rolls_back_all_writes() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let result: Result<(), _> = registry.with_transaction(|tx| {
        tx.execute("INSERT INTO project(project_id) VALUES ('temporary')", [])
            .unwrap();
        Err(agent_proc_core::CoreError {
            code: ErrorCode::InvalidRequest,
            message: "回滾測試".to_owned(),
        })
    });
    assert!(result.is_err());
    let connection = Connection::open(&database.path).unwrap();
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM project", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn live_service_key_is_unique_but_stopped_history_is_allowed() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let first = record("first", "project-a", "web");
    let second = record("second", "project-a", "web");
    registry.save_record(&first).unwrap();
    let error = registry.save_record(&second).unwrap_err();
    assert_eq!(error.code, ErrorCode::ServiceConflict);
    assert!(
        registry
            .get_record(&second.summary.scope_id)
            .unwrap()
            .is_none()
    );
    let mut stopped = first.clone();
    stopped.summary.process_status = ProcessStatus::Stopped;
    registry.save_record(&stopped).unwrap();
    registry.save_record(&second).unwrap();
    assert_eq!(
        registry
            .get(&second.summary.service_key)
            .unwrap()
            .unwrap()
            .scope_id,
        second.summary.scope_id
    );
}

#[test]
fn trait_updates_preserve_origin_and_require_full_initial_record() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let original = record("first", "project-a", "web");
    assert_eq!(
        registry.save(&original.summary).unwrap_err().code,
        ErrorCode::InvalidRequest
    );
    registry.save_record(&original).unwrap();
    let mut changed = original.summary.clone();
    changed.process_status = ProcessStatus::Stopped;
    changed.started_by_session_id = Some("session-b".to_owned());
    changed.ownership = Ownership::Observed;
    registry.save(&changed).unwrap();
    let stored = registry.get_record(&changed.scope_id).unwrap().unwrap();
    assert_eq!(stored.summary.process_status, ProcessStatus::Stopped);
    assert_eq!(
        stored.summary.started_by_session_id.as_deref(),
        Some("session-a")
    );
    assert_eq!(stored.summary.ownership, Ownership::Managed);
    assert_eq!(stored.argv_fingerprint, "fingerprint");
    assert_eq!(stored.pid_start_time, Some(123456));
}

#[test]
fn previous_boot_cannot_be_mistaken_for_live_process() {
    let database = TestDatabase::new();
    let first = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let original = record("old", "project-a", "web");
    first.save_record(&original).unwrap();
    drop(first);

    let next_boot = SqliteRegistry::open(&database.path, "boot-b").unwrap();
    let old = next_boot
        .get(&original.summary.service_key)
        .unwrap()
        .unwrap();
    assert_eq!(old.process_status, ProcessStatus::Stopped);
    assert!(!old.boundary_verified);
    assert!(old.last_verified.is_none());
    // 前次開機的 Job／程序群組已不存在；保留 reference 會讓同鍵 ensure 永遠卡在 UNKNOWN。
    assert!(old.boundary_reference.is_none());
    next_boot
        .save_record(&record("new", "project-a", "web"))
        .unwrap();
}

#[test]
fn uses_wal_and_updates_the_same_database_file() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let observer = Connection::open(&database.path).unwrap();
    let mode: String = observer
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    registry
        .save_record(&record("first", "project-a", "web"))
        .unwrap();
    let count: i64 = observer
        .query_row("SELECT COUNT(*) FROM scope", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    registry
        .save_record(&record("second", "project-b", "api"))
        .unwrap();
    let count: i64 = observer
        .query_row(
            "SELECT COUNT(*) FROM scope WHERE project_id = ?1",
            params!["project-b"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    drop(observer);
    drop(registry);
    let header = std::fs::read(&database.path).unwrap();
    assert_eq!(&header[..16], b"SQLite format 3\0");
}

#[test]
fn trait_queries_distinguish_projects_and_prefer_live_records() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let mut old = record("old", "project-a", "web");
    old.summary.process_status = ProcessStatus::Stopped;
    let current = record("current", "project-a", "web");
    let other = record("other", "project-b", "web");
    registry.create(&old).unwrap();
    registry.create(&current).unwrap();
    registry.create(&other).unwrap();

    assert_eq!(
        Registry::find(&registry, &old.summary.scope_id).unwrap(),
        Some(old.clone())
    );
    assert_eq!(
        Registry::get_record(&registry, &current.summary.service_key).unwrap(),
        Some(current.clone())
    );
    assert_eq!(
        Registry::get_record(&registry, &other.summary.service_key).unwrap(),
        Some(other.clone())
    );
    assert_eq!(
        Registry::get(&registry, &current.summary.service_key).unwrap(),
        Some(current.summary)
    );
    assert!(
        Registry::find(&registry, &ScopeId("missing".into()))
            .unwrap()
            .is_none()
    );
    assert!(
        Registry::get_record(&registry, &scope("missing", "project-c", "web").service_key)
            .unwrap()
            .is_none()
    );
}

#[test]
fn list_filters_project_and_orders_all_history_stably() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let b = record("b", "project-b", "web");
    let mut a_old = record("a-old", "project-a", "web");
    a_old.summary.process_status = ProcessStatus::Stopped;
    let a_api = record("a-api", "project-a", "api");
    let a_new = record("a-new", "project-a", "web");
    for item in [&b, &a_old, &a_api, &a_new] {
        registry.create(item).unwrap();
    }
    let ids = |items: Vec<ScopeSummary>| {
        items
            .into_iter()
            .map(|item| item.scope_id.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(registry.list(None).unwrap()),
        ["a-api", "a-old", "a-new", "b"]
    );
    assert_eq!(
        ids(registry.list(Some(&ProjectId("project-a".into()))).unwrap()),
        ["a-api", "a-old", "a-new"]
    );
    assert_eq!(
        ids(registry.list(Some(&ProjectId("project-b".into()))).unwrap()),
        ["b"]
    );
    assert!(
        registry
            .list(Some(&ProjectId("missing".into())))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        ids(registry.list(None).unwrap()),
        ["a-api", "a-old", "a-new", "b"]
    );
}

#[test]
fn launch_round_trips_updates_and_returns_none_when_missing() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let original = record("first", "project-a", "web");
    registry.create(&original).unwrap();
    assert!(
        registry
            .get_launch(&original.summary.scope_id)
            .unwrap()
            .is_none()
    );
    assert!(
        registry
            .get_launch(&ScopeId("missing".into()))
            .unwrap()
            .is_none()
    );
    let mut launch = ScopeLaunch {
        scope_id: original.summary.scope_id.clone(),
        argv_redacted: vec!["server".into(), "--token=[REDACTED]".into()],
        cwd: "C:/workspace/project-a".into(),
        log_path: Some("C:/state/logs/first.log".into()),
        log_file_id: Some("owned-file".into()),
        root_pid: Some(456),
        surface: SurfaceReference {
            kind: SurfaceKind::Herdr,
            workspace_id: Some("workspace-1".into()),
            pane_id: Some("pane-1".into()),
            boundary_quality: BoundaryQuality::Degraded,
            tab_id: Some("tab-1".into()),
            terminal_id: Some("term-1".into()),
            herdr_target: Some(HerdrTarget::Endpoint("private-endpoint".into())),
            created_workspace: true,
            created_pane: true,
            stop_authority_lost: false,
        },
    };
    registry.save_launch(&launch).unwrap();
    assert_eq!(
        registry.get_launch(&launch.scope_id).unwrap(),
        Some(launch.clone())
    );
    launch.log_path = None;
    launch.root_pid = None;
    registry.save_launch(&launch).unwrap();
    assert_eq!(
        registry.get_launch(&launch.scope_id).unwrap(),
        Some(launch.clone())
    );
    let connection = Connection::open(&database.path).unwrap();
    let (argv, surface): (String, String) = connection
        .query_row(
            "SELECT argv_redacted_json, surface_json FROM scope_launch WHERE scope_id = ?1",
            [&launch.scope_id.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&argv).unwrap(),
        launch.argv_redacted
    );
    assert_eq!(
        serde_json::from_str::<SurfaceReference>(&surface).unwrap(),
        launch.surface
    );
    drop(connection);
    drop(registry);
    let reopened = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    assert_eq!(reopened.get_launch(&launch.scope_id).unwrap(), Some(launch));
}

#[test]
fn version_three_launch_reference_reads_old_and_new_surface_json() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let original = record("old-herdr", "project-a", "web");
    registry.create(&original).unwrap();
    let launch = ScopeLaunch {
        scope_id: original.summary.scope_id.clone(),
        argv_redacted: vec!["node".into()],
        cwd: "C:/project".into(),
        log_path: None,
        log_file_id: None,
        root_pid: None,
        surface: SurfaceReference::default(),
    };
    registry.save_launch(&launch).unwrap();
    drop(registry);
    let connection = Connection::open(&database.path).unwrap();
    connection.execute("UPDATE scope_launch SET surface_json = ?1 WHERE scope_id = ?2", params![r#"{"kind":"HERDR","workspace_id":"w1","pane_id":"w1:p1","boundary_quality":"DEGRADED"}"#, original.summary.scope_id.0]).unwrap();
    drop(connection);
    let reopened = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let surface = reopened
        .get_launch(&launch.scope_id)
        .unwrap()
        .unwrap()
        .surface;
    assert_eq!(surface.kind, SurfaceKind::Herdr);
    assert_eq!(surface.tab_id, None);
    assert_eq!(surface.herdr_target, None);
    assert!(!surface.created_pane);
    let connection = Connection::open(&database.path).unwrap();
    assert_eq!(
        connection
            .query_row("SELECT version FROM schema_version", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        5
    );
}

#[test]
fn append_event_writes_existing_event_table_with_source_and_time() {
    let database = TestDatabase::new();
    let registry = SqliteRegistry::open(&database.path, "boot-a").unwrap();
    let original = record("first", "project-a", "web");
    registry.create(&original).unwrap();
    let event = ScopeEvent {
        scope_id: original.summary.scope_id,
        kind: "started".into(),
        source: "cli".into(),
        details: "已遮罩的啟動內容".into(),
    };
    registry.append_event(&event).unwrap();
    let connection = Connection::open(&database.path).unwrap();
    let (scope_id, occurred_at, kind, details): (String, String, String, String) = connection
        .query_row(
            "SELECT scope_id, occurred_at, event_kind, details_json FROM event",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(scope_id, event.scope_id.0);
    assert_eq!(kind, event.kind);
    assert!(occurred_at.ends_with('Z'));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&details).unwrap(),
        serde_json::json!({"source": "cli", "details": "已遮罩的啟動內容"})
    );
}
