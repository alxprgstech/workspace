//! Workspace lifecycle: persistence, validation and runtime orchestration.
//!
//! Ordering rule: the database row is written before the runtime is touched,
//! so an interrupted operation always leaves a record that reconciliation can
//! finish or clean up. Deleting a workspace only ever touches resources named by
//! its own row (its UUID directory and its project identifier).

use crate::storage;
use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};
use thiserror::Error;
use uuid::Uuid;
use workspace_core::workspace::{ExecutionMode, Limits, Workspace, WorkspaceState, validate_name};

/// Maximum number of workspaces one owner may keep at once.
pub const MAX_WORKSPACES_PER_OWNER: u32 = 3;

/// Outcome of a guarded state transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    /// The state was changed by this call.
    Started,
    /// The row is already being deleted; a deletion retry may continue.
    AlreadyDeleting,
}

/// Workspace-level failures with stable codes for HTTP and MCP.
#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("{0}")]
    Invalid(&'static str),

    #[error("workspace not found")]
    NotFound,

    #[error("workspace limit reached")]
    LimitReached,

    #[error("{0}")]
    Capability(String),

    #[error("the execution runtime is not ready: {0}")]
    RuntimeUnavailable(String),

    #[error("the workspace has active jobs")]
    Busy,

    #[error("storage operation failed: {0}")]
    Storage(String),

    #[error("database operation failed: {0}")]
    Database(String),

    #[error("workspace belongs to another owner")]
    Forbidden,
}

impl WorkspaceError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid_request",
            Self::NotFound => "workspace_not_found",
            Self::LimitReached => "workspace_limit_reached",
            Self::Capability(_) => "capability_error",
            Self::RuntimeUnavailable(_) => "runtime_not_ready",
            Self::Busy => "workspace_busy",
            Self::Storage(_) => "storage_error",
            Self::Database(_) => "database_error",
            Self::Forbidden => "forbidden",
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::Invalid(_) | Self::Capability(_) => 400,
            Self::NotFound => 404,
            Self::Forbidden => 403,
            Self::LimitReached | Self::Busy => 409,
            Self::RuntimeUnavailable(_) => 503,
            Self::Storage(_) | Self::Database(_) => 500,
        }
    }
}

/// Per-workspace quota numbers returned to clients.
#[derive(Debug, Clone, Default, Serialize)]
pub struct QuotaSnapshot {
    pub used_bytes: u64,
    pub used_files: u64,
    pub hard_bytes: u64,
    pub hard_files: u64,
}

/// Runtime operations the manager needs.
///
/// Implemented by the Docker bridge in production and by a fake in tests; the
/// manager itself never talks to Docker, so its rules are testable without a
/// daemon.
#[async_trait]
pub trait WorkspaceRuntime: Send + Sync {
    async fn prepare_storage(&self, workspace: &Workspace) -> Result<(), WorkspaceError>;
    async fn release_storage(&self, workspace: &Workspace) -> Result<(), WorkspaceError>;
    async fn start_container(&self, workspace: &Workspace) -> Result<String, WorkspaceError>;
    async fn stop_container(&self, workspace: &Workspace) -> Result<(), WorkspaceError>;
    async fn quota_usage(&self, workspace: &Workspace) -> Result<QuotaSnapshot, WorkspaceError>;

    /// Recreate runtime networking for an existing workspace after a restart.
    async fn ensure_network(&self, _workspace: &Workspace) -> Result<(), WorkspaceError> {
        Ok(())
    }
}

/// Instance-wide settings applied to every workspace.
#[derive(Debug, Clone)]
pub struct ManagerSettings {
    pub budget: Limits,
    pub default_ttl_seconds: u64,
    pub idle_timeout_seconds: u64,
    pub network_mode: String,
    pub base_image: String,
}

/// Creation request after transport-level parsing.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateRequest {
    pub name: String,
    #[serde(default)]
    pub execution_mode: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
    #[serde(default)]
    pub cpu_millis: Option<u32>,
    #[serde(default)]
    pub memory_mib: Option<u64>,
    #[serde(default)]
    pub persistent: Option<bool>,
}

/// Mutable parameters of an existing workspace.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
    #[serde(default)]
    pub pinned: Option<bool>,
    #[serde(default)]
    pub execution_mode: Option<String>,
}

/// Durable workspace records.
#[derive(Debug, Clone)]
pub struct Store {
    data_dir: PathBuf,
}

impl Store {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    fn connection(&self) -> Result<rusqlite::Connection, WorkspaceError> {
        storage::open(&self.data_dir).map_err(|error| WorkspaceError::Database(error.to_string()))
    }

    pub fn build_status(
        &self,
        owner: &str,
        key: &str,
        by_workspace: bool,
    ) -> Result<Option<crate::builds::Status>, WorkspaceError> {
        crate::builds::status(&self.connection()?, owner, key, by_workspace)
    }
    pub fn build_logs(
        &self,
        owner: &str,
        id: &str,
        offset: u64,
        limit: u64,
    ) -> Result<Option<crate::builds::Page>, WorkspaceError> {
        crate::builds::page(&mut self.connection()?, owner, id, offset, limit)
    }
    pub fn cleanup_builds(&self) -> Result<usize, WorkspaceError> {
        crate::builds::cleanup(&self.connection()?).map_err(map_sqlite)
    }

    pub fn insert(&self, workspace: &Workspace) -> Result<(), WorkspaceError> {
        let connection = self.connection()?;

        insert_in(&connection, workspace)
    }

    /// Enforce the owner limit, allocate a project identifier and insert the
    /// record as one atomic decision.
    ///
    /// `IMMEDIATE` takes SQLite's write lock before the count, so two concurrent
    /// creations cannot both observe a free slot or the same project id.
    pub fn reserve(
        &self,
        workspace: &mut Workspace,
        owner_limit: u32,
    ) -> Result<(), WorkspaceError> {
        self.reserve_inner(workspace, owner_limit, false)
    }

    fn reserve_inner(
        &self,
        workspace: &mut Workspace,
        owner_limit: u32,
        track_image: bool,
    ) -> Result<(), WorkspaceError> {
        let mut connection = self.connection()?;

        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;

        let owned = count_owned_in(&transaction, &workspace.owner_id)?;

        if owned >= owner_limit {
            return Err(WorkspaceError::LimitReached);
        }

        let external_floor = crate::native_operator::retained_project_floor(&self.data_dir)
            .map_err(|e| WorkspaceError::Storage(e.to_string()))?;
        workspace.project_id = next_project_id_in(&transaction, external_floor)?;

        insert_in(&transaction, workspace)?;
        transaction.execute("INSERT INTO settings(key,value) VALUES ('quota.project.high_water',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![workspace.project_id.to_string()]).map_err(map_sqlite)?;
        if track_image {
            crate::builds::reserve(&transaction, &workspace.id).map_err(map_sqlite)?;
        }

        transaction.commit().map_err(map_sqlite)
    }

    pub fn get(&self, id: &str) -> Result<Option<Workspace>, WorkspaceError> {
        let connection = self.connection()?;

        connection
            .query_row(
                "SELECT id, owner_id, name, execution_mode, state, capabilities, image,
                        network_mode, cpu_millis, memory_mib, pids, disk_mib, files,
                        max_job_seconds, project_id, container_name, created_at_unix,
                        updated_at_unix, last_activity_unix, ttl_seconds, expires_at_unix,
                        pinned, error
                 FROM workspaces WHERE id = ?1",
                params![id],
                row_to_workspace,
            )
            .optional()
            .map_err(map_sqlite)
    }

    pub fn list(&self, owner: &str) -> Result<Vec<Workspace>, WorkspaceError> {
        let connection = self.connection()?;

        let mut statement = connection
            .prepare(
                "SELECT id, owner_id, name, execution_mode, state, capabilities, image,
                        network_mode, cpu_millis, memory_mib, pids, disk_mib, files,
                        max_job_seconds, project_id, container_name, created_at_unix,
                        updated_at_unix, last_activity_unix, ttl_seconds, expires_at_unix,
                        pinned, error
                 FROM workspaces WHERE owner_id = ?1 ORDER BY created_at_unix DESC",
            )
            .map_err(map_sqlite)?;

        let rows = statement
            .query_map(params![owner], row_to_workspace)
            .map_err(map_sqlite)?;

        rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
    }

    pub fn list_all(&self) -> Result<Vec<Workspace>, WorkspaceError> {
        let connection = self.connection()?;

        let mut statement = connection
            .prepare(
                "SELECT id, owner_id, name, execution_mode, state, capabilities, image,
                        network_mode, cpu_millis, memory_mib, pids, disk_mib, files,
                        max_job_seconds, project_id, container_name, created_at_unix,
                        updated_at_unix, last_activity_unix, ttl_seconds, expires_at_unix,
                        pinned, error
                 FROM workspaces ORDER BY created_at_unix DESC",
            )
            .map_err(map_sqlite)?;

        let rows = statement
            .query_map([], row_to_workspace)
            .map_err(map_sqlite)?;

        rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)
    }

    pub fn count_owned(&self, owner: &str) -> Result<u32, WorkspaceError> {
        let connection = self.connection()?;

        count_owned_in(&connection, owner)
    }

    /// Next free project identifier for this instance.
    pub fn next_project_id(&self) -> Result<u32, WorkspaceError> {
        let connection = self.connection()?;

        let external_floor = crate::native_operator::retained_project_floor(&self.data_dir)
            .map_err(|e| WorkspaceError::Storage(e.to_string()))?;
        next_project_id_in(&connection, external_floor)
    }

    pub fn set_state(
        &self,
        id: &str,
        state: WorkspaceState,
        error: Option<&str>,
    ) -> Result<(), WorkspaceError> {
        let connection = self.connection()?;

        connection
            .execute(
                "UPDATE workspaces SET state = ?2, error = ?3, updated_at_unix = unixepoch()
                 WHERE id = ?1",
                params![id, state.as_str(), error],
            )
            .map_err(map_sqlite)?;

        Ok(())
    }

    pub fn set_image(&self, id: &str, image: &str) -> Result<(), WorkspaceError> {
        let connection = self.connection()?;

        connection
            .execute(
                "UPDATE workspaces SET image = ?2, updated_at_unix = unixepoch()
                 WHERE id = ?1",
                params![id, image],
            )
            .map_err(map_sqlite)?;

        Ok(())
    }

    pub fn set_container(&self, id: &str, container: Option<&str>) -> Result<(), WorkspaceError> {
        let connection = self.connection()?;

        connection
            .execute(
                "UPDATE workspaces SET container_name = ?2, updated_at_unix = unixepoch()
                 WHERE id = ?1",
                params![id, container],
            )
            .map_err(map_sqlite)?;

        Ok(())
    }

    pub fn touch(&self, id: &str, extend_ttl: bool) -> Result<(), WorkspaceError> {
        let connection = self.connection()?;

        connection
            .execute(
                "UPDATE workspaces
                 SET last_activity_unix = unixepoch(),
                     updated_at_unix = unixepoch(),
                     expires_at_unix = CASE WHEN ?2 THEN unixepoch() + ttl_seconds
                                            ELSE expires_at_unix END
                 WHERE id = ?1",
                params![id, i64::from(extend_ttl)],
            )
            .map_err(map_sqlite)?;

        Ok(())
    }

    pub fn update(
        &self,
        id: &str,
        name: Option<&str>,
        ttl_seconds: Option<u64>,
        pinned: Option<bool>,
        execution_mode: Option<ExecutionMode>,
    ) -> Result<(), WorkspaceError> {
        let connection = self.connection()?;

        connection
            .execute(
                "UPDATE workspaces SET
                    name = COALESCE(?2, name),
                    ttl_seconds = COALESCE(?3, ttl_seconds),
                    expires_at_unix = CASE WHEN ?3 IS NULL THEN expires_at_unix
                                           ELSE unixepoch() + ?3 END,
                    pinned = COALESCE(?4, pinned),
                    execution_mode = COALESCE(?5, execution_mode),
                    updated_at_unix = unixepoch()
                 WHERE id = ?1",
                params![
                    id,
                    name,
                    ttl_seconds.map(|value| value as i64),
                    pinned.map(i64::from),
                    execution_mode.map(ExecutionMode::as_str),
                ],
            )
            .map_err(map_sqlite)?;

        Ok(())
    }

    fn finish_mode_change(
        &self,
        id: &str,
        request: &UpdateRequest,
        mode: ExecutionMode,
    ) -> Result<(), WorkspaceError> {
        let connection = self.connection()?;
        let next = WorkspaceState::Created;
        let changed = connection.execute(
            "UPDATE workspaces SET name=COALESCE(?2,name), ttl_seconds=COALESCE(?3,ttl_seconds),
                expires_at_unix=CASE WHEN ?3 IS NULL THEN expires_at_unix ELSE unixepoch()+?3 END,
                pinned=COALESCE(?4,pinned), execution_mode=?5, state=?6, container_name=NULL,
                error=NULL, updated_at_unix=unixepoch() WHERE id=?1 AND state='stopping'",
            params![id, request.name.as_deref().map(str::trim), request.ttl_seconds.map(|v|v as i64),
                request.pinned.map(i64::from),mode.as_str(),next.as_str()]
        ).map_err(map_sqlite)?;
        if changed != 1 {
            return Err(WorkspaceError::Invalid("workspace mode transition lost"));
        }
        Ok(())
    }

    fn begin_expiry(&self, id: &str, now: i64) -> Result<bool, WorkspaceError> {
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE workspaces SET state='deleting',error='time to live elapsed',updated_at_unix=unixepoch()
             WHERE id=?1 AND pinned=0 AND expires_at_unix<=?2
             AND state NOT IN ('preparing','starting','stopping','deleting')
             AND NOT EXISTS(SELECT 1 FROM jobs WHERE workspace_id=?1 AND state IN ('queued','running'))",
            params![id,now]).map_err(map_sqlite)?;
        Ok(changed == 1)
    }

    fn begin_idle_stop(&self, id: &str, cutoff: i64) -> Result<bool, WorkspaceError> {
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE workspaces SET state='stopping',updated_at_unix=unixepoch()
             WHERE id=?1 AND execution_mode='persistent' AND state='idle' AND last_activity_unix<=?2
             AND NOT EXISTS(SELECT 1 FROM jobs WHERE workspace_id=?1 AND state IN ('queued','running'))",
            params![id,cutoff]).map_err(map_sqlite)?;
        Ok(changed == 1)
    }

    pub fn delete(&self, id: &str) -> Result<bool, WorkspaceError> {
        let connection = self.connection()?;

        let removed = connection
            .execute("DELETE FROM workspaces WHERE id = ?1", params![id])
            .map_err(map_sqlite)?;

        Ok(removed > 0)
    }

    pub fn has_active_jobs(&self, id: &str) -> Result<bool, WorkspaceError> {
        let connection = self.connection()?;

        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM jobs
                 WHERE workspace_id = ?1 AND state IN ('queued', 'running')",
                params![id],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;

        Ok(count > 0)
    }

    /// Atomically begin a deletion.
    ///
    /// The write lock is taken before the checks, so a concurrent submission
    /// either commits first (and this update refuses with `Busy`) or sees the
    /// `deleting` state and refuses. Nothing can start between the check and
    /// the state change.
    pub fn begin_delete(&self, id: &str) -> Result<TransitionOutcome, WorkspaceError> {
        self.begin_transition(id, WorkspaceState::Deleting)
    }

    /// Atomically begin a stop: same invariant as deletion.
    pub fn begin_stop(&self, id: &str) -> Result<(), WorkspaceError> {
        match self.begin_transition(id, WorkspaceState::Stopping)? {
            TransitionOutcome::Started => Ok(()),
            TransitionOutcome::AlreadyDeleting => {
                Err(WorkspaceError::Invalid("workspace is being deleted"))
            }
        }
    }

    fn begin_transition(
        &self,
        id: &str,
        target: WorkspaceState,
    ) -> Result<TransitionOutcome, WorkspaceError> {
        let mut connection = self.connection()?;

        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;

        let changed = transaction
            .execute(
                "UPDATE workspaces
                 SET state = ?2, updated_at_unix = unixepoch()
                 WHERE id = ?1
                   AND state NOT IN ('preparing', 'starting', 'stopping', 'deleting')
                   AND NOT EXISTS (
                       SELECT 1 FROM jobs
                       WHERE workspace_id = ?1 AND state IN ('queued', 'running')
                   )",
                params![id, target.as_str()],
            )
            .map_err(map_sqlite)?;

        if changed > 0 {
            transaction.commit().map_err(map_sqlite)?;

            return Ok(TransitionOutcome::Started);
        }

        let state: Option<String> = transaction
            .query_row(
                "SELECT state FROM workspaces WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;

        let active: i64 = transaction
            .query_row(
                "SELECT count(*) FROM jobs
                 WHERE workspace_id = ?1 AND state IN ('queued', 'running')",
                params![id],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;

        transaction.commit().map_err(map_sqlite)?;

        match state.as_deref() {
            None => Err(WorkspaceError::NotFound),
            Some("deleting") => Ok(TransitionOutcome::AlreadyDeleting),
            Some(_) if active > 0 => Err(WorkspaceError::Busy),
            Some(_) => Err(WorkspaceError::Invalid(
                "workspace operation already in progress",
            )),
        }
    }

    pub fn audit(
        &self,
        actor: &str,
        action: &str,
        target: Option<&str>,
        outcome: &str,
        detail: Option<&str>,
    ) -> Result<(), WorkspaceError> {
        let connection = self.connection()?;

        connection
            .execute(
                "INSERT INTO audit_events (at_unix, actor, action, target, outcome, detail)
                 VALUES (unixepoch(), ?1, ?2, ?3, ?4, ?5)",
                params![actor, action, target, outcome, detail],
            )
            .map_err(map_sqlite)?;

        Ok(())
    }
}

fn map_sqlite(error: rusqlite::Error) -> WorkspaceError {
    WorkspaceError::Database(error.to_string())
}

fn count_owned_in(connection: &Connection, owner: &str) -> Result<u32, WorkspaceError> {
    let count: i64 = connection
        .query_row(
            "SELECT count(*) FROM workspaces WHERE owner_id = ?1 AND state != 'deleting'",
            params![owner],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;

    Ok(count as u32)
}

fn next_project_id_in(connection: &Connection, external_floor: u32) -> Result<u32, WorkspaceError> {
    let maximum: Option<i64> = connection
        .query_row("SELECT max(project_id) FROM workspaces", [], |row| {
            row.get(0)
        })
        .map_err(map_sqlite)?;
    let recorded: Option<String> = connection
        .query_row(
            "SELECT value FROM settings WHERE key='quota.project.high_water'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    let minimum = workspace_runtime::quota::FIRST_WORKSPACE_PROJECT_ID - 1;
    let upper = workspace_runtime::quota::MAX_PROJECT_ID;
    let maximum = maximum
        .map(u32::try_from)
        .transpose()
        .map_err(|_| WorkspaceError::Storage("invalid project id floor".into()))?
        .unwrap_or(minimum);
    let recorded = recorded
        .map(|v| v.parse::<u32>())
        .transpose()
        .map_err(|_| WorkspaceError::Storage("invalid recorded project id floor".into()))?
        .unwrap_or(minimum);
    let floor = maximum.max(recorded).max(external_floor).max(minimum);
    if maximum > upper || recorded > upper || external_floor > upper || floor >= upper {
        return Err(WorkspaceError::Storage(
            "no project identifiers left on this instance".into(),
        ));
    }
    Ok(floor + 1)
}

fn insert_in(connection: &Connection, workspace: &Workspace) -> Result<(), WorkspaceError> {
    connection
        .execute(
            "INSERT INTO workspaces (
                id, owner_id, name, execution_mode, state, capabilities, image,
                network_mode, cpu_millis, memory_mib, pids, disk_mib, files,
                max_job_seconds, project_id, container_name, created_at_unix,
                updated_at_unix, last_activity_unix, ttl_seconds, expires_at_unix,
                pinned, error
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23
             )",
            params![
                workspace.id,
                workspace.owner_id,
                workspace.name,
                workspace.execution_mode.as_str(),
                workspace.state.as_str(),
                serde_json::to_string(&workspace.capabilities)
                    .map_err(|error| WorkspaceError::Database(error.to_string()))?,
                workspace.image,
                workspace.network_mode,
                workspace.limits.cpu_millis,
                workspace.limits.memory_mib as i64,
                workspace.limits.pids,
                workspace.limits.disk_mib as i64,
                workspace.limits.files as i64,
                workspace.limits.max_job_seconds as i64,
                workspace.project_id,
                workspace.container_name,
                workspace.created_at_unix,
                workspace.updated_at_unix,
                workspace.last_activity_unix,
                workspace.ttl_seconds as i64,
                workspace.expires_at_unix,
                i64::from(workspace.pinned),
                workspace.error,
            ],
        )
        .map_err(map_sqlite)?;

    Ok(())
}

fn row_to_workspace(row: &rusqlite::Row<'_>) -> rusqlite::Result<Workspace> {
    let capabilities: String = row.get(5)?;
    let mode: String = row.get(3)?;
    let state: String = row.get(4)?;

    Ok(Workspace {
        id: row.get(0)?,
        owner_id: row.get(1)?,
        name: row.get(2)?,
        execution_mode: ExecutionMode::parse(&mode).unwrap_or(ExecutionMode::Ephemeral),
        state: WorkspaceState::parse(&state).unwrap_or(WorkspaceState::Failed),
        capabilities: serde_json::from_str(&capabilities).unwrap_or_default(),
        image: row.get(6)?,
        network_mode: row.get(7)?,
        limits: Limits {
            cpu_millis: row.get(8)?,
            memory_mib: row.get::<_, i64>(9)? as u64,
            pids: row.get(10)?,
            disk_mib: row.get::<_, i64>(11)? as u64,
            files: row.get::<_, i64>(12)? as u64,
            max_job_seconds: row.get::<_, i64>(13)? as u64,
        },
        project_id: row.get(14)?,
        container_name: row.get(15)?,
        created_at_unix: row.get(16)?,
        updated_at_unix: row.get(17)?,
        last_activity_unix: row.get(18)?,
        ttl_seconds: row.get::<_, i64>(19)? as u64,
        expires_at_unix: row.get(20)?,
        pinned: row.get::<_, i64>(21)? != 0,
        error: row.get(22)?,
    })
}

/// Workspace manager.
pub struct Manager {
    store: Store,
    runtime: Arc<dyn WorkspaceRuntime>,
    settings: ManagerSettings,
    images: Option<Arc<crate::images::ImageBuilder>>,
    deletion_locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl Manager {
    pub fn new(
        store: Store,
        runtime: Arc<dyn WorkspaceRuntime>,
        settings: ManagerSettings,
    ) -> Self {
        Self {
            store,
            runtime,
            settings,
            images: None,
            deletion_locks: Mutex::new(HashMap::new()),
        }
    }

    /// Attach the trusted image builder.
    pub fn with_images(mut self, images: Arc<crate::images::ImageBuilder>) -> Self {
        self.images = Some(images);
        self
    }

    pub fn images(&self) -> Option<&Arc<crate::images::ImageBuilder>> {
        self.images.as_ref()
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn settings(&self) -> &ManagerSettings {
        &self.settings
    }

    /// Create a workspace for `owner`.
    /// Create and fully prepare a workspace.
    pub async fn create(
        &self,
        owner: &str,
        request: &CreateRequest,
    ) -> Result<Workspace, WorkspaceError> {
        let workspace = self.reserve(owner, request).await?;

        self.prepare(&workspace.id).await
    }

    /// Reserve a workspace record in the `preparing` state.
    ///
    /// Image preparation can take minutes, so transports reserve first, return
    /// the identifier and run [`Self::prepare`] in the background.
    pub async fn reserve(
        &self,
        owner: &str,
        request: &CreateRequest,
    ) -> Result<Workspace, WorkspaceError> {
        validate_name(&request.name).map_err(WorkspaceError::Invalid)?;

        let execution_mode = match request.execution_mode.as_deref() {
            Some(value) => ExecutionMode::parse(value)
                .ok_or(WorkspaceError::Invalid("unknown execution mode"))?,
            None if request.persistent == Some(true) => ExecutionMode::Persistent,
            None => ExecutionMode::Ephemeral,
        };

        let modules = workspace_core::capabilities::resolve(&request.capabilities)
            .map_err(|error| WorkspaceError::Capability(error.message()))?;

        let capabilities = workspace_core::capabilities::canonical_ids(&modules);

        // Requested values are clamped; the server decides the final limits.
        let requested = Limits {
            cpu_millis: request
                .cpu_millis
                .unwrap_or(self.settings.budget.cpu_millis / 2),
            memory_mib: request
                .memory_mib
                .unwrap_or(self.settings.budget.memory_mib / 2),
            pids: self.settings.budget.pids,
            disk_mib: self.settings.budget.disk_mib,
            files: self.settings.budget.files,
            max_job_seconds: self.settings.budget.max_job_seconds,
        };

        let limits = requested.clamp_to(&self.settings.budget);

        let ttl_seconds = request
            .ttl_seconds
            .unwrap_or(self.settings.default_ttl_seconds)
            .clamp(60, self.settings.default_ttl_seconds.max(60));

        let now = unix_now();
        let id = Uuid::new_v4().to_string();

        let mut workspace = Workspace {
            id: id.clone(),
            owner_id: owner.to_owned(),
            name: request.name.trim().to_owned(),
            execution_mode,
            state: WorkspaceState::Preparing,
            capabilities,
            image: self.settings.base_image.clone(),
            network_mode: self.settings.network_mode.clone(),
            limits,
            project_id: 0,
            container_name: None,
            created_at_unix: now,
            updated_at_unix: now,
            last_activity_unix: now,
            ttl_seconds,
            expires_at_unix: now + ttl_seconds as i64,
            pinned: false,
            error: None,
        };

        // Write-ahead: the record exists before any external resource. The
        // owner limit, the project identifier and the insert are one
        // transaction, so concurrent creations cannot overshoot either.
        self.store.reserve_inner(
            &mut workspace,
            MAX_WORKSPACES_PER_OWNER,
            self.images.is_some(),
        )?;

        self.store
            .audit(owner, "workspace.reserve", Some(&id), "ok", None)?;

        self.get_owned(owner, &id).await
    }

    /// Prepare the image, storage and (for persistent workspaces) the container.
    pub async fn prepare(&self, id: &str) -> Result<Workspace, WorkspaceError> {
        let workspace = self.store.get(id)?.ok_or(WorkspaceError::NotFound)?;

        if workspace.state != WorkspaceState::Preparing {
            return Ok(workspace);
        }

        let image = match self.images.as_ref() {
            Some(builder) => match builder.ensure_workspace(id, &workspace.capabilities).await {
                Ok(image) => image.reference,
                Err(error) => {
                    self.fail_preparation(&workspace, error.code())?;

                    return Err(WorkspaceError::Capability(error.code().into()));
                }
            },
            None => self.settings.base_image.clone(),
        };

        self.store.set_image(id, &image)?;

        let prepared = self.store.get(id)?.ok_or(WorkspaceError::NotFound)?;

        if let Err(error) = self.runtime.prepare_storage(&prepared).await {
            self.fail_preparation(&prepared, &error.to_string())?;

            return Err(error);
        }

        if prepared.execution_mode == ExecutionMode::Persistent {
            match self.runtime.start_container(&prepared).await {
                Ok(container) => {
                    self.store.set_container(id, Some(&container))?;
                    self.store.set_state(id, WorkspaceState::Idle, None)?;
                }
                Err(error) => {
                    self.fail_preparation(&prepared, &error.to_string())?;

                    return Err(error);
                }
            }
        } else {
            self.store.set_state(id, WorkspaceState::Created, None)?;
        }

        self.store.audit(
            &prepared.owner_id,
            "workspace.prepare",
            Some(id),
            "ok",
            None,
        )?;

        self.get_owned(&prepared.owner_id, id).await
    }

    fn fail_preparation(&self, workspace: &Workspace, error: &str) -> Result<(), WorkspaceError> {
        self.store
            .set_state(&workspace.id, WorkspaceState::Failed, Some(error))?;

        let _ = self.store.audit(
            &workspace.owner_id,
            "workspace.prepare",
            Some(&workspace.id),
            "failed",
            Some(error),
        );

        Ok(())
    }

    /// Load a workspace and enforce ownership.
    pub fn owned(&self, owner: &str, id: &str) -> Result<Workspace, WorkspaceError> {
        let workspace = self.store.get(id)?.ok_or(WorkspaceError::NotFound)?;

        if workspace.owner_id != owner {
            return Err(WorkspaceError::Forbidden);
        }

        Ok(workspace)
    }

    pub async fn get_owned(&self, owner: &str, id: &str) -> Result<Workspace, WorkspaceError> {
        let workspace = self.owned(owner, id)?;

        // Reading is not "significant activity": it must not extend the TTL.
        Ok(workspace)
    }

    pub fn list(&self, owner: &str) -> Result<Vec<Workspace>, WorkspaceError> {
        self.store.list(owner)
    }

    pub fn list_all(&self) -> Result<Vec<Workspace>, WorkspaceError> {
        self.store.list_all()
    }

    pub async fn usage(&self, workspace: &Workspace) -> Result<QuotaSnapshot, WorkspaceError> {
        self.runtime.quota_usage(workspace).await
    }

    /// Update mutable parameters. Changing the execution mode stops compute
    /// first and is refused while jobs are active.
    pub async fn update(
        &self,
        owner: &str,
        id: &str,
        request: &UpdateRequest,
    ) -> Result<Workspace, WorkspaceError> {
        let workspace = self.owned(owner, id)?;

        if let Some(name) = request.name.as_deref() {
            validate_name(name).map_err(WorkspaceError::Invalid)?;
        }

        let new_mode = match request.execution_mode.as_deref() {
            Some(value) => Some(
                ExecutionMode::parse(value)
                    .ok_or(WorkspaceError::Invalid("unknown execution mode"))?,
            ),
            None => None,
        };

        if request
            .ttl_seconds
            .is_some_and(|ttl| !(60..=i64::MAX as u64 / 2).contains(&ttl))
        {
            return Err(WorkspaceError::Invalid(
                "ttl must be within the supported range",
            ));
        }
        if let Some(mode) = new_mode.filter(|mode| *mode != workspace.execution_mode) {
            // Atomically fence job submission, deletion and reaping before any
            // container stop. Refresh authoritative parameters after fencing.
            self.store.begin_stop(id)?;
            let fenced = self.store.get(id)?.ok_or(WorkspaceError::NotFound)?;
            if (workspace.state.holds_compute() || fenced.container_name.is_some())
                && let Err(error) = self.runtime.stop_container(&fenced).await
            {
                let _ = self
                    .store
                    .set_state(id, WorkspaceState::Failed, Some(&error.to_string()));
                return Err(error);
            }
            self.store.finish_mode_change(id, request, mode)?;
        } else {
            self.store.update(
                id,
                request.name.as_deref().map(str::trim),
                request.ttl_seconds,
                request.pinned,
                None,
            )?;
        }

        self.store
            .audit(owner, "workspace.update", Some(id), "ok", None)?;

        self.get_owned(owner, id).await
    }

    /// Stop compute while preserving data.
    pub async fn stop(&self, owner: &str, id: &str) -> Result<Workspace, WorkspaceError> {
        let workspace = self.owned(owner, id)?;

        // The stop transition and the "no active job" invariant are one
        // database decision, so a job cannot slip in between them.
        self.store.begin_stop(id)?;

        if let Err(error) = self.runtime.stop_container(&workspace).await {
            let _ = self
                .store
                .set_state(id, WorkspaceState::Failed, Some(&error.to_string()));

            return Err(error);
        }

        self.store.set_container(id, None)?;

        let next = if workspace.execution_mode == ExecutionMode::Persistent {
            WorkspaceState::Stopped
        } else {
            WorkspaceState::Created
        };

        self.store.set_state(id, next, None)?;
        self.store
            .audit(owner, "workspace.stop", Some(id), "ok", None)?;

        self.get_owned(owner, id).await
    }

    /// Delete a workspace and every resource owned by its row.
    ///
    /// The row is deliberately kept (in `Deleting`) until the container is
    /// confirmed gone and the storage and project quota are released. A failed
    /// attempt returns an error and stays retryable: the reaper and a later
    /// request finish it, and nothing is freed while a container may still run.
    pub async fn delete(&self, owner: &str, id: &str) -> Result<(), WorkspaceError> {
        let workspace = self.owned(owner, id)?;

        match self.store.begin_delete(id)? {
            TransitionOutcome::Started => {
                let refreshed = self.store.get(id)?.ok_or(WorkspaceError::NotFound)?;

                self.finalize_delete(&refreshed).await?;
            }
            TransitionOutcome::AlreadyDeleting => {
                self.finalize_delete(&workspace).await?;
            }
        }

        self.store
            .audit(owner, "workspace.delete", Some(id), "ok", None)?;

        Ok(())
    }

    /// Stop the container, release storage and only then drop the row.
    ///
    /// Each step is idempotent, so a retry after a partial failure is safe. A
    /// container stop that cannot be confirmed aborts the sequence with the row
    /// still present: the project id and storage stay accounted for.
    async fn finalize_delete(&self, workspace: &Workspace) -> Result<bool, WorkspaceError> {
        let lock = {
            let mut locks = self.deletion_locks.lock().unwrap();
            locks.retain(|_, entry| entry.strong_count() > 0);
            match locks.get(&workspace.id).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(workspace.id.clone(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        let _guard = lock.lock().await;
        // A second HTTP/MCP/reaper finalizer must re-read after acquiring the
        // lock. Never clear a project id from a stale row after it was reused.
        let Some(current) = self.store.get(&workspace.id)? else {
            return Ok(false);
        };
        if current.state != WorkspaceState::Deleting || current.project_id != workspace.project_id {
            return Err(WorkspaceError::Invalid(
                "workspace deletion identity changed",
            ));
        }
        self.runtime.stop_container(&current).await.map_err(|error| WorkspaceError::Storage(format!("the workspace container could not be stopped; deletion will be retried: {error}")))?;
        self.store.set_container(&current.id, None)?;
        self.runtime.release_storage(&current).await?;
        self.store.delete(&current.id)
    }

    /// Bring a stopped workspace back to a usable state.
    pub async fn start(&self, owner: &str, id: &str) -> Result<Workspace, WorkspaceError> {
        let workspace = self.owned(owner, id)?;

        if workspace.state.holds_compute() {
            return Ok(workspace);
        }

        if workspace.state.is_transitional() {
            return Err(WorkspaceError::Invalid(
                "workspace operation already in progress",
            ));
        }

        if workspace.execution_mode == ExecutionMode::Persistent {
            self.store.set_state(id, WorkspaceState::Starting, None)?;

            match self.runtime.start_container(&workspace).await {
                Ok(container) => {
                    self.store.set_container(id, Some(&container))?;
                    self.store.set_state(id, WorkspaceState::Idle, None)?;
                }
                Err(error) => {
                    let _ =
                        self.store
                            .set_state(id, WorkspaceState::Failed, Some(&error.to_string()));

                    return Err(error);
                }
            }
        } else {
            self.store.set_state(id, WorkspaceState::Created, None)?;
        }

        self.store.touch(id, false)?;

        self.get_owned(owner, id).await
    }

    /// Record a significant activity and optionally extend the TTL.
    pub fn touch(&self, id: &str) -> Result<(), WorkspaceError> {
        self.store.touch(id, true)
    }

    /// Repair per-workspace runtime networking after a restart.
    ///
    /// Workspaces whose policy needs an internal network have their network and
    /// egress proxy recreated. Failures are reported but never block startup:
    /// the workspace still fails closed (no network) until the next attempt.
    pub async fn ensure_networks(&self) -> Vec<(String, String)> {
        let mut failures = Vec::new();

        let workspaces = match self.store.list_all() {
            Ok(workspaces) => workspaces,
            Err(error) => return vec![("store".to_owned(), error.to_string())],
        };

        for workspace in workspaces {
            if workspace.network_mode != "allowlist"
                || matches!(
                    workspace.state,
                    WorkspaceState::Deleting | WorkspaceState::Expired
                )
            {
                continue;
            }

            if let Err(error) = self.runtime.ensure_network(&workspace).await {
                failures.push((workspace.id, error.to_string()));
            }
        }

        failures
    }

    /// Delete expired, unpinned workspaces and stop idle containers.
    ///
    /// Returns `(deleted, stopped)` counts.
    pub async fn reap(&self, now: i64) -> Result<(usize, usize), WorkspaceError> {
        let mut deleted = 0;
        let mut stopped = 0;

        for workspace in self.store.list_all()? {
            if workspace.state == WorkspaceState::Deleting {
                // Finish a deletion interrupted by a runtime failure. The row
                // and its project id were kept on purpose, so retrying here is
                // both safe and required.
                match self.finalize_delete(&workspace).await {
                    Ok(true) => deleted += 1,
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, workspace = %workspace.id, "pending deletion could not be finished");
                    }
                }

                continue;
            }

            if workspace.is_expired_at(now) {
                if self.store.begin_expiry(&workspace.id, now)? {
                    match self.delete_expired(&workspace).await {
                        Ok(true) => deleted += 1,
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(%error, workspace = %workspace.id, "expired workspace cleanup failed")
                        }
                    }
                }
                continue;
            }

            let idle_for = now - workspace.last_activity_unix;
            let idle_limit = self.settings.idle_timeout_seconds as i64;

            if workspace.execution_mode == ExecutionMode::Persistent
                && workspace.state == WorkspaceState::Idle
                && idle_for >= idle_limit
            {
                if !self
                    .store
                    .begin_idle_stop(&workspace.id, now.saturating_sub(idle_limit))?
                {
                    continue;
                }
                let current = self
                    .store
                    .get(&workspace.id)?
                    .ok_or(WorkspaceError::NotFound)?;
                match self.runtime.stop_container(&current).await {
                    Ok(()) => {
                        self.store.set_container(&current.id, None)?;
                        self.store
                            .set_state(&current.id, WorkspaceState::Stopped, None)?;
                        stopped += 1;
                    }
                    Err(error) => {
                        self.store.set_state(
                            &current.id,
                            WorkspaceState::Failed,
                            Some(&error.to_string()),
                        )?;
                    }
                }
            }
        }

        Ok((deleted, stopped))
    }

    async fn delete_expired(&self, workspace: &Workspace) -> Result<bool, WorkspaceError> {
        // Same ordering as an explicit delete: the container must be gone
        // before its storage and quota are released.
        let removed = self.finalize_delete(workspace).await?;
        if !removed {
            return Ok(false);
        }
        let _ = self.store.audit(
            "system",
            "workspace.expire",
            Some(&workspace.id),
            "ok",
            Some("ttl elapsed"),
        );

        Ok(true)
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

/// Directory of the workspace inside `runtime.data_root` (Linux path).
pub fn workspace_data_dir(data_root: &str, id: &str) -> String {
    format!("{data_root}/workspaces/{id}")
}

/// Path helper used by the Docker bridge and the file service.
pub fn files_path(data_root: &str, id: &str) -> String {
    format!("{}/files", workspace_data_dir(data_root, id))
}

/// Path of the persistent cache mount.
pub fn cache_path(data_root: &str, id: &str) -> String {
    format!("{}/cache", workspace_data_dir(data_root, id))
}

/// Validate a workspace identifier before it is turned into a path.
pub fn valid_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id)
}

/// Local directory of a workspace on the control-plane filesystem.
pub fn control_dir(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("workspaces").join(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Pause {
        entered: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    #[derive(Default)]
    struct FakeRuntime {
        prepared: Mutex<Vec<String>>,
        released: Mutex<Vec<String>>,
        started: Mutex<Vec<String>>,
        stopped: Mutex<Vec<String>>,
        fail_prepare: Mutex<Option<String>>,
        fail_start: Mutex<Option<String>>,
        fail_stop: Mutex<Option<String>>,
        fail_release: Mutex<Option<String>>,
        stop_pause: Mutex<Option<Arc<Pause>>>,
        release_pause: Mutex<Option<Arc<Pause>>>,
        usage: Mutex<Option<QuotaSnapshot>>,
    }

    #[async_trait]
    impl WorkspaceRuntime for FakeRuntime {
        async fn prepare_storage(&self, workspace: &Workspace) -> Result<(), WorkspaceError> {
            if let Some(message) = self.fail_prepare.lock().unwrap().as_ref() {
                return Err(WorkspaceError::Storage(message.clone()));
            }

            self.prepared.lock().unwrap().push(workspace.id.clone());

            Ok(())
        }

        async fn release_storage(&self, workspace: &Workspace) -> Result<(), WorkspaceError> {
            if let Some(message) = self.fail_release.lock().unwrap().as_ref() {
                return Err(WorkspaceError::Storage(message.clone()));
            }

            let pause = self.release_pause.lock().unwrap().clone();
            if let Some(pause) = pause {
                pause.entered.notify_one();
                pause.resume.notified().await;
            }
            self.released.lock().unwrap().push(workspace.id.clone());

            Ok(())
        }

        async fn start_container(&self, workspace: &Workspace) -> Result<String, WorkspaceError> {
            if let Some(message) = self.fail_start.lock().unwrap().as_ref() {
                return Err(WorkspaceError::RuntimeUnavailable(message.clone()));
            }

            self.started.lock().unwrap().push(workspace.id.clone());

            Ok(format!("container-{}", workspace.id))
        }

        async fn stop_container(&self, workspace: &Workspace) -> Result<(), WorkspaceError> {
            if let Some(message) = self.fail_stop.lock().unwrap().as_ref() {
                return Err(WorkspaceError::RuntimeUnavailable(message.clone()));
            }

            let pause = self.stop_pause.lock().unwrap().clone();
            if let Some(pause) = pause {
                pause.entered.notify_one();
                pause.resume.notified().await;
            }
            self.stopped.lock().unwrap().push(workspace.id.clone());

            Ok(())
        }

        async fn quota_usage(
            &self,
            _workspace: &Workspace,
        ) -> Result<QuotaSnapshot, WorkspaceError> {
            Ok(self.usage.lock().unwrap().clone().unwrap_or_default())
        }
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        manager: Manager,
        runtime: Arc<FakeRuntime>,
        owner: String,
    }

    fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();

        crate::storage::initialize(directory.path()).unwrap();

        let connection = crate::storage::open(directory.path()).unwrap();
        connection
            .execute_batch(
                "INSERT INTO users (id, issuer, subject, role, is_enabled, created_at_unix, updated_at_unix)
                 VALUES ('owner-1', 'https://auth.example.com', 'subject-1', 'admin', 1, 1, 1);
                 INSERT INTO users (id, issuer, subject, role, is_enabled, created_at_unix, updated_at_unix)
                 VALUES ('owner-2', 'https://auth.example.com', 'subject-2', 'user', 1, 1, 1);",
            )
            .unwrap();
        drop(connection);

        let runtime = Arc::new(FakeRuntime::default());

        let settings = ManagerSettings {
            budget: Limits {
                cpu_millis: 2000,
                memory_mib: 4096,
                pids: 256,
                disk_mib: 8192,
                files: 200_000,
                max_job_seconds: 3600,
            },
            default_ttl_seconds: 86_400,
            idle_timeout_seconds: 300,
            network_mode: "none".into(),
            base_image: "debian@sha256:00".into(),
        };

        let manager = Manager::new(
            Store::new(directory.path()),
            Arc::clone(&runtime) as Arc<dyn WorkspaceRuntime>,
            settings,
        );

        Fixture {
            _directory: directory,
            manager,
            runtime,
            owner: "owner-1".to_owned(),
        }
    }

    fn request() -> CreateRequest {
        CreateRequest {
            name: "probe".into(),
            execution_mode: None,
            capabilities: vec![],
            ttl_seconds: None,
            cpu_millis: None,
            memory_mib: None,
            persistent: None,
        }
    }

    #[tokio::test]
    async fn creates_an_ephemeral_workspace_and_its_storage() {
        let fixture = fixture();

        let workspace = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();

        assert_eq!(workspace.state, WorkspaceState::Created);
        assert_eq!(workspace.execution_mode, ExecutionMode::Ephemeral);
        assert_eq!(workspace.capabilities, vec!["base".to_owned()]);
        assert_eq!(fixture.runtime.prepared.lock().unwrap().len(), 1);
        assert!(fixture.runtime.started.lock().unwrap().is_empty());
        assert!(fixture.manager.list(&fixture.owner).unwrap().len() == 1);
    }

    #[tokio::test]
    async fn persistent_workspaces_start_a_container() {
        let fixture = fixture();
        let mut request = request();
        request.execution_mode = Some("persistent".into());

        let workspace = fixture
            .manager
            .create(&fixture.owner, &request)
            .await
            .unwrap();

        assert_eq!(workspace.state, WorkspaceState::Idle);
        assert_eq!(fixture.runtime.started.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn storage_failure_marks_the_workspace_failed() {
        let fixture = fixture();
        *fixture.runtime.fail_prepare.lock().unwrap() = Some("no quota".into());

        assert!(
            fixture
                .manager
                .create(&fixture.owner, &request())
                .await
                .is_err()
        );

        let workspace = fixture.manager.list(&fixture.owner).unwrap().pop().unwrap();

        assert_eq!(workspace.state, WorkspaceState::Failed);
    }

    #[tokio::test]
    async fn owners_cannot_operate_on_each_others_workspaces() {
        let fixture = fixture();
        let workspace = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();
        let intruder = "owner-2";

        assert!(matches!(
            fixture.manager.get_owned(intruder, &workspace.id).await,
            Err(WorkspaceError::Forbidden)
        ));
        assert!(matches!(
            fixture.manager.owned(intruder, &workspace.id),
            Err(WorkspaceError::Forbidden)
        ));
        assert!(matches!(
            fixture
                .manager
                .update(intruder, &workspace.id, &UpdateRequest::default())
                .await,
            Err(WorkspaceError::Forbidden)
        ));
        assert!(matches!(
            fixture.manager.stop(intruder, &workspace.id).await,
            Err(WorkspaceError::Forbidden)
        ));
        assert!(matches!(
            fixture.manager.start(intruder, &workspace.id).await,
            Err(WorkspaceError::Forbidden)
        ));
        assert!(matches!(
            fixture.manager.delete(intruder, &workspace.id).await,
            Err(WorkspaceError::Forbidden)
        ));
        assert!(fixture.manager.list(intruder).unwrap().is_empty());

        // The owner still sees the workspace untouched.
        assert_eq!(
            fixture
                .manager
                .owned(&fixture.owner, &workspace.id)
                .unwrap()
                .state,
            WorkspaceState::Created
        );
    }

    #[tokio::test]
    async fn owners_cannot_see_each_others_workspaces() {
        let fixture = fixture();
        let workspace = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();

        assert!(matches!(
            fixture.manager.owned("owner-2", &workspace.id),
            Err(WorkspaceError::Forbidden)
        ));
        assert!(fixture.manager.list("owner-2").unwrap().is_empty());
    }

    #[tokio::test]
    async fn workspace_limit_is_enforced() {
        let fixture = fixture();

        for index in 0..MAX_WORKSPACES_PER_OWNER {
            let mut request = request();
            request.name = format!("probe-{index}");
            fixture
                .manager
                .create(&fixture.owner, &request)
                .await
                .unwrap();
        }

        let mut extra = request();
        extra.name = "one-too-many".into();

        assert!(matches!(
            fixture.manager.create(&fixture.owner, &extra).await,
            Err(WorkspaceError::LimitReached)
        ));
    }

    fn exec_request(key: &str) -> crate::jobs::ExecRequest {
        crate::jobs::ExecRequest {
            argv: vec!["true".to_owned()],
            cwd: String::new(),
            env: Vec::new(),
            timeout_seconds: Some(30),
            idempotency_key: Some(key.to_owned()),
        }
    }

    #[test]
    fn a_deletion_and_a_job_submission_cannot_both_win() {
        let (directory, store) = store_fixture();
        let mut workspace = reservation("owner-1");

        store
            .reserve(&mut workspace, MAX_WORKSPACES_PER_OWNER)
            .unwrap();

        // Reservation leaves the row in `preparing`; a real deletion targets a
        // workspace that finished preparation.
        store
            .set_state(&workspace.id, WorkspaceState::Created, None)
            .unwrap();

        let jobs = crate::jobs::JobStore::new(directory.path());

        // Deletion wins first: the guarded insert refuses and starts nothing.
        assert_eq!(
            store.begin_delete(&workspace.id).unwrap(),
            TransitionOutcome::Started
        );

        assert!(matches!(
            jobs.insert("owner-1", &workspace.id, &exec_request("deleting"), 30),
            Err(crate::jobs::JobError::WorkspaceBusy)
        ));
    }

    #[test]
    fn an_active_job_blocks_a_deletion() {
        let (directory, store) = store_fixture();
        let mut workspace = reservation("owner-1");

        store
            .reserve(&mut workspace, MAX_WORKSPACES_PER_OWNER)
            .unwrap();

        // Reservation leaves the row in `preparing`; a real deletion targets a
        // workspace that finished preparation.
        store
            .set_state(&workspace.id, WorkspaceState::Created, None)
            .unwrap();

        let jobs = crate::jobs::JobStore::new(directory.path());

        assert!(matches!(
            jobs.insert("owner-1", &workspace.id, &exec_request("active"), 30)
                .unwrap(),
            crate::jobs::InsertOutcome::Created(_)
        ));

        assert!(matches!(
            store.begin_delete(&workspace.id),
            Err(WorkspaceError::Busy)
        ));

        // Once the job is terminal the deletion may begin.
        let connection = crate::storage::open(directory.path()).unwrap();
        connection
            .execute(
                "UPDATE jobs SET state = 'succeeded', finished_at_unix = unixepoch()
                 WHERE workspace_id = ?1",
                params![workspace.id],
            )
            .unwrap();
        drop(connection);

        assert_eq!(
            store.begin_delete(&workspace.id).unwrap(),
            TransitionOutcome::Started
        );
    }

    #[test]
    fn the_database_enforces_one_active_job_per_workspace() {
        let (directory, store) = store_fixture();
        let mut workspace = reservation("owner-1");

        store
            .reserve(&mut workspace, MAX_WORKSPACES_PER_OWNER)
            .unwrap();

        // Reservation leaves the row in `preparing`; a real deletion targets a
        // workspace that finished preparation.
        store
            .set_state(&workspace.id, WorkspaceState::Created, None)
            .unwrap();

        let jobs = crate::jobs::JobStore::new(directory.path());

        jobs.insert("owner-1", &workspace.id, &exec_request("first"), 30)
            .unwrap();

        assert!(matches!(
            jobs.insert("owner-1", &workspace.id, &exec_request("second"), 30),
            Err(crate::jobs::JobError::WorkspaceBusy)
        ));

        // The partial unique index is the last authority: even a direct write
        // that bypasses the guarded insert cannot create a second active job.
        let connection = crate::storage::open(directory.path()).unwrap();

        let index: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_schema
                 WHERE type = 'index' AND name = 'jobs_one_active'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        assert_eq!(index, 1);

        assert!(
            connection
                .execute(
                    "INSERT INTO jobs (
                        id, workspace_id, owner_id, state, argv, cwd, env,
                        created_at_unix, timeout_seconds
                     ) VALUES ('duplicate', ?1, 'owner-1', 'queued', '[]', '', '[]', 0, 30)",
                    params![workspace.id],
                )
                .is_err(),
            "the database must refuse a second active job"
        );
    }

    #[tokio::test]
    async fn a_failed_container_stop_keeps_the_workspace_and_its_storage() {
        let fixture = fixture();
        let workspace = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();

        *fixture.runtime.fail_stop.lock().unwrap() = Some("engine is down".into());

        assert!(
            fixture
                .manager
                .delete(&fixture.owner, &workspace.id)
                .await
                .is_err()
        );

        let kept = fixture
            .manager
            .owned(&fixture.owner, &workspace.id)
            .unwrap();

        assert_eq!(kept.state, WorkspaceState::Deleting);
        assert!(
            fixture.runtime.released.lock().unwrap().is_empty(),
            "storage must not be released while the container is unconfirmed"
        );

        // The same request retries successfully once the runtime is back.
        *fixture.runtime.fail_stop.lock().unwrap() = None;

        fixture
            .manager
            .delete(&fixture.owner, &workspace.id)
            .await
            .unwrap();

        assert!(
            fixture
                .manager
                .owned(&fixture.owner, &workspace.id)
                .is_err()
        );
        assert!(
            fixture
                .runtime
                .released
                .lock()
                .unwrap()
                .contains(&workspace.id)
        );
    }

    #[tokio::test]
    async fn a_failed_storage_release_is_retryable() {
        let fixture = fixture();
        let workspace = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();

        *fixture.runtime.fail_release.lock().unwrap() = Some("helper failed".into());

        assert!(
            fixture
                .manager
                .delete(&fixture.owner, &workspace.id)
                .await
                .is_err()
        );

        assert_eq!(
            fixture
                .manager
                .owned(&fixture.owner, &workspace.id)
                .unwrap()
                .state,
            WorkspaceState::Deleting
        );

        *fixture.runtime.fail_release.lock().unwrap() = None;

        fixture
            .manager
            .delete(&fixture.owner, &workspace.id)
            .await
            .unwrap();

        assert!(
            fixture
                .manager
                .owned(&fixture.owner, &workspace.id)
                .is_err()
        );
    }

    #[tokio::test]
    async fn the_reaper_finishes_an_interrupted_deletion() {
        let fixture = fixture();
        let workspace = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();

        *fixture.runtime.fail_stop.lock().unwrap() = Some("engine is down".into());

        assert!(
            fixture
                .manager
                .delete(&fixture.owner, &workspace.id)
                .await
                .is_err()
        );

        *fixture.runtime.fail_stop.lock().unwrap() = None;

        let (deleted, _) = fixture.manager.reap(0).await.unwrap();

        assert_eq!(deleted, 1);
        assert!(
            fixture
                .manager
                .owned(&fixture.owner, &workspace.id)
                .is_err()
        );
    }

    #[tokio::test]
    async fn delete_removes_only_the_workspace_resources() {
        let fixture = fixture();

        let first = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();
        let second = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();

        fixture
            .manager
            .delete(&fixture.owner, &first.id)
            .await
            .unwrap();

        assert!(fixture.runtime.released.lock().unwrap().contains(&first.id));
        assert!(
            !fixture
                .runtime
                .released
                .lock()
                .unwrap()
                .contains(&second.id)
        );
        assert!(fixture.manager.owned(&fixture.owner, &first.id).is_err());
        assert!(fixture.manager.owned(&fixture.owner, &second.id).is_ok());
    }

    #[tokio::test]
    async fn stop_rejects_unknown_transition_and_keeps_state_consistent() {
        let fixture = fixture();
        let workspace = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();

        let stopped = fixture
            .manager
            .stop(&fixture.owner, &workspace.id)
            .await
            .unwrap();

        assert_eq!(stopped.state, WorkspaceState::Created);
        assert_eq!(fixture.runtime.stopped.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn pinning_prevents_expiry_cleanup() {
        let fixture = fixture();
        let workspace = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();

        fixture
            .manager
            .update(
                &fixture.owner,
                &workspace.id,
                &UpdateRequest {
                    pinned: Some(true),
                    ..UpdateRequest::default()
                },
            )
            .await
            .unwrap();

        let pinned = fixture
            .manager
            .owned(&fixture.owner, &workspace.id)
            .unwrap();

        assert!(pinned.pinned);
        assert!(!pinned.is_expired_at(i64::MAX / 2));
    }

    #[tokio::test]
    async fn mode_change_stops_the_container_first() {
        let fixture = fixture();
        let mut create = request();
        create.execution_mode = Some("persistent".into());

        let workspace = fixture
            .manager
            .create(&fixture.owner, &create)
            .await
            .unwrap();

        let updated = fixture
            .manager
            .update(
                &fixture.owner,
                &workspace.id,
                &UpdateRequest {
                    execution_mode: Some("ephemeral".into()),
                    ..UpdateRequest::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(updated.execution_mode, ExecutionMode::Ephemeral);
        assert_eq!(updated.state, WorkspaceState::Created);
        assert_eq!(fixture.runtime.stopped.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn invalid_mode_update_ttl_does_not_stop_compute() {
        let fixture = fixture();
        let mut create = request();
        create.execution_mode = Some("persistent".into());
        let workspace = fixture
            .manager
            .create(&fixture.owner, &create)
            .await
            .unwrap();
        let result = fixture
            .manager
            .update(
                &fixture.owner,
                &workspace.id,
                &UpdateRequest {
                    ttl_seconds: Some(1),
                    execution_mode: Some("ephemeral".into()),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.is_err());
        assert!(fixture.runtime.stopped.lock().unwrap().is_empty());
        assert_eq!(
            fixture
                .manager
                .owned(&fixture.owner, &workspace.id)
                .unwrap()
                .execution_mode,
            ExecutionMode::Persistent
        );
    }

    #[tokio::test]
    async fn mode_change_fences_job_submission_and_delete_during_stop() {
        let fixture = fixture();
        let mut create = request();
        create.execution_mode = Some("persistent".into());
        let workspace = fixture
            .manager
            .create(&fixture.owner, &create)
            .await
            .unwrap();
        let pause = Arc::new(Pause::default());
        *fixture.runtime.stop_pause.lock().unwrap() = Some(pause.clone());
        let update_request = UpdateRequest {
            execution_mode: Some("ephemeral".into()),
            ..Default::default()
        };
        let change = fixture
            .manager
            .update(&fixture.owner, &workspace.id, &update_request);
        let concurrent = async {
            pause.entered.notified().await;
            assert_eq!(
                fixture
                    .manager
                    .owned(&fixture.owner, &workspace.id)
                    .unwrap()
                    .state,
                WorkspaceState::Stopping
            );
            let job = crate::jobs::JobStore::new(fixture._directory.path()).insert(
                &fixture.owner,
                &workspace.id,
                &crate::jobs::ExecRequest {
                    argv: vec!["true".into()],
                    cwd: String::new(),
                    env: Vec::new(),
                    timeout_seconds: None,
                    idempotency_key: None,
                },
                30,
            );
            assert!(job.is_err());
            assert!(
                fixture
                    .manager
                    .delete(&fixture.owner, &workspace.id)
                    .await
                    .is_err()
            );
            pause.resume.notify_one();
        };
        let (updated, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(change, concurrent)
        })
        .await
        .unwrap();
        assert_eq!(updated.unwrap().execution_mode, ExecutionMode::Ephemeral);
        assert_eq!(fixture.runtime.stopped.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn deleted_project_id_is_never_reallocated() {
        let fixture = fixture();
        let first = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();
        fixture
            .manager
            .delete(&fixture.owner, &first.id)
            .await
            .unwrap();
        let second = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();
        assert!(second.project_id > first.project_id);
        assert_eq!(
            fixture.manager.store().next_project_id().unwrap(),
            second.project_id + 1
        );
    }

    #[tokio::test]
    async fn concurrent_reaper_cannot_finalize_deleted_project_twice() {
        let fixture = fixture();
        let workspace = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();
        let pause = Arc::new(Pause::default());
        *fixture.runtime.release_pause.lock().unwrap() = Some(pause.clone());
        let deletion = fixture.manager.delete(&fixture.owner, &workspace.id);
        let concurrent = async {
            pause.entered.notified().await;
            let reap = fixture.manager.reap(i64::MAX / 2);
            tokio::pin!(reap);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(20), &mut reap)
                    .await
                    .is_err()
            );
            pause.resume.notify_one();
            assert_eq!(reap.await.unwrap(), (0, 0));
        };
        let (deleted, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(deletion, concurrent)
        })
        .await
        .unwrap();
        deleted.unwrap();
        assert_eq!(fixture.runtime.released.lock().unwrap().len(), 1);
        assert!(
            fixture
                .manager
                .store()
                .get(&workspace.id)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn ttl_expiry_deletes_unpinned_workspaces() {
        let fixture = fixture();
        let workspace = fixture
            .manager
            .create(&fixture.owner, &request())
            .await
            .unwrap();

        let (deleted, _) = fixture.manager.reap(i64::MAX / 2).await.unwrap();

        assert_eq!(deleted, 1);
        assert!(
            fixture
                .manager
                .owned(&fixture.owner, &workspace.id)
                .is_err()
        );
    }

    #[test]
    fn identifiers_are_validated_before_becoming_paths() {
        assert!(valid_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!valid_id("../etc"));
        assert!(!valid_id("550E8400-E29B-41D4-A716-446655440000"));
        assert_eq!(
            files_path("/data", "550e8400-e29b-41d4-a716-446655440000"),
            "/data/workspaces/550e8400-e29b-41d4-a716-446655440000/files"
        );
    }

    fn store_fixture() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();

        crate::storage::initialize(directory.path()).unwrap();

        let connection = crate::storage::open(directory.path()).unwrap();
        connection
            .execute_batch(
                "INSERT INTO users (id, issuer, subject, role, is_enabled, created_at_unix, updated_at_unix)
                 VALUES ('owner-1', 'https://auth.example.com', 'subject-1', 'admin', 1, 1, 1);
                 INSERT INTO users (id, issuer, subject, role, is_enabled, created_at_unix, updated_at_unix)
                 VALUES ('owner-2', 'https://auth.example.com', 'subject-2', 'user', 1, 1, 1);",
            )
            .unwrap();
        drop(connection);

        let store = Store::new(directory.path());

        (directory, store)
    }

    fn reservation(owner: &str) -> Workspace {
        Workspace {
            id: Uuid::new_v4().to_string(),
            owner_id: owner.to_owned(),
            name: "probe".into(),
            execution_mode: ExecutionMode::Ephemeral,
            state: WorkspaceState::Preparing,
            capabilities: vec!["base".into()],
            image: "debian@sha256:00".into(),
            network_mode: "none".into(),
            limits: Limits {
                cpu_millis: 1000,
                memory_mib: 512,
                pids: 64,
                disk_mib: 1024,
                files: 1000,
                max_job_seconds: 60,
            },
            project_id: 0,
            container_name: None,
            created_at_unix: 0,
            updated_at_unix: 0,
            last_activity_unix: 0,
            ttl_seconds: 3600,
            expires_at_unix: 3600,
            pinned: false,
            error: None,
        }
    }

    #[test]
    fn concurrent_reservations_never_exceed_the_owner_limit() {
        let (_directory, store) = store_fixture();

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();

                std::thread::spawn(move || {
                    let mut workspace = reservation("owner-1");

                    store
                        .reserve(&mut workspace, MAX_WORKSPACES_PER_OWNER)
                        .map(|()| workspace.project_id)
                })
            })
            .collect();

        let mut reserved = Vec::new();
        let mut refused = 0;

        for handle in handles {
            match handle.join().expect("thread") {
                Ok(project_id) => reserved.push(project_id),
                Err(WorkspaceError::LimitReached) => refused += 1,
                Err(error) => panic!("unexpected reservation error: {error}"),
            }
        }

        assert_eq!(reserved.len(), MAX_WORKSPACES_PER_OWNER as usize);
        assert_eq!(refused, 8 - MAX_WORKSPACES_PER_OWNER as usize);

        reserved.sort_unstable();
        reserved.dedup();
        assert_eq!(
            reserved.len(),
            MAX_WORKSPACES_PER_OWNER as usize,
            "project ids must be unique"
        );

        assert_eq!(
            store.count_owned("owner-1").unwrap(),
            MAX_WORKSPACES_PER_OWNER
        );
    }

    #[test]
    fn a_failed_reservation_leaves_no_partial_record() {
        let (_directory, store) = store_fixture();

        let mut first = reservation("owner-1");
        store.reserve(&mut first, MAX_WORKSPACES_PER_OWNER).unwrap();

        // Reusing the primary key fails after the project id was chosen; the
        // whole transaction must roll back, so neither the row nor the
        // counter moves.
        let mut duplicate = first.clone();
        duplicate.name = "duplicate".into();

        assert!(
            store
                .reserve(&mut duplicate, MAX_WORKSPACES_PER_OWNER)
                .is_err()
        );

        assert_eq!(store.count_owned("owner-1").unwrap(), 1);
        assert_eq!(store.get(&first.id).unwrap().unwrap().name, "probe");
    }

    #[test]
    fn the_owner_limit_is_checked_before_a_project_id_is_allocated() {
        let (_directory, store) = store_fixture();

        for _ in 0..MAX_WORKSPACES_PER_OWNER {
            let mut workspace = reservation("owner-2");
            store
                .reserve(&mut workspace, MAX_WORKSPACES_PER_OWNER)
                .unwrap();
        }

        let mut extra = reservation("owner-2");
        assert!(matches!(
            store.reserve(&mut extra, MAX_WORKSPACES_PER_OWNER),
            Err(WorkspaceError::LimitReached)
        ));
        assert_eq!(extra.project_id, 0);
    }
}
