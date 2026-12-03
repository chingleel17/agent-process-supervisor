//! SQLite 服務登錄；資料庫位置與開機識別由呼叫端提供。

use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use agent_proc_core::types::{HerdrPending, HerdrPendingPhase, ProcessStatus};
use agent_proc_core::{
    CoreError, ErrorCode, ProjectId, Registry, ScopeEvent, ScopeId, ScopeLaunch, ScopeSummary,
    ServiceKey,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

const SCHEMA_VERSION: i64 = 5;
const SCHEMA_V5: &str = "ALTER TABLE scope_launch ADD COLUMN log_file_id TEXT;";

const SCHEMA_V1: &str = "
    CREATE TABLE project (
        project_id TEXT PRIMARY KEY
    );
    CREATE TABLE scope (
        scope_id TEXT PRIMARY KEY,
        project_id TEXT NOT NULL REFERENCES project(project_id),
        execution_domain TEXT NOT NULL,
        service_name TEXT NOT NULL,
        argv_fingerprint TEXT NOT NULL,
        started_by_session_id TEXT,
        process_status TEXT NOT NULL,
        owner_status TEXT NOT NULL,
        surface_status TEXT NOT NULL,
        readiness TEXT NOT NULL,
        ownership TEXT NOT NULL,
        host_surface TEXT NOT NULL,
        boundary_quality TEXT NOT NULL,
        boundary_reference TEXT,
        boundary_verified INTEGER NOT NULL DEFAULT 0,
        pid_start_time INTEGER,
        last_verified TEXT,
        declared_port INTEGER,
        actual_port INTEGER,
        port_drifted INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE process (
        scope_id TEXT NOT NULL REFERENCES scope(scope_id) ON DELETE CASCADE,
        pid INTEGER NOT NULL,
        start_time INTEGER NOT NULL,
        exit_code INTEGER,
        PRIMARY KEY(scope_id, pid, start_time)
    );
    CREATE TABLE port (
        scope_id TEXT NOT NULL REFERENCES scope(scope_id) ON DELETE CASCADE,
        protocol TEXT NOT NULL,
        address TEXT NOT NULL,
        port INTEGER NOT NULL,
        PRIMARY KEY(scope_id, protocol, address, port)
    );
    CREATE TABLE host_surface (
        scope_id TEXT PRIMARY KEY REFERENCES scope(scope_id) ON DELETE CASCADE,
        surface_kind TEXT NOT NULL,
        surface_reference TEXT,
        status TEXT NOT NULL
    );
    CREATE TABLE event (
        event_id INTEGER PRIMARY KEY,
        scope_id TEXT REFERENCES scope(scope_id) ON DELETE SET NULL,
        occurred_at TEXT NOT NULL,
        event_kind TEXT NOT NULL,
        details_json TEXT NOT NULL CHECK(json_valid(details_json))
    );
    CREATE UNIQUE INDEX scope_live_service_key ON scope(project_id, execution_domain, service_name)
        WHERE process_status IN ('CREATED', 'STARTING', 'RUNNING', 'STOPPING', 'UNKNOWN');
";

const SCHEMA_V2: &str = "ALTER TABLE scope ADD COLUMN boot_id TEXT;";
const SCHEMA_V3: &str = "
    CREATE TABLE scope_launch (
        scope_id TEXT PRIMARY KEY REFERENCES scope(scope_id) ON DELETE CASCADE,
        argv_redacted_json TEXT NOT NULL CHECK(json_valid(argv_redacted_json)),
        cwd TEXT NOT NULL,
        log_path TEXT,
        root_pid INTEGER,
        surface_json TEXT NOT NULL CHECK(json_valid(surface_json))
    );
";

const SCHEMA_V4: &str = r#"
    CREATE TABLE herdr_pending (
        reservation_id INTEGER PRIMARY KEY,
        project_id TEXT NOT NULL,
        execution_domain TEXT NOT NULL,
        service_name TEXT NOT NULL,
        scope_id TEXT NOT NULL REFERENCES scope(scope_id),
        phase TEXT NOT NULL,
        surface_json TEXT NOT NULL CHECK(json_valid(surface_json)),
        resolved_at TEXT,
        resolution TEXT
    );
    CREATE UNIQUE INDEX herdr_pending_active_key
        ON herdr_pending(project_id, execution_domain, service_name)
        WHERE resolved_at IS NULL;
    CREATE UNIQUE INDEX herdr_pending_active_scope
        ON herdr_pending(scope_id) WHERE resolved_at IS NULL;
    INSERT INTO herdr_pending(project_id, execution_domain, service_name, scope_id, phase, surface_json)
        SELECT s.project_id, s.execution_domain, s.service_name, s.scope_id, 'legacy_unverified',
            COALESCE(l.surface_json, '{"kind":"HERDR","workspace_id":null,"pane_id":null,"boundary_quality":"DEGRADED"}')
        FROM scope s LEFT JOIN scope_launch l ON l.scope_id = s.scope_id
        WHERE s.host_surface = 'herdr' AND s.process_status = 'UNKNOWN';
"#;

const SERVICE_KEY_PREDICATE: &str =
    "project_id = ?1 AND execution_domain = ?2 AND service_name = ?3
    ORDER BY CASE WHEN process_status IN ('CREATED', 'STARTING', 'RUNNING', 'STOPPING', 'UNKNOWN')
        THEN 0 ELSE 1 END, rowid DESC LIMIT 1";

const SCOPE_COLUMNS: &str =
    "scope_id, project_id, execution_domain, service_name, argv_fingerprint,
    started_by_session_id, process_status, owner_status, surface_status, readiness,
    ownership, host_surface, boundary_quality, boundary_reference, boundary_verified,
    pid_start_time, last_verified, declared_port, actual_port, port_drifted";

pub use agent_proc_core::ScopeRecord;

pub struct SqliteRegistry {
    connection: Mutex<Connection>,
    boot_id: String,
}

impl SqliteRegistry {
    /// 呼叫端負責選擇持久化路徑，並提供作業系統此次開機的穩定識別。
    pub fn open(path: impl AsRef<Path>, boot_id: impl Into<String>) -> Result<Self, CoreError> {
        let boot_id = boot_id.into();
        if boot_id.is_empty() {
            return Err(error(ErrorCode::InvalidRequest, "開機識別不可為空"));
        }
        let mut connection = Connection::open(path).map_err(database_error)?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(database_error)?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(database_error)?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(database_error)?;
        let journal_mode: String = connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(database_error)?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Err(error(ErrorCode::InvalidRequest, "登錄資料庫無法啟用 WAL"));
        }
        migrate(&mut connection)?;
        invalidate_unverified(&mut connection, &boot_id)?;
        Ok(Self {
            connection: Mutex::new(connection),
            boot_id,
        })
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>, CoreError> {
        self.connection
            .lock()
            .map_err(|_| error(ErrorCode::InvalidRequest, "登錄連線無法使用"))
    }

    /// 同一交易內寫入多筆資料；closure 失敗或資料庫約束失敗時會回滾。
    pub fn with_transaction<T>(
        &self,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T, CoreError>,
    ) -> Result<T, CoreError> {
        let mut connection = self.connection()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let result = operation(&transaction)?;
        transaction.commit().map_err(database_error)?;
        Ok(result)
    }

    pub fn save_record(&self, record: &ScopeRecord) -> Result<(), CoreError> {
        self.with_transaction(|tx| save_record(tx, record, &self.boot_id))
    }

    pub fn get_record(&self, scope_id: &ScopeId) -> Result<Option<ScopeRecord>, CoreError> {
        let connection = self.connection()?;
        load_record(&connection, "scope_id = ?1", [&scope_id.0])
    }

    /// 保存程序樹中的一個程序；PID 與 start time 必須一起提供。
    pub fn record_process(
        &self,
        scope_id: &ScopeId,
        pid: u32,
        start_time: u64,
        exit_code: Option<i32>,
    ) -> Result<(), CoreError> {
        let start_time = as_i64(start_time)?;
        self.with_transaction(|tx| {
            tx.execute(
                "INSERT INTO process(scope_id, pid, start_time, exit_code) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(scope_id, pid, start_time) DO UPDATE SET exit_code = excluded.exit_code",
                params![scope_id.0, pid, start_time, exit_code],
            )
            .map_err(database_error)?;
            Ok(())
        })
    }

    pub fn record_port(
        &self,
        scope_id: &ScopeId,
        protocol: &str,
        address: &str,
        port: u16,
    ) -> Result<(), CoreError> {
        self.with_transaction(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO port(scope_id, protocol, address, port) VALUES (?1, ?2, ?3, ?4)",
                params![scope_id.0, protocol, address, port],
            )
            .map_err(database_error)?;
            Ok(())
        })
    }

    pub fn record_surface(
        &self,
        scope_id: &ScopeId,
        reference: Option<&str>,
    ) -> Result<(), CoreError> {
        self.with_transaction(|tx| {
            tx.execute(
                "INSERT INTO host_surface(scope_id, surface_kind, surface_reference, status)
                 SELECT scope_id, host_surface, ?2, surface_status FROM scope WHERE scope_id = ?1
                 ON CONFLICT(scope_id) DO UPDATE SET surface_kind = excluded.surface_kind,
                     surface_reference = excluded.surface_reference, status = excluded.status",
                params![scope_id.0, reference],
            )
            .map_err(database_error)?;
            Ok(())
        })
    }

    /// `details` 必須是呼叫端已遮罩的事件內容；不接受環境變數或原始 argv。
    pub fn record_event(
        &self,
        scope_id: Option<&ScopeId>,
        occurred_at: &str,
        event_kind: &str,
        details: &serde_json::Value,
    ) -> Result<(), CoreError> {
        let details = serde_json::to_string(details).map_err(json_error)?;
        self.with_transaction(|tx| {
            tx.execute(
                "INSERT INTO event(scope_id, occurred_at, event_kind, details_json) VALUES (?1, ?2, ?3, ?4)",
                params![scope_id.map(|id| &id.0), occurred_at, event_kind, details],
            )
            .map_err(database_error)?;
            Ok(())
        })
    }
}

impl Registry for SqliteRegistry {
    fn get(&self, key: &ServiceKey) -> Result<Option<ScopeSummary>, CoreError> {
        <Self as Registry>::get_record(self, key).map(|record| record.map(|record| record.summary))
    }

    fn create(&self, record: &ScopeRecord) -> Result<(), CoreError> {
        self.save_record(record)
    }

    fn save(&self, scope: &ScopeSummary) -> Result<(), CoreError> {
        self.with_transaction(|tx| {
            let previous =
                load_record(tx, "scope_id = ?1", [&scope.scope_id.0])?.ok_or_else(|| {
                    error(
                        ErrorCode::InvalidRequest,
                        "新增 scope 須提供 argv fingerprint 與程序啟動時間",
                    )
                })?;
            save_record(
                tx,
                &ScopeRecord {
                    summary: scope.clone(),
                    argv_fingerprint: previous.argv_fingerprint,
                    pid_start_time: previous.pid_start_time,
                },
                &self.boot_id,
            )
        })
    }

    fn get_record(&self, key: &ServiceKey) -> Result<Option<ScopeRecord>, CoreError> {
        let connection = self.connection()?;
        load_record(
            &connection,
            SERVICE_KEY_PREDICATE,
            [&key.project.0, &key.domain.0, &key.service_name],
        )
    }

    fn find(&self, scope_id: &ScopeId) -> Result<Option<ScopeRecord>, CoreError> {
        SqliteRegistry::get_record(self, scope_id)
    }

    fn list(&self, project: Option<&ProjectId>) -> Result<Vec<ScopeSummary>, CoreError> {
        let connection = self.connection()?;
        let sql = format!(
            "SELECT {SCOPE_COLUMNS} FROM scope
             WHERE (?1 IS NULL OR project_id = ?1)
             ORDER BY project_id, service_name, scope.rowid"
        );
        let mut statement = connection.prepare(&sql).map_err(database_error)?;
        let rows = statement
            .query_map(params![project.map(|id| &id.0)], read_raw_scope)
            .map_err(database_error)?;
        rows.map(|row| decode_record(row.map_err(database_error)?).map(|record| record.summary))
            .collect()
    }

    fn save_launch(&self, launch: &ScopeLaunch) -> Result<(), CoreError> {
        self.with_transaction(|tx| save_launch(tx, launch))
    }

    fn get_launch(&self, scope_id: &ScopeId) -> Result<Option<ScopeLaunch>, CoreError> {
        let connection = self.connection()?;
        let row: Option<RawLaunch> = connection
            .query_row(
                "SELECT argv_redacted_json, cwd, log_path, root_pid, surface_json, log_file_id
                 FROM scope_launch WHERE scope_id = ?1",
                [&scope_id.0],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(database_error)?;
        row.map(|(argv, cwd, log_path, root_pid, surface, log_file_id)| {
            Ok(ScopeLaunch {
                scope_id: scope_id.clone(),
                argv_redacted: serde_json::from_str(&argv).map_err(json_error)?,
                cwd,
                log_path,
                log_file_id,
                root_pid,
                surface: serde_json::from_str(&surface).map_err(json_error)?,
            })
        })
        .transpose()
    }

    fn append_event(&self, event: &ScopeEvent) -> Result<(), CoreError> {
        let details = serde_json::json!({"source": event.source, "details": event.details});
        let details = serde_json::to_string(&details).map_err(json_error)?;
        self.with_transaction(|tx| {
            tx.execute(
                "INSERT INTO event(scope_id, occurred_at, event_kind, details_json)
                 VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?2, ?3)",
                params![event.scope_id.0, event.kind, details],
            )
            .map_err(database_error)?;
            Ok(())
        })
    }

    fn reserve_herdr(
        &self,
        record: &ScopeRecord,
        launch: &ScopeLaunch,
        pending: &HerdrPending,
    ) -> Result<(), CoreError> {
        if record.summary.scope_id != pending.scope_id
            || launch.scope_id != pending.scope_id
            || record.summary.service_key != pending.service_key
        {
            return Err(error(
                ErrorCode::InvalidRequest,
                "Herdr reservation 身分不一致",
            ));
        }
        self.with_transaction(|tx| {
            let phase = serde_json::to_value(pending.phase).map_err(json_error)?;
            let phase = phase.as_str().ok_or_else(|| error(ErrorCode::InvalidRequest, "無效的階段"))?;
            let surface = serde_json::to_string(&pending.surface).map_err(json_error)?;
            let count = tx.execute(
                "UPDATE herdr_pending SET phase = ?2, surface_json = ?3
                 WHERE scope_id = ?1 AND resolved_at IS NULL AND project_id = ?4
                   AND execution_domain = ?5 AND service_name = ?6",
                params![pending.scope_id.0, phase, surface, pending.service_key.project.0,
                    pending.service_key.domain.0, pending.service_key.service_name],
            ).map_err(database_error)?;
            if count == 0 {
                if load_record(tx, "scope_id = ?1", [&pending.scope_id.0])?.is_some() {
                    return Err(error(ErrorCode::InvalidRequest, "Herdr reservation 已解除"));
                }
                save_record(tx, record, &self.boot_id)?;
                tx.execute(
                    "INSERT INTO herdr_pending(project_id, execution_domain, service_name, scope_id, phase, surface_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![pending.service_key.project.0, pending.service_key.domain.0,
                        pending.service_key.service_name, pending.scope_id.0, phase, surface],
                ).map_err(database_error)?;
            } else {
                save_record(tx, record, &self.boot_id)?;
            }
            save_launch(tx, launch)?;
            Ok(())
        })
    }

    fn pending_for_key(&self, key: &ServiceKey) -> Result<Option<HerdrPending>, CoreError> {
        self.load_pending(
            "project_id = ?1 AND execution_domain = ?2 AND service_name = ?3",
            [&key.project.0, &key.domain.0, &key.service_name],
        )
    }

    fn pending_for_scope(&self, scope_id: &ScopeId) -> Result<Option<HerdrPending>, CoreError> {
        self.load_pending("scope_id = ?1", [&scope_id.0])
    }

    fn pending_keys(&self) -> Result<Vec<HerdrPending>, CoreError> {
        let connection = self.connection()?;
        let mut statement = connection
            .prepare(
                "SELECT project_id, execution_domain, service_name, scope_id, phase, surface_json
            FROM herdr_pending WHERE resolved_at IS NULL",
            )
            .map_err(database_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })
            .map_err(database_error)?;
        rows.map(|row| {
            let (project, domain, service_name, scope_id, phase, surface) =
                row.map_err(database_error)?;
            Ok(HerdrPending {
                service_key: ServiceKey {
                    project: ProjectId(project),
                    domain: agent_proc_core::ExecutionDomain(domain),
                    service_name,
                },
                scope_id: ScopeId(scope_id),
                phase: decode(phase)?,
                surface: serde_json::from_str(&surface).map_err(json_error)?,
            })
        })
        .collect()
    }

    fn complete_herdr(&self, record: &ScopeRecord, launch: &ScopeLaunch) -> Result<(), CoreError> {
        self.with_transaction(|tx| {
            if tx.execute("UPDATE herdr_pending SET resolved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), resolution = 'verified'
                WHERE scope_id = ?1 AND resolved_at IS NULL", [&record.summary.scope_id.0]).map_err(database_error)? != 1 {
                return Err(error(ErrorCode::InvalidRequest, "找不到未解除的 Herdr reservation"));
            }
            save_record(tx, record, &self.boot_id)?;
            save_launch(tx, launch)
        })
    }

    fn resolve_herdr(
        &self,
        scope_id: &ScopeId,
        phase: HerdrPendingPhase,
        status: ProcessStatus,
        event: &ScopeEvent,
    ) -> Result<(), CoreError> {
        let phase = encode(&phase)?;
        let details = serde_json::to_string(
            &serde_json::json!({"source": event.source, "details": event.details,
            "previous_phase": phase, "risk": "may_duplicate_launch"}),
        )
        .map_err(json_error)?;
        self.with_transaction(|tx| {
            if tx.execute("UPDATE herdr_pending SET resolved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), resolution = ?3
                 WHERE scope_id = ?1 AND phase = ?2 AND resolved_at IS NULL",
                params![scope_id.0, phase, encode(&status)?]).map_err(database_error)? != 1 {
                return Err(error(ErrorCode::InvalidRequest, "找不到該 scope 的未解除 pending"));
            }
            tx.execute("UPDATE scope SET process_status = ?2, boundary_verified = 0 WHERE scope_id = ?1",
                params![scope_id.0, encode(&status)?]).map_err(database_error)?;
            tx.execute("INSERT INTO event(scope_id, occurred_at, event_kind, details_json)
                 VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?2, ?3)",
                params![scope_id.0, event.kind, details]).map_err(database_error)?;
            Ok(())
        })
    }

    fn save_reconciled(
        &self,
        record: &ScopeRecord,
        launch: &ScopeLaunch,
        event: Option<&ScopeEvent>,
    ) -> Result<(), CoreError> {
        self.with_transaction(|tx| {
            save_record(tx, record, &self.boot_id)?;
            save_launch(tx, launch)?;
            if let Some(event) = event {
                tx.execute(
                    "INSERT INTO event(scope_id, occurred_at, event_kind, details_json)
                    VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?2, ?3)",
                    params![
                        event.scope_id.0,
                        event.kind,
                        serde_json::to_string(
                            &serde_json::json!({"source":event.source,"details":event.details})
                        )
                        .map_err(json_error)?
                    ],
                )
                .map_err(database_error)?;
            }
            Ok(())
        })
    }
}

impl SqliteRegistry {
    fn load_pending<const N: usize>(
        &self,
        predicate: &str,
        values: [&String; N],
    ) -> Result<Option<HerdrPending>, CoreError> {
        let connection = self.connection()?;
        let sql = format!(
            "SELECT project_id, execution_domain, service_name, scope_id, phase, surface_json
            FROM herdr_pending WHERE {predicate} AND resolved_at IS NULL"
        );
        let row: Option<(String, String, String, String, String, String)> = connection
            .query_row(&sql, rusqlite::params_from_iter(values), |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .optional()
            .map_err(database_error)?;
        row.map(
            |(project, domain, service_name, scope_id, phase, surface)| {
                Ok(HerdrPending {
                    service_key: ServiceKey {
                        project: ProjectId(project),
                        domain: agent_proc_core::ExecutionDomain(domain),
                        service_name,
                    },
                    scope_id: ScopeId(scope_id),
                    phase: decode(phase)?,
                    surface: serde_json::from_str(&surface).map_err(json_error)?,
                })
            },
        )
        .transpose()
    }
}

fn migrate(connection: &mut Connection) -> Result<(), CoreError> {
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database_error)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1), version INTEGER NOT NULL
        );
        INSERT OR IGNORE INTO schema_version(singleton, version) VALUES (1, 0);",
    )
    .map_err(database_error)?;
    let version: i64 = tx
        .query_row(
            "SELECT version FROM schema_version WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if !(0..=SCHEMA_VERSION).contains(&version) {
        return Err(error(ErrorCode::InvalidRequest, "不支援的登錄 schema 版本"));
    }
    if version < 1 {
        tx.execute_batch(SCHEMA_V1).map_err(database_error)?;
    }
    if version < 2 {
        tx.execute_batch(SCHEMA_V2).map_err(database_error)?;
    }
    if version < 3 {
        tx.execute_batch(SCHEMA_V3).map_err(database_error)?;
    }
    if version < 4 {
        tx.execute_batch(SCHEMA_V4).map_err(database_error)?;
    }
    if version < 5 {
        tx.execute_batch(SCHEMA_V5).map_err(database_error)?;
    }
    tx.execute(
        "UPDATE schema_version SET version = ?1 WHERE singleton = 1",
        [SCHEMA_VERSION],
    )
    .map_err(database_error)?;
    tx.commit().map_err(database_error)
}

fn invalidate_unverified(connection: &mut Connection, boot_id: &str) -> Result<(), CoreError> {
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database_error)?;
    tx.execute(
        "UPDATE scope SET process_status = 'STOPPED', boundary_verified = 0, last_verified = NULL
         WHERE process_status IN ('CREATED', 'STARTING', 'RUNNING', 'STOPPING', 'UNKNOWN')
           AND scope_id NOT IN (SELECT scope_id FROM herdr_pending WHERE resolved_at IS NULL)
           AND (boot_id IS NULL OR boot_id <> ?1)",
        [boot_id],
    )
    .map_err(database_error)?;
    // 核心開機識別不同代表前次開機的程序與 Job／程序群組都已不存在；
    // 清除其 boundary reference，避免後續以不存在的邊界回報 UNKNOWN 而永久阻擋同鍵啟動。
    tx.execute(
        "UPDATE scope SET boundary_reference = NULL, boundary_verified = 0
         WHERE boundary_reference IS NOT NULL AND (boot_id IS NULL OR boot_id <> ?1)",
        [boot_id],
    )
    .map_err(database_error)?;
    tx.execute(
        "UPDATE scope SET process_status = 'UNKNOWN', boundary_verified = 0, last_verified = NULL
         WHERE process_status IN ('CREATED', 'STARTING', 'RUNNING', 'STOPPING') AND boot_id = ?1",
        [boot_id],
    )
    .map_err(database_error)?;
    tx.commit().map_err(database_error)
}

fn save_record(tx: &Transaction<'_>, record: &ScopeRecord, boot_id: &str) -> Result<(), CoreError> {
    if record.argv_fingerprint.is_empty() {
        return Err(error(
            ErrorCode::InvalidRequest,
            "argv fingerprint 不可為空",
        ));
    }
    let summary = &record.summary;
    let key = &summary.service_key;
    let boundary = summary
        .boundary_reference
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(json_error)?;
    let start_time = record.pid_start_time.map(as_i64).transpose()?;
    tx.execute(
        "INSERT OR IGNORE INTO project(project_id) VALUES (?1)",
        [&key.project.0],
    )
    .map_err(database_error)?;
    tx.execute(
        "INSERT INTO scope(scope_id, project_id, execution_domain, service_name, argv_fingerprint,
             started_by_session_id, process_status, owner_status, surface_status, readiness,
             ownership, host_surface, boundary_quality, boundary_reference, boundary_verified,
             pid_start_time, last_verified, declared_port, actual_port, port_drifted, boot_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                 ?16, ?17, ?18, ?19, ?20, ?21)
         ON CONFLICT(scope_id) DO UPDATE SET project_id = excluded.project_id,
             execution_domain = excluded.execution_domain, service_name = excluded.service_name,
             argv_fingerprint = excluded.argv_fingerprint,
             process_status = excluded.process_status, owner_status = excluded.owner_status,
             surface_status = excluded.surface_status, readiness = excluded.readiness,
             host_surface = excluded.host_surface,
             boundary_quality = excluded.boundary_quality, boundary_reference = excluded.boundary_reference,
             boundary_verified = excluded.boundary_verified, pid_start_time = excluded.pid_start_time,
             last_verified = excluded.last_verified, declared_port = excluded.declared_port,
             actual_port = excluded.actual_port, port_drifted = excluded.port_drifted,
             boot_id = excluded.boot_id",
        params![
            summary.scope_id.0, key.project.0, key.domain.0, key.service_name,
            record.argv_fingerprint, summary.started_by_session_id,
            encode(&summary.process_status)?, encode(&summary.owner_status)?,
            encode(&summary.surface_status)?, encode(&summary.readiness)?,
            encode(&summary.ownership)?, summary.host_surface, encode(&summary.boundary_quality)?,
            boundary, summary.boundary_verified, start_time, summary.last_verified,
            summary.declared_port, summary.actual_port, summary.port_drifted, boot_id
        ],
    )
    .map_err(database_error)?;
    Ok(())
}

fn save_launch(tx: &Transaction<'_>, launch: &ScopeLaunch) -> Result<(), CoreError> {
    let argv = serde_json::to_string(&launch.argv_redacted).map_err(json_error)?;
    let surface = serde_json::to_string(&launch.surface).map_err(json_error)?;
    tx.execute(
        "INSERT INTO scope_launch(scope_id, argv_redacted_json, cwd, log_path, root_pid, surface_json, log_file_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(scope_id) DO UPDATE SET argv_redacted_json = excluded.argv_redacted_json,
             cwd = excluded.cwd, log_path = excluded.log_path, root_pid = excluded.root_pid,
             surface_json = excluded.surface_json, log_file_id = excluded.log_file_id",
        params![launch.scope_id.0, argv, launch.cwd, launch.log_path, launch.root_pid, surface, launch.log_file_id],
    ).map_err(database_error)?;
    Ok(())
}

type RawScope = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    bool,
    Option<i64>,
    Option<String>,
    Option<u16>,
    Option<u16>,
    bool,
);

type RawLaunch = (
    String,
    String,
    Option<String>,
    Option<u32>,
    String,
    Option<String>,
);

fn load_record<const N: usize>(
    connection: &Connection,
    predicate: &str,
    values: [&String; N],
) -> Result<Option<ScopeRecord>, CoreError> {
    let sql = format!("SELECT {SCOPE_COLUMNS} FROM scope WHERE {predicate}");
    let raw: Option<RawScope> = connection
        .query_row(&sql, rusqlite::params_from_iter(values), read_raw_scope)
        .optional()
        .map_err(database_error)?;
    raw.map(decode_record).transpose()
}

fn read_raw_scope(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawScope> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14)?,
        row.get(15)?,
        row.get(16)?,
        row.get(17)?,
        row.get(18)?,
        row.get(19)?,
    ))
}

fn decode_record(raw: RawScope) -> Result<ScopeRecord, CoreError> {
    let (
        id,
        project,
        domain,
        service_name,
        argv_fingerprint,
        session,
        process,
        owner,
        surface,
        readiness,
        ownership,
        host_surface,
        quality,
        boundary,
        verified,
        start_time,
        last_verified,
        declared_port,
        actual_port,
        drifted,
    ) = raw;
    Ok(ScopeRecord {
        summary: ScopeSummary {
            readiness_reason: None,
            scope_id: ScopeId(id),
            service_key: ServiceKey {
                project: agent_proc_core::ProjectId(project),
                domain: agent_proc_core::ExecutionDomain(domain),
                service_name,
            },
            process_status: decode(process)?,
            owner_status: decode(owner)?,
            surface_status: decode(surface)?,
            readiness: decode(readiness)?,
            host_surface,
            ownership: decode(ownership)?,
            boundary_quality: decode(quality)?,
            boundary_reference: boundary
                .map(|json| serde_json::from_str(&json))
                .transpose()
                .map_err(json_error)?,
            boundary_verified: verified,
            herdr_stop_verified: false,
            declared_port,
            actual_port,
            port_drifted: drifted,
            started_by_session_id: session,
            last_verified,
            log_size_warning: None,
        },
        argv_fingerprint,
        pid_start_time: start_time
            .map(|value| {
                u64::try_from(value)
                    .map_err(|_| error(ErrorCode::InvalidRequest, "無效的程序啟動時間"))
            })
            .transpose()?,
    })
}

fn encode(value: &impl Serialize) -> Result<String, CoreError> {
    serde_json::to_value(value)
        .map_err(json_error)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| error(ErrorCode::InvalidRequest, "無效的狀態值"))
}

fn decode<T: DeserializeOwned>(value: String) -> Result<T, CoreError> {
    serde_json::from_value(serde_json::Value::String(value)).map_err(json_error)
}

fn as_i64(value: u64) -> Result<i64, CoreError> {
    i64::try_from(value).map_err(|_| error(ErrorCode::InvalidRequest, "程序啟動時間超出範圍"))
}

fn error(code: ErrorCode, message: &str) -> CoreError {
    CoreError {
        code,
        message: message.to_owned(),
    }
}

fn database_error(err: rusqlite::Error) -> CoreError {
    let code = match &err {
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            ErrorCode::ServiceConflict
        }
        _ => ErrorCode::InvalidRequest,
    };
    error(code, "SQLite 登錄操作失敗")
}

fn json_error(_: serde_json::Error) -> CoreError {
    error(ErrorCode::InvalidRequest, "登錄資料格式無效")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v3_unknown_herdr_migrates_to_legacy_gate_and_rolls_back_on_failure() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("PRAGMA foreign_keys = ON;")
            .unwrap();
        connection.execute_batch(SCHEMA_V1).unwrap();
        connection.execute_batch(SCHEMA_V2).unwrap();
        connection.execute_batch(SCHEMA_V3).unwrap();
        connection.execute_batch(
            "CREATE TABLE schema_version(singleton INTEGER PRIMARY KEY, version INTEGER NOT NULL);
             INSERT INTO schema_version VALUES (1, 3);
             INSERT INTO project VALUES ('project');
             INSERT INTO scope(scope_id, project_id, execution_domain, service_name, argv_fingerprint,
                process_status, owner_status, surface_status, readiness, ownership, host_surface, boundary_quality)
                VALUES ('legacy', 'project', 'local', 'web', 'hash', 'UNKNOWN', 'UNKNOWN', 'UNREACHABLE',
                    'UNKNOWN', 'MANAGED', 'herdr', 'DEGRADED');",
        ).unwrap();
        migrate(&mut connection).unwrap();
        let (version, phase, surface): (i64, String, String) = connection.query_row(
            "SELECT (SELECT version FROM schema_version), phase, surface_json FROM herdr_pending", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(phase, "legacy_unverified");
        assert_eq!(
            serde_json::from_str::<agent_proc_core::surface::SurfaceReference>(&surface)
                .unwrap()
                .kind,
            agent_proc_core::surface::SurfaceKind::Herdr
        );
        migrate(&mut connection).unwrap();

        let mut broken = Connection::open_in_memory().unwrap();
        broken.execute_batch(SCHEMA_V1).unwrap();
        broken.execute_batch(SCHEMA_V2).unwrap();
        broken.execute_batch(SCHEMA_V3).unwrap();
        broken.execute_batch("CREATE TABLE schema_version(singleton INTEGER PRIMARY KEY, version INTEGER NOT NULL);
            INSERT INTO schema_version VALUES (1, 3); CREATE TABLE herdr_pending(conflicting TEXT);").unwrap();
        assert!(migrate(&mut broken).is_err());
        let version: i64 = broken
            .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 3);
    }

    #[test]
    fn upgrades_version_one_without_losing_records() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("PRAGMA foreign_keys = ON;")
            .unwrap();
        connection.execute_batch(SCHEMA_V1).unwrap();
        connection.execute_batch(
            "CREATE TABLE schema_version (singleton INTEGER PRIMARY KEY, version INTEGER NOT NULL);
             INSERT INTO schema_version VALUES (1, 1);
             INSERT INTO project VALUES ('project');
             INSERT INTO scope(scope_id, project_id, execution_domain, service_name, argv_fingerprint,
                process_status, owner_status, surface_status, readiness, ownership, host_surface,
                boundary_quality) VALUES ('old', 'project', 'local', 'web', 'hash',
                'RUNNING', 'UNKNOWN', 'ACTIVE', 'READY', 'MANAGED', 'managed', 'VERIFIED');",
        ).unwrap();

        migrate(&mut connection).unwrap();
        let (version, fingerprint, boot_id): (i64, String, Option<String>) = connection
            .query_row(
                "SELECT (SELECT version FROM schema_version), argv_fingerprint, boot_id FROM scope",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(fingerprint, "hash");
        assert!(boot_id.is_none());
        migrate(&mut connection).unwrap();
        invalidate_unverified(&mut connection, "new-boot").unwrap();
        let status: String = connection
            .query_row(
                "SELECT process_status FROM scope WHERE scope_id = 'old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "STOPPED");
    }

    #[test]
    fn failed_migration_rolls_back_version_and_data() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE schema_version(singleton INTEGER PRIMARY KEY, version INTEGER NOT NULL);
             INSERT INTO schema_version VALUES (1, 1);
             CREATE TABLE project(project_id TEXT PRIMARY KEY);
             INSERT INTO project VALUES ('existing');",
        ).unwrap();
        assert!(migrate(&mut connection).is_err());
        let (version, name): (i64, String) = connection
            .query_row(
                "SELECT version, (SELECT project_id FROM project) FROM schema_version",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((version, name.as_str()), (1, "existing"));
        assert!(connection.prepare("SELECT boot_id FROM scope").is_err());
    }

    #[test]
    fn failed_version_three_migration_preserves_version_two_data() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(SCHEMA_V1).unwrap();
        connection.execute_batch(SCHEMA_V2).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE schema_version(singleton INTEGER PRIMARY KEY, version INTEGER NOT NULL);
                 INSERT INTO schema_version VALUES (1, 2);
                 INSERT INTO project VALUES ('existing');
                 CREATE TABLE scope_launch (conflicting TEXT);",
            )
            .unwrap();
        assert!(migrate(&mut connection).is_err());
        let version: i64 = connection
            .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .unwrap();
        let project: String = connection
            .query_row("SELECT project_id FROM project", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
        assert_eq!(project, "existing");
        assert!(connection.prepare("SELECT boot_id FROM scope").is_ok());
    }

    #[test]
    fn upgrades_version_two_without_losing_records_or_readiness() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(SCHEMA_V1).unwrap();
        connection.execute_batch(SCHEMA_V2).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE schema_version(singleton INTEGER PRIMARY KEY, version INTEGER NOT NULL);
                 INSERT INTO schema_version VALUES (1, 2);
                 INSERT INTO project VALUES ('project');
                 INSERT INTO scope(scope_id, project_id, execution_domain, service_name, argv_fingerprint,
                     process_status, owner_status, surface_status, readiness, ownership, host_surface,
                     boundary_quality, boot_id)
                 VALUES ('old', 'project', 'local', 'web', 'hash', 'STOPPED', 'UNKNOWN',
                     'ACTIVE', 'UNHEALTHY', 'MANAGED', 'managed', 'VERIFIED', 'boot-a');",
            )
            .unwrap();

        migrate(&mut connection).unwrap();
        let (version, record) = (
            connection
                .query_row("SELECT version FROM schema_version", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
            load_record(&connection, "scope_id = ?1", [&"old".to_owned()])
                .unwrap()
                .unwrap(),
        );
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(record.argv_fingerprint, "hash");
        assert_eq!(
            record.summary.readiness,
            agent_proc_core::Readiness::Unhealthy
        );
        let boot: String = connection
            .query_row(
                "SELECT boot_id FROM scope WHERE scope_id = 'old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(boot, "boot-a");
        assert!(
            connection
                .prepare("SELECT surface_json FROM scope_launch")
                .is_ok()
        );
        migrate(&mut connection).unwrap();
    }
}
