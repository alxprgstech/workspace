//! Trusted capability image builder.
//!
//! The caller names module identifiers. The server decides which packages land
//! in the image, which base image is used and how the build runs; an MCP client
//! can never supply a Dockerfile, a build argument or an image reference.
//!
//! Builds are serialised, resource-limited, keyed by a canonical cache key and
//! recorded with the immutable image identifier that was produced. A cached
//! image is only reused while that identifier still exists.

use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Mutex;

use workspace_core::helper::Operation;
use workspace_runtime::docker::Docker;
use workspace_runtime::status::RuntimeMonitor;
use workspace_runtime::{Helper, build_progress::BuildEvent};

use crate::storage;

/// Pinned Debian base for package-only images.
pub const DEBIAN_BASE: &str =
    "debian@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0";

/// Rust toolchain image; the tag is resolved to an immutable identifier during
/// the build and that identifier is what gets recorded and reused.
pub const RUST_BASE: &str = "rust:1.100-slim";

const MANIFESTS: &str = include_str!("../../../images/manifests.toml");
const PLAYWRIGHT_LOCK: &str = include_str!("../../../images/playwright-package-lock.json");

/// Longest a single trusted build may take.
const BUILD_TIMEOUT: Duration = Duration::from_secs(1800);

#[derive(Debug, Deserialize)]
pub struct Recipe {
    version: String,
    packages: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Manifests {
    base: Recipe,
    git: Recipe,
    cpp: Recipe,
    python: Recipe,
    ffmpeg: Recipe,
    nodejs: NodeRecipe,
    playwright: PlaywrightRecipe,
}

#[derive(Debug, Deserialize)]
struct PlaywrightRecipe {
    version: String,
    chrome_version: String,
    chromium_revision: String,
    ffmpeg_revision: String,
    linux_x64_chrome_sha256: String,
    linux_x64_headless_sha256: String,
    linux_x64_ffmpeg_sha256: String,
    linux_arm64_chrome_sha256: String,
    linux_arm64_headless_sha256: String,
    linux_arm64_ffmpeg_sha256: String,
}

#[derive(Debug, Deserialize)]
struct NodeRecipe {
    version: String,
    linux_x64_sha256: String,
    linux_arm64_sha256: String,
}

#[derive(Debug, Error)]
pub enum ImageError {
    #[error("{0}")]
    Invalid(String),

    #[error("image build failed: {0}")]
    Build(String),

    #[error("image storage failed: {0}")]
    Storage(String),

    #[error("image database failed: {0}")]
    Database(String),

    #[error("the execution runtime is not configured")]
    RuntimeUnavailable,
}

impl ImageError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "capability_error",
            Self::Build(_) => "image_build_failed",
            Self::Storage(_) => "image_storage_error",
            Self::Database(_) => "database_error",
            Self::RuntimeUnavailable => "runtime_not_ready",
        }
    }
}

/// Result of ensuring an image.
#[derive(Debug, Clone, Serialize)]
pub struct BuiltImage {
    pub reference: String,
    pub image_id: String,
    pub cache_key: String,
    pub modules: Vec<String>,
}

/// Builder bound to one runtime and one data set.
pub struct ImageBuilder {
    docker: Docker,
    helper: Helper,
    data_dir: PathBuf,
    data_root: String,
    build_lock: Mutex<()>,
}

impl ImageBuilder {
    pub fn new(monitor: &RuntimeMonitor, data_dir: PathBuf) -> Result<Self, ImageError> {
        let settings = monitor.settings().ok_or(ImageError::RuntimeUnavailable)?;

        Ok(Self {
            docker: monitor
                .docker()
                .cloned()
                .ok_or(ImageError::RuntimeUnavailable)?,
            helper: monitor
                .helper()
                .cloned()
                .ok_or(ImageError::RuntimeUnavailable)?,
            data_dir,
            data_root: settings.data_root.clone(),
            build_lock: Mutex::new(()),
        })
    }

    /// Canonical cache key for a module set.
    pub fn cache_key(modules: &[String]) -> String {
        let sorted: BTreeSet<&str> = modules.iter().map(String::as_str).collect();

        let nodejs = sorted.contains("nodejs");
        let playwright = sorted.contains("playwright");
        let mut canonical = format!(
            "alxprgs-workspace-image-v1|{}|{}",
            DEBIAN_BASE,
            sorted.into_iter().collect::<Vec<_>>().join(",")
        );

        if nodejs {
            // Keep existing module caches unchanged; Node recipes are versioned
            // by the compiled manifest and explicit renderer revision.
            canonical.push_str("|nodejs-v1|");
            canonical.push_str(MANIFESTS);
        }

        if playwright {
            canonical.push_str("|playwright-v2-checksum-pinned-browser-archives|");
            canonical.push_str(PLAYWRIGHT_LOCK);
        }

        hex(&crate::crypto::hash_handle(&canonical))
    }

    /// Ensure an image exists for these modules.
    pub async fn ensure(&self, modules: &[String]) -> Result<BuiltImage, ImageError> {
        self.ensure_observed(modules, &|_| {})
            .await
            .map(|(image, _)| image)
    }

    /// Keep diagnostic writers bounded and off both the runtime worker and the
    /// BuildKit output pipes. Terminal events cannot be dropped.
    pub async fn ensure_workspace(
        &self,
        workspace: &str,
        modules: &[String],
    ) -> Result<BuiltImage, ImageError> {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let dropped = Arc::new(AtomicBool::new(false));
        let lost = Arc::clone(&dropped);
        let dir = self.data_dir.clone();
        let ws = workspace.to_owned();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<BuildEvent>(64);
        let writer = tokio::spawn(async move {
            let mut events = Vec::with_capacity(64);
            while rx.recv_many(&mut events, 64).await != 0 {
                let dir = dir.clone();
                let ws = ws.clone();
                let batch = std::mem::take(&mut events);
                let skipped = lost.load(Ordering::Relaxed);
                tokio::task::spawn_blocking(move || {
                    let mut db =
                        storage::open(&dir).map_err(|e| ImageError::Database(e.to_string()))?;
                    crate::builds::record(&mut db, &ws, &batch, skipped)
                        .map_err(|e| ImageError::Database(e.to_string()))
                })
                .await
                .map_err(|_| ImageError::Database("diagnostic writer stopped".into()))??;
            }
            Ok::<(), ImageError>(())
        });
        let result = self
            .ensure_observed(modules, &|e| {
                if tx.try_send(e).is_err() {
                    dropped.store(true, Ordering::Relaxed);
                }
            })
            .await;
        let terminal = match &result {
            Ok((_, true)) => BuildEvent::new("ready", "image_reused"),
            Ok((_, false)) => BuildEvent::new("ready", "image_ready"),
            Err(e) => BuildEvent::new("failed", e.code()),
        };
        let _ = tx.send(terminal).await;
        drop(tx);
        writer
            .await
            .map_err(|_| ImageError::Database("diagnostic writer stopped".into()))??;
        result.map(|(image, _)| image)
    }

    async fn ensure_observed(
        &self,
        modules: &[String],
        emit: &(impl Fn(BuildEvent) + Sync),
    ) -> Result<(BuiltImage, bool), ImageError> {
        let _guard = self.build_lock.lock().await;
        emit(BuildEvent::new("queued", "checking_cache"));
        let recipe = self.recipe()?;
        let dockerfile = render_dockerfile(&recipe, modules)?;
        let key = Self::cache_key(modules);

        if let Some(image) = self.cached(&key).await? {
            return Ok((image, true));
        }

        emit(BuildEvent::new("queued", "preparing_context"));
        self.build(&key, modules, &dockerfile, emit)
            .await
            .map(|image| (image, false))
    }

    fn recipe(&self) -> Result<Manifests, ImageError> {
        toml::from_str(MANIFESTS).map_err(|error| ImageError::Invalid(format!("recipe: {error}")))
    }

    async fn cached(&self, key: &str) -> Result<Option<BuiltImage>, ImageError> {
        let connection = self.connection()?;

        let record = connection
            .query_row(
                "SELECT image_ref, image_id, modules, state, error
                 FROM image_specs WHERE cache_key = ?1",
                params![key],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .ok();

        let Some((reference, image_id, modules, state, error)) = record else {
            return Ok(None);
        };

        match state.as_str() {
            "ready" => {}
            "building" => {
                return Err(ImageError::Build(
                    "an image build for this module set is already running".into(),
                ));
            }
            // A failed build is retryable on the next explicit request.
            // The build lock serializes lookup and retry.
            "failed" => return Ok(None),
            _ => {
                return Err(ImageError::Build(
                    error.unwrap_or_else(|| "unknown image build state".into()),
                ));
            }
        }

        let (Some(reference), Some(image_id)) = (reference, image_id) else {
            return Ok(None);
        };

        // Reuse only while the recorded identifier still describes the image.
        match self.docker.image_id(&reference).await {
            Ok(current) if current == image_id => Ok(Some(BuiltImage {
                reference,
                image_id,
                cache_key: key.to_owned(),
                modules: serde_json::from_str(&modules).unwrap_or_default(),
            })),
            _ => Ok(None),
        }
    }

    async fn build(
        &self,
        key: &str,
        modules: &[String],
        dockerfile: &str,
        emit: &(impl Fn(BuildEvent) + Sync),
    ) -> Result<BuiltImage, ImageError> {
        self.record_building(key, modules)?;

        match self.run_build(key, dockerfile, modules, emit).await {
            Ok(image) => {
                self.record_ready(key, modules, &image)?;
                Ok(image)
            }
            Err(error) => {
                let _ = self.record_failed(key, modules, error.code());
                Err(error)
            }
        }
    }

    async fn run_build(
        &self,
        key: &str,
        dockerfile: &str,
        modules: &[String],
        emit: &(impl Fn(BuildEvent) + Sync),
    ) -> Result<BuiltImage, ImageError> {
        let context = format!("{}/builds/{key}", self.data_root);

        // Create the whole build path from the data root: capability roots must
        // already exist, so the root itself can never be created implicitly.
        self.helper
            .call(
                Operation::Mkdir {
                    root: self.data_root.clone(),
                    path: format!("builds/{key}"),
                    parents: true,
                },
                &[],
            )
            .await
            .map_err(|error| ImageError::Storage(error.to_string()))?;

        self.helper
            .call(
                Operation::Write {
                    root: context.clone(),
                    path: "Dockerfile".to_owned(),
                    create_parents: false,
                    replace: true,
                    expected_sha256: None,
                },
                dockerfile.as_bytes(),
            )
            .await
            .map_err(|error| ImageError::Storage(error.to_string()))?;

        let temporary = format!("alxprgs-workspace/{key}:latest");

        self.docker
            .build_image_observed(&context, &temporary, false, BUILD_TIMEOUT, emit)
            .await
            .map_err(|error| ImageError::Build(error.to_string()))?;

        let image_id =
            self.docker.image_id(&temporary).await.map_err(|error| {
                ImageError::Build(format!("cannot read the built image: {error}"))
            })?;

        let short = image_id.trim_start_matches("sha256:");
        let reference = format!("alxprgs-workspace/{key}:{short}");

        self.docker
            .tag(&temporary, &reference)
            .await
            .map_err(|error| ImageError::Build(format!("cannot pin the built image: {error}")))?;

        Ok(BuiltImage {
            reference,
            image_id,
            cache_key: key.to_owned(),
            modules: modules.to_vec(),
        })
    }

    fn connection(&self) -> Result<rusqlite::Connection, ImageError> {
        storage::open(&self.data_dir).map_err(|error| ImageError::Database(error.to_string()))
    }

    fn record_building(&self, key: &str, modules: &[String]) -> Result<(), ImageError> {
        let connection = self.connection()?;

        connection
            .execute(
                "INSERT INTO image_specs
                 (cache_key, modules, base_image, state, created_at_unix, updated_at_unix)
                 VALUES (?1, ?2, ?3, 'building', unixepoch(), unixepoch())
                 ON CONFLICT(cache_key) DO UPDATE SET
                    state = 'building', error = NULL, updated_at_unix = unixepoch()",
                params![
                    key,
                    serde_json::to_string(modules).unwrap_or_default(),
                    DEBIAN_BASE
                ],
            )
            .map_err(|error| ImageError::Database(error.to_string()))?;

        Ok(())
    }

    fn record_ready(
        &self,
        key: &str,
        modules: &[String],
        image: &BuiltImage,
    ) -> Result<(), ImageError> {
        let connection = self.connection()?;

        connection
            .execute(
                "UPDATE image_specs SET
                    image_ref = ?2, image_id = ?3, state = 'ready', error = NULL,
                    updated_at_unix = unixepoch()
                 WHERE cache_key = ?1",
                params![key, image.reference, image.image_id],
            )
            .map_err(|error| ImageError::Database(error.to_string()))?;

        let _ = modules;

        Ok(())
    }

    fn record_failed(&self, key: &str, modules: &[String], error: &str) -> Result<(), ImageError> {
        let connection = self.connection()?;

        connection
            .execute(
                "INSERT INTO image_specs
                 (cache_key, modules, base_image, state, error, created_at_unix, updated_at_unix)
                 VALUES (?1, ?2, ?3, 'failed', ?4, unixepoch(), unixepoch())
                 ON CONFLICT(cache_key) DO UPDATE SET
                    state = 'failed', error = excluded.error, updated_at_unix = unixepoch()",
                params![
                    key,
                    serde_json::to_string(modules).unwrap_or_default(),
                    DEBIAN_BASE,
                    error
                ],
            )
            .map_err(|error| ImageError::Database(error.to_string()))?;

        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Render the trusted Dockerfile for a module set.
///
/// `rust` selects the pinned Rust toolchain image; every other module is an
/// apt package installed on the pinned Debian base. `whisper-vad` fails closed
/// because this build has no trusted, checksum-pinned source for it.
pub fn render_dockerfile(recipes: &Manifests, modules: &[String]) -> Result<String, ImageError> {
    let requested: BTreeSet<&str> = modules.iter().map(String::as_str).collect();

    if requested.contains("whisper-vad") {
        return Err(ImageError::Invalid(
            "whisper-vad has no trusted, checksum-pinned source in this build".into(),
        ));
    }

    if requested.contains("playwright") && !requested.contains("nodejs") {
        return Err(ImageError::Invalid("playwright requires nodejs".into()));
    }

    let mut packages: BTreeSet<&str> = BTreeSet::new();

    packages.extend(recipes.base.packages.iter().map(String::as_str));

    for (id, recipe) in [
        ("git", &recipes.git),
        ("cpp", &recipes.cpp),
        ("python", &recipes.python),
        ("ffmpeg", &recipes.ffmpeg),
    ] {
        if requested.contains(id) {
            packages.extend(recipe.packages.iter().map(String::as_str));
        }
    }

    let base = if requested.contains("rust") {
        RUST_BASE
    } else {
        DEBIAN_BASE
    };

    let packages = packages.into_iter().collect::<Vec<_>>().join(" ");

    let mut dockerfile = format!(
        "# Generated from compiled-in trusted recipes; do not edit by hand.\n\
         FROM {base}\n\
         ENV DEBIAN_FRONTEND=noninteractive\n\
         RUN apt-get update \\\n\
          && apt-get install -y --no-install-recommends {packages} \\\n\
          && rm -rf /var/lib/apt/lists/*\n"
    );

    if requested.contains("rust") {
        // Cargo caches live on the workspace cache mount, never in the image.
        dockerfile.push_str(
            "ENV RUSTUP_HOME=/usr/local/rustup \\\n\
             \x20   CARGO_HOME=/usr/local/cargo \\\n\
             \x20   PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\n\
             RUN rustup component add clippy rustfmt \\\n\
             \x20 && cargo --version && rustc --version && cargo clippy --version\n",
        );
    }

    if requested.contains("nodejs") {
        let node = &recipes.nodejs;
        let version = &node.version;
        // Only compiled-in, explicitly checksum-pinned release archives.
        dockerfile.push_str(&format!(
            "RUN set -eu; \\\n\
             \x20   case \"$(dpkg --print-architecture)\" in \\\n\
             \x20     amd64) arch=x64; checksum={x64} ;; \\\n\
             \x20     arm64) arch=arm64; checksum={arm64} ;; \\\n\
             \x20     *) echo 'unsupported Node.js architecture' >&2; exit 1 ;; \\\n\
             \x20   esac; \\\n\
             \x20   archive=node-v{version}-linux-$arch.tar.xz; \\\n\
             \x20   curl --fail --silent --show-error --location --proto '=https' \\\n\
             \x20     https://nodejs.org/dist/v{version}/$archive -o /tmp/$archive; \\\n\
             \x20   echo \"$checksum  /tmp/$archive\" | sha256sum -c -; \\\n\
             \x20   tar -xJf /tmp/$archive -C /usr/local --strip-components=1 --no-same-owner; \\\n\
             \x20   rm /tmp/$archive; \\\n\
             \x20   node --version && npm --version && npx --version\n",
            x64 = node.linux_x64_sha256,
            arm64 = node.linux_arm64_sha256,
        ));
    }

    if requested.contains("playwright") {
        let version = &recipes.playwright.version;
        // npm tarballs and the matching browser archives are pinned
        // independently. Never invoke the unverified browser downloader.
        let package = serde_json::json!({
            "name": "workspace-playwright",
            "version": "1.0.0",
            "private": true,
            "dependencies": {"@playwright/test": version}
        });
        dockerfile.push_str(&format!(
            r#"ENV PLAYWRIGHT_BROWSERS_PATH=/opt/workspace-playwright/browsers
ENV PLAYWRIGHT_SKIP_BROWSER_GC=1
RUN set -eu; mkdir -p /opt/workspace-playwright; \
    cd /opt/workspace-playwright; \
    printf '%s\n' '{package}' > package.json; \
    printf '%s\n' '{lock}' > package-lock.json; \
    npm ci --ignore-scripts --omit=optional --no-audit --no-fund --cache /tmp/workspace-npm; \
    node node_modules/@playwright/test/cli.js install-deps chromium; \
    node node_modules/@playwright/test/cli.js --version; \
    ln -s /opt/workspace-playwright/node_modules/@playwright/test/cli.js /usr/local/bin/playwright; \
    rm -rf /tmp/workspace-npm /var/lib/apt/lists/*
RUN set -eu; \
    case "$(dpkg --print-architecture)" in \
      amd64) arch=linux64; chrome_sha={x64_chrome}; headless_sha={x64_headless}; ffmpeg_sha={x64_ffmpeg}; ffmpeg_file=ffmpeg-linux.zip ;; \
      arm64) arch=linux-arm64; chrome_sha={arm64_chrome}; headless_sha={arm64_headless}; ffmpeg_sha={arm64_ffmpeg}; ffmpeg_file=ffmpeg-linux-arm64.zip ;; \
      *) echo 'unsupported Playwright architecture' >&2; exit 1 ;; \
    esac; \
    fetch_verified() {{ curl --fail --silent --show-error --location --proto '=https' --max-time 300 --max-filesize 536870912 "$1" -o /tmp/pw.zip; printf '%s\n' 'Verifying browser archive checksum'; printf '%s  /tmp/pw.zip\n' "$2" | sha256sum -c -; mkdir -p "$3"; unzip -q /tmp/pw.zip -d "$3"; rm /tmp/pw.zip; }}; \
    cd /opt/workspace-playwright; \
    browser_root=/opt/workspace-playwright/browsers; \
    chrome_dir="$browser_root/chromium-{chromium_revision}"; headless_dir="$browser_root/chromium_headless_shell-{chromium_revision}"; ffmpeg_dir="$browser_root/ffmpeg-{ffmpeg_revision}"; \
    chrome_base=https://storage.googleapis.com/chrome-for-testing-public/{chrome_version}; \
    printf '%s\n' 'Downloading Chromium verified archive'; fetch_verified "$chrome_base/$arch/chrome-$arch.zip" "$chrome_sha" "$chrome_dir"; \
    printf '%s\n' 'Downloading Chromium headless archive'; fetch_verified "$chrome_base/$arch/chrome-headless-shell-$arch.zip" "$headless_sha" "$headless_dir"; \
    printf '%s\n' 'Downloading Chromium ffmpeg archive'; fetch_verified "https://playwright.download.prss.microsoft.com/dbazure/download/playwright/builds/ffmpeg/{ffmpeg_revision}/$ffmpeg_file" "$ffmpeg_sha" "$ffmpeg_dir"; \
    test -x "$chrome_dir/chrome-$arch/chrome"; test -x "$headless_dir/chrome-headless-shell-$arch/chrome-headless-shell"; test -x "$ffmpeg_dir/ffmpeg-linux"; \
    touch "$chrome_dir/INSTALLATION_COMPLETE" "$headless_dir/INSTALLATION_COMPLETE" "$ffmpeg_dir/INSTALLATION_COMPLETE"; \
    node -e 'const fs=require("fs");const {{chromium}}=require("/opt/workspace-playwright/node_modules/playwright");if(!fs.existsSync(chromium.executablePath()))process.exit(1);'
ENV PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1
"#,
            lock = PLAYWRIGHT_LOCK.trim(),
            chrome_version = recipes.playwright.chrome_version,
            chromium_revision = recipes.playwright.chromium_revision,
            ffmpeg_revision = recipes.playwright.ffmpeg_revision,
            x64_chrome = recipes.playwright.linux_x64_chrome_sha256,
            x64_headless = recipes.playwright.linux_x64_headless_sha256,
            x64_ffmpeg = recipes.playwright.linux_x64_ffmpeg_sha256,
            arm64_chrome = recipes.playwright.linux_arm64_chrome_sha256,
            arm64_headless = recipes.playwright.linux_arm64_headless_sha256,
            arm64_ffmpeg = recipes.playwright.linux_arm64_ffmpeg_sha256,
        ));
    }

    // A stable, non-secret user descriptor keeps the image reproducible.
    dockerfile.push_str("ENV LANG=C.UTF-8\n");

    Ok(dockerfile)
}

/// Version list of the modules available in this build.
pub fn module_versions() -> Result<Vec<(String, String)>, ImageError> {
    let recipes: Manifests = toml::from_str(MANIFESTS)
        .map_err(|error| ImageError::Invalid(format!("recipe: {error}")))?;

    Ok(vec![
        ("base".to_owned(), recipes.base.version),
        ("git".to_owned(), recipes.git.version),
        ("cpp".to_owned(), recipes.cpp.version),
        ("python".to_owned(), recipes.python.version),
        ("ffmpeg".to_owned(), recipes.ffmpeg.version),
        ("rust".to_owned(), "1.100.0".to_owned()),
        ("nodejs".to_owned(), recipes.nodejs.version),
        ("playwright".to_owned(), recipes.playwright.version),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipes() -> Manifests {
        toml::from_str(MANIFESTS).unwrap()
    }

    #[test]
    fn dockerfile_only_contains_manifest_packages() {
        let dockerfile =
            render_dockerfile(&recipes(), &["base".to_owned(), "ffmpeg".to_owned()]).unwrap();

        assert!(dockerfile.starts_with("# Generated"));
        assert!(dockerfile.contains(&format!("FROM {DEBIAN_BASE}")));
        assert!(dockerfile.contains("ffmpeg"));
        assert!(!dockerfile.contains("gcc"));
    }

    #[test]
    fn rust_uses_the_pinned_toolchain_image() {
        let dockerfile =
            render_dockerfile(&recipes(), &["base".to_owned(), "rust".to_owned()]).unwrap();

        assert!(dockerfile.contains(&format!("FROM {RUST_BASE}")));
        assert!(dockerfile.contains("cargo clippy --version"));
    }

    #[test]
    fn nodejs_recipe_pins_both_linux_archives() {
        let recipe = recipes();
        let dockerfile =
            render_dockerfile(&recipe, &["base".to_owned(), "nodejs".to_owned()]).unwrap();

        assert!(dockerfile.contains("https://nodejs.org/dist/v24.23.0/"));
        assert!(dockerfile.contains(&recipe.nodejs.linux_x64_sha256));
        assert!(dockerfile.contains(&recipe.nodejs.linux_arm64_sha256));
        assert!(dockerfile.contains("sha256sum -c -"));
        assert!(dockerfile.contains("node --version && npm --version && npx --version"));
        assert!(!dockerfile.contains("playwright"));

        let base = render_dockerfile(&recipe, &["base".to_owned()]).unwrap();
        assert!(!base.contains("nodejs.org"));
    }

    #[test]
    fn playwright_recipe_uses_locked_matching_browser() {
        let recipe = recipes();
        let modules = ["base", "nodejs", "playwright"].map(str::to_owned);
        let dockerfile = render_dockerfile(&recipe, &modules).unwrap();
        assert!(dockerfile.contains("install-deps chromium"));
        assert!(dockerfile.contains(&recipe.playwright.chrome_version));
        assert!(dockerfile.contains(&recipe.playwright.linux_x64_chrome_sha256));
        assert!(dockerfile.contains(&recipe.playwright.linux_arm64_ffmpeg_sha256));
        assert!(dockerfile.contains("sha256sum -c -"));
        assert!(dockerfile.contains("Downloading Chromium verified archive"));
        assert!(dockerfile.contains("Verifying browser archive checksum"));
        assert!(!dockerfile.contains("install --with-deps chromium"));
        assert!(dockerfile.contains("PLAYWRIGHT_BROWSERS_PATH=/opt/workspace-playwright/browsers"));
        assert!(dockerfile.contains("npm ci --ignore-scripts"));
        assert!(dockerfile.contains("sha512-IaYGml/"));
        assert!(dockerfile.contains("1.64.1"));
        assert!(render_dockerfile(&recipe, &["playwright".to_owned()]).is_err());
    }

    #[test]
    fn unsupported_modules_fail_closed() {
        assert!(render_dockerfile(&recipes(), &["whisper-vad".to_owned()]).is_err());
    }

    #[test]
    fn cache_keys_are_canonical_and_stable() {
        let first = ImageBuilder::cache_key(&["base".to_owned(), "ffmpeg".to_owned()]);
        let second = ImageBuilder::cache_key(&["ffmpeg".to_owned(), "base".to_owned()]);

        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        assert_ne!(first, ImageBuilder::cache_key(&["base".to_owned()]));
    }

    #[test]
    fn every_advertised_module_has_a_version() {
        let versions = module_versions().unwrap();

        for id in [
            "base",
            "git",
            "cpp",
            "python",
            "ffmpeg",
            "rust",
            "nodejs",
            "playwright",
        ] {
            assert!(
                versions.iter().any(|(module, _)| module == id),
                "missing {id}"
            );
        }
    }
}
