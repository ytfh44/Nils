//! Nils virtual filesystem: one address space over local, memory, help, and remote resources.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backing {
    File,
    Virtual,
    Remote,
    Device,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Workspace,
    Sandbox,
    Coordination,
}

/// How a session's namespace is served (D10, wired at runtime by D18).
///
/// `Fuse` projects the [`MountTable`] through FUSE at the session's `ns/`
/// mountpoint; `Vfs` is the degraded fallback where tools address the
/// [`MountTable`] directly and the shell keeps the host workspace behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Fuse,
    Vfs,
}

impl Mode {
    /// The lowercase wire name used by clients and reports ("fuse"/"vfs").
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fuse => "fuse",
            Self::Vfs => "vfs",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spec {
    pub backing: Backing,
    pub immutable: bool,
    pub scope: Scope,
    pub policy: Policy,
}

pub type SchemeSpec = Spec;

impl From<Policy> for Spec {
    fn from(policy: Policy) -> Self {
        Self {
            backing: Backing::File,
            immutable: false,
            scope: Scope::Workspace,
            policy,
        }
    }
}

impl Default for Spec {
    fn default() -> Self {
        Self {
            backing: Backing::File,
            immutable: false,
            scope: Scope::Workspace,
            policy: Policy::ReadWrite,
        }
    }
}

impl Spec {
    pub fn is_read_only(&self) -> bool {
        self.immutable || self.policy == Policy::ReadOnly
    }

    pub fn is_read_write(&self) -> bool {
        self.policy == Policy::ReadWrite && !self.immutable
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
}

#[derive(Debug, Clone)]
pub struct ReadResult {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WriteResult {
    pub bytes: usize,
    pub version: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Stat {
    pub kind: EntryKind,
    pub size: u64,
    pub version: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum VfsError {
    #[error("unknown scheme: {scheme}")]
    UnknownScheme { scheme: String, known: Vec<String> },
    #[error("path escapes the mount: {path}")]
    Escape { path: String },
    #[error("read-only mount: {path}")]
    ReadOnly { path: String },
    #[error("not found: {path}")]
    NotFound { path: String },
    #[error("not a directory: {path}")]
    NotDirectory { path: String },
    /// A payload or argument was well-formed at the type level but not at
    /// the value level (for example a malformed `/proc/exec` launch
    /// spec). The message carries the detail and, at the tool layer, the
    /// next step (0002 rule 7); the FUSE layer maps it to EINVAL because
    /// the kernel has no message channel.
    #[error("invalid input for {path}: {message}")]
    InvalidInput { path: String, message: String },
    #[error("io error: {0}")]
    Io(String),
}

impl From<std::io::Error> for VfsError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct Location {
    pub scheme: String,
    pub path: String,
}

impl Location {
    pub fn parse(raw: &str, known: &[&str]) -> Result<Self, VfsError> {
        let Some((scheme, rest)) = raw.split_once("://") else {
            return Err(VfsError::UnknownScheme {
                scheme: raw.to_string(),
                known: known.iter().map(ToString::to_string).collect(),
            });
        };
        if !known.contains(&scheme) {
            return Err(VfsError::UnknownScheme {
                scheme: scheme.to_string(),
                known: known.iter().map(ToString::to_string).collect(),
            });
        }
        let path = percent_decode(rest);
        Ok(Self {
            scheme: scheme.to_string(),
            path,
        })
    }
}

fn percent_decode(raw: &str) -> String {
    percent_encoding::percent_decode_str(raw)
        .decode_utf8_lossy()
        .to_string()
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn scheme(&self) -> &'static str;
    fn spec(&self) -> Spec {
        Spec {
            backing: Backing::File,
            immutable: false,
            scope: Scope::Workspace,
            policy: Policy::ReadWrite,
        }
    }
    fn enumerate(&self) -> Option<Vec<(String, String)>> {
        None
    }

    async fn list(&self, path: &str) -> Result<Vec<Entry>, VfsError>;
    async fn read(&self, path: &str) -> Result<ReadResult, VfsError>;
    async fn write(&self, path: &str, bytes: &[u8]) -> Result<WriteResult, VfsError>;
    async fn stat(&self, path: &str) -> Result<Stat, VfsError>;

    async fn mkdir(&self, path: &str) -> Result<(), VfsError> {
        Err(VfsError::ReadOnly {
            path: path.to_string(),
        })
    }

    async fn remove(&self, path: &str) -> Result<(), VfsError> {
        Err(VfsError::ReadOnly {
            path: path.to_string(),
        })
    }

    async fn rename(&self, path: &str, to: &str) -> Result<(), VfsError> {
        let _ = to;
        Err(VfsError::ReadOnly {
            path: path.to_string(),
        })
    }
}

pub struct LocalProvider {
    root: PathBuf,
}

impl LocalProvider {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, VfsError> {
        let root = root.into();
        let root = root
            .canonicalize()
            .map_err(|error| VfsError::Io(format!("workspace {}: {error}", root.display())))?;
        Ok(Self { root })
    }

    fn resolve(&self, path: &str) -> Result<PathBuf, VfsError> {
        let raw = Path::new(path);
        if raw.is_absolute() {
            return Err(VfsError::Escape {
                path: path.to_string(),
            });
        }
        if raw.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir | std::path::Component::RootDir
            )
        }) {
            return Err(VfsError::Escape {
                path: path.to_string(),
            });
        }
        Ok(self.root.join(raw))
    }

    fn checked(&self, path: &str) -> Result<PathBuf, VfsError> {
        let joined = self.resolve(path)?;
        let target = joined.canonicalize().unwrap_or_else(|_| joined.clone());
        if !target.starts_with(&self.root) {
            return Err(VfsError::Escape {
                path: path.to_string(),
            });
        }
        Ok(joined)
    }
}

#[async_trait]
impl Provider for LocalProvider {
    fn scheme(&self) -> &'static str {
        "local"
    }

    async fn list(&self, path: &str) -> Result<Vec<Entry>, VfsError> {
        let target = self.checked(path)?;
        let mut entries = tokio::fs::read_dir(&target).await?;
        let mut result = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let kind = if entry.file_type().await?.is_dir() {
                EntryKind::Directory
            } else {
                EntryKind::File
            };
            result.push(Entry {
                name: entry.file_name().to_string_lossy().to_string(),
                kind,
            });
        }
        result.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(result)
    }

    async fn read(&self, path: &str) -> Result<ReadResult, VfsError> {
        let target = self.checked(path)?;
        let metadata = tokio::fs::metadata(&target).await?;
        if metadata.is_dir() {
            return Err(VfsError::NotDirectory {
                path: path.to_string(),
            });
        }
        let bytes = tokio::fs::read(&target).await?;
        let version = metadata.modified().ok().map(|time| format!("{time:?}"));
        Ok(ReadResult {
            bytes,
            mime: mime_for(&target).to_string(),
            version,
        })
    }

    async fn write(&self, path: &str, bytes: &[u8]) -> Result<WriteResult, VfsError> {
        let target = self.resolve(path)?;
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp = target.with_extension("nils.tmp");
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(&tmp, &target).await?;
        Ok(WriteResult {
            bytes: bytes.len(),
            version: None,
        })
    }

    async fn stat(&self, path: &str) -> Result<Stat, VfsError> {
        let target = self.checked(path)?;
        let metadata = tokio::fs::metadata(&target).await?;
        Ok(Stat {
            kind: if metadata.is_dir() {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            size: metadata.len(),
            version: None,
        })
    }

    async fn mkdir(&self, path: &str) -> Result<(), VfsError> {
        let target = self.checked(path)?;
        tokio::fs::create_dir_all(target).await?;
        Ok(())
    }

    async fn remove(&self, path: &str) -> Result<(), VfsError> {
        let target = self.checked(path)?;
        if tokio::fs::metadata(&target).await?.is_dir() {
            tokio::fs::remove_dir_all(target).await?;
        } else {
            tokio::fs::remove_file(target).await?;
        }
        Ok(())
    }

    async fn rename(&self, path: &str, to: &str) -> Result<(), VfsError> {
        let from = self.checked(path)?;
        let to = self.resolve(to)?;
        if let Some(parent) = to.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::rename(from, to).await?;
        Ok(())
    }
}

fn mime_for(path: &Path) -> &'static str {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("md") => "text/markdown",
        Some("json") => "application/json",
        Some("toml") => "text/plain",
        Some("rs") => "text/plain",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        _ => "text/plain",
    }
}

#[derive(Default)]
pub struct MemProvider {
    data: RwLock<HashMap<String, Vec<u8>>>,
}

#[async_trait]
impl Provider for MemProvider {
    fn scheme(&self) -> &'static str {
        "mem"
    }

    async fn list(&self, path: &str) -> Result<Vec<Entry>, VfsError> {
        let prefix = path.trim_matches('/');
        let data = self.data.read().unwrap();
        let mut names: Vec<String> = data
            .keys()
            .filter(|key| {
                prefix.is_empty() || key.starts_with(&format!("{prefix}/")) || **key == prefix
            })
            .cloned()
            .collect();
        names.sort();
        Ok(names
            .into_iter()
            .map(|name| Entry {
                name,
                kind: EntryKind::File,
            })
            .collect())
    }

    async fn read(&self, path: &str) -> Result<ReadResult, VfsError> {
        let key = path.trim_matches('/');
        let data = self.data.read().unwrap();
        let bytes = data.get(key).cloned().ok_or_else(|| VfsError::NotFound {
            path: path.to_string(),
        })?;
        Ok(ReadResult {
            bytes,
            mime: "text/plain".to_string(),
            version: None,
        })
    }

    async fn write(&self, path: &str, bytes: &[u8]) -> Result<WriteResult, VfsError> {
        let key = path.trim_matches('/');
        if key.is_empty() {
            return Err(VfsError::NotDirectory {
                path: path.to_string(),
            });
        }
        self.data
            .write()
            .unwrap()
            .insert(key.to_string(), bytes.to_vec());
        Ok(WriteResult {
            bytes: bytes.len(),
            version: None,
        })
    }

    async fn stat(&self, path: &str) -> Result<Stat, VfsError> {
        let key = path.trim_matches('/');
        let data = self.data.read().unwrap();
        if let Some(bytes) = data.get(key) {
            return Ok(Stat {
                kind: EntryKind::File,
                size: bytes.len() as u64,
                version: None,
            });
        }
        let prefix = if key.is_empty() {
            String::new()
        } else {
            format!("{key}/")
        };
        if data.keys().any(|candidate| candidate.starts_with(&prefix)) {
            return Ok(Stat {
                kind: EntryKind::Directory,
                size: 0,
                version: None,
            });
        }
        Err(VfsError::NotFound {
            path: path.to_string(),
        })
    }

    async fn mkdir(&self, _path: &str) -> Result<(), VfsError> {
        Ok(())
    }

    async fn remove(&self, path: &str) -> Result<(), VfsError> {
        let key = path.trim_matches('/');
        let mut data = self.data.write().unwrap();
        let before = data.len();
        data.retain(|candidate, _| candidate != key && !candidate.starts_with(&format!("{key}/")));
        if data.len() == before {
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        }
        Ok(())
    }

    async fn rename(&self, path: &str, to: &str) -> Result<(), VfsError> {
        let from = path.trim_matches('/');
        let to = to.trim_matches('/');
        let mut data = self.data.write().unwrap();
        let mut moved = Vec::new();
        for (key, value) in data.iter() {
            if key == from || key.starts_with(&format!("{from}/")) {
                moved.push((key.clone(), value.clone()));
            }
        }
        if moved.is_empty() {
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        }
        for (key, _) in &moved {
            data.remove(key);
        }
        for (key, value) in moved {
            let suffix = key.strip_prefix(from).unwrap_or("");
            data.insert(format!("{to}{suffix}"), value);
        }
        Ok(())
    }
}

pub struct HelpProvider {
    docs: HashMap<String, String>,
}

impl Default for HelpProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl HelpProvider {
    pub fn new() -> Self {
        let mut docs = HashMap::new();
        docs.insert(
            "README.md".to_string(),
            concat!(
                "Nils help\n\n",
                "/work  session workspace (read-write)\n",
                "/mem   session memory, persists while the daemon runs\n",
                "/res   remote resources (mcp: listed servers read-only; web: HTTP read/write)\n",
                "/help  this directory\n",
                "/proc  session jobs (status/stdout/stderr; write kill to cancel) and exec\n",
                "       (write a JSON {argv|command} to /proc/exec to launch a job; read it\n",
                "       for recent launch history; argv takes precedence when both are given)\n",
            )
            .to_string(),
        );
        docs.insert(
            "tools.md".to_string(),
            concat!(
                "read   read a file from /work, /mem, /res, /help\n",
                "write  write a file under /work or /mem\n",
                "edit   replace old_string with new_string in a file\n",
                "ls     list a directory\n",
                "grep   search file contents by regex\n",
                "glob   find files by glob\n",
                "shell  run a command in the session namespace (background jobs at /proc/<id>)\n",
                "help   this help\n",
                "ns     show the namespace: mounts, specs, generation, and mode\n",
            )
            .to_string(),
        );
        Self { docs }
    }
}

#[async_trait]
impl Provider for HelpProvider {
    fn scheme(&self) -> &'static str {
        "help"
    }
    fn spec(&self) -> Spec {
        Spec {
            backing: Backing::Virtual,
            immutable: false,
            scope: Scope::Workspace,
            policy: Policy::ReadOnly,
        }
    }
    fn enumerate(&self) -> Option<Vec<(String, String)>> {
        let mut docs: Vec<(String, String)> = self
            .docs
            .iter()
            .map(|(path, content)| (path.clone(), content.clone()))
            .collect();
        docs.sort_by(|left, right| left.0.cmp(&right.0));
        Some(docs)
    }

    async fn list(&self, _path: &str) -> Result<Vec<Entry>, VfsError> {
        let mut names: Vec<String> = self.docs.keys().cloned().collect();
        names.sort();
        Ok(names
            .into_iter()
            .map(|name| Entry {
                name,
                kind: EntryKind::File,
            })
            .collect())
    }

    async fn read(&self, path: &str) -> Result<ReadResult, VfsError> {
        let key = path.trim_matches('/');
        if key.is_empty() {
            return self.read("README.md").await;
        }
        let text = self.docs.get(key).ok_or_else(|| VfsError::NotFound {
            path: path.to_string(),
        })?;
        Ok(ReadResult {
            bytes: text.as_bytes().to_vec(),
            mime: "text/markdown".to_string(),
            version: None,
        })
    }

    async fn write(&self, path: &str, _bytes: &[u8]) -> Result<WriteResult, VfsError> {
        Err(VfsError::ReadOnly {
            path: path.to_string(),
        })
    }

    async fn stat(&self, path: &str) -> Result<Stat, VfsError> {
        let read = self.read(path).await?;
        Ok(Stat {
            kind: EntryKind::File,
            size: read.bytes.len() as u64,
            version: None,
        })
    }
}

pub struct Mount {
    pub point: String,
    pub provider: Arc<dyn Provider>,
    pub spec: Spec,
}

pub struct MountInfo {
    pub point: String,
    pub scheme: String,
    pub policy: Policy,
    pub spec: Spec,
}

pub struct MountTable {
    mounts: RwLock<Vec<Mount>>,
    generation: AtomicU64,
}

impl MountTable {
    pub fn new(workspace: impl Into<PathBuf>) -> Result<Self, VfsError> {
        Self::new_with_mcp(workspace, Vec::new())
    }

    pub fn new_with_mcp(
        workspace: impl Into<PathBuf>,
        servers: Vec<(String, mcp::McpServerConfig)>,
    ) -> Result<Self, VfsError> {
        Self::with_mcp_sandbox(workspace, servers, None)
    }

    /// The full constructor: like [`MountTable::new_with_mcp`] but the
    /// MCP stdio children spawn through `mcp_sandbox` (D22).
    pub fn new_with_mcp_sandboxed(
        workspace: impl Into<PathBuf>,
        servers: Vec<(String, mcp::McpServerConfig)>,
        mcp_sandbox: Option<Arc<dyn mcp::SpawnSandbox>>,
    ) -> Result<Self, VfsError> {
        Self::with_mcp_sandbox(workspace, servers, mcp_sandbox)
    }

    fn with_mcp_sandbox(
        workspace: impl Into<PathBuf>,
        servers: Vec<(String, mcp::McpServerConfig)>,
        mcp_sandbox: Option<Arc<dyn mcp::SpawnSandbox>>,
    ) -> Result<Self, VfsError> {
        let workspace = workspace.into();
        let local = Arc::new(LocalProvider::new(workspace.clone())?);
        let mem: Arc<dyn Provider> = Arc::new(MemProvider::default());
        let help: Arc<dyn Provider> = Arc::new(HelpProvider::new());
        let web = Arc::new(web::WebProvider::new()?);
        let mcp = Arc::new(mcp::McpProvider::new(servers, workspace, mcp_sandbox));
        let res: Arc<dyn Provider> = Arc::new(res::ResProvider::new(web, mcp));
        Ok(Self {
            mounts: RwLock::new(vec![
                Mount {
                    point: "/work".to_string(),
                    provider: local,
                    spec: Spec {
                        backing: Backing::File,
                        immutable: false,
                        scope: Scope::Workspace,
                        policy: Policy::ReadWrite,
                    },
                },
                Mount {
                    point: "/mem".to_string(),
                    provider: mem,
                    spec: Spec {
                        backing: Backing::File,
                        immutable: false,
                        scope: Scope::Workspace,
                        policy: Policy::ReadWrite,
                    },
                },
                Mount {
                    point: "/help".to_string(),
                    provider: help,
                    spec: Spec {
                        backing: Backing::Virtual,
                        immutable: false,
                        scope: Scope::Workspace,
                        policy: Policy::ReadOnly,
                    },
                },
                Mount {
                    point: "/res".to_string(),
                    provider: res,
                    spec: Spec {
                        backing: Backing::Remote,
                        immutable: false,
                        scope: Scope::Workspace,
                        // Deliberate deviation from D7 ("remote backings are
                        // immutable"): /res/web supports write-back via HTTP
                        // PUT, so the mount policy is read-write. The provider
                        // still refuses /res/mcp writes (see ResProvider).
                        policy: Policy::ReadWrite,
                    },
                },
            ]),
            generation: AtomicU64::new(1),
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn list(&self) -> Vec<MountInfo> {
        self.mounts
            .read()
            .unwrap()
            .iter()
            .map(|mount| MountInfo {
                point: mount.point.clone(),
                scheme: mount.provider.scheme().to_string(),
                policy: mount.spec.policy,
                spec: mount.spec,
            })
            .collect()
    }
    pub fn mount_points(&self) -> Vec<String> {
        self.mounts
            .read()
            .unwrap()
            .iter()
            .map(|mount| mount.point.clone())
            .collect()
    }

    /// Enumerates self-described leaves from every mounted provider.
    ///
    /// Paths are fully qualified against their mount point (for example
    /// `/help/README.md`). Mounts whose provider does not enumerate are
    /// skipped; returns `None` when no mounted provider enumerates.
    pub fn enumerate(&self) -> Option<Vec<(String, String)>> {
        let mounts = self.mounts.read().unwrap();
        let mut entries = Vec::new();
        let mut found = false;
        for mount in mounts.iter() {
            let Some(docs) = mount.provider.enumerate() else {
                continue;
            };
            found = true;
            entries.extend(docs.into_iter().map(|(path, content)| {
                (
                    format!(
                        "{}/{}",
                        mount.point.trim_end_matches('/'),
                        path.trim_start_matches('/')
                    ),
                    content,
                )
            }));
        }
        if found { Some(entries) } else { None }
    }

    pub fn is_mount_point(&self, path: &str) -> bool {
        self.mounts
            .read()
            .unwrap()
            .iter()
            .any(|mount| mount.point == path)
    }

    pub fn spec(&self, raw: &str) -> Spec {
        let mounts = self.mounts.read().unwrap();
        let mut best: Option<&Mount> = None;
        for mount in mounts.iter() {
            let is_prefix = raw == mount.point || raw.starts_with(&format!("{}/", mount.point));
            if is_prefix && best.is_none_or(|current| current.point.len() < mount.point.len()) {
                best = Some(mount);
            }
        }
        best.map(|mount| mount.spec).unwrap_or_default()
    }

    pub fn spec_for(&self, raw: &str) -> Spec {
        self.spec(raw)
    }

    pub fn spec_for_path(&self, raw: &str) -> Spec {
        self.spec(raw)
    }

    pub fn add(
        &self,
        point: impl Into<String>,
        provider: Arc<dyn Provider>,
        spec: impl Into<Spec>,
    ) {
        let spec = spec.into();
        self.mounts.write().unwrap().push(Mount {
            point: point.into(),
            provider,
            spec,
        });
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    pub fn remove_mount(&self, point: &str) -> bool {
        let mut mounts = self.mounts.write().unwrap();
        let before = mounts.len();
        mounts.retain(|mount| mount.point != point);
        let removed = mounts.len() != before;
        if removed {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        removed
    }

    /// Mounts a job registry at `/proc` using the device specification.
    ///
    /// Attaching again is a no-op so a re-used mount table keeps the jobs
    /// injected by its first session. Without a launcher the `/proc/exec`
    /// leaf is absent and `/proc` behaves exactly as before (D24).
    pub fn attach_jobs(&self, jobs: Arc<dyn proc::Jobs>) {
        self.attach_jobs_inner(jobs, None);
    }

    /// Mounts a job registry at `/proc` together with the `/proc/exec`
    /// launch verb (D24): write on the `exec` leaf launches through the
    /// [`proc::ExecLauncher`], read reports the launch history.
    ///
    /// Attaching again is a no-op, like [`MountTable::attach_jobs`].
    pub fn attach_jobs_with_launcher(
        &self,
        jobs: Arc<dyn proc::Jobs>,
        launcher: Arc<dyn proc::ExecLauncher>,
    ) {
        self.attach_jobs_inner(jobs, Some(launcher));
    }

    fn attach_jobs_inner(
        &self,
        jobs: Arc<dyn proc::Jobs>,
        launcher: Option<Arc<dyn proc::ExecLauncher>>,
    ) {
        if self.is_mount_point("/proc") {
            return;
        }
        let provider: Arc<dyn Provider> = Arc::new(proc::ProcProvider::new(jobs, launcher));
        let spec = provider.spec();
        self.add("/proc", provider, spec);
    }

    fn resolve(&self, raw: &str) -> Result<(Arc<dyn Provider>, String, Spec), VfsError> {
        let mounts = self.mounts.read().unwrap();
        if let Some((scheme, rest)) = raw.split_once("://") {
            let mount = mounts
                .iter()
                .find(|mount| mount.provider.scheme() == scheme)
                .ok_or_else(|| VfsError::UnknownScheme {
                    scheme: scheme.to_string(),
                    known: mounts
                        .iter()
                        .map(|mount| mount.provider.scheme().to_string())
                        .collect(),
                })?;
            return Ok((mount.provider.clone(), percent_decode(rest), mount.spec));
        }
        let mut best: Option<&Mount> = None;
        for mount in mounts.iter() {
            let is_prefix = raw == mount.point || raw.starts_with(&format!("{}/", mount.point));
            if is_prefix && best.is_none_or(|current| current.point.len() < mount.point.len()) {
                best = Some(mount);
            }
        }
        let mount = best.ok_or_else(|| VfsError::NotFound {
            path: raw.to_string(),
        })?;
        let relative = raw
            .strip_prefix(&mount.point)
            .unwrap_or(raw)
            .trim_start_matches('/');
        Ok((mount.provider.clone(), relative.to_string(), mount.spec))
    }

    pub async fn read(&self, raw: &str) -> Result<ReadResult, VfsError> {
        let (provider, path, _spec) = self.resolve(raw)?;
        provider.read(&path).await
    }

    pub async fn write(&self, raw: &str, bytes: &[u8]) -> Result<WriteResult, VfsError> {
        let (provider, path, spec) = self.resolve(raw)?;
        if spec.is_read_only() {
            return Err(VfsError::ReadOnly {
                path: raw.to_string(),
            });
        }
        provider.write(&path, bytes).await
    }

    pub async fn list_path(&self, raw: &str) -> Result<Vec<Entry>, VfsError> {
        let (provider, path, _spec) = self.resolve(raw)?;
        provider.list(&path).await
    }

    pub async fn stat(&self, raw: &str) -> Result<Stat, VfsError> {
        let (provider, path, _spec) = self.resolve(raw)?;
        provider.stat(&path).await
    }

    pub async fn mkdir(&self, raw: &str) -> Result<(), VfsError> {
        let (provider, path, spec) = self.resolve(raw)?;
        if spec.is_read_only() {
            return Err(VfsError::ReadOnly {
                path: raw.to_string(),
            });
        }
        provider.mkdir(&path).await
    }

    pub async fn remove(&self, raw: &str) -> Result<(), VfsError> {
        let (provider, path, spec) = self.resolve(raw)?;
        if spec.is_read_only() {
            return Err(VfsError::ReadOnly {
                path: raw.to_string(),
            });
        }
        provider.remove(&path).await
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<(), VfsError> {
        let (provider, from_path, from_spec) = self.resolve(from)?;
        let (to_provider, to_path, to_spec) = self.resolve(to)?;
        if from_spec.is_read_only() || to_spec.is_read_only() {
            return Err(VfsError::ReadOnly {
                path: from.to_string(),
            });
        }
        if !Arc::ptr_eq(&provider, &to_provider) {
            return Err(VfsError::Io(
                "cross-mount rename is not supported".to_string(),
            ));
        }
        provider.rename(&from_path, &to_path).await
    }
}

pub fn is_url(raw: &str) -> bool {
    raw.contains("://")
}

pub mod mcp;
pub mod proc;
pub mod res;
pub use mcp::{McpServerConfig, SpawnSandbox};
pub use proc::{Jobs, ProcProvider};
pub mod web;

#[cfg(target_os = "linux")]
pub mod fuse;

#[cfg(target_os = "linux")]
pub use fuse::FuseMount;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_scheme() {
        let location = Location::parse("mem://notes/a%20b", &["mem"]).unwrap();
        assert_eq!(location.scheme, "mem");
        assert_eq!(location.path, "notes/a b");
    }

    #[test]
    fn mode_serializes_as_snake_case() {
        assert_eq!(serde_json::to_string(&Mode::Fuse).unwrap(), "\"fuse\"");
        assert_eq!(serde_json::to_string(&Mode::Vfs).unwrap(), "\"vfs\"");
        let mode: Mode = serde_json::from_str("\"vfs\"").unwrap();
        assert_eq!(mode, Mode::Vfs);
        assert_eq!(Mode::Fuse.as_str(), "fuse");
        assert_eq!(Mode::Vfs.as_str(), "vfs");
    }

    #[test]
    fn rejects_unknown_scheme() {
        assert!(Location::parse("ftp://x", &["mem"]).is_err());
    }

    #[tokio::test]
    async fn local_and_mem_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), b"hello").unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let read = table.read("/work/hello.txt").await.unwrap();
        assert_eq!(read.bytes, b"hello");
        table.write("/mem/note", b"remember").await.unwrap();
        assert_eq!(table.read("/mem/note").await.unwrap().bytes, b"remember");
    }

    #[tokio::test]
    async fn res_lists_web_and_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let mut names: Vec<String> = table
            .list_path("/res")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        names.sort();
        assert_eq!(names, ["mcp", "web"]);
    }

    #[tokio::test]
    async fn read_only_mounts_reject_writes() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        assert!(matches!(
            table.write("/help/README.md", b"x").await,
            Err(VfsError::ReadOnly { .. })
        ));
    }

    #[tokio::test]
    async fn path_traversal_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        assert!(matches!(
            table.read("/work/../../etc/passwd").await,
            Err(VfsError::Escape { .. })
        ));
    }

    #[test]
    fn spec_resolution_mount_list_exposes_specs() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let infos = table.list();
        let work = infos.iter().find(|info| info.point == "/work").unwrap();
        assert_eq!(work.spec.backing, Backing::File);
        assert_eq!(work.spec.scope, Scope::Workspace);
        assert_eq!(work.spec.policy, Policy::ReadWrite);
        assert!(!work.spec.immutable);
        assert_eq!(work.policy, Policy::ReadWrite);
        let help = infos.iter().find(|info| info.point == "/help").unwrap();
        assert_eq!(help.spec.backing, Backing::Virtual);
        assert_eq!(help.spec.policy, Policy::ReadOnly);
        let res = infos.iter().find(|info| info.point == "/res").unwrap();
        assert_eq!(res.spec.backing, Backing::Remote);
        assert_eq!(res.spec.policy, Policy::ReadWrite);
        assert!(!res.spec.immutable);
        let res_web = table.spec("/res/web/https/example.com/a");
        assert_eq!(res_web.policy, Policy::ReadWrite);
        let mem = infos.iter().find(|info| info.point == "/mem").unwrap();
        assert_eq!(mem.spec.backing, Backing::File);
        assert_eq!(mem.spec.policy, Policy::ReadWrite);
    }

    #[test]
    fn spec_resolution_provider_default() {
        let dir = tempfile::tempdir().unwrap();
        let local = LocalProvider::new(dir.path()).unwrap();
        assert_eq!(local.spec().backing, Backing::File);
        assert_eq!(local.spec().policy, Policy::ReadWrite);
        assert_eq!(local.spec().scope, Scope::Workspace);
        assert!(!local.spec().immutable);
        let mem = MemProvider::default();
        assert_eq!(mem.spec().backing, Backing::File);
        assert_eq!(mem.spec().policy, Policy::ReadWrite);
        let help = HelpProvider::new();
        assert_eq!(help.spec().backing, Backing::Virtual);
        assert_eq!(help.spec().policy, Policy::ReadOnly);
    }

    #[test]
    fn help_enumerate_lists_docs() {
        let help = HelpProvider::new();
        let docs = help.enumerate().expect("help enumerates its docs");
        let paths: Vec<&str> = docs.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, ["README.md", "tools.md"]);
        assert!(docs.iter().all(|(_, content)| !content.is_empty()));
    }

    #[test]
    fn mount_table_enumerate_qualifies_help_paths() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let docs = table
            .enumerate()
            .expect("the help mount enumerates its docs");
        let paths: Vec<&str> = docs.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, ["/help/README.md", "/help/tools.md"]);
    }

    #[test]
    fn mount_table_enumerate_skips_non_enumerating_mounts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("visible.txt"), b"workspace file").unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let docs = table
            .enumerate()
            .expect("the help mount enumerates its docs");
        assert!(
            docs.iter().all(|(path, _)| path.starts_with("/help/")),
            "only the help mount enumerates: {docs:?}"
        );
        for prefix in ["/work/", "/mem/", "/res/"] {
            assert!(
                docs.iter().all(|(path, _)| !path.starts_with(prefix)),
                "{prefix} does not enumerate its leaves: {docs:?}"
            );
        }
        // A file that exists under /work proves the mount itself is skipped,
        // not that the workspace is empty.
        assert!(!docs.iter().any(|(path, _)| path == "/work/visible.txt"));
    }

    #[test]
    fn mount_table_enumerate_empty_table_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        assert!(table.remove_mount("/help"));
        assert!(
            table.enumerate().is_none(),
            "a table with only non-enumerating mounts has nothing to enumerate"
        );
        for point in table.mount_points() {
            assert!(table.remove_mount(&point), "{point} is mounted");
        }
        assert!(table.mount_points().is_empty());
        assert!(
            table.enumerate().is_none(),
            "an empty table enumerates nothing"
        );
    }

    #[tokio::test]
    async fn mount_table_enumerate_matches_read_only_mount_content() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let docs = table
            .enumerate()
            .expect("the help mount enumerates its docs");
        assert_eq!(docs.len(), 2);
        for (path, content) in docs {
            assert!(path.starts_with("/help/"), "unexpected leaf: {path}");
            let spec = table.spec(&path);
            assert_eq!(spec.policy, Policy::ReadOnly);
            assert_eq!(spec.backing, Backing::Virtual);
            let read = table.read(&path).await.unwrap();
            assert_eq!(read.bytes, content.as_bytes(), "{path} content");
            assert_eq!(read.mime, "text/markdown");
        }
    }

    #[test]
    fn spec_resolution_resolve_by_mount_point() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let (provider, path, spec) = table.resolve("/work/hello.txt").unwrap();
        assert_eq!(provider.scheme(), "local");
        assert_eq!(path, "hello.txt");
        assert_eq!(spec.policy, Policy::ReadWrite);
        assert_eq!(spec.backing, Backing::File);

        let (provider, path, spec) = table.resolve("/help/README.md").unwrap();
        assert_eq!(provider.scheme(), "help");
        assert_eq!(path, "README.md");
        assert_eq!(spec.policy, Policy::ReadOnly);

        let (provider, path, spec) = table.resolve("/res").unwrap();
        assert_eq!(provider.scheme(), "res");
        assert_eq!(path, "");
        assert_eq!(spec.policy, Policy::ReadWrite);
        assert_eq!(spec.backing, Backing::Remote);

        let (provider, path, spec) = table.resolve("/mem").unwrap();
        assert_eq!(provider.scheme(), "mem");
        assert_eq!(path, "");
        assert_eq!(spec.policy, Policy::ReadWrite);
    }

    #[test]
    fn spec_resolution_resolve_unknown_returns_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        assert!(matches!(
            table.resolve("/nope/x"),
            Err(VfsError::NotFound { .. })
        ));
    }

    #[test]
    fn spec_resolution_resolve_by_scheme() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let (provider, path, spec) = table.resolve("mem://notes/a%20b").unwrap();
        assert_eq!(provider.scheme(), "mem");
        assert_eq!(path, "notes/a b");
        assert_eq!(spec.policy, Policy::ReadWrite);

        let (provider, path, spec) = table.resolve("help://tools.md").unwrap();
        assert_eq!(provider.scheme(), "help");
        assert_eq!(path, "tools.md");
        assert_eq!(spec.policy, Policy::ReadOnly);
    }

    #[test]
    fn spec_resolution_resolve_unknown_scheme() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let result = table.resolve("ftp://x");
        assert!(result.is_err());
        if let Err(err) = result {
            assert!(matches!(err, VfsError::UnknownScheme { .. }));
        }
    }

    #[test]
    fn spec_resolution_longest_mount_point() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let nested_root = tempfile::tempdir().unwrap();
        let nested = Arc::new(LocalProvider::new(nested_root.path()).unwrap());
        table.add(
            "/work/nested",
            nested,
            Spec {
                backing: Backing::File,
                immutable: false,
                scope: Scope::Workspace,
                policy: Policy::ReadOnly,
            },
        );
        let (provider, path, spec) = table.resolve("/work/nested/file.txt").unwrap();
        assert_eq!(provider.scheme(), "local");
        assert_eq!(path, "file.txt");
        assert_eq!(spec.policy, Policy::ReadOnly);

        let (provider, path, spec) = table.resolve("/work/other.txt").unwrap();
        assert_eq!(provider.scheme(), "local");
        assert_eq!(path, "other.txt");
        assert_eq!(spec.policy, Policy::ReadWrite);
    }

    #[test]
    fn spec_resolution_custom_mount_spec() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let mem: Arc<dyn Provider> = Arc::new(MemProvider::default());
        table.add(
            "/coord",
            mem,
            Spec {
                backing: Backing::Virtual,
                immutable: true,
                scope: Scope::Coordination,
                policy: Policy::ReadOnly,
            },
        );
        let info = table
            .list()
            .into_iter()
            .find(|i| i.point == "/coord")
            .unwrap();
        assert_eq!(info.spec.backing, Backing::Virtual);
        assert!(info.spec.immutable);
        assert_eq!(info.spec.scope, Scope::Coordination);
        assert_eq!(info.spec.policy, Policy::ReadOnly);
        let (provider, path, spec) = table.resolve("/coord/x").unwrap();
        assert_eq!(provider.scheme(), "mem");
        assert_eq!(path, "x");
        assert!(spec.immutable);
        assert_eq!(spec.scope, Scope::Coordination);
    }

    #[test]
    fn spec_resolution_from_policy() {
        let spec: Spec = Policy::ReadWrite.into();
        assert_eq!(spec.backing, Backing::File);
        assert!(!spec.immutable);
        assert_eq!(spec.scope, Scope::Workspace);
        assert_eq!(spec.policy, Policy::ReadWrite);
        let spec: Spec = Policy::ReadOnly.into();
        assert_eq!(spec.policy, Policy::ReadOnly);
    }

    #[tokio::test]
    async fn ro_rw_mounts_reject_writes_on_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        for path in ["/help/README.md", "/res/mcp/demo/resource"] {
            let result = table.write(path, b"x").await;
            assert!(
                matches!(result, Err(VfsError::ReadOnly { .. })),
                "write {path}"
            );
        }
        // /res/web is writable at the mount level. Writing to the bare
        // web directory is still refused by the provider: there is no file
        // URL to PUT to.
        assert!(matches!(
            table.write("/res/web", b"x").await,
            Err(VfsError::NotDirectory { .. })
        ));
    }

    #[tokio::test]
    async fn ro_rw_mounts_reject_mkdir_remove_rename() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        assert!(matches!(
            table.mkdir("/help/newdir").await,
            Err(VfsError::ReadOnly { .. })
        ));
        assert!(matches!(
            table.remove("/help/README.md").await,
            Err(VfsError::ReadOnly { .. })
        ));
        assert!(matches!(
            table.rename("/work/a", "/help/b").await,
            Err(VfsError::ReadOnly { .. })
        ));
        assert!(matches!(
            table.rename("/help/a", "/work/b").await,
            Err(VfsError::ReadOnly { .. })
        ));
    }

    #[tokio::test]
    async fn mount_table_web_writes_reach_target_parsing_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        // /res is read-write so these paths reach WebProvider::write_target.
        // Private and userinfo-smuggled hosts are rejected by target parsing
        // before any HTTP request is sent.
        for path in [
            "/res/web/https/127.0.0.1/x",
            "/res/web/https/user@127.0.0.1/x",
            "/res/web/http/169.254.169.254/latest",
        ] {
            let error = table.write(path, b"x").await.unwrap_err();
            assert!(
                matches!(error, VfsError::Escape { .. }),
                "write {path}: {error:?}"
            );
        }
        // Paths that do not name a file URL are refused at the same layer
        // instead of being sent as a request to the bare directory.
        for path in [
            "/res/web",
            "/res/web/https",
            "/res/web/https/example.com",
            "/res/web/ftp/example.com/x",
        ] {
            let error = table.write(path, b"x").await.unwrap_err();
            assert!(
                matches!(error, VfsError::NotDirectory { .. }),
                "write {path}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn mount_table_write_back_refuses_mcp_and_help_with_guidance() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let mcp = table
            .write("/res/mcp/demo/resource", b"x")
            .await
            .unwrap_err();
        assert!(matches!(mcp, VfsError::ReadOnly { .. }), "{mcp:?}");
        let message = mcp.to_string();
        assert!(
            message.contains("MCP resources have no write API"),
            "{message}"
        );
        assert!(message.contains("/work"), "{message}");
        let help = table.write("/help/README.md", b"x").await.unwrap_err();
        assert!(matches!(help, VfsError::ReadOnly { .. }), "{help:?}");
        assert!(
            help.to_string()
                .contains("read-only mount: /help/README.md"),
            "{help}"
        );
    }

    #[tokio::test]
    async fn ro_rw_read_write_mounts_allow_writes() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        table.write("/work/hello.txt", b"hi").await.unwrap();
        assert_eq!(table.read("/work/hello.txt").await.unwrap().bytes, b"hi");
        table.write("/mem/note", b"yo").await.unwrap();
        assert_eq!(table.read("/mem/note").await.unwrap().bytes, b"yo");
        table.mkdir("/work/sub").await.unwrap();
        table.write("/work/sub/f.txt", b"data").await.unwrap();
        table
            .rename("/work/sub/f.txt", "/work/sub/g.txt")
            .await
            .unwrap();
        assert!(table.read("/work/sub/g.txt").await.is_ok());
        table.remove("/work/sub/g.txt").await.unwrap();
        assert!(table.read("/work/sub/g.txt").await.is_err());
    }

    #[tokio::test]
    async fn ro_rw_custom_read_only_mount_rejects() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let mem: Arc<dyn Provider> = Arc::new(MemProvider::default());
        table.add("/ro", mem, Policy::ReadOnly);
        assert!(matches!(
            table.write("/ro/x", b"x").await,
            Err(VfsError::ReadOnly { .. })
        ));
        assert!(table.read("/ro/x").await.is_err());
    }

    #[test]
    fn escape_local_resolve_rejects_absolute_and_parent() {
        let dir = tempfile::tempdir().unwrap();
        let provider = LocalProvider::new(dir.path()).unwrap();
        assert!(matches!(
            provider.resolve("/abs"),
            Err(VfsError::Escape { .. })
        ));
        assert!(matches!(
            provider.resolve("../x"),
            Err(VfsError::Escape { .. })
        ));
        assert!(matches!(
            provider.resolve("a/../b"),
            Err(VfsError::Escape { .. })
        ));
        assert!(matches!(
            provider.resolve("a/./../../b"),
            Err(VfsError::Escape { .. })
        ));
    }

    #[test]
    fn escape_local_resolve_accepts_safe_relative() {
        let dir = tempfile::tempdir().unwrap();
        let provider = LocalProvider::new(dir.path()).unwrap();
        let path = provider.resolve("a/b.txt").unwrap();
        assert!(path.starts_with(dir.path()));
        assert_eq!(path, dir.path().join("a/b.txt"));
    }

    #[tokio::test]
    async fn escape_mount_table_rejects_traversal_and_absolute() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        assert!(matches!(
            table.read("/work/../../etc/passwd").await,
            Err(VfsError::Escape { .. })
        ));
        assert!(matches!(
            table.write("/work/../escape", b"x").await,
            Err(VfsError::Escape { .. })
        ));
    }

    #[tokio::test]
    async fn escape_checked_rejects_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            let _ = std::os::unix::fs::symlink(outside.path(), &link);
            let provider = LocalProvider::new(dir.path()).unwrap();
            assert!(provider.resolve("link/secret.txt").is_ok());
            let result = provider.checked("link/secret.txt");
            assert!(matches!(result, Err(VfsError::Escape { .. })));
        }
    }

    #[test]
    fn generation_initial_value() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        assert_eq!(table.generation(), 1);
    }

    #[test]
    fn generation_increments_on_add() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let before = table.generation();
        let mem: Arc<dyn Provider> = Arc::new(MemProvider::default());
        table.add("/extra", mem, Policy::ReadWrite);
        assert_eq!(table.generation(), before + 1);
    }

    #[test]
    fn generation_increments_on_remove_existing() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let before = table.generation();
        assert!(table.remove_mount("/help"));
        assert_eq!(table.generation(), before + 1);
        let before2 = table.generation();
        assert!(!table.remove_mount("/help"));
        assert_eq!(table.generation(), before2);
    }

    #[test]
    fn generation_increments_multiple_adds() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let start = table.generation();
        for i in 0..3 {
            let mem: Arc<dyn Provider> = Arc::new(MemProvider::default());
            table.add(format!("/m{i}"), mem, Policy::ReadWrite);
        }
        assert_eq!(table.generation(), start + 3);
    }

    #[test]
    fn is_mount_point_works() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        assert!(table.is_mount_point("/work"));
        assert!(table.is_mount_point("/help"));
        assert!(!table.is_mount_point("/work/x"));
        assert!(!table.is_mount_point("/nope"));
    }

    #[test]
    fn mount_points_lists_all() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let mut points = table.mount_points();
        points.sort();
        assert_eq!(points, ["/help", "/mem", "/res", "/work"]);
    }

    struct EmptyJobs;

    impl proc::Jobs for EmptyJobs {
        fn list(&self) -> Vec<String> {
            Vec::new()
        }
        fn status(&self, _id: &str) -> Option<String> {
            None
        }
        fn command(&self, _id: &str) -> Option<String> {
            None
        }
        fn stdout(&self, _id: &str) -> Option<String> {
            None
        }
        fn stderr(&self, _id: &str) -> Option<String> {
            None
        }
        fn cancel(&self, _id: &str) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn attach_jobs_mounts_proc_once() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        assert!(!table.is_mount_point("/proc"));
        let before = table.generation();
        let jobs: Arc<dyn proc::Jobs> = Arc::new(EmptyJobs);
        table.attach_jobs(jobs.clone());
        assert!(table.is_mount_point("/proc"));
        assert_eq!(table.generation(), before + 1);
        let info = table
            .list()
            .into_iter()
            .find(|info| info.point == "/proc")
            .unwrap();
        assert_eq!(info.scheme, "proc");
        assert_eq!(info.spec.backing, Backing::Device);
        assert_eq!(info.spec.policy, Policy::ReadWrite);
        assert_eq!(info.spec.scope, Scope::Workspace);
        assert!(!info.spec.immutable);
        assert!(table.list_path("/proc").await.unwrap().is_empty());
        let generation = table.generation();
        table.attach_jobs(jobs);
        assert_eq!(
            table.generation(),
            generation,
            "duplicate attach is a no-op"
        );
        assert_eq!(
            table
                .mount_points()
                .into_iter()
                .filter(|point| point == "/proc")
                .count(),
            1
        );
    }

    /// A launcher that only records what it was asked to launch.
    struct RecordingLauncher {
        requests: std::sync::Mutex<Vec<proc::ExecRequest>>,
    }

    #[async_trait]
    impl proc::ExecLauncher for RecordingLauncher {
        async fn launch(&self, req: proc::ExecRequest) -> Result<String, VfsError> {
            self.requests.lock().unwrap().push(req);
            Ok("job-9".to_string())
        }
    }

    /// With a launcher attached the `/proc` root gains the `exec` leaf
    /// (D24): a valid write reaches the launcher and returns the byte
    /// count, a malformed write is `InvalidInput`, and the leaf is absent
    /// without a launcher (the test above asserts the unchanged listing).
    #[tokio::test]
    async fn attach_jobs_with_launcher_mounts_exec_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let table = MountTable::new(dir.path()).unwrap();
        let launcher = Arc::new(RecordingLauncher {
            requests: std::sync::Mutex::new(Vec::new()),
        });
        table.attach_jobs_with_launcher(Arc::new(EmptyJobs), launcher.clone());
        let listed = table.list_path("/proc").await.unwrap();
        assert_eq!(
            listed.iter().filter(|entry| entry.name == "exec").count(),
            1,
            "the exec leaf is listed"
        );
        let payload = br#"{"command": "true"}"#;
        let result = table.write("/proc/exec", payload).await.unwrap();
        assert_eq!(result.bytes, payload.len());
        {
            let requests = launcher.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].command.as_deref(), Some("true"));
            assert!(requests[0].argv.is_none());
            assert!(requests[0].session.is_none());
        }
        // Malformed JSON is InvalidInput (EINVAL at the FUSE layer, the
        // message carries the next step at the tool layer).
        let error = table.write("/proc/exec", b"{").await.unwrap_err();
        assert!(matches!(error, VfsError::InvalidInput { .. }), "{error:?}");
        assert!(error.to_string().contains("next:"), "{error}");
    }
}
