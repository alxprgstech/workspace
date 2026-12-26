//! Typed Docker control.
//!
//! Every operation is a fixed `docker` invocation with server-generated
//! arguments. There is no code path that accepts a Docker flag, mount, device,
//! network mode or image from a caller: the only knob a caller controls is the
//! set of already validated fields in [`ContainerSpec`].

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use workspace_core::helper::MAX_PATH_BYTES;

use crate::host::Host;
use crate::{RuntimeError, RuntimeSettings};

/// Hardened container description.
#[derive(Debug, Clone)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    pub labels: Vec<(String, String)>,
    pub workspace_dir: String,
    pub cache_dir: Option<String>,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cpu_millis: u32,
    pub memory_mib: u64,
    pub pids: u32,
    pub tmpfs_mib: u64,
    /// Network context: either fully disabled or one internal network whose
    /// only reachable service is the trusted egress proxy.
    pub network: Network,
    /// Extra read-only bind mounts, used for the trusted egress proxy binary
    /// and its allowlist. Server-generated paths only.
    pub extra_mounts: Vec<(String, String)>,
}

/// Container network context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Network {
    /// No network interfaces beyond loopback.
    None,
    /// A dedicated Docker network; for workspaces it is an internal network
    /// whose only route is the trusted egress proxy.
    Named(String),
}

impl Network {
    fn docker_argument(&self) -> Result<String, RuntimeError> {
        match self {
            Self::None => Ok("none".to_owned()),
            Self::Named(name) => {
                validate_network_name(name)?;
                Ok(name.clone())
            }
        }
    }
}

fn validate_network_name(name: &str) -> Result<(), RuntimeError> {
    let valid = (3..=63).contains(&name.len())
        && name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        });

    if !valid {
        return Err(RuntimeError::Protocol("invalid network name".to_owned()));
    }

    Ok(())
}

impl ContainerSpec {
    /// Build the `docker create`/`docker run` argument list.
    ///
    /// Called by the server only; every value is validated here so a malformed
    /// field can never reach the engine.
    pub fn arguments(&self, subcommand: &str) -> Result<Vec<String>, RuntimeError> {
        if !matches!(subcommand, "create" | "run") {
            return Err(RuntimeError::Protocol("unsupported docker verb".into()));
        }

        validate_container_name(&self.name)?;
        validate_image(&self.image)?;
        validate_path(&self.workspace_dir)?;

        if let Some(cache) = self.cache_dir.as_deref() {
            validate_path(cache)?;
        }

        if self.argv.is_empty() {
            return Err(RuntimeError::Protocol(
                "a container command is required".into(),
            ));
        }

        if !(100..=32_000).contains(&self.cpu_millis) {
            return Err(RuntimeError::Protocol("cpu limit out of range".into()));
        }

        if !(64..=65_536).contains(&self.memory_mib) {
            return Err(RuntimeError::Protocol("memory limit out of range".into()));
        }

        if !(16..=4096).contains(&self.pids) {
            return Err(RuntimeError::Protocol("pid limit out of range".into()));
        }

        if !(16..=1024).contains(&self.tmpfs_mib) {
            return Err(RuntimeError::Protocol("tmpfs limit out of range".into()));
        }

        let network = self.network.docker_argument()?;

        let mut arguments = vec![
            subcommand.to_owned(),
            "--name".to_owned(),
            self.name.clone(),
        ];

        for (key, value) in &self.labels {
            validate_label(key, value)?;
            arguments.push("--label".to_owned());
            arguments.push(format!("{key}={value}"));
        }

        // No inbound ports, no host namespaces, no extra capabilities.
        arguments.extend([
            "--network".to_owned(),
            network,
            "--read-only".to_owned(),
            "--tmpfs".to_owned(),
            format!("/tmp:rw,nosuid,nodev,noexec,size={}m", self.tmpfs_mib),
            "--cap-drop".to_owned(),
            "ALL".to_owned(),
            "--security-opt".to_owned(),
            "no-new-privileges".to_owned(),
            "--pids-limit".to_owned(),
            self.pids.to_string(),
            "--memory".to_owned(),
            format!("{}m", self.memory_mib),
            "--memory-swap".to_owned(),
            format!("{}m", self.memory_mib),
            "--cpus".to_owned(),
            format!("{:.3}", f64::from(self.cpu_millis) / 1000.0),
            // Rootless Docker maps container root to the unprivileged host
            // user, so root inside the container has no host authority.
            "--user".to_owned(),
            "0:0".to_owned(),
            "--workdir".to_owned(),
            "/workspace".to_owned(),
            "--log-driver".to_owned(),
            "local".to_owned(),
            "--log-opt".to_owned(),
            "max-size=8m".to_owned(),
            "--log-opt".to_owned(),
            "max-file=2".to_owned(),
            "--mount".to_owned(),
            format!("type=bind,source={},target=/workspace", self.workspace_dir),
        ]);

        if let Some(cache) = self.cache_dir.as_deref() {
            arguments.push("--mount".to_owned());
            arguments.push(format!("type=bind,source={cache},target=/cache"));
        }

        for (source, target) in &self.extra_mounts {
            validate_path(source)?;
            validate_path(target)?;

            arguments.push("--mount".to_owned());
            arguments.push(format!(
                "type=bind,source={source},target={target},readonly"
            ));
        }

        for (key, value) in &self.env {
            validate_env(key, value)?;
            arguments.push("--env".to_owned());
            arguments.push(format!("{key}={value}"));
        }

        arguments.push(self.image.clone());
        arguments.extend(self.argv.iter().cloned());

        Ok(arguments)
    }
}

/// Engine properties observed through `docker info`.
#[derive(Debug, Clone, Serialize)]
pub struct EngineInfo {
    pub name: String,
    pub server_version: String,
    pub ostype: String,
    pub rootless: bool,
    pub seccomp: bool,
    pub cgroup_version: String,
    pub cgroup_driver: String,
    pub root_dir: String,
    pub storage_driver: String,
    pub security_options: Vec<String>,
}

impl EngineInfo {
    /// Parse `docker info --format {{json .}}`.
    pub fn parse(raw: &str) -> Result<Self, RuntimeError> {
        let value: Value = serde_json::from_str(raw)
            .map_err(|error| RuntimeError::Protocol(format!("invalid docker info: {error}")))?;

        let text = |field: &str| -> Result<String, RuntimeError> {
            value[field]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| RuntimeError::Protocol(format!("docker info lacks {field}")))
        };

        let security_options: Vec<String> = value["SecurityOptions"]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| entry.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        let has_option = |wanted: &str| {
            security_options
                .iter()
                .any(|option| option.split(',').any(|part| part == wanted))
        };

        Ok(Self {
            name: text("Name")?,
            server_version: text("ServerVersion")?,
            ostype: text("OSType")?,
            rootless: has_option("name=rootless"),
            seccomp: has_option("name=seccomp"),
            cgroup_version: text("CgroupVersion")?,
            cgroup_driver: text("CgroupDriver")?,
            root_dir: text("DockerRootDir")?,
            storage_driver: text("Driver")?,
            security_options,
        })
    }
}

/// Container state as reported by `docker inspect`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerState {
    pub status: String,
    pub running: bool,
    pub exit_code: i64,
    pub oom_killed: bool,
    pub error: Option<String>,
}

impl ContainerState {
    pub fn is_finished(&self) -> bool {
        !self.running && self.status != "created"
    }
}

/// A container created by this instance.
#[derive(Debug, Clone, Serialize)]
pub struct ManagedContainer {
    pub name: String,
    pub id: String,
    pub state: String,
    pub workspace: Option<String>,
    pub job: Option<String>,
    pub kind: Option<String>,
}

const BUILDER_NAME: &str = "workspace-bounded";
const BUILDER_NODE: &str = "workspace-bounded0";
const BUILDER_CONTAINER: &str = "buildx_buildkit_workspace-bounded0";

fn validate_builder_endpoint(raw: &str, socket: &str) -> Result<(), RuntimeError> {
    let values = |key: &str| -> Vec<&str> {
        raw.lines()
            .filter_map(|line| line.trim().split_once(':'))
            .filter(|(name, _)| *name == key)
            .map(|(_, value)| value.trim())
            .collect()
    };

    if values("Name") != [BUILDER_NAME, BUILDER_NODE]
        || values("Driver") != ["docker-container"]
        || values("Endpoint") != [socket]
        || values("Status") != ["running"]
    {
        return Err(RuntimeError::Engine(
            "workspace-bounded must be a running single-node docker-container builder on the dedicated socket".into(),
        ));
    }
    Ok(())
}

fn builder_identity(value: &Value) -> Result<(&str, u64), RuntimeError> {
    let config = &value["HostConfig"];
    let state = &value["State"];
    let id = value["Id"].as_str().unwrap_or_default();
    let pid = state["Pid"].as_u64().unwrap_or_default();

    if value["Name"].as_str() != Some("/buildx_buildkit_workspace-bounded0")
        || state["Running"].as_bool() != Some(true)
        || id.len() != 64
        || !id.bytes().all(|byte| byte.is_ascii_hexdigit())
        || pid == 0
        || config["Memory"].as_u64() != Some(2_147_483_648)
        || config["MemorySwap"].as_u64() != Some(2_147_483_648)
        || config["CpuPeriod"].as_u64() != Some(100_000)
        || config["CpuQuota"].as_u64() != Some(200_000)
    {
        return Err(RuntimeError::Engine(
            "workspace-bounded container must be running with 2 CPU, 2 GiB RAM and no swap".into(),
        ));
    }
    Ok((id, pid))
}

fn builder_cgroup(raw: &str, id: &str) -> Result<String, RuntimeError> {
    let path = raw
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| RuntimeError::Engine("builder has no cgroup v2 path".into()))?;
    validate_path(path)?;
    // Docker may place its init process in a delegated child cgroup (/init).
    // Check the container's own resource boundary, not the leaf cgroup.
    let scope = format!("docker-{id}.scope");
    let components: Vec<_> = path.split('/').collect();
    let index = components
        .iter()
        .position(|part| *part == scope.as_str())
        .ok_or_else(|| {
            RuntimeError::Engine(
                "builder PID is not in its dedicated systemd container scope".into(),
            )
        })?;
    let boundary = components[..=index].join("/");
    Ok(format!("/sys/fs/cgroup{boundary}"))
}

/// Docker client bound to one explicit dedicated endpoint.
#[derive(Debug, Clone)]
pub struct Docker {
    host: Host,
    socket: String,
    docker_path: String,
    build_lock: Arc<Mutex<()>>,
}

impl Docker {
    pub fn new(host: Host, settings: &RuntimeSettings) -> Self {
        Self {
            host,
            socket: settings.socket.clone(),
            docker_path: settings.docker_path.clone(),
            build_lock: Arc::new(Mutex::new(())),
        }
    }

    fn arguments(&self, extra: Vec<String>) -> Vec<String> {
        let mut arguments = vec!["--host".to_owned(), self.socket.clone()];

        arguments.extend(extra);
        arguments
    }

    /// Check the exact builder identity, its Docker configuration and live
    /// kernel cgroup limits. A missing or misconfigured builder fails closed.
    async fn verify_builder(&self) -> Result<(), RuntimeError> {
        let raw = self
            .host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "buildx".to_owned(),
                    "inspect".to_owned(),
                    BUILDER_NAME.to_owned(),
                ]),
            )
            .await?;
        validate_builder_endpoint(&raw, &self.socket)?;

        let raw = self
            .host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "inspect".to_owned(),
                    "--type".to_owned(),
                    "container".to_owned(),
                    "--format".to_owned(),
                    "{{json .}}".to_owned(),
                    BUILDER_CONTAINER.to_owned(),
                ]),
            )
            .await?;
        let value: Value = serde_json::from_str(&raw)
            .map_err(|error| RuntimeError::Protocol(format!("invalid builder inspect: {error}")))?;
        let (id, pid) = builder_identity(&value)?;

        let raw = self
            .host
            .run("/usr/bin/cat", &[format!("/proc/{pid}/cgroup")])
            .await?;
        let cgroup = builder_cgroup(&raw, id)?;
        for (file, expected) in [
            ("cpu.max", "200000 100000"),
            ("memory.max", "2147483648"),
            ("memory.swap.max", "0"),
        ] {
            let actual = self
                .host
                .run("/usr/bin/cat", &[format!("{cgroup}/{file}")])
                .await?;
            if actual.trim() != expected {
                return Err(RuntimeError::Engine(format!(
                    "builder kernel limit {file}: expected {expected}, got {}",
                    actual.trim()
                )));
            }
        }
        Ok(())
    }

    /// Build a trusted, server-generated context using the dedicated engine.
    /// No fallback to the embedded, potentially unbounded BuildKit.
    pub async fn build_image(
        &self,
        context: &str,
        reference: &str,
        no_cache: bool,
        timeout: Duration,
    ) -> Result<(), RuntimeError> {
        self.build_image_observed(context, reference, no_cache, timeout, |_| {})
            .await
    }

    pub async fn build_image_observed(
        &self,
        context: &str,
        reference: &str,
        no_cache: bool,
        timeout: Duration,
        emit: impl Fn(crate::build_progress::BuildEvent) + Sync,
    ) -> Result<(), RuntimeError> {
        use crate::build_progress::{BuildEvent, drain};
        validate_reference(reference)?;
        emit(BuildEvent::new("queued", "waiting_builder"));
        let _guard = self.build_lock.lock().await;
        emit(BuildEvent::new("building", "verifying_builder"));
        if let Err(error) = self.verify_builder().await {
            emit(BuildEvent::new("building", "builder_verification_failed"));
            return Err(error);
        }
        emit(BuildEvent::new("building", "running_build"));
        let mut args = vec![
            "buildx".to_owned(),
            "build".to_owned(),
            "--builder".to_owned(),
            BUILDER_NAME.to_owned(),
            "--load".to_owned(),
            "--progress".to_owned(),
            "plain".to_owned(),
            "--network".to_owned(),
            "default".to_owned(),
            "--tag".to_owned(),
            reference.to_owned(),
            "--file".to_owned(),
            format!("{context}/Dockerfile"),
        ];
        if no_cache {
            args.push("--no-cache".to_owned());
        }
        args.push(context.to_owned());
        let mut child = self
            .host
            .command(&self.docker_path, &self.arguments(args))?
            .spawn()
            .map_err(|e| RuntimeError::Transport(e.to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RuntimeError::Protocol("missing build output".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RuntimeError::Protocol("missing build diagnostics".into()))?;
        let (_, _, status) = tokio::time::timeout(timeout, async {
            tokio::try_join!(drain(stdout, &emit), drain(stderr, &emit), child.wait())
        })
        .await
        .map_err(|_| {
            emit(BuildEvent::new("building", "build_timed_out"));
            RuntimeError::Timeout(timeout.as_secs())
        })?
        .map_err(|e| RuntimeError::Transport(e.to_string()))?;
        if !status.success() {
            return Err(RuntimeError::Engine(format!(
                "bounded image build exited with {status}"
            )));
        }
        Ok(())
    }

    /// Remove only the named, temporary acceptance image tag.
    pub(crate) async fn remove_probe_image(&self, reference: &str) -> Result<(), RuntimeError> {
        validate_reference(reference)?;
        self.host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "image".to_owned(),
                    "rm".to_owned(),
                    reference.to_owned(),
                ]),
            )
            .await
            .map(|_| ())
    }

    /// Direct engine query. Never cached here; callers decide about caching.
    pub async fn info(&self) -> Result<EngineInfo, RuntimeError> {
        let raw = self
            .host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "info".to_owned(),
                    "--format".to_owned(),
                    "{{json .}}".to_owned(),
                ]),
            )
            .await?;

        EngineInfo::parse(&raw)
    }

    /// Wait for a cold start and return the verified engine description.
    ///
    /// A stopped WSL2 distribution and its rootless engine need several seconds
    /// before the socket accepts connections. Every attempt is a bounded,
    /// read-only query and the total wait is capped by the startup timeout.
    pub async fn wait_until_ready(&self) -> Result<EngineInfo, RuntimeError> {
        self.wait_until_ready_within(self.host.startup_timeout())
            .await
    }

    /// Bounded variant for request paths, where a full startup timeout would
    /// hold the caller for too long.
    pub async fn wait_until_ready_within(
        &self,
        timeout: Duration,
    ) -> Result<EngineInfo, RuntimeError> {
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let error = match self.info().await {
                Ok(info) if info.ostype == "linux" => return Ok(info),
                Ok(_) => RuntimeError::Engine("engine is not a Linux engine".into()),
                Err(error) => error,
            };

            if tokio::time::Instant::now() >= deadline {
                return Err(error);
            }

            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Start the enabled rootless user engine.
    ///
    /// A WSL2 distribution stops when idle. When it boots again the user systemd
    /// manager is not running yet, so the enabled `docker.service` is not
    /// started and the socket never appears. Starting that unit is the
    /// documented recovery and is idempotent: `systemctl start` on a running
    /// engine is a no-op, never a restart.
    ///
    /// The unit and the action are fixed literals; no caller value reaches the
    /// command.
    pub async fn start_user_engine(&self) -> Result<(), RuntimeError> {
        self.host
            .run(
                "/usr/bin/systemctl",
                &[
                    "--user".to_owned(),
                    "start".to_owned(),
                    "docker.service".to_owned(),
                ],
            )
            .await
            .map(|_| ())
    }

    /// Create a Docker network. Internal networks have no default route.
    pub async fn network_create(
        &self,
        name: &str,
        internal: bool,
        instance: &str,
    ) -> Result<(), RuntimeError> {
        validate_network_name(name)?;

        let mut arguments = vec!["network".to_owned(), "create".to_owned()];

        if internal {
            arguments.push("--internal".to_owned());
        }

        arguments.push("--label".to_owned());
        arguments.push(format!("{INSTANCE_LABEL}={instance}"));
        arguments.push(name.to_owned());

        self.host
            .run(&self.docker_path, &self.arguments(arguments))
            .await
            .map(|_| ())
    }

    /// Remove a Docker network, ignoring an absent one.
    pub async fn network_remove(&self, name: &str) -> Result<(), RuntimeError> {
        validate_network_name(name)?;

        let result = self
            .host
            .run(
                &self.docker_path,
                &self.arguments(vec!["network".to_owned(), "rm".to_owned(), name.to_owned()]),
            )
            .await;

        match result {
            Ok(_) => Ok(()),
            Err(RuntimeError::Transport(message))
                if message.contains("No such network") || message.contains("not found") =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Connect a container to a network.
    pub async fn network_connect(
        &self,
        network: &str,
        container: &str,
    ) -> Result<(), RuntimeError> {
        validate_network_name(network)?;
        validate_container_name(container)?;

        let result = self
            .host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "network".to_owned(),
                    "connect".to_owned(),
                    network.to_owned(),
                    container.to_owned(),
                ]),
            )
            .await;

        match result {
            Ok(_) => Ok(()),
            // Already connected is not an error for an idempotent reconcile.
            Err(RuntimeError::Transport(message)) if message.contains("already exists") => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Disconnect a container from a network, ignoring an absent endpoint.
    pub async fn network_disconnect(
        &self,
        network: &str,
        container: &str,
    ) -> Result<(), RuntimeError> {
        validate_network_name(network)?;
        validate_container_name(container)?;

        let result = self
            .host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "network".to_owned(),
                    "disconnect".to_owned(),
                    network.to_owned(),
                    container.to_owned(),
                ]),
            )
            .await;

        match result {
            Ok(_) => Ok(()),
            Err(RuntimeError::Transport(message))
                if message.contains("is not connected") || message.contains("No such network") =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Whether an exact image reference (preferably digest-pinned) exists.
    pub async fn image_present(&self, reference: &str) -> Result<bool, RuntimeError> {
        let result = self
            .host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "image".to_owned(),
                    "inspect".to_owned(),
                    "--format".to_owned(),
                    "{{.Id}}".to_owned(),
                    reference.to_owned(),
                ]),
            )
            .await;

        match result {
            Ok(_) => Ok(true),
            Err(RuntimeError::Transport(message)) if message.contains("No such image") => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Immutable identifier of an existing image.
    pub async fn image_id(&self, reference: &str) -> Result<String, RuntimeError> {
        validate_reference(reference)?;

        self.host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "image".to_owned(),
                    "inspect".to_owned(),
                    "--format".to_owned(),
                    "{{.Id}}".to_owned(),
                    reference.to_owned(),
                ]),
            )
            .await
    }

    /// Retag an image, used to pin a build to its immutable identifier.
    pub async fn tag(&self, source: &str, target: &str) -> Result<(), RuntimeError> {
        validate_reference(source)?;
        validate_reference(target)?;

        self.host
            .run(
                &self.docker_path,
                &self.arguments(vec!["tag".to_owned(), source.to_owned(), target.to_owned()]),
            )
            .await
            .map(|_| ())
    }

    /// Pull an immutable image reference. Used only for digest-pinned images.
    pub async fn pull(&self, reference: &str) -> Result<(), RuntimeError> {
        validate_image(reference)?;

        self.host
            .run_with_timeout(
                &self.docker_path,
                &self.arguments(vec!["pull".to_owned(), reference.to_owned()]),
                Duration::from_secs(600),
            )
            .await
            .map(|_| ())
    }

    /// Create a container without starting it.
    pub async fn create(&self, spec: &ContainerSpec) -> Result<(), RuntimeError> {
        self.host
            .run(
                &self.docker_path,
                &self.arguments(spec.arguments("create")?),
            )
            .await
            .map(|_| ())
    }

    /// Start a previously created container.
    pub async fn start(&self, name: &str) -> Result<(), RuntimeError> {
        validate_container_name(name)?;

        self.host
            .run(
                &self.docker_path,
                &self.arguments(vec!["start".to_owned(), name.to_owned()]),
            )
            .await
            .map(|_| ())
    }

    /// Run a container attached and return its captured output.
    pub async fn run_attached(
        &self,
        spec: &ContainerSpec,
        timeout: Duration,
    ) -> Result<AttachedRun, RuntimeError> {
        let arguments = self.arguments(spec.arguments("run")?);

        let mut command = self.host.command(&self.docker_path, &arguments)?;

        let output = tokio::time::timeout(timeout, command.output())
            .await
            .map_err(|_| RuntimeError::Timeout(timeout.as_secs()))?
            .map_err(|error| RuntimeError::Transport(error.to_string()))?;

        let exit_code = i64::from(output.status.code().unwrap_or(-1));

        // Docker itself uses 125 for daemon-level failures; the container never
        // started in that case.
        if exit_code == 125 {
            return Err(RuntimeError::Engine(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }

        Ok(AttachedRun {
            exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    /// Build an attached `docker run` command for a job.
    pub fn command_run(
        &self,
        spec: &ContainerSpec,
    ) -> Result<tokio::process::Command, RuntimeError> {
        let arguments = self.arguments(spec.arguments("run")?);

        self.host.command(&self.docker_path, &arguments)
    }

    /// Build an attached `docker exec` command inside a workspace container.
    pub fn command_exec(
        &self,
        name: &str,
        argv: &[String],
        workdir: &str,
        env: &[(String, String)],
    ) -> Result<tokio::process::Command, RuntimeError> {
        validate_container_name(name)?;

        if argv.is_empty() {
            return Err(RuntimeError::Protocol(
                "an exec command is required".to_owned(),
            ));
        }

        let mut arguments = vec![
            "exec".to_owned(),
            "--workdir".to_owned(),
            workdir.to_owned(),
        ];

        for (key, value) in env {
            validate_env(key, value)?;
            arguments.push("--env".to_owned());
            arguments.push(format!("{key}={value}"));
        }

        arguments.push(name.to_owned());
        arguments.extend(argv.iter().cloned());

        self.host
            .command(&self.docker_path, &self.arguments(arguments))
    }

    /// Inspect one container.
    pub async fn inspect(&self, name: &str) -> Result<ContainerState, RuntimeError> {
        validate_container_name(name)?;

        let raw = self
            .host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "inspect".to_owned(),
                    "--format".to_owned(),
                    "{{json .State}}".to_owned(),
                    name.to_owned(),
                ]),
            )
            .await?;

        let value: Value = serde_json::from_str(&raw)
            .map_err(|error| RuntimeError::Protocol(format!("invalid inspect: {error}")))?;

        Ok(ContainerState {
            status: value["Status"].as_str().unwrap_or("unknown").to_owned(),
            running: value["Running"].as_bool().unwrap_or(false),
            exit_code: value["ExitCode"].as_i64().unwrap_or(-1),
            oom_killed: value["OOMKilled"].as_bool().unwrap_or(false),
            error: value["Error"].as_str().map(str::to_owned),
        })
    }

    /// Tail a container's log, bounded by `tail` lines.
    pub async fn logs(&self, name: &str, tail: u32) -> Result<String, RuntimeError> {
        validate_container_name(name)?;

        self.host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "logs".to_owned(),
                    "--tail".to_owned(),
                    tail.clamp(1, 5000).to_string(),
                    name.to_owned(),
                ]),
            )
            .await
    }

    /// Kill a container immediately.
    pub async fn kill(&self, name: &str) -> Result<(), RuntimeError> {
        validate_container_name(name)?;

        self.host
            .run(
                &self.docker_path,
                &self.arguments(vec!["kill".to_owned(), name.to_owned()]),
            )
            .await
            .map(|_| ())
    }

    /// Remove a container, ignoring an already absent one.
    pub async fn remove(&self, name: &str) -> Result<(), RuntimeError> {
        validate_container_name(name)?;

        let result = self
            .host
            .run(
                &self.docker_path,
                &self.arguments(vec!["rm".to_owned(), "--force".to_owned(), name.to_owned()]),
            )
            .await;

        match result {
            Ok(_) => Ok(()),
            Err(RuntimeError::Transport(message)) if message.contains("No such container") => {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// List containers carrying this instance's label.
    pub async fn list_managed(
        &self,
        instance: &str,
    ) -> Result<Vec<ManagedContainer>, RuntimeError> {
        validate_label(INSTANCE_LABEL, instance)?;

        let raw = self
            .host
            .run(
                &self.docker_path,
                &self.arguments(vec![
                    "ps".to_owned(),
                    "--all".to_owned(),
                    "--no-trunc".to_owned(),
                    "--filter".to_owned(),
                    format!("label={INSTANCE_LABEL}={instance}"),
                    "--format".to_owned(),
                    "{{json .}}".to_owned(),
                ]),
            )
            .await?;

        let mut containers = Vec::new();

        for line in raw.lines().filter(|line| !line.trim().is_empty()) {
            let value: Value = serde_json::from_str(line).map_err(|error| {
                RuntimeError::Protocol(format!("invalid container listing: {error}"))
            })?;

            let labels = value["Labels"].as_str().unwrap_or_default();

            let label = |key: &str| {
                labels
                    .split(',')
                    .find_map(|entry| entry.strip_prefix(&format!("{key}=")))
                    .map(str::to_owned)
            };

            containers.push(ManagedContainer {
                name: value["Names"].as_str().unwrap_or_default().to_owned(),
                id: value["ID"].as_str().unwrap_or_default().to_owned(),
                state: value["State"].as_str().unwrap_or_default().to_owned(),
                workspace: label(WORKSPACE_LABEL),
                job: label(JOB_LABEL),
                kind: label(KIND_LABEL),
            });
        }

        Ok(containers)
    }
}

/// Output of an attached run.
#[derive(Debug)]
pub struct AttachedRun {
    pub exit_code: i64,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Server label names. Every resource created by this instance carries them.
pub const INSTANCE_LABEL: &str = "tech.alxprgs.workspace.instance";
pub const WORKSPACE_LABEL: &str = "tech.alxprgs.workspace.workspace";
pub const JOB_LABEL: &str = "tech.alxprgs.workspace.job";
pub const KIND_LABEL: &str = "tech.alxprgs.workspace.kind";

fn validate_container_name(name: &str) -> Result<(), RuntimeError> {
    let valid = (3..=63).contains(&name.len())
        && name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
        && name.starts_with(|character: char| character.is_ascii_alphanumeric());

    if !valid {
        return Err(RuntimeError::Protocol("invalid container name".to_owned()));
    }

    Ok(())
}

/// Syntax check for references used by internal image operations.
fn validate_reference(reference: &str) -> Result<(), RuntimeError> {
    let allowed = reference.len() <= 255
        && reference
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "/:._-@".contains(character))
        && (reference.contains(':') || reference.contains('@'));

    if !allowed {
        return Err(RuntimeError::Protocol("invalid image reference".to_owned()));
    }

    Ok(())
}

fn validate_image(reference: &str) -> Result<(), RuntimeError> {
    let allowed = reference
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "/:._-@".contains(character));

    // Either a registry digest reference, or one of this instance's own build
    // tags whose tag component is the immutable image identifier.
    let digest_pinned = reference.contains("@sha256:");
    let local_pinned = reference
        .strip_prefix("alxprgs-workspace/")
        .and_then(|rest| rest.rsplit_once(':'))
        .is_some_and(|(_, tag)| tag.len() == 64 && tag.chars().all(|c| c.is_ascii_hexdigit()));

    if reference.len() > 255 || !allowed || !(digest_pinned || local_pinned) {
        return Err(RuntimeError::Protocol(
            "images must be pinned references".to_owned(),
        ));
    }

    Ok(())
}

fn validate_path(path: &str) -> Result<(), RuntimeError> {
    let valid = path.starts_with('/')
        && path.len() <= MAX_PATH_BYTES
        && !path.contains("..")
        && !path.chars().any(char::is_control);

    if !valid {
        return Err(RuntimeError::Protocol("invalid runtime path".to_owned()));
    }

    Ok(())
}

fn validate_label(key: &str, value: &str) -> Result<(), RuntimeError> {
    let key_valid = !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || ".-_".contains(character));

    let value_valid = value.len() <= 200
        && !value.contains('=')
        && !value.chars().any(|character| character.is_control());

    if !key_valid || !value_valid {
        return Err(RuntimeError::Protocol("invalid container label".to_owned()));
    }

    Ok(())
}

fn validate_env(key: &str, value: &str) -> Result<(), RuntimeError> {
    let key_valid = !key.is_empty()
        && key.len() <= 128
        && key.chars().enumerate().all(|(index, character)| {
            if index == 0 {
                character.is_ascii_alphabetic() || character == '_'
            } else {
                character.is_ascii_alphanumeric() || character == '_'
            }
        });

    if !key_valid || value.contains('\0') || value.len() > 4096 {
        return Err(RuntimeError::Protocol(
            "invalid environment variable".to_owned(),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_builder_requires_one_exact_local_node() {
        let socket = "unix:///run/user/1001/docker.sock";
        let raw = format!(
            "Name: workspace-bounded\nDriver: docker-container\nNodes:\nName: workspace-bounded0\nEndpoint: {socket}\nStatus: running\n"
        );
        assert!(validate_builder_endpoint(&raw, socket).is_ok());
        assert!(
            validate_builder_endpoint(&raw.replace("docker-container", "docker"), socket).is_err()
        );
        assert!(validate_builder_endpoint(&raw, "unix:///var/run/docker.sock").is_err());
        assert!(validate_builder_endpoint(&raw.replace("running", "stopped"), socket).is_err());
        assert!(validate_builder_endpoint(&format!("{raw}Name: other\n"), socket).is_err());
    }

    #[test]
    fn bounded_builder_rejects_unlimited_or_wrong_container() {
        let id = "a".repeat(64);
        let mut value = serde_json::json!({
            "Id": id,
            "Name": "/buildx_buildkit_workspace-bounded0",
            "State": {"Running": true, "Pid": 123},
            "HostConfig": {
                "Memory": 2147483648_u64,
                "MemorySwap": 2147483648_u64,
                "CpuPeriod": 100000,
                "CpuQuota": 200000
            }
        });
        assert!(builder_identity(&value).is_ok());
        for key in ["Memory", "MemorySwap", "CpuQuota", "CpuPeriod"] {
            let mut unlimited = value.clone();
            unlimited["HostConfig"][key] = serde_json::json!(0);
            assert!(builder_identity(&unlimited).is_err());
        }
        value["State"]["Running"] = serde_json::json!(false);
        assert!(builder_identity(&value).is_err());
    }

    #[test]
    fn builder_cgroup_requires_the_exact_container_scope() {
        let id = "a".repeat(64);
        let raw = format!("0::/user.slice/docker-{id}.scope\n");
        assert_eq!(
            builder_cgroup(&raw, &id).unwrap(),
            format!("/sys/fs/cgroup/user.slice/docker-{id}.scope")
        );
        for suffix in ["/init", "/init/nested"] {
            let raw = format!("0::/user.slice/docker-{id}.scope{suffix}\n");
            assert_eq!(
                builder_cgroup(&raw, &id).unwrap(),
                format!("/sys/fs/cgroup/user.slice/docker-{id}.scope")
            );
        }
        let wrong_scope = format!("0::/user.slice/docker-{id}.scope-fake/init\n");
        assert!(builder_cgroup(&wrong_scope, &id).is_err());
        let wrong_id = "b".repeat(64);
        let wrong_scope = format!("0::/user.slice/docker-{wrong_id}.scope/init\n");
        assert!(builder_cgroup(&wrong_scope, &id).is_err());
        assert!(builder_cgroup("0::/user.slice\n", &id).is_err());
        assert!(builder_cgroup(&format!("0::/../docker-{id}.scope"), &id).is_err());
    }

    fn spec() -> ContainerSpec {
        ContainerSpec {
            name: "alxprgs-12345678-job-87654321".into(),
            image: "debian@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0"
                .into(),
            labels: vec![
                (INSTANCE_LABEL.into(), "f32ac08f-5f8c-41df".into()),
                (KIND_LABEL.into(), "job".into()),
            ],
            workspace_dir: "/srv/alxprgs-workspace/data/workspaces/550e8400".into(),
            cache_dir: Some("/srv/alxprgs-workspace/data/workspaces/550e8400/cache".into()),
            argv: vec!["/bin/sh".into(), "-c".into(), "cargo build".into()],
            env: vec![("HOME".into(), "/tmp".into())],
            cpu_millis: 1000,
            memory_mib: 1024,
            pids: 128,
            tmpfs_mib: 64,
            network: Network::None,
            extra_mounts: Vec::new(),
        }
    }

    #[test]
    fn hardening_flags_are_always_present() {
        let arguments = spec().arguments("create").unwrap();
        let joined = arguments.join(" ");

        for expected in [
            "--network none",
            "--read-only",
            "--cap-drop ALL",
            "--security-opt no-new-privileges",
            "--pids-limit 128",
            "--memory 1024m",
            "--memory-swap 1024m",
            "--user 0:0",
            "--log-driver local",
            "--mount type=bind,source=/srv/alxprgs-workspace/data/workspaces/550e8400,target=/workspace",
        ] {
            assert!(joined.contains(expected), "missing {expected}");
        }

        assert!(!joined.contains("--privileged"));
        assert!(!joined.contains("--network host"));
        assert!(!joined.contains("--pid host"));
        assert!(!joined.contains("docker.sock"));
        assert!(!joined.contains("--publish"));
    }

    #[test]
    fn images_must_be_digest_pinned() {
        let mut container = spec();
        container.image = "debian:13-slim".into();

        assert!(container.arguments("create").is_err());
    }

    #[test]
    fn user_input_cannot_inject_flags() {
        let mut container = spec();
        container.argv = vec!["--privileged".into()];

        let arguments = container.arguments("create").unwrap();

        // The value after the image is a command, not a Docker flag.
        let image_index = arguments
            .iter()
            .position(|argument| argument.starts_with("debian@sha256:"))
            .unwrap();

        assert_eq!(arguments[image_index + 1], "--privileged");
        assert!(!arguments[..image_index].contains(&"--privileged".to_owned()));
    }

    #[test]
    fn named_networks_are_validated() {
        let mut container = spec();
        container.network = Network::Named("alxprgs-f32ac08f-ws-550e8400".to_owned());

        let arguments = container.arguments("create").unwrap().join(" ");
        assert!(arguments.contains("--network alxprgs-f32ac08f-ws-550e8400"));

        container.network = Network::Named("bad name".to_owned());
        assert!(container.arguments("create").is_err());
    }

    #[test]
    fn engine_information_detects_rootless_and_seccomp() {
        let raw = serde_json::json!({
            "Name": "alxprgs-workspace",
            "ServerVersion": "29.10.1",
            "OSType": "linux",
            "SecurityOptions": ["name=seccomp,profile=builtin", "name=rootless", "name=cgroupns"],
            "CgroupVersion": "2",
            "CgroupDriver": "systemd",
            "DockerRootDir": "/home/workspace/.local/share/docker",
            "Driver": "overlayfs"
        })
        .to_string();

        let info = EngineInfo::parse(&raw).unwrap();

        assert!(info.rootless);
        assert!(info.seccomp);
        assert_eq!(info.cgroup_version, "2");
        assert_eq!(info.name, "alxprgs-workspace");

        let rootful = raw.replace("name=rootless", "name=selinux");
        assert!(!EngineInfo::parse(&rootful).unwrap().rootless);
    }

    #[test]
    fn invalid_container_names_are_rejected() {
        let mut container = spec();
        container.name = "bad name; rm -rf /".into();

        assert!(container.arguments("create").is_err());
    }
}
