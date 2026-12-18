//! Nils virtual filesystem: one address space over local, memory, help, and remote resources.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;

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
            "Nils help\n\n/work  local workspace\n/mem   session memory\n/help  this directory\n/res   remote resources (M2)\n".to_string(),
        );
        docs.insert(
            "tools.md".to_string(),
            "read, write, ls, grep, glob, shell, help: local tools (M1)".to_string(),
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
        let workspace = workspace.into();
        let local = Arc::new(LocalProvider::new(workspace.clone())?);
        let mem: Arc<dyn Provider> = Arc::new(MemProvider::default());
        let help: Arc<dyn Provider> = Arc::new(HelpProvider::new());
        let web = Arc::new(web::WebProvider::new()?);
        let mcp = Arc::new(mcp::McpProvider::new(servers, workspace));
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
                        policy: Policy::ReadOnly,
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
pub mod res;
pub use mcp::McpServerConfig;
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

}
