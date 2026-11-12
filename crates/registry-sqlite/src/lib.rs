//! SQLite 服務登錄；資料庫位置與開機識別由呼叫端提供。

use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use agent_proc_core::{CoreError, ErrorCode, Registry, ScopeId, ScopeSummary, ServiceKey};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

const SCHEMA_VERSION: i64 = 2;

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

/// 完整 scope 資料；`ScopeSummary` 之外的欄位供程序身分驗證使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRecord {
    pub summary: ScopeSummary,
    pub argv_fingerprint: String,
    pub pid_start_time: Option<u64>,
}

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
        let connection = self.connection()?;
        load_record(
            &connection,
            "project_id = ?1 AND execution_domain = ?2 AND service_name = ?3
             ORDER BY CASE WHEN process_status IN ('CREATED', 'STARTING', 'RUNNING', 'STOPPING', 'UNKNOWN')
                 THEN 0 ELSE 1 END, rowid DESC LIMIT 1",
            [&key.project.0, &key.domain.0, &key.service_name],
        )
        .map(|record| record.map(|record| record.summary))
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
           AND (boot_id IS NULL OR boot_id <> ?1)",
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

fn load_record<const N: usize>(
    connection: &Connection,
    predicate: &str,
    values: [&String; N],
) -> Result<Option<ScopeRecord>, CoreError> {
    let sql = format!(
        "SELECT scope_id, project_id, execution_domain, service_name, argv_fingerprint,
                started_by_session_id, process_status, owner_status, surface_status, readiness,
                ownership, host_surface, boundary_quality, boundary_reference, boundary_verified,
                pid_start_time, last_verified, declared_port, actual_port, port_drifted
         FROM scope WHERE {predicate}"
    );
    let raw: Option<RawScope> = connection
        .query_row(&sql, rusqlite::params_from_iter(values), |row| {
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
        })
        .optional()
        .map_err(database_error)?;
    raw.map(|raw| {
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
                declared_port,
                actual_port,
                port_drifted: drifted,
                started_by_session_id: session,
                last_verified,
            },
            argv_fingerprint,
            pid_start_time: start_time
                .map(|value| {
                    u64::try_from(value)
                        .map_err(|_| error(ErrorCode::InvalidRequest, "無效的程序啟動時間"))
                })
                .transpose()?,
        })
    })
    .transpose()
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
        assert_eq!(version, 2);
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
}
