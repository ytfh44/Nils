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
            // Deliberate deviation from D7 ("remote backings are immutable"):
            // /res/web supports write-back via HTTP PUT, so the mount has to
            // be read-write for the edit tool to reach WebProvider::write.
            // Write permission is still refused per subtree in write:
            // /res/mcp is read-only because MCP resources have no write API.
            policy: Policy::ReadWrite,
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
        let path = path.trim_matches('/');
        if path == "mcp" || path.starts_with("mcp/") {
            // MCP resources are read-only: the protocol has no resource write
            // method, so there is nothing to PUT back. Name the escape hatch
            // rather than reporting a bare read-only mount.
            return Err(VfsError::ReadOnly {
                path: format!(
                    "{path} (MCP resources have no write API; copy the file to /work instead)"
                ),
            });
        }
        if path == "web" || path.starts_with("web/") {
            return self.web.write(path, bytes).await;
        }
        Err(VfsError::NotFound {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> ResProvider {
        let web = Arc::new(WebProvider::new().unwrap());
        let mcp = Arc::new(McpProvider::new(
            Vec::new(),
            std::path::PathBuf::from("."),
            None,
        ));
        ResProvider::new(web, mcp)
    }

    #[test]
    fn mount_spec_is_read_write_for_web_write_back() {
        let spec = provider().spec();
        assert_eq!(spec.backing, Backing::Remote);
        assert!(!spec.immutable);
        assert_eq!(spec.policy, Policy::ReadWrite);
    }

    #[tokio::test]
    async fn mcp_writes_are_refused_with_guidance() {
        let provider = provider();
        for path in ["mcp", "mcp/demo/resource"] {
            let error = provider.write(path, b"x").await.unwrap_err();
            assert!(
                matches!(error, VfsError::ReadOnly { .. }),
                "{path}: {error:?}"
            );
            assert!(error.to_string().contains("/work"), "{path}: {error}");
        }
    }

    #[tokio::test]
    async fn unknown_subtree_writes_are_not_found() {
        let provider = provider();
        assert!(matches!(
            provider.write("", b"x").await,
            Err(VfsError::NotFound { .. })
        ));
        assert!(matches!(
            provider.write("nope/x", b"x").await,
            Err(VfsError::NotFound { .. })
        ));
    }
}
