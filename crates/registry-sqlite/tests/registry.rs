use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_proc_core::{
    BoundaryQuality, BoundaryReference, ErrorCode, ExecutionDomain, OwnerStatus, Ownership,
    ProcessStatus, ProjectId, Readiness, Registry, ScopeId, ScopeSummary, ServiceKey,
    SurfaceStatus,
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
        declared_port: Some(5173),
        actual_port: Some(5174),
        port_drifted: true,
        started_by_session_id: Some("session-a".to_owned()),
        last_verified: Some("2026-11-12T00:00:00Z".to_owned()),
    }
}

fn record(id: &str, project: &str, name: &str) -> ScopeRecord {
    ScopeRecord {
        summary: scope(id, project, name),
        argv_fingerprint: "fingerprint".to_owned(),
        pid_start_time: Some(123456),
    }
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
