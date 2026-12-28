//! Linux native lifecycle contract. The root-owned marker is durable; the
//! file lock retains accepted activity through HTTP cancellation and detached work.
use axum::{
    Json,
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(target_os = "linux")]
const CONTROL: &str = "/srv/alxprgs-workspace/control";
#[cfg(target_os = "linux")]
const AUTHORITY: &str = "/srv/alxprgs/workspace";

#[derive(Clone, Default)]
pub(crate) struct Gate(Option<PathBuf>);

#[derive(Clone)]
pub struct Permit(#[allow(dead_code)] Option<Arc<File>>);

tokio::task_local! { static REQUEST_PERMIT: Permit; }

pub(crate) fn retained_permit() -> Option<Permit> {
    REQUEST_PERMIT.try_with(Clone::clone).ok()
}

impl Gate {
    pub(crate) fn for_storage(data: &Path) -> Self {
        #[cfg(target_os = "linux")]
        if data == Path::new(CONTROL)
            || std::fs::canonicalize(data).is_ok_and(|p| p == Path::new(CONTROL))
        {
            return Self(Some(PathBuf::from(AUTHORITY)));
        }
        let _ = data;
        Self::default()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn closed(&self) -> bool {
        self.0.as_ref().is_some_and(|p| {
            !matches!(std::fs::symlink_metadata(p.join("admission.closed")), Err(e) if e.kind() == io::ErrorKind::NotFound)
        })
    }

    /// Candidate startup's bounded infrastructure proof may run behind the
    /// closed marker, but never concurrently with the root exclusive lock.
    pub(crate) fn startup_permit(&self) -> io::Result<Permit> {
        #[cfg(target_os = "linux")]
        if self.closed() {
            use std::os::unix::fs::MetadataExt;
            // Durable maintenance must block automatic reboot/start during an
            // interrupted transaction. Only CTL's per-boot root authorization
            // for the exact verified executable permits a staged startup.
            let path = Path::new("/run/alxprgs-workspace-start.authority");
            let marker = self.0.as_ref().unwrap().join("admission.closed");
            let m = std::fs::symlink_metadata(path)?;
            let marker_info = std::fs::symlink_metadata(&marker)?;
            if !marker_info.is_file()
                || marker_info.uid() != 0
                || marker_info.gid() != 0
                || marker_info.mode() & 0o022 != 0
                || marker_info.nlink() != 1
                || marker_info.len() != 33
                || !m.is_file()
                || m.uid() != 0
                || m.gid() != 0
                || m.mode() & 0o022 != 0
                || m.nlink() != 1
                || m.len() != 74
            {
                return Err(io::Error::other("maintenance startup is not authorized"));
            }
            let transaction = std::fs::read_to_string(&marker)?;
            if transaction.len() != 33
                || !transaction.ends_with('\n')
                || !transaction.as_bytes()[..32]
                    .iter()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
                || std::fs::read_to_string(path)?
                    != format!("{}\n{transaction}", workspace_core::GIT_SHA)
            {
                return Err(io::Error::other("maintenance startup is not authorized"));
            }
        }
        self.lock_shared()
    }

    pub(crate) fn enter(&self) -> io::Result<Permit> {
        if self.closed() {
            return Err(io::Error::other("maintenance"));
        }
        let permit = self.lock_shared()?;
        if self.closed() {
            return Err(io::Error::other("maintenance"));
        }
        Ok(permit)
    }

    fn lock_shared(&self) -> io::Result<Permit> {
        let Some(folder) = &self.0 else {
            return Ok(Permit(None));
        };
        #[cfg(target_os = "linux")]
        {
            let file = Self::open_lock(folder)?;
            file.try_lock_shared().map_err(io::Error::other)?;
            Ok(Permit(Some(Arc::new(file))))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = folder;
            Err(io::Error::other("native operator unavailable"))
        }
    }

    #[cfg(target_os = "linux")]
    fn open_lock(folder: &Path) -> io::Result<File> {
        use std::os::unix::fs::MetadataExt;
        for parent in folder.ancestors() {
            let m = std::fs::symlink_metadata(parent)?;
            if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
                return Err(io::Error::other("unsafe operator authority"));
            }
        }
        let path = folder.join("admission.lock");
        let lstat = std::fs::symlink_metadata(&path)?;
        if !lstat.is_file()
            || lstat.uid() != 0
            || lstat.gid() != 0
            || lstat.mode() & 0o022 != 0
            || lstat.nlink() != 1
        {
            return Err(io::Error::other("unsafe operator lock"));
        }
        let file = File::open(path)?;
        let opened = file.metadata()?;
        if opened.ino() != lstat.ino() || opened.dev() != lstat.dev() {
            return Err(io::Error::other("operator lock changed"));
        }
        Ok(file)
    }

    #[cfg(target_os = "linux")]
    fn exclusive_held(&self) -> bool {
        let Some(folder) = &self.0 else {
            return false;
        };
        let Ok(file) = Self::open_lock(folder) else {
            return false;
        };
        matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
    }
}

pub(crate) fn maintenance_response() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"maintenance", "message":"Workspace admission is closed for maintenance"}))).into_response()
}

pub(crate) async fn admit(State(gate): State<Gate>, request: Request, next: Next) -> Response {
    if request.uri().path() == "/health" {
        return next.run(request).await;
    }
    match gate.enter() {
        Ok(permit) => REQUEST_PERMIT.scope(permit, next.run(request)).await,
        Err(_) => maintenance_response(),
    }
}

#[cfg(target_os = "linux")]
pub(crate) async fn bind_operator(state: crate::AppState, sso_configured: bool) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
    };
    if !state.admission.enabled() {
        return Ok(());
    }
    // The operator listener is never exposed by the HTTP router or NGINX.
    let uid = std::fs::metadata("/proc/self")?.uid();
    if uid == 0 {
        return Err(io::Error::other(
            "native Workspace service must not run as root",
        ));
    }
    let folder = PathBuf::from(format!("/run/user/{uid}"));
    let metadata = std::fs::symlink_metadata(&folder)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other("unsafe operator socket directory"));
    }
    let path = folder.join("workspace-operator.sock");
    if let Ok(existing) = std::fs::symlink_metadata(&path) {
        if !existing.file_type().is_socket() || existing.uid() != uid {
            return Err(io::Error::other("unsafe stale operator socket"));
        }
        match tokio::net::UnixStream::connect(&path).await {
            Ok(_) => return Err(io::Error::other("operator socket already active")),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => std::fs::remove_file(&path)?,
            Err(e) => return Err(e),
        }
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            if !matches!(stream.peer_cred().map(|c| c.uid()), Ok(0)) {
                continue;
            }
            let mut command = [0u8; 1];
            if !matches!(
                tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut command)).await,
                Ok(Ok(_))
            ) {
                continue;
            }
            let output = match command[0] {
                b'S' => {
                    let runtime = state.runtime.status().await;
                    json!({"contract":1,"pid":std::process::id(), "build_sha":workspace_core::GIT_SHA,
                        "version":workspace_core::VERSION,"instance_id":state.storage.instance_id,
                        "schema_version":state.storage.schema_version,"admission_closed":state.admission.closed(),
                        "execution_ready":runtime.execution_ready,"infrastructure_ready":runtime.infrastructure_ready,
                        "sso_configured":sso_configured})
                }
                b'Q' if state.admission.closed() && state.admission.exclusive_held() => {
                    let result = quiesce(&state).await;
                    json!({"contract":1,"quiesced":result.is_ok()})
                }
                _ => json!({"error":"unsupported"}),
            };
            let bytes = serde_json::to_vec(&output).unwrap_or_default();
            let _ = tokio::time::timeout(Duration::from_secs(2), stream.write_all(&bytes)).await;
        }
    });
    Ok(())
}

#[cfg(target_os = "linux")]
async fn quiesce(state: &crate::AppState) -> Result<(), crate::workspaces::WorkspaceError> {
    use crate::workspaces::WorkspaceError;
    use workspace_core::workspace::ExecutionMode;
    // CTL holds the root exclusive flock across this command. Even queued tasks
    // retain shared locks until their final container cleanup returns.
    let db = crate::storage::open(Path::new(CONTROL))
        .map_err(|e| WorkspaceError::Database(e.to_string()))?;
    let pending: i64 = db.query_row("SELECT (SELECT count(*) FROM jobs WHERE state IN ('queued','running')) + (SELECT count(*) FROM image_builds WHERE state NOT IN ('ready','failed'))", [], |r| r.get(0)).map_err(|e| WorkspaceError::Database(e.to_string()))?;
    drop(db);
    if pending != 0 {
        return Err(WorkspaceError::Invalid("unfinished jobs or builds remain"));
    }
    let all = state.workspaces.list_all()?;
    if all.iter().any(|w| w.state.is_transitional()) {
        return Err(WorkspaceError::Invalid("transitional workspaces remain"));
    }
    for workspace in all
        .iter()
        .filter(|w| w.execution_mode == ExecutionMode::Persistent && w.state.holds_compute())
    {
        state
            .workspaces
            .stop(&workspace.owner_id, &workspace.id)
            .await?;
    }
    if state.workspaces.list_all()?.iter().any(|w| {
        w.state.is_transitional()
            || (w.execution_mode == ExecutionMode::Persistent && w.state.holds_compute())
    }) {
        return Err(WorkspaceError::Invalid("workspace compute remains"));
    }
    // The dedicated egress proxy also mounts this instance's data root.
    // Remove only verified instance-labelled managed resources, never a global
    // Docker stop or another project's containers.
    let docker = state.runtime.docker().ok_or_else(|| {
        WorkspaceError::RuntimeUnavailable("dedicated Docker is unavailable".into())
    })?;
    for container in docker
        .list_managed(&state.storage.instance_id)
        .await
        .map_err(|e| WorkspaceError::RuntimeUnavailable(e.to_string()))?
    {
        if !matches!(
            container.kind.as_deref(),
            Some("workspace" | "job" | "egress")
        ) {
            return Err(WorkspaceError::Invalid(
                "unknown instance-managed container",
            ));
        }
        docker
            .remove(&container.name)
            .await
            .map_err(|e| WorkspaceError::RuntimeUnavailable(e.to_string()))?;
    }
    if !docker
        .list_managed(&state.storage.instance_id)
        .await
        .map_err(|e| WorkspaceError::RuntimeUnavailable(e.to_string()))?
        .is_empty()
    {
        return Err(WorkspaceError::Invalid(
            "instance-managed containers remain",
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn bind_operator(_: crate::AppState, _: bool) -> io::Result<()> {
    Ok(())
}

/// The root-owned retention ledger is outside the restored database. Never
/// allocate or clear an old project's quota while a retained generation can
/// still carry its ext4 project attribution.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RetainedProjects {
    format: u32,
    high_water: u32,
    projects: Vec<u32>,
}

fn retained_policy(path: &Path) -> io::Result<Option<RetainedProjects>> {
    #[cfg(target_os = "linux")]
    {
        use std::{collections::HashSet, os::unix::fs::MetadataExt};
        let native_data = Path::new("/srv/alxprgs-workspace/data");
        let canonical = std::fs::canonicalize(path).ok();
        if path != Path::new(CONTROL)
            && path != native_data
            && !canonical
                .as_ref()
                .is_some_and(|p| p == Path::new(CONTROL) || p == native_data)
        {
            return Ok(None);
        }
        let folder = Path::new(AUTHORITY);
        for parent in folder.ancestors() {
            let metadata = std::fs::symlink_metadata(parent)?;
            if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
                return Err(io::Error::other("unsafe quota retention authority"));
            }
        }
        let file = folder.join("retained-projects.json");
        let metadata = match std::fs::symlink_metadata(&file) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if !metadata.is_file()
            || metadata.uid() != 0
            || metadata.gid() != 0
            || metadata.mode() & 0o022 != 0
            || metadata.nlink() != 1
            || metadata.len() > 1024 * 1024
        {
            return Err(io::Error::other("unsafe quota retention ledger"));
        }
        let policy: RetainedProjects =
            serde_json::from_slice(&std::fs::read(file)?).map_err(io::Error::other)?;
        let unique: HashSet<_> = policy.projects.iter().copied().collect();
        if policy.format != 1
            || !(1009..=999999).contains(&policy.high_water)
            || unique.len() != policy.projects.len()
            || policy
                .projects
                .iter()
                .any(|id| !(1010..=policy.high_water).contains(id))
        {
            return Err(io::Error::other("invalid quota retention ledger"));
        }
        Ok(Some(policy))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Ok(None)
    }
}

pub(crate) fn retained_project_floor(path: &Path) -> io::Result<u32> {
    Ok(retained_policy(path)?.map_or(1009, |p| p.high_water))
}

pub(crate) fn project_retained(path: &Path, id: u32) -> io::Result<bool> {
    Ok(retained_policy(path)?.is_some_and(|p| p.projects.contains(&id)))
}

/// No offline staging command may target the actual native control tree even
/// when the caller supplied a different configuration file.
pub fn is_native_control(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        path.starts_with(Path::new(CONTROL)) || Path::new(CONTROL).starts_with(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

/// CLI mutations in the contracted native control directory share admission.
pub fn admit_cli(data_dir: &Path) -> io::Result<Permit> {
    Gate::for_storage(data_dir).enter()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_descriptor_blocks_exclusive_until_background_completion() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let reader = File::open(temp.path()).unwrap();
        reader.try_lock_shared().unwrap();
        let permit = Permit(Some(Arc::new(reader)));
        let retained = permit.clone();
        let writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(temp.path())
            .unwrap();
        assert!(writer.try_lock().is_err());
        drop(permit);
        assert!(writer.try_lock().is_err());
        drop(retained);
        writer.try_lock().unwrap();
        assert!(File::open(temp.path()).unwrap().try_lock_shared().is_err());
    }

    #[test]
    fn marker_and_missing_authority_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let gate = Gate(Some(temp.path().join("missing")));
        assert!(gate.enter().is_err());
        let gate = Gate(Some(temp.path().to_path_buf()));
        std::fs::write(temp.path().join("admission.closed"), b"transaction").unwrap();
        assert!(gate.closed());
        assert!(gate.enter().is_err());
        assert!(Gate::default().enter().is_ok());
    }
}
