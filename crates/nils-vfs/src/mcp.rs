use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use oi_kit_agent::action_required_manager::ActionRequiredManager;
use oi_kit_agent::mcp::client::{
    ConnectContext, GooseMcpClientCapabilities, McpClient, McpClientTrait,
};
use oi_kit_agent::mcp::spawn_stdio;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use rmcp::model::ResourceContents;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{Entry, EntryKind, Provider, ReadResult, Stat, VfsError, WriteResult};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// The operator explicitly opted this server out of the spawn
    /// sandbox (D22, 0005 section 5.5). Default: contained like every
    /// other agent-spawned child.
    #[serde(default)]
    pub unsandboxed: bool,
}

/// Host-provided hook applying spawn-time containment to MCP stdio
/// children (D22, 0005 section 5.5). The host (nils-core) builds it from
/// the sandbox crate; nils-vfs stays agnostic of landlock specifics.
/// An implementation returns Err to abort the spawn (fail closed).
pub trait SpawnSandbox: Send + Sync {
    fn apply(&self, command: &mut tokio::process::Command) -> std::io::Result<()>;
}

pub struct McpProvider {
    servers: HashMap<String, McpServerConfig>,
    working_dir: PathBuf,
    clients: tokio::sync::Mutex<HashMap<String, Arc<McpClient>>>,
    sandbox: Option<Arc<dyn SpawnSandbox>>,
}

impl McpProvider {
    pub fn new(
        servers: Vec<(String, McpServerConfig)>,
        working_dir: PathBuf,
        sandbox: Option<Arc<dyn SpawnSandbox>>,
    ) -> Self {
        Self {
            servers: servers.into_iter().collect(),
            working_dir,
            clients: tokio::sync::Mutex::new(HashMap::new()),
            sandbox,
        }
    }

    /// The containment hook for a server, or None when it is opted out
    /// (`unsandboxed = true`) or no hook was wired (tests, minimal hosts).
    fn sandbox_for(&self, config: &McpServerConfig) -> Option<&Arc<dyn SpawnSandbox>> {
        if config.unsandboxed {
            None
        } else {
            self.sandbox.as_ref()
        }
    }

    async fn client(&self, name: &str) -> Result<Arc<McpClient>, VfsError> {
        if let Some(client) = self.clients.lock().await.get(name) {
            return Ok(Arc::clone(client));
        }
        let config = self.servers.get(name).ok_or_else(|| VfsError::NotFound {
            path: format!("mcp/{name}"),
        })?;
        let mut command = tokio::process::Command::new(&config.command);
        command.args(&config.args).envs(&config.env);
        // D22 (0005 section 5.5): an MCP stdio child is an agent-spawned
        // process like any other; contain it unless the operator opted
        // this server out explicitly.
        match self.sandbox_for(config) {
            Some(sandbox) => {
                sandbox.apply(&mut command).map_err(|error| {
                    VfsError::Io(format!("sandbox for mcp server {name}: {error}"))
                })?;
            }
            None if config.unsandboxed => {
                tracing::warn!(server = %name, "MCP server runs UNSANDBOXED (unsandboxed = true)");
            }
            None => {}
        }
        let context = ConnectContext {
            timeout: Duration::from_secs(30),
            client_name: "nils".to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            capabilities: GooseMcpClientCapabilities {
                mcpui: false,
                host_info: None,
                elicitation_handler: None,
                protocol_version: None,
            },
            working_dir: self.working_dir.clone(),
            docker_container: None,
            action_required: Arc::new(ActionRequiredManager::new()),
            tools_version: Arc::new(AtomicU64::new(0)),
            trace_context: None,
        };
        // D22 gap (0005 section 5.5): oi-kit alpha.16's spawn_stdio exposes
        // no Command hook, so MCP stdio children stay UNSANDBOXED this
        // cycle - unlike shell children, they never pass through
        // nils_sandbox::apply_sandbox. `nils doctor` surfaces the gap; closing
        // it needs an oi-kit hook. Do not "fix" this by wrapping the command
        // in a shell: that would change the child's process semantics.
        let client = spawn_stdio(command, context)
            .await
            .map_err(|error| VfsError::Io(error.to_string()))?;
        let client = Arc::new(client);
        self.clients
            .lock()
            .await
            .insert(name.to_string(), Arc::clone(&client));
        Ok(client)
    }

    fn split(path: &str) -> (&str, Option<&str>) {
        let path = path.trim_matches('/');
        match path.split_once('/') {
            Some((server, rest)) => (server, Some(rest)),
            None => (path, None),
        }
    }
}

#[async_trait]
impl Provider for McpProvider {
    fn scheme(&self) -> &'static str {
        "res"
    }

    async fn list(&self, path: &str) -> Result<Vec<Entry>, VfsError> {
        let path = path.trim_matches('/');
        if path == "mcp" {
            return Ok(self
                .servers
                .keys()
                .map(|name| Entry {
                    name: name.clone(),
                    kind: EntryKind::Directory,
                })
                .collect());
        }
        let Some(rest) = path.strip_prefix("mcp/") else {
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        };
        let (server, tail) = Self::split(rest);
        if tail.is_some() {
            return Err(VfsError::NotDirectory {
                path: path.to_string(),
            });
        }
        let client = self.client(server).await?;
        let listed = client
            .list_resources("nils", None, CancellationToken::new())
            .await
            .map_err(|error| VfsError::Io(error.to_string()))?;
        Ok(listed
            .resources
            .into_iter()
            .map(|resource| Entry {
                name: encode_uri(&resource.uri),
                kind: EntryKind::File,
            })
            .collect())
    }

    async fn read(&self, path: &str) -> Result<ReadResult, VfsError> {
        let path = path.trim_matches('/');
        let Some(rest) = path.strip_prefix("mcp/") else {
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        };
        let (server, tail) = Self::split(rest);
        let Some(encoded) = tail else {
            return Err(VfsError::NotDirectory {
                path: path.to_string(),
            });
        };
        let uri = decode_uri(encoded);
        let client = self.client(server).await?;
        let result = client
            .read_resource("nils", &uri, CancellationToken::new())
            .await
            .map_err(|error| VfsError::Io(error.to_string()))?;
        let mut bytes = Vec::new();
        let mut mime = "application/octet-stream".to_string();
        for content in result.contents {
            match content {
                ResourceContents::TextResourceContents {
                    text, mime_type, ..
                } => {
                    if let Some(mime_type) = mime_type {
                        mime = mime_type;
                    }
                    bytes.extend_from_slice(text.as_bytes());
                }
                ResourceContents::BlobResourceContents {
                    blob, mime_type, ..
                } => {
                    if let Some(mime_type) = mime_type {
                        mime = mime_type;
                    }
                    let decoded = base64::engine::general_purpose::STANDARD
                        .decode(blob)
                        .map_err(|error| VfsError::Io(error.to_string()))?;
                    bytes.extend_from_slice(&decoded);
                }
                _ => {}
            }
        }
        Ok(ReadResult {
            bytes,
            mime,
            version: None,
        })
    }

    async fn write(&self, path: &str, _bytes: &[u8]) -> Result<WriteResult, VfsError> {
        Err(VfsError::ReadOnly {
            path: path.to_string(),
        })
    }

    async fn stat(&self, path: &str) -> Result<Stat, VfsError> {
        let path = path.trim_matches('/');
        if path == "mcp" {
            return Ok(Stat {
                kind: EntryKind::Directory,
                size: 0,
                version: None,
            });
        }
        let Some(rest) = path.strip_prefix("mcp/") else {
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        };
        let (server, tail) = Self::split(rest);
        if tail.is_none() {
            if self.servers.contains_key(server) {
                return Ok(Stat {
                    kind: EntryKind::Directory,
                    size: 0,
                    version: None,
                });
            }
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        }
        let read = self.read(path).await?;
        Ok(Stat {
            kind: EntryKind::File,
            size: read.bytes.len() as u64,
            version: None,
        })
    }
}

fn encode_uri(uri: &str) -> String {
    utf8_percent_encode(uri, NON_ALPHANUMERIC).to_string()
}

fn decode_uri(value: &str) -> String {
    percent_decode_str(value).decode_utf8_lossy().to_string()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::MountTable;
    use std::collections::HashMap;

    struct RecordingSpawner {
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl SpawnSandbox for RecordingSpawner {
        fn apply(&self, command: &mut tokio::process::Command) -> std::io::Result<()> {
            self.calls.lock().unwrap().push(format!("{command:?}"));
            Ok(())
        }
    }

    fn provider_with(
        config: McpServerConfig,
        sandbox: Option<Arc<dyn SpawnSandbox>>,
    ) -> McpProvider {
        McpProvider::new(
            vec![("demo".to_string(), config)],
            std::env::temp_dir(),
            sandbox,
        )
    }

    fn demo_config(unsandboxed: bool) -> McpServerConfig {
        McpServerConfig {
            command: "true".to_string(),
            args: Vec::new(),
            env: HashMap::new(),
            unsandboxed,
        }
    }

    #[test]
    fn sandbox_is_wired_by_default() {
        let provider = provider_with(
            demo_config(false),
            Some(Arc::new(RecordingSpawner {
                calls: std::sync::Mutex::new(Vec::new()),
            })),
        );
        let config = provider.servers.get("demo").unwrap();
        assert!(provider.sandbox_for(config).is_some());
    }

    #[test]
    fn unsandboxed_true_opts_out_of_containment() {
        let provider = provider_with(
            demo_config(true),
            Some(Arc::new(RecordingSpawner {
                calls: std::sync::Mutex::new(Vec::new()),
            })),
        );
        let config = provider.servers.get("demo").unwrap();
        assert!(provider.sandbox_for(config).is_none());
    }

    #[test]
    fn absent_hook_leaves_the_child_untouched() {
        let provider = provider_with(demo_config(false), None);
        let config = provider.servers.get("demo").unwrap();
        assert!(provider.sandbox_for(config).is_none());
    }

    #[tokio::test]
    async fn reads_a_resource_from_a_live_mcp_server() {
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/mcp_resource_server.py"
        );
        if !std::path::Path::new(&fixture).exists() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let config = McpServerConfig {
            command: "python3".to_string(),
            args: vec![fixture.to_string()],
            env: HashMap::new(),
            unsandboxed: true,
        };
        let table =
            MountTable::new_with_mcp(directory.path(), vec![("demo".to_string(), config)]).unwrap();
        let servers = table.list_path("/res/mcp").await.unwrap();
        assert_eq!(servers.len(), 1);
        let resources = table.list_path("/res/mcp/demo").await.unwrap();
        assert_eq!(resources.len(), 1);
        let name = &resources[0].name;
        let path = format!("/res/mcp/demo/{name}");
        let read = table.read(&path).await.unwrap();
        assert_eq!(String::from_utf8(read.bytes).unwrap(), "hello from mcp");
    }
}
