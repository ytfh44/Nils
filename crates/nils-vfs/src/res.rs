use std::sync::Arc;

use async_trait::async_trait;

use crate::mcp::McpProvider;
use crate::web::WebProvider;
use crate::{
    Backing, Entry, Policy, Provider, ReadResult, Scope, Spec, Stat, VfsError, WriteResult,
};

pub struct ResProvider {
    web: Arc<WebProvider>,
    mcp: Arc<McpProvider>,
}

impl ResProvider {
    pub fn new(web: Arc<WebProvider>, mcp: Arc<McpProvider>) -> Self {
        Self { web, mcp }
    }

    fn route<'a>(&'a self, path: &'a str) -> Result<(&'a dyn Provider, &'a str), VfsError> {
        let path = path.trim_matches('/');
        if path == "web" || path.starts_with("web/") {
            return Ok((self.web.as_ref(), path));
        }
        if path == "mcp" || path.starts_with("mcp/") {
            return Ok((self.mcp.as_ref(), path));
        }
        Err(VfsError::NotFound {
            path: path.to_string(),
        })
    }
}

#[async_trait]
impl Provider for ResProvider {
    fn scheme(&self) -> &'static str {
        "res"
    }
    fn spec(&self) -> Spec {
        Spec {
            backing: Backing::Remote,
            immutable: false,
            scope: Scope::Workspace,
            policy: Policy::ReadOnly,
        }
    }

    async fn list(&self, path: &str) -> Result<Vec<Entry>, VfsError> {
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Ok(vec![
                Entry {
                    name: "web".to_string(),
                    kind: crate::EntryKind::Directory,
                },
                Entry {
                    name: "mcp".to_string(),
                    kind: crate::EntryKind::Directory,
                },
            ]);
        }
        let (provider, rest) = self.route(path)?;
        provider.list(rest).await
    }

    async fn read(&self, path: &str) -> Result<ReadResult, VfsError> {
        let (provider, rest) = self.route(path)?;
        provider.read(rest).await
    }

    async fn write(&self, path: &str, bytes: &[u8]) -> Result<WriteResult, VfsError> {
        let _ = bytes;
        Err(VfsError::ReadOnly {
            path: path.to_string(),
        })
    }

    async fn stat(&self, path: &str) -> Result<Stat, VfsError> {
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Ok(Stat {
                kind: crate::EntryKind::Directory,
                size: 0,
                version: None,
            });
        }
        let (provider, rest) = self.route(path)?;
        provider.stat(rest).await
    }
}
