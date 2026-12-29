//! Shared public package CAS. Never mounted into a workspace or made writable
//! by packages. A single async gate pins a blob during verified transfer and
//! serializes import, quota accounting, metadata publication and GC.
use crate::{AppState, auth_store::SessionInfo};
use axum::{
    Extension, Json,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::Engine;
use futures_util::StreamExt;
use ring::digest::{Context, SHA256, SHA512};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncWriteExt;
use workspace_core::config::DependencyCacheConfig;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    ecosystem: String,
    name: String,
    version: String,
    url: String,
    integrity: String,
    platform: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    package: Package,
    digest: String,
    bytes: u64,
    created_at: u64,
    last_used: u64,
    hits: u64,
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Index {
    entries: BTreeMap<String, Entry>,
    hits: u64,
    misses: u64,
    saved_bytes: u64,
}

pub struct Cache {
    root: PathBuf,
    config: DependencyCacheConfig,
    gate: tokio::sync::Mutex<Index>,
    _instance_lock: fs::File,
    unhealthy: std::sync::atomic::AtomicBool,
}
type Failure = &'static str;
type Result<T> = std::result::Result<T, Failure>;
const CHUNK: u64 = 64 * 1024;
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn hash(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&SHA256, bytes).as_ref())
}
fn safe(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && s != "."
        && s != ".."
}
impl Package {
    fn validate(&self) -> Result<reqwest::Url> {
        if !safe(&self.version, 96) || !safe(&self.platform, 100) || self.url.len() > 1024 {
            return Err("invalid package version, platform or URL");
        }
        let u = reqwest::Url::parse(&self.url).map_err(|_| "invalid package URL")?;
        if u.scheme() != "https"
            || !u.username().is_empty()
            || u.password().is_some()
            || u.query().is_some()
            || u.fragment().is_some()
            || u.port().is_some()
            || u.as_str() != self.url
        {
            return Err("only canonical public HTTPS package URLs are allowed");
        }
        let p = u.path();
        let host = u.host_str().unwrap_or("");
        let valid = match self.ecosystem.as_str() {
            "npm" => {
                let leaf = self.name.rsplit('/').next().unwrap_or("");
                let valid = if let Some(scoped) = self.name.strip_prefix('@') {
                    scoped
                        .split_once('/')
                        .is_some_and(|(scope, leaf)| safe(scope, 100) && safe(leaf, 100))
                } else {
                    safe(&self.name, 100)
                };
                valid
                    && host == "registry.npmjs.org"
                    && p == format!("/{}/-/{}-{}.tgz", self.name, leaf, self.version)
                    && self.platform == "any"
            }
            "cargo" => {
                safe(&self.name, 100)
                    && host == "static.crates.io"
                    && p == format!("/crates/{}/{}-{}.crate", self.name, self.name, self.version)
                    && self.platform == "any"
            }
            "pip" => {
                let segments: Vec<_> = p.split('/').collect();
                let file = segments.last().copied().unwrap_or("");
                let mut normalized = self.name.to_ascii_lowercase();
                normalized = normalized.replace(['-', '.'], "_");
                let prefix = format!("{}-{}-", normalized, self.version);
                let tags = file
                    .strip_prefix(&prefix)
                    .and_then(|v| v.strip_suffix(".whl"));
                // Wheels only. Neither fetching nor installing source distributions
                // may silently execute a build backend.
                safe(&self.name, 100)
                    && host == "files.pythonhosted.org"
                    && segments.len() == 6
                    && segments[1] == "packages"
                    && segments[2..5]
                        .iter()
                        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    && safe(file, 240)
                    && tags.is_some_and(|x| x == self.platform)
            }
            _ => false,
        };
        if !valid {
            return Err("package source or platform is not an allowed public registry artifact");
        }
        self.checksum()?;
        Ok(u)
    }
    fn checksum(&self) -> Result<(&'static ring::digest::Algorithm, Vec<u8>)> {
        if let Some(h) = self.integrity.strip_prefix("sha256:") {
            if h.len() != 64
                || !h
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err("invalid SHA-256");
            }
            let bytes = (0..64)
                .step_by(2)
                .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
                .collect();
            Ok((&SHA256, bytes))
        } else if self.ecosystem == "npm" && self.integrity.starts_with("sha512-") {
            let h = base64::engine::general_purpose::STANDARD
                .decode(&self.integrity[7..])
                .map_err(|_| "invalid SRI")?;
            if h.len() != 64 {
                return Err("invalid SRI length");
            }
            Ok((&SHA512, h))
        } else {
            Err("expected exact sha256:<hex>, or npm sha512-<base64> from lockfile")
        }
    }
    fn key(&self) -> String {
        hash(&serde_json::to_vec(self).expect("package serialization"))
    }
}
fn verify(path: &Path, p: &Package) -> Result<(String, u64)> {
    let (algo, expected) = p.checksum()?;
    let mut sha = Context::new(&SHA256);
    let mut check = Context::new(algo);
    let mut file = fs::File::open(path).map_err(|_| "blob unavailable")?;
    let mut buf = [0u8; CHUNK as usize];
    let mut bytes = 0;
    loop {
        let n = file.read(&mut buf).map_err(|_| "blob read failed")?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
        check.update(&buf[..n]);
        bytes += n as u64;
    }
    if check.finish().as_ref() != expected {
        return Err("package integrity mismatch");
    }
    Ok((hex(sha.finish().as_ref()), bytes))
}
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(|_| "cache directory sync failed")?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
async fn verify_async(path: PathBuf, p: Package) -> Result<(String, u64)> {
    tokio::task::spawn_blocking(move || verify(&path, &p))
        .await
        .map_err(|_| "verification interrupted")?
}
fn save(root: &Path, index: &Index) -> Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(root).map_err(|_| "cache index write failed")?;
    serde_json::to_writer(&mut f, index).map_err(|_| "cache index write failed")?;
    f.as_file()
        .sync_all()
        .map_err(|_| "cache index sync failed")?;
    f.persist(root.join("index.json"))
        .map_err(|_| "cache index replacement failed")?;
    sync_dir(root)
}
fn physical(index: &Index) -> u64 {
    let mut seen = BTreeSet::new();
    index
        .entries
        .values()
        .filter(|e| seen.insert(&e.digest))
        .map(|e| e.bytes)
        .sum()
}
impl Cache {
    pub fn open(root: PathBuf, config: DependencyCacheConfig) -> Result<Self> {
        if config.max_mib == 0
            || config.max_mib > 1_048_576
            || config.max_entries == 0
            || config.max_entries > 100_000
            || config.ttl_seconds == 0
        {
            return Err("invalid dependency cache quota");
        }
        fs::create_dir_all(root.join("blobs")).map_err(|_| "cache directory unavailable")?;
        fs::create_dir_all(root.join("staging"))
            .map_err(|_| "cache staging journal unavailable")?;
        let instance_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("instance.lock"))
            .map_err(|_| "cache lock unavailable")?;
        instance_lock
            .try_lock()
            .map_err(|_| "cache is open by another server")?;
        let mut i = match fs::File::open(root.join("index.json")) {
            Ok(f) => serde_json::from_reader(f).map_err(|_| "cache index invalid")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Index::default(),
            Err(_) => return Err("cache index unavailable"),
        };
        // Stale temps and publication orphans are private cache files, never
        // arbitrary workspace paths. Revalidate metadata and physical lengths.
        i.entries.retain(|key, e| {
            e.package.validate().is_ok()
                && key == &e.package.key()
                && e.digest.len() == 64
                && e.digest
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && fs::metadata(root.join("blobs").join(&e.digest))
                    .is_ok_and(|m| m.is_file() && m.len() == e.bytes)
        });
        save(&root, &i)?;
        let live: BTreeSet<_> = i.entries.values().map(|e| e.digest.as_str()).collect();
        for f in fs::read_dir(root.join("blobs")).map_err(|_| "cache recovery failed")? {
            let f = f.map_err(|_| "cache recovery failed")?;
            if !live.contains(f.file_name().to_string_lossy().as_ref()) {
                fs::remove_file(f.path()).map_err(|_| "orphan cleanup failed")?;
            }
        }
        Ok(Self {
            root,
            config,
            gate: tokio::sync::Mutex::new(i),
            _instance_lock: instance_lock,
            unhealthy: std::sync::atomic::AtomicBool::new(false),
        })
    }
    fn ensure_healthy(&self) -> Result<()> {
        if self.unhealthy.load(std::sync::atomic::Ordering::Acquire) {
            Err("cache index unavailable; restart required")
        } else {
            Ok(())
        }
    }
    fn persist_index(&self, current: &mut Index, next: Index) -> Result<()> {
        if let Err(error) = save(&self.root, &next) {
            // A directory fsync can fail after rename. Read the actual committed
            // file before determining orphan status. If it cannot be read,
            // freeze this cache instead of exposing or deleting uncertain data.
            match fs::File::open(self.root.join("index.json"))
                .ok()
                .and_then(|f| serde_json::from_reader(f).ok())
            {
                Some(persisted) => *current = persisted,
                None => self
                    .unhealthy
                    .store(true, std::sync::atomic::Ordering::Release),
            }
            return Err(error);
        }
        *current = next;
        Ok(())
    }
    fn disk_bytes(&self) -> Result<u64> {
        fs::read_dir(self.root.join("blobs"))
            .map_err(|_| "cache capacity unavailable")?
            .try_fold(0u64, |sum, file| {
                let len = file
                    .and_then(|f| f.metadata())
                    .map_err(|_| "cache capacity unavailable")?
                    .len();
                sum.checked_add(len).ok_or("cache capacity overflow")
            })
    }
    fn remaining(&self) -> u64 {
        self.disk_bytes()
            .map_or(0, |n| (self.config.max_mib * 1024 * 1024).saturating_sub(n))
    }
    // Called only under the mutation gate. No reader or transfer retains
    // a file handle across this operation.
    fn trim_orphans(&self, index: &Index) -> Result<()> {
        self.ensure_healthy()?;
        sync_dir(&self.root)?;
        let live: BTreeSet<_> = index.entries.values().map(|e| e.digest.as_str()).collect();
        let blob = self.root.join("blobs");
        for file in fs::read_dir(&blob).map_err(|_| "orphan scan failed")? {
            let file = file.map_err(|_| "orphan scan failed")?;
            if !live.contains(file.file_name().to_string_lossy().as_ref()) {
                fs::remove_file(file.path()).map_err(|_| "orphan cleanup failed")?;
            }
        }
        sync_dir(&blob)
    }
    fn audit(
        &self,
        actor: &str,
        action: &str,
        target: Option<&str>,
        outcome: &str,
        detail: Value,
    ) -> Result<()> {
        let data_dir = self
            .root
            .parent()
            .ok_or("cache audit storage unavailable")?;
        let db = crate::storage::open(data_dir).map_err(|_| "cache audit storage unavailable")?;
        db.execute("INSERT INTO audit_events (at_unix,actor,action,target,outcome,detail) VALUES (unixepoch(),?1,?2,?3,?4,?5)",
            rusqlite::params![actor,action,target,outcome,detail.to_string()])
            .map_err(|_|"cache audit write failed")?;
        Ok(())
    }
    fn remove_corrupt(&self, index: &mut Index, key: &str, actor: &str) -> Result<()> {
        let Some(e) = index.entries.get(key) else {
            return Ok(());
        };
        let digest = e.digest.clone();
        let mut next = index.clone();
        // All aliases for this digest are invalid when its stored contents
        // cannot be authenticated. Never return another alias of bad bytes.
        next.entries.retain(|_, entry| entry.digest != digest);
        self.audit(
            actor,
            "dependency_cache.corrupt",
            Some(&digest),
            "started",
            json!({"entries":index.entries.len()-next.entries.len()}),
        )?;
        self.persist_index(index, next)?;
        self.trim_orphans(index)?;
        self.audit(
            actor,
            "dependency_cache.corrupt",
            Some(&digest),
            "ok",
            json!({}),
        )
    }
    pub async fn stats(&self) -> Result<Value> {
        self.ensure_healthy()?;
        let i = self
            .gate
            .try_lock()
            .map_err(|_| "cache operation busy; retry")?;
        let breakdown=["npm","cargo","pip"].map(|kind|json!({"ecosystem":kind,"entries":i.entries.values().filter(|e|e.package.ecosystem==kind).count()}));
        Ok(
            json!({"bytes":self.disk_bytes()?,"indexed_bytes":physical(&i),"limit_bytes":self.config.max_mib*1024*1024,"entries":i.entries.len(),"max_entries":self.config.max_entries,"ttl_seconds":self.config.ttl_seconds,"hits":i.hits,"misses":i.misses,"saved_bytes":i.saved_bytes,"by_ecosystem":breakdown}),
        )
    }
    pub async fn list(&self, filter: Filter) -> Result<Value> {
        self.ensure_healthy()?;
        let filter = filter.normalized()?;
        let i = self
            .gate
            .try_lock()
            .map_err(|_| "cache operation busy; retry")?;
        let mut rows: Vec<_> = i
            .entries
            .iter()
            .filter(|(k, e)| filter.matches(k, e, self.config.ttl_seconds))
            .collect();
        rows.sort_by(|(ka, a), (kb, b)| {
            match filter.sort.as_deref() {
                Some("size") => b.bytes.cmp(&a.bytes),
                _ => b.last_used.cmp(&a.last_used),
            }
            .then(ka.cmp(kb))
        });
        let total = rows.len();
        let selected=rows.into_iter().skip(filter.offset.unwrap_or(0)).take(filter.limit.unwrap_or(50).clamp(1,100)).map(|(id,e)|json!({"id":id,"name":e.package.name,"version":e.package.version,"ecosystem":e.package.ecosystem,"source":reqwest::Url::parse(&e.package.url).ok().and_then(|u|u.host_str().map(str::to_owned)),"platform":e.package.platform,"bytes":e.bytes,"created_at":e.created_at,"last_used":e.last_used,"hits":e.hits,"verification":"verified_on_last_import"})).collect::<Vec<_>>();
        Ok(json!({"items":selected,"total":total}))
    }
    pub async fn contains(&self, p: &Package) -> Result<Value> {
        self.ensure_healthy()?;
        p.validate()?;
        let i = self
            .gate
            .try_lock()
            .map_err(|_| "cache operation busy; retry")?;
        let present = if let Some(e) = i.entries.get(&p.key()) {
            verify_async(self.root.join("blobs").join(&e.digest), p.clone())
                .await
                .is_ok_and(|(d, n)| d == e.digest && n == e.bytes)
        } else {
            false
        };
        Ok(json!({"present":present}))
    }
    pub async fn prepare(
        &self,
        state: &crate::mcp::GatewayServices,
        user: &str,
        workspace: &str,
        destination: &str,
        p: Package,
    ) -> Result<Value> {
        self.ensure_healthy()?;
        let url = p.validate()?;
        let files = state.files.as_ref().ok_or("file service unavailable")?;
        let host = state.runtime.host().ok_or("runtime unavailable")?;
        let downloader = state.downloader.as_ref().ok_or("downloader unavailable")?;
        if !downloader.package_host_allowed(url.host_str().unwrap_or("")) {
            return Err("package host not allowlisted");
        }
        files
            .list(user, workspace, "", 0, 1)
            .await
            .map_err(|_| "workspace unavailable or access denied")?;
        let mut i = self
            .gate
            .try_lock()
            .map_err(|_| "cache operation busy; retry")?;
        let key = p.key();
        let at = now();
        let blob = self.root.join("blobs");
        let hit = if let Some(e) = i.entries.get(&key) {
            verify_async(blob.join(&e.digest), p.clone())
                .await
                .is_ok_and(|(d, n)| d == e.digest && n == e.bytes)
        } else {
            false
        };
        self.audit(
            user,
            "dependency_cache.prepare",
            Some(&key),
            "started",
            json!({"cache_hit":hit}),
        )?;
        if !hit {
            self.remove_corrupt(&mut i, &key, user)?;
            self.trim_orphans(&i)?;
        }
        // TTL collection only on misses; policy-configured expiration is
        // performed under the same pinning gate as imports and manual GC.
        if !hit {
            let expired: Vec<_> = i
                .entries
                .iter()
                .filter(|(k, e)| {
                    *k != &key && at.saturating_sub(e.last_used) >= self.config.ttl_seconds
                })
                .map(|(k, _)| k.clone())
                .collect();
            if !expired.is_empty() {
                let mut next = i.clone();
                let mut digests = BTreeSet::new();
                let count = expired.len();
                self.audit(
                    user,
                    "dependency_cache.ttl_gc",
                    None,
                    "started",
                    json!({"entries":count}),
                )?;
                for id in expired {
                    if let Some(e) = next.entries.remove(&id) {
                        digests.insert(e.digest);
                    }
                }
                for e in next.entries.values() {
                    digests.remove(&e.digest);
                }
                self.persist_index(&mut i, next)?;
                let mut failures = 0;
                for d in digests {
                    if fs::remove_file(blob.join(d)).is_err() {
                        failures += 1;
                    }
                }
                self.audit(
                    user,
                    "dependency_cache.ttl_gc",
                    None,
                    if failures == 0 { "ok" } else { "partial" },
                    json!({"entries":count,"failed_blobs":failures}),
                )?;
            }
        }
        let mut candidate = i.clone();
        if !hit {
            if !i.entries.contains_key(&key) && i.entries.len() >= self.config.max_entries as usize
            {
                return Err("cache entry quota reached");
            }
            let limit = self.remaining().min(files.max_import_bytes());
            if limit == 0 {
                return Err("cache byte quota reached");
            }
            let mut tmp =
                tempfile::NamedTempFile::new_in(&blob).map_err(|_| "cache staging failed")?;
            let response = downloader
                .public_package_response(url.as_str())
                .await
                .map_err(|_| "public package download denied or failed")?;
            if response.content_length().is_some_and(|n| n > limit) {
                return Err("cache download exceeds quota");
            }
            let mut stream = response.bytes_stream();
            let mut size = 0u64;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| "package download interrupted")?;
                size = size
                    .checked_add(chunk.len() as u64)
                    .ok_or("package too large")?;
                if size > limit {
                    return Err("cache download exceeds quota");
                }
                tmp.write_all(&chunk).map_err(|_| "cache storage full")?;
            }
            tmp.as_file().sync_all().map_err(|_| "blob sync failed")?;
            let (digest, bytes) = verify_async(tmp.path().to_owned(), p.clone()).await?;
            let target = blob.join(&digest);
            if target.exists()
                && verify_async(target.clone(), p.clone())
                    .await
                    .is_ok_and(|(d, n)| d == digest && n == bytes)
            {
            } else {
                tmp.persist(&target)
                    .map_err(|_| "verified blob publication failed")?;
            }
            sync_dir(&blob)?;
            candidate.entries.insert(
                key.clone(),
                Entry {
                    package: p.clone(),
                    digest,
                    bytes,
                    created_at: at,
                    last_used: at,
                    hits: 0,
                },
            );
            candidate.misses = candidate.misses.saturating_add(1);
        }
        let e = candidate
            .entries
            .get_mut(&key)
            .ok_or("missing cache index entry")?;
        e.last_used = at;
        if hit {
            e.hits += 1
        }
        let entry = e.clone();
        if hit {
            candidate.hits = candidate.hits.saturating_add(1);
            candidate.saved_bytes = candidate.saved_bytes.saturating_add(entry.bytes);
        }
        if let Err(e) = self.persist_index(&mut i, candidate) {
            self.trim_orphans(&i)?;
            return Err(e);
        }
        // Staging stays outside the workspace; the helper copies a regular
        // file into only the authorized workspace, never mounts our CAS.
        // A durable journal names only our own random staging objects. A
        // cancelled request or server restart leaves an entry for next import.
        let journal = self.root.join("staging");
        for pending in fs::read_dir(&journal).map_err(|_| "cache staging journal unavailable")? {
            let pending = pending.map_err(|_| "cache staging journal unavailable")?;
            let name = pending.file_name().to_string_lossy().into_owned();
            if files.discard_staged(&name).await.is_ok() {
                fs::remove_file(pending.path()).map_err(|_| "staging journal cleanup failed")?;
            } else {
                return Err("previous cache staging cleanup pending");
            }
        }
        let staging = files.staging_name();
        let target = files
            .staging_path(&staging)
            .map_err(|_| "staging path unavailable")?;
        let staging_record = journal.join(&staging);
        fs::File::create(&staging_record)
            .and_then(|f| f.sync_all())
            .map_err(|_| "staging journal write failed")?;
        sync_dir(&journal)?;
        let mut child = host
            .stream_stdin_command("/usr/bin/tee", &[target])
            .map_err(|_| "runtime unavailable")?
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "staging transfer failed")?;
        let copy=tokio::time::timeout(std::time::Duration::from_secs(180),async{
            let mut input=tokio::fs::File::open(blob.join(&entry.digest)).await.map_err(|_|"blob unavailable")?;
            let mut stdin=child.stdin.take().ok_or("staging pipe unavailable")?;
            tokio::io::copy(&mut input,&mut stdin).await.map_err(|_|"staging transfer failed")?;
            stdin.shutdown().await.map_err(|_|"staging transfer failed")?;
            drop(stdin);
            if !child.wait().await.map_err(|_|"staging transfer failed")?.success(){return Err("staging transfer failed")}
            let result=files.import_staged_verified(user,workspace,&staging,destination,false,Some(entry.digest.clone())).await.map_err(|_|"workspace import failed")?;
            if result.sha256!=entry.digest{return Err("workspace copy integrity failed")}
            Ok(json!({"path":result.path,"sha256":entry.digest,"bytes":entry.bytes,"cache_hit":hit,"package":entry.package}))
        }).await.unwrap_or(Err("workspace transfer timed out"));
        // Ensure tee exited before deleting staging on timeout.
        let _ = child.kill().await;
        if files.discard_staged(&staging).await.is_ok() {
            let _ = fs::remove_file(staging_record);
        }
        self.audit(
            user,
            "dependency_cache.prepare",
            Some(&key),
            if copy.is_ok() { "ok" } else { "failed" },
            json!({"cache_hit":hit,"bytes":entry.bytes}),
        )?;
        copy
    }
    pub async fn cleanup(
        &self,
        filter: Filter,
        confirm: Option<String>,
        actor: &str,
    ) -> Result<Value> {
        self.ensure_healthy()?;
        // try_lock avoids deleting or delaying any object pinned by an ongoing
        // transfer; an operator must preview again once that operation ends.
        let mut i = self
            .gate
            .try_lock()
            .map_err(|_| "active cache operation: cleanup deferred")?;
        let filter = filter.normalized()?;
        let ids: Vec<_> = i
            .entries
            .iter()
            .filter(|(k, e)| filter.matches(k, e, self.config.ttl_seconds))
            .map(|(k, _)| k.clone())
            .collect();
        let candidates: BTreeSet<_> = ids.iter().cloned().collect();
        let kept: BTreeSet<_> = i
            .entries
            .iter()
            .filter(|(k, _)| !candidates.contains(*k))
            .map(|(_, e)| &e.digest)
            .collect();
        let mut free = BTreeMap::new();
        for id in &ids {
            let e = &i.entries[id];
            if !kept.contains(&e.digest) {
                free.insert(
                    e.digest.clone(),
                    fs::metadata(self.root.join("blobs").join(&e.digest)).map_or(0, |m| m.len()),
                );
            }
        }
        let signature = hash(
            &serde_json::to_vec(&(actor, &ids, &free, &i.entries))
                .map_err(|_| "cache preview failed")?,
        );
        if confirm.is_none() {
            return Ok(
                json!({"confirmation":signature,"entries":ids.len(),"bytes":free.values().sum::<u64>(),"active_operation":false}),
            );
        }
        if confirm.as_deref() != Some(&signature) {
            return Err("cache changed: preview again");
        }
        self.audit(
            actor,
            "dependency_cache.cleanup",
            Some(&signature),
            "started",
            json!({"entries":ids.len(),"estimated_bytes":free.values().sum::<u64>()}),
        )?;
        let mut next = i.clone();
        for id in &ids {
            next.entries.remove(id);
        }
        self.persist_index(&mut i, next)?;
        let mut removed = 0;
        let mut failures = 0;
        for (digest, bytes) in free {
            match fs::remove_file(self.root.join("blobs").join(digest)) {
                Ok(()) => removed += bytes,
                Err(_) => failures += 1,
            }
        }
        self.audit(
            actor,
            "dependency_cache.cleanup",
            Some(&signature),
            if failures == 0 { "ok" } else { "partial" },
            json!({"entries":ids.len(),"released_bytes":removed,"failed_blobs":failures}),
        )?;
        Ok(json!({"removed_entries":ids.len(),"released_bytes":removed,"failed_blobs":failures}))
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    ecosystem: Option<String>,
    q: Option<String>,
    id: Option<String>,
    stale: Option<bool>,
    sort: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}
impl Filter {
    fn normalized(mut self) -> Result<Self> {
        if self.q.as_ref().is_some_and(|q| q.len() > 256)
            || self.id.as_ref().is_some_and(|s| s.len() > 64)
            || self
                .ecosystem
                .as_ref()
                .is_some_and(|s| !matches!(s.as_str(), "npm" | "cargo" | "pip"))
            || self
                .sort
                .as_ref()
                .is_some_and(|s| !matches!(s.as_str(), "size" | "recent"))
        {
            return Err("invalid cache filter");
        }
        self.q = self.q.map(|q| q.to_lowercase());
        Ok(self)
    }
    fn matches(&self, id: &str, e: &Entry, ttl: u64) -> bool {
        self.ecosystem
            .as_ref()
            .is_none_or(|v| v == &e.package.ecosystem)
            && self.id.as_ref().is_none_or(|v| v == id)
            && self.q.as_ref().is_none_or(|q| {
                format!("{} {}", e.package.name, e.package.version)
                    .to_lowercase()
                    .contains(q)
            })
            && (self.stale != Some(true) || now().saturating_sub(e.last_used) >= ttl)
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cleanup {
    filter: Filter,
    confirmation: Option<String>,
}
/// Keep the HTTP error compact until Axum materializes the response.
pub struct CacheHttpError {
    status: StatusCode,
    message: Option<Failure>,
}
impl From<StatusCode> for CacheHttpError {
    fn from(status: StatusCode) -> Self {
        Self {
            status,
            message: None,
        }
    }
}
impl IntoResponse for CacheHttpError {
    fn into_response(self) -> Response {
        match self.message {
            Some(message) => (
                self.status,
                Json(json!({"error":"dependency_cache","message":message})),
            )
                .into_response(),
            None => self.status.into_response(),
        }
    }
}
fn error(e: Failure) -> CacheHttpError {
    CacheHttpError {
        status: StatusCode::CONFLICT,
        message: Some(e),
    }
}
fn access(
    session: Option<Extension<Arc<SessionInfo>>>,
    admin: bool,
) -> std::result::Result<Arc<SessionInfo>, CacheHttpError> {
    let s = session
        .map(|Extension(s)| s)
        .ok_or_else(|| CacheHttpError::from(StatusCode::UNAUTHORIZED))?;
    if !s.user.is_enabled || (admin && s.user.role != "admin") {
        return Err(StatusCode::FORBIDDEN.into());
    }
    Ok(s)
}
fn cache(s: &AppState) -> std::result::Result<&Cache, CacheHttpError> {
    s.dependency_cache
        .as_deref()
        .ok_or_else(|| CacheHttpError::from(StatusCode::SERVICE_UNAVAILABLE))
}
pub async fn stats(
    State(s): State<AppState>,
    session: Option<Extension<Arc<SessionInfo>>>,
) -> std::result::Result<Json<Value>, CacheHttpError> {
    access(session, false)?;
    cache(&s)?.stats().await.map(Json).map_err(error)
}
pub async fn list(
    State(s): State<AppState>,
    session: Option<Extension<Arc<SessionInfo>>>,
    Query(filter): Query<Filter>,
) -> std::result::Result<Json<Value>, CacheHttpError> {
    access(session, false)?;
    cache(&s)?.list(filter).await.map(Json).map_err(error)
}
pub async fn cleanup(
    State(s): State<AppState>,
    session: Option<Extension<Arc<SessionInfo>>>,
    Json(body): Json<Cleanup>,
) -> std::result::Result<Json<Value>, CacheHttpError> {
    let actor = access(session, true)?;
    cache(&s)?
        .cleanup(body.filter, body.confirmation, &actor.user.id)
        .await
        .map(Json)
        .map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn npm(version: &str, bytes: &[u8]) -> Package {
        Package {
            ecosystem: "npm".into(),
            name: "fixture".into(),
            version: version.into(),
            url: format!("https://registry.npmjs.org/fixture/-/fixture-{version}.tgz"),
            integrity: format!(
                "sha512-{}",
                base64::engine::general_purpose::STANDARD
                    .encode(ring::digest::digest(&SHA512, bytes).as_ref())
            ),
            platform: "any".into(),
        }
    }
    #[test]
    fn registry_namespace_and_checksum_are_strict() {
        let p = npm("1.0.0", b"fixture");
        assert!(p.validate().is_ok());
        for url in [
            "https://private.example/fixture/-/fixture-1.0.0.tgz",
            "https://registry.npmjs.org/fixture/-/fixture-1.0.0.tgz?secret=x",
            "https://registry.npmjs.org/other/-/other-1.0.0.tgz",
        ] {
            let mut bad = p.clone();
            bad.url = url.into();
            assert!(bad.validate().is_err());
        }
        let cargo = Package {
            ecosystem: "cargo".into(),
            name: "fixture".into(),
            version: "1.0.0".into(),
            url: "https://static.crates.io/crates/fixture/fixture-1.0.0.crate".into(),
            integrity: format!("sha256:{}", hash(b"fixture")),
            platform: "any".into(),
        };
        let pip = Package {
            ecosystem: "pip".into(),
            name: "fixture".into(),
            version: "1.0.0".into(),
            url:
                "https://files.pythonhosted.org/packages/aa/bb/1234/fixture-1.0.0-py3-none-any.whl"
                    .into(),
            integrity: cargo.integrity.clone(),
            platform: "py3-none-any".into(),
        };
        assert!(cargo.validate().is_ok() && pip.validate().is_ok());
        let mut incompatible = pip.clone();
        incompatible.platform = "cp310-cp310-win_amd64".into();
        assert!(incompatible.validate().is_err());
    }
    #[test]
    fn filter_normalizes_once_and_rejects_excessive_utf8_bytes() {
        let f = Filter {
            q: Some("FIXTURE".into()),
            ..Default::default()
        }
        .normalized()
        .unwrap();
        assert_eq!(f.q.as_deref(), Some("fixture"));
        assert!(
            Filter {
                q: Some("я".repeat(129)),
                ..Default::default()
            }
            .normalized()
            .is_err()
        );
    }
    #[tokio::test]
    async fn corrupt_full_quota_and_orphan_are_reclaimed_before_refetch() {
        let dir = tempfile::tempdir().unwrap();
        crate::storage::initialize(dir.path()).unwrap();
        let cache = Cache::open(
            dir.path().join("dependency-cache"),
            DependencyCacheConfig {
                max_mib: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let payload = vec![42u8; 1024 * 1024];
        let digest = hash(&payload);
        let a = npm("1.0.0", &payload);
        let b = npm("1.0.1", &payload);
        let blob = cache.root.join("blobs").join(&digest);
        fs::write(&blob, vec![0u8; payload.len()]).unwrap(); // full quota, corrupt same length
        let mut i = cache.gate.lock().await;
        for package in [a.clone(), b] {
            i.entries.insert(
                package.key(),
                Entry {
                    package,
                    digest: digest.clone(),
                    bytes: payload.len() as u64,
                    created_at: now(),
                    last_used: now(),
                    hits: 0,
                },
            );
        }
        save(&cache.root, &i).unwrap();
        assert_eq!(cache.remaining(), 0);
        cache.remove_corrupt(&mut i, &a.key(), "owner").unwrap();
        assert!(i.entries.is_empty() && !blob.exists());
        assert_eq!(cache.remaining(), payload.len() as u64);
        fs::write(cache.root.join("blobs").join("orphan"), &payload).unwrap();
        assert_eq!(cache.remaining(), 0);
        cache.trim_orphans(&i).unwrap();
        assert_eq!(cache.remaining(), payload.len() as u64);
        drop(i);
        let disk = cache.stats().await.unwrap();
        assert_eq!(disk["bytes"], 0);
        assert_eq!(disk["indexed_bytes"], 0);
    }
    #[tokio::test]
    async fn dedup_cleanup_preview_pin_restart_and_corruption() {
        let dir = tempfile::tempdir().unwrap();
        crate::storage::initialize(dir.path()).unwrap();
        let cache_root = dir.path().join("dependency-cache");
        let cache = Cache::open(cache_root.clone(), DependencyCacheConfig::default()).unwrap();
        assert!(Cache::open(cache_root.clone(), DependencyCacheConfig::default()).is_err());
        let content = b"fixture";
        let digest = hash(content);
        fs::write(cache_root.join("blobs").join(&digest), content).unwrap();
        let a = npm("1.0.0", content);
        let b = npm("1.0.1", content);
        let mut index = cache.gate.lock().await;
        for p in [a.clone(), b.clone()] {
            index.entries.insert(
                p.key(),
                Entry {
                    package: p,
                    digest: digest.clone(),
                    bytes: 7,
                    created_at: now(),
                    last_used: now(),
                    hits: 0,
                },
            );
        }
        assert_eq!(physical(&index), 7);
        assert!(cache.stats().await.is_err());
        assert!(cache.list(Filter::default()).await.is_err());
        assert!(cache.contains(&a).await.is_err());
        save(&cache.root, &index).unwrap();
        assert!(
            cache
                .cleanup(Filter::default(), None, "owner")
                .await
                .is_err()
        );
        drop(index);
        assert_eq!(cache.contains(&a).await.unwrap()["present"], true);
        let filter = Filter {
            id: Some(a.key()),
            ..Default::default()
        };
        let preview = cache.cleanup(filter, None, "owner").await.unwrap();
        assert_eq!(preview["bytes"], 0);
        let confirm = preview["confirmation"].as_str().unwrap().to_string();
        assert!(
            cache
                .cleanup(
                    Filter {
                        id: Some(a.key()),
                        ..Default::default()
                    },
                    Some(confirm.clone()),
                    "other"
                )
                .await
                .is_err()
        );
        let done = cache
            .cleanup(
                Filter {
                    id: Some(a.key()),
                    ..Default::default()
                },
                Some(confirm),
                "owner",
            )
            .await
            .unwrap();
        assert_eq!(done["released_bytes"], 0);
        drop(cache);
        let cache = Cache::open(cache_root.clone(), DependencyCacheConfig::default()).unwrap();
        assert_eq!(cache.contains(&b).await.unwrap()["present"], true);
        fs::write(cache.root.join("blobs").join(&digest), b"badbody").unwrap();
        assert_eq!(cache.contains(&b).await.unwrap()["present"], false);
        let preview = cache
            .cleanup(Filter::default(), None, "owner")
            .await
            .unwrap();
        let result = cache
            .cleanup(
                Filter::default(),
                Some(preview["confirmation"].as_str().unwrap().to_string()),
                "owner",
            )
            .await
            .unwrap();
        assert_eq!(result["released_bytes"], 7);
        assert!(!cache.root.join("blobs").join(digest).exists());
        let db = crate::storage::open(dir.path()).unwrap();
        let count:i64=db.query_row("SELECT count(*) FROM audit_events WHERE action='dependency_cache.cleanup' AND outcome='ok'",[],|r|r.get(0)).unwrap();
        assert_eq!(count, 2);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareRequest {
    workspace_id: String,
    path: String,
    package: Package,
}

pub async fn check(
    State(s): State<AppState>,
    session: Option<Extension<Arc<SessionInfo>>>,
    Json(package): Json<Package>,
) -> std::result::Result<Json<Value>, CacheHttpError> {
    access(session, false)?;
    cache(&s)?.contains(&package).await.map(Json).map_err(error)
}

pub async fn prepare(
    State(s): State<AppState>,
    session: Option<Extension<Arc<SessionInfo>>>,
    Json(body): Json<PrepareRequest>,
) -> std::result::Result<Json<Value>, CacheHttpError> {
    let caller = access(session, false)?;
    cache(&s)?
        .prepare(
            &s.mcp_services(),
            &caller.user.id,
            &body.workspace_id,
            &body.path,
            body.package,
        )
        .await
        .map(Json)
        .map_err(error)
}
