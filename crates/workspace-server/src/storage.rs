use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::Serialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;
use uuid::Uuid;

pub const SCHEMA_VERSION: u32 = 12;

const APPLICATION_ID: i64 = 0x414C5857;
const MIN_SQLITE_VERSION: i32 = 3_051_003;

const MIGRATION_001: &str = include_str!("../migrations/0001_initial.sql");
const MIGRATION_002: &str = include_str!("../migrations/0002_auth.sql");
const MIGRATION_003: &str = include_str!("../migrations/0003_refresh_lease.sql");
const MIGRATION_004: &str = include_str!("../migrations/0004_mcp_oauth.sql");
const MIGRATION_005: &str = include_str!("../migrations/0005_workspaces.sql");
const MIGRATION_006: &str = include_str!("../migrations/0006_scopes.sql");
const MIGRATION_007: &str = include_str!("../migrations/0007_artifacts.sql");
const MIGRATION_008: &str = include_str!("../migrations/0008_images.sql");
const MIGRATION_009: &str = include_str!("../migrations/0009_scopes_expand.sql");
const MIGRATION_010: &str = include_str!("../migrations/0010_active_jobs.sql");
const MIGRATION_011: &str = include_str!("../migrations/0011_artifact_budget.sql");

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StorageInfo {
    pub instance_id: String,
    pub schema_version: u32,
    pub sqlite_version: String,
    pub journal_mode: String,
    pub created_at_unix: i64,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage filesystem error: {0}")]
    Io(#[from] io::Error),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("unsupported database schema version: {0}")]
    UnsupportedSchema(u32),

    #[error("unexpected database application ID")]
    ForeignDatabase,

    #[error("invalid instance identifier")]
    InvalidInstance,

    #[error("WAL mode is unavailable")]
    WalUnavailable,

    #[error("database integrity check failed: {0}")]
    Integrity(String),

    #[error("SQLite version is too old: {0}")]
    UnsupportedSqlite(String),
}

pub fn database_path(data_dir: &Path) -> PathBuf {
    data_dir.join("state").join("workspace.db")
}

fn check_sqlite_version() -> Result<(), StorageError> {
    if rusqlite::version_number() < MIN_SQLITE_VERSION {
        return Err(StorageError::UnsupportedSqlite(
            rusqlite::version().to_owned(),
        ));
    }

    Ok(())
}

fn configure(connection: &Connection) -> Result<(), StorageError> {
    connection.busy_timeout(Duration::from_secs(5))?;

    connection.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA synchronous = FULL;
         PRAGMA trusted_schema = OFF;",
    )?;

    Ok(())
}

fn schema_version(connection: &Connection) -> Result<u32, StorageError> {
    Ok(connection.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

fn application_id(connection: &Connection) -> Result<i64, StorageError> {
    Ok(connection.query_row("PRAGMA application_id", [], |row| row.get(0))?)
}

fn migrate(connection: &mut Connection) -> Result<(), StorageError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

    let version = schema_version(&tx)?;
    let app_id = application_id(&tx)?;

    if version == 0 {
        let objects: i64 = tx.query_row(
            "SELECT count(*) FROM sqlite_schema
             WHERE name NOT GLOB 'sqlite_*'",
            [],
            |row| row.get(0),
        )?;

        if app_id != 0 || objects != 0 {
            return Err(StorageError::ForeignDatabase);
        }

        tx.execute_batch(MIGRATION_001)?;

        tx.execute(
            "INSERT INTO instances
             (singleton, instance_id, created_at_unix)
             VALUES (1, ?1, unixepoch())",
            params![Uuid::new_v4().to_string()],
        )?;
    } else {
        if app_id != APPLICATION_ID {
            return Err(StorageError::ForeignDatabase);
        }

        if version > SCHEMA_VERSION {
            return Err(StorageError::UnsupportedSchema(version));
        }
    }

    if version < 2 {
        tx.execute_batch(MIGRATION_002)?;
    }

    if version < 3 {
        tx.execute_batch(MIGRATION_003)?;
    }

    if version < 4 {
        tx.execute_batch(MIGRATION_004)?;
    }

    if version < 5 {
        tx.execute_batch(MIGRATION_005)?;
    }

    if version < 6 {
        tx.execute_batch(MIGRATION_006)?;
    }

    if version < 7 {
        tx.execute_batch(MIGRATION_007)?;
    }

    if version < 8 {
        tx.execute_batch(MIGRATION_008)?;
    }

    if version < 9 {
        tx.execute_batch(MIGRATION_009)?;
    }

    if version < 10 {
        tx.execute_batch(MIGRATION_010)?;
    }

    if version < 11 {
        tx.execute_batch(MIGRATION_011)?;
    }

    if version < 12 {
        tx.execute_batch(include_str!("../migrations/0012_build_diagnostics.sql"))?;
    }
    tx.commit()?;

    Ok(())
}

fn read_info(connection: &Connection) -> Result<StorageInfo, StorageError> {
    read_info_versioned(connection, false)
}

/// Read storage metadata.
///
/// `allow_outdated` exists for read-only diagnostics: a database created by an
/// older build is migratable, not broken, so `doctor` must be able to report it
/// instead of failing before the server has had a chance to migrate it.
fn read_info_versioned(
    connection: &Connection,
    allow_outdated: bool,
) -> Result<StorageInfo, StorageError> {
    if application_id(connection)? != APPLICATION_ID {
        return Err(StorageError::ForeignDatabase);
    }

    let version = schema_version(connection)?;

    if version > SCHEMA_VERSION || (version != SCHEMA_VERSION && !allow_outdated) {
        return Err(StorageError::UnsupportedSchema(version));
    }

    let journal_mode: String = connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;

    // Diagnostics report the mode instead of failing: a writable open()
    // switches the database to WAL on the next server start anyway.
    if journal_mode != "wal" && !allow_outdated {
        return Err(StorageError::WalUnavailable);
    }

    let (instance_id, created_at_unix): (String, i64) = connection.query_row(
        "SELECT instance_id, created_at_unix
             FROM instances WHERE singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;

    let uuid = Uuid::parse_str(&instance_id).map_err(|_| StorageError::InvalidInstance)?;

    if uuid.is_nil() {
        return Err(StorageError::InvalidInstance);
    }

    Ok(StorageInfo {
        instance_id,
        schema_version: version,
        sqlite_version: rusqlite::version().to_owned(),
        journal_mode,
        created_at_unix,
    })
}

/// Copy the database to a consistent backup before a destructive migration.
///
/// `VACUUM INTO` produces a byte-consistent snapshot without stopping writers
/// that are not running yet (the server migrates before serving requests).
fn backup_before_migration(
    connection: &Connection,
    data_dir: &Path,
    version: u32,
) -> Result<PathBuf, StorageError> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();

    let directory = data_dir
        .join("backups")
        .join(format!("pre-schema{version}-{stamp}"));

    fs::create_dir_all(&directory)?;

    let target = directory.join("workspace.db");

    connection.execute(
        "VACUUM INTO ?1",
        params![target.to_string_lossy().to_string()],
    )?;

    Ok(target)
}

pub fn initialize(data_dir: &Path) -> Result<StorageInfo, StorageError> {
    check_sqlite_version()?;

    fs::create_dir_all(data_dir.join("state"))?;

    let path = database_path(data_dir);
    let mut connection = Connection::open(path)?;

    configure(&connection)?;

    let version = schema_version(&connection)?;

    if version > 0 && version < SCHEMA_VERSION {
        let backup = backup_before_migration(&connection, data_dir, version)?;

        tracing::info!(
            path = %backup.display(),
            from_version = version,
            to_version = SCHEMA_VERSION,
            "Database backup created before migration"
        );
    }

    migrate(&mut connection)?;

    let journal_mode: String =
        connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;

    if journal_mode != "wal" {
        return Err(StorageError::WalUnavailable);
    }

    read_info(&connection)
}

pub(crate) fn open(data_dir: &Path) -> Result<Connection, StorageError> {
    check_sqlite_version()?;

    let connection =
        Connection::open_with_flags(database_path(data_dir), OpenFlags::SQLITE_OPEN_READ_WRITE)?;

    configure(&connection)?;
    read_info(&connection)?;

    Ok(connection)
}

pub fn inspect(data_dir: &Path) -> Result<Option<StorageInfo>, StorageError> {
    check_sqlite_version()?;

    let path = database_path(data_dir);

    if !path.try_exists()? {
        return Ok(None);
    }

    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;

    connection.busy_timeout(Duration::from_secs(5))?;

    let info = read_info_versioned(&connection, true)?;

    let integrity: String = connection.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;

    if integrity != "ok" {
        return Err(StorageError::Integrity(integrity));
    }

    Ok(Some(info))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_database() {
        let dir = tempfile::tempdir().unwrap();
        let info = initialize(dir.path()).unwrap();

        assert_eq!(info.schema_version, SCHEMA_VERSION);
        assert_eq!(info.journal_mode, "wal");
        assert!(Uuid::parse_str(&info.instance_id).is_ok());
        assert!(database_path(dir.path()).is_file());
    }

    #[test]
    fn preserves_instance_id_on_reopen() {
        let dir = tempfile::tempdir().unwrap();

        let first = initialize(dir.path()).unwrap();
        let second = initialize(dir.path()).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn independent_instances_have_unique_ids() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();

        let a = initialize(first.path()).unwrap();
        let b = initialize(second.path()).unwrap();

        assert_ne!(a.instance_id, b.instance_id);
    }

    #[test]
    fn inspect_does_not_initialize_database() {
        let dir = tempfile::tempdir().unwrap();

        assert!(inspect(dir.path()).unwrap().is_none());
        assert!(!database_path(dir.path()).exists());
    }

    #[test]
    fn inspect_reads_initialized_database() {
        let dir = tempfile::tempdir().unwrap();

        let expected = initialize(dir.path()).unwrap();
        let actual = inspect(dir.path()).unwrap().unwrap();

        assert_eq!(expected, actual);
    }

    #[test]
    fn rejects_foreign_database() {
        let dir = tempfile::tempdir().unwrap();

        fs::create_dir_all(dir.path().join("state")).unwrap();

        let connection = Connection::open(database_path(dir.path())).unwrap();

        connection
            .execute_batch("CREATE TABLE foreign_data (id INTEGER PRIMARY KEY);")
            .unwrap();

        drop(connection);

        assert!(matches!(
            initialize(dir.path()),
            Err(StorageError::ForeignDatabase)
        ));
    }

    #[test]
    fn rejects_newer_schema() {
        let dir = tempfile::tempdir().unwrap();

        initialize(dir.path()).unwrap();

        let connection = Connection::open(database_path(dir.path())).unwrap();

        connection
            .execute_batch("PRAGMA user_version = 999;")
            .unwrap();

        drop(connection);

        assert!(matches!(
            initialize(dir.path()),
            Err(StorageError::UnsupportedSchema(999))
        ));
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    const INSTANCE_ID: &str = "550e8400-e29b-41d4-a716-446655440000";

    fn create_v1(data_dir: &Path) -> Connection {
        fs::create_dir_all(data_dir.join("state")).unwrap();

        let connection = Connection::open(database_path(data_dir)).unwrap();

        configure(&connection).unwrap();
        connection.execute_batch(MIGRATION_001).unwrap();

        connection
            .execute(
                "INSERT INTO instances
             (singleton, instance_id, created_at_unix)
             VALUES (1, ?1, unixepoch())",
                params![INSTANCE_ID],
            )
            .unwrap();

        connection
    }

    #[test]
    fn upgrades_v1_preserving_instance_identity() {
        let dir = tempfile::tempdir().unwrap();

        drop(create_v1(dir.path()));

        let info = initialize(dir.path()).unwrap();

        assert_eq!(info.schema_version, SCHEMA_VERSION);
        assert_eq!(info.instance_id, INSTANCE_ID);

        let connection = open(dir.path()).unwrap();

        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_schema
             WHERE type = 'table'
             AND name IN ('users', 'auth_flows', 'web_sessions')",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(count, 3);
    }

    fn create_v2(data_dir: &Path) -> Connection {
        let connection = create_v1(data_dir);

        connection.execute_batch(MIGRATION_002).unwrap();

        connection
    }

    #[test]
    fn upgrades_v2_without_losing_auth_rows() {
        let dir = tempfile::tempdir().unwrap();

        let connection = create_v2(dir.path());

        connection
            .execute_batch(
                "INSERT INTO users
                 (id, issuer, subject, role, is_enabled, created_at_unix, updated_at_unix)
                 VALUES ('user-1', 'https://auth.example.com', 'subject-1', 'admin', 1, 1, 1);",
            )
            .unwrap();

        drop(connection);

        let info = initialize(dir.path()).unwrap();

        assert_eq!(info.schema_version, SCHEMA_VERSION);
        assert_eq!(info.instance_id, INSTANCE_ID);

        let connection = open(dir.path()).unwrap();

        let users: i64 = connection
            .query_row("SELECT count(*) FROM users", [], |row| row.get(0))
            .unwrap();

        assert_eq!(users, 1);

        let lease_columns: i64 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('web_sessions')
                 WHERE name = 'refresh_lease_id'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(lease_columns, 1);

        // The lease identifier is unique while it exists and is free when NULL.
        connection
            .execute_batch(
                "INSERT INTO web_sessions
                 (handle_hash, user_id, client_id, csrf_hash, encrypted_tokens,
                  created_at_unix, expires_at_unix, access_expires_at_unix)
                 VALUES (randomblob(32), 'user-1', 'c', randomblob(32), x'03', 1, 100, 10),
                        (randomblob(32), 'user-1', 'c', randomblob(32), x'04', 1, 100, 10);

                 UPDATE web_sessions
                 SET refresh_lease_id = x'00000000000000000000000000000001'
                 WHERE rowid = 1;",
            )
            .unwrap();

        // A lease identifier can only belong to one session at a time.
        let duplicate = connection.execute(
            "UPDATE web_sessions
             SET refresh_lease_id = x'00000000000000000000000000000001'
             WHERE rowid = 2",
            [],
        );

        assert!(duplicate.is_err());

        // Released leases are free again, so many rows can hold NULL.
        connection
            .execute_batch("UPDATE web_sessions SET refresh_lease_id = NULL;")
            .unwrap();
    }

    #[test]
    fn inspect_reports_a_migratable_database() {
        let dir = tempfile::tempdir().unwrap();

        drop(create_v2(dir.path()));

        // Read-only diagnostics must not fail before the server migrates.
        let info = inspect(dir.path()).unwrap().expect("database exists");

        assert_eq!(info.schema_version, 2);
        assert_eq!(info.instance_id, INSTANCE_ID);

        // A newer schema stays an error: this build cannot read it.
        let connection = Connection::open(database_path(dir.path())).unwrap();
        connection
            .execute_batch("PRAGMA user_version = 999;")
            .unwrap();
        drop(connection);

        assert!(matches!(
            inspect(dir.path()),
            Err(StorageError::UnsupportedSchema(999))
        ));
    }

    #[test]
    fn failed_migration_rolls_back_schema_changes() {
        let dir = tempfile::tempdir().unwrap();

        let connection = create_v1(dir.path());

        connection
            .execute_batch(
                "CREATE TABLE web_sessions (
                id INTEGER PRIMARY KEY
            );",
            )
            .unwrap();

        drop(connection);

        assert!(initialize(dir.path()).is_err());

        let connection = Connection::open(database_path(dir.path())).unwrap();

        assert_eq!(schema_version(&connection).unwrap(), 1);

        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_schema
             WHERE name IN ('users', 'auth_flows')",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(count, 0);
    }
}

#[cfg(test)]
mod mcp_oauth_migration_tests {
    use super::*;

    #[test]
    fn upgrades_v3_preserving_existing_users() {
        let dir = tempfile::tempdir().unwrap();

        fs::create_dir_all(dir.path().join("state")).unwrap();

        let connection = Connection::open(database_path(dir.path())).unwrap();

        configure(&connection).unwrap();

        connection.execute_batch(MIGRATION_001).unwrap();
        connection.execute_batch(MIGRATION_002).unwrap();
        connection.execute_batch(MIGRATION_003).unwrap();

        connection
            .execute_batch(
                "INSERT INTO instances
             (singleton, instance_id, created_at_unix)
             VALUES (
                1,
                '550e8400-e29b-41d4-a716-446655440000',
                1
             );

             INSERT INTO users
             (id, issuer, subject, role, is_enabled,
              created_at_unix, updated_at_unix)
             VALUES (
                'user-1',
                'https://auth.alxprgs.tech',
                'subject-1',
                'admin', 1, 1, 1
             );",
            )
            .unwrap();

        drop(connection);

        let info = initialize(dir.path()).unwrap();

        assert_eq!(info.schema_version, SCHEMA_VERSION);
        assert_eq!(info.instance_id, "550e8400-e29b-41d4-a716-446655440000");

        let connection = open(dir.path()).unwrap();

        let users: i64 = connection
            .query_row("SELECT count(*) FROM users", [], |row| row.get(0))
            .unwrap();

        assert_eq!(users, 1);

        let tables: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_schema
             WHERE type = 'table'
               AND name IN (
                 'mcp_oauth_clients',
                 'mcp_oauth_requests',
                 'mcp_oauth_grants',
                 'mcp_oauth_codes',
                 'mcp_access_tokens',
                 'mcp_refresh_tokens'
               )",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(tables, 6);
    }

    #[test]
    fn expands_legacy_client_scopes_without_touching_grants() {
        let connection = Connection::open_in_memory().unwrap();

        for migration in [
            MIGRATION_001,
            MIGRATION_002,
            MIGRATION_003,
            MIGRATION_004,
            MIGRATION_005,
            MIGRATION_006,
            MIGRATION_007,
            MIGRATION_008,
        ] {
            connection.execute_batch(migration).unwrap();
        }

        connection
            .execute_batch(
                "INSERT INTO mcp_oauth_clients
                 (client_id, name, secret_hash, redirect_uri, allowed_scope, is_enabled, created_at_unix)
                 VALUES (
                    'client-legacy', 'ChatGPT', randomblob(32),
                    'https://chatgpt.com/connector_platform_oauth_redirect',
                    'workspace:read workspace:write execution:run files:read files:write artifacts:read artifacts:publish',
                    1, 1
                 );",
            )
            .unwrap();

        connection.execute_batch(MIGRATION_009).unwrap();

        let (scope, version): (String, i64) = connection
            .query_row(
                "SELECT allowed_scope, (SELECT user_version FROM pragma_user_version)
                 FROM mcp_oauth_clients WHERE client_id = 'client-legacy'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();

        assert_eq!(
            scope,
            "workspace:read workspace:write workspace:delete execution:run \
             files:read files:write files:import artifacts:read artifacts:publish"
        );
        assert_eq!(version, 9);
    }

    #[test]
    fn rejects_invalid_client_secret_hash() {
        let dir = tempfile::tempdir().unwrap();
        initialize(dir.path()).unwrap();

        let connection = open(dir.path()).unwrap();

        let result = connection.execute(
            "INSERT INTO mcp_oauth_clients
             (client_id, name, secret_hash, redirect_uri,
              allowed_scope, created_at_unix)
             VALUES (
                'test-client', 'Test', x'01',
                'https://example.com/callback',
                'workspace.read', 1
             )",
            [],
        );

        assert!(result.is_err());
    }

    #[test]
    fn rejects_tokens_without_existing_grant() {
        let dir = tempfile::tempdir().unwrap();
        initialize(dir.path()).unwrap();

        let connection = open(dir.path()).unwrap();

        let result = connection.execute(
            "INSERT INTO mcp_access_tokens
             (token_hash, grant_id,
              created_at_unix, expires_at_unix)
             VALUES (
                randomblob(32), 'missing-grant', 1, 600
             )",
            [],
        );

        assert!(result.is_err());
    }
}
