use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use async_trait::async_trait;
use nils_vfs::{McpServerConfig, MountTable};
use oi_kit_agent::machine::{EffectHandler, SessionLoader};
use oi_kit_agent::operation::{ConversationEffect, Emitter};
use oi_kit_provider_types::conversation::Conversation;
use oi_kit_provider_types::conversation::message::Message;
use oi_kit_provider_types::conversation::token_usage::ProviderUsage;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::ApprovalMode;
use crate::effect::NilsEffect;
use crate::exec::{BrokerExecLauncher, SessionSandboxCtx};
use crate::jobs::JobRegistry;
use crate::namespace::{NamespaceRegistry, UnmountOutcome, mount_active};
use crate::session::NilsSession;

const SESSION_VERSION: u8 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionMeta {
    version: u8,
    id: String,
    workspace: PathBuf,
    provider: String,
    model: String,
    created_at: String,
    title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Event {
    Message { message: Message },
    Conversation { conversation: Conversation },
    Usage { usage: Box<ProviderUsage> },
    Title { title: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EventRecord {
    v: u8,
    seq: u64,
    ts: String,
    #[serde(flatten)]
    event: Event,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub workspace: PathBuf,
    pub provider: String,
    pub model: String,
    pub created_at: String,
    pub title: Option<String>,
}

pub struct NilsStore {
    root: PathBuf,
    mcp_servers: Vec<(String, McpServerConfig)>,
    seq: Mutex<HashMap<String, u64>>,
    /// Per-session FUSE namespace handles (D18). One registry per store:
    /// it is not process-global, and `NilsSession` never carries a
    /// handle.
    namespaces: Arc<NamespaceRegistry>,
}

impl NilsStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_mcp(root, Vec::new())
    }

    pub fn with_mcp(root: impl Into<PathBuf>, mcp_servers: Vec<(String, McpServerConfig)>) -> Self {
        Self {
            root: root.into(),
            mcp_servers,
            seq: Mutex::new(HashMap::new()),
            namespaces: Arc::new(NamespaceRegistry::new()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        if id.is_empty() || id.contains('/') || id.contains("..") {
            anyhow::bail!("invalid session id");
        }
        let directory = self.session_dir(id);
        // Best effort: release the live mount first. A busy mount (a shell
        // still runs inside it) is left for the daemon-start sweep; the
        // delete continues either way (D18).
        if let UnmountOutcome::Busy(reason) = self.namespaces.unmount(id) {
            tracing::warn!(
                %reason,
                "session {id} namespace mount is busy; leaving it for the daemon-start sweep"
            );
        }
        if directory.exists() {
            remove_session_dir(&directory)?;
        }
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<SessionInfo>> {
        let directory = self.root.join("sessions");
        if !directory.exists() {
            return Ok(Vec::new());
        }
        let mut sessions = Vec::new();
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if !file_type.is_dir() {
                continue;
            }
            let Ok(meta) = self.load_meta(&entry.file_name().to_string_lossy()) else {
                continue;
            };
            sessions.push(SessionInfo {
                id: meta.id,
                workspace: meta.workspace,
                provider: meta.provider,
                model: meta.model,
                created_at: meta.created_at,
                title: meta.title,
            });
        }
        sessions.sort_by(|left, right| right.created_at.cmp(&left.created_at));
        Ok(sessions)
    }

    fn session_dir(&self, id: &str) -> PathBuf {
        self.root.join("sessions").join(id)
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("meta.json")
    }

    fn events_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("events.jsonl")
    }

    /// The session's namespace mountpoint: `state_dir/sessions/<id>/ns`, a
    /// subdirectory of the session dir so the JSONL store is never
    /// shadowed by the projection (0005 section 3.1).
    fn ns_root(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("ns")
    }

    pub fn create(
        &self,
        workspace: impl Into<PathBuf>,
        provider: impl Into<String>,
        model: impl Into<String>,
        mode: ApprovalMode,
        title: Option<String>,
    ) -> Result<NilsSession> {
        let workspace: PathBuf = workspace.into();
        let id = Uuid::new_v4().to_string();
        let dir = self.session_dir(&id);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("create session dir {}", dir.display()))?;
        let meta = SessionMeta {
            version: SESSION_VERSION,
            id: id.clone(),
            workspace: workspace.clone(),
            provider: provider.into(),
            model: model.into(),
            created_at: chrono::Utc::now().to_rfc3339(),
            title: title.clone(),
        };
        write_meta(&self.meta_path(&id), &meta)?;
        std::fs::write(self.events_path(&id), b"")
            .with_context(|| format!("create events file for {id}"))?;
        self.seq.lock().unwrap().insert(id.clone(), 0);
        let mounts = Arc::new(MountTable::new_with_mcp(
            workspace.clone(),
            self.mcp_servers.clone(),
        )?);
        // Mount the per-session namespace (D18): idempotent per session id,
        // degrading to Vfs instead of failing session creation.
        let namespace = self
            .namespaces
            .ensure(&id, mounts.clone(), self.ns_root(&id));
        // The /proc/exec launch verb (D24): the session owns the job
        // registry and the launcher; the launcher reads the process-wide
        // exec policy lazily at launch time (the approval router may be
        // injected after session construction).
        let jobs = Arc::new(JobRegistry::new());
        let launcher = Arc::new(BrokerExecLauncher::new(
            jobs.clone(),
            SessionSandboxCtx {
                session_id: id.clone(),
                workspace: workspace.clone(),
                mounts: mounts.clone(),
                ns_mode: namespace.mode,
                ns_root: namespace.ns_root.clone(),
                mode,
            },
        ));
        let mut session = NilsSession::new_with_launcher(
            id,
            workspace,
            mounts,
            meta.provider,
            meta.model,
            mode,
            namespace,
            jobs,
            launcher,
        );
        session.title = title;
        Ok(session)
    }

    pub(crate) fn append_event(&self, id: &str, event: Event) -> Result<u64> {
        let mut seq = self.seq.lock().unwrap();
        let next = seq.get(id).copied().unwrap_or(0) + 1;
        seq.insert(id.to_string(), next);
        let record = EventRecord {
            v: SESSION_VERSION,
            seq: next,
            ts: chrono::Utc::now().to_rfc3339(),
            event,
        };
        let line = serde_json::to_string(&record)?;
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.events_path(id))
            .with_context(|| format!("open events for {id}"))?;
        writeln!(file, "{line}")?;
        Ok(next)
    }

    pub fn append_message(&self, id: &str, message: Message) -> Result<u64> {
        self.append_event(id, Event::Message { message })
    }

    fn read_events(&self, id: &str) -> Result<Vec<EventRecord>> {
        let path = self.events_path(id);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("read events {}", path.display()))?;
        let mut records = Vec::new();
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<EventRecord>(line) {
                Ok(record) if record.v == SESSION_VERSION => records.push(record),
                Ok(record) => anyhow::bail!(
                    "session {id} event version {} is not supported (expected {SESSION_VERSION})",
                    record.v
                ),
                Err(error) => {
                    tracing::warn!(%error, "skipping malformed session event");
                }
            }
        }
        Ok(records)
    }

    fn load_meta(&self, id: &str) -> Result<SessionMeta> {
        let path = self.meta_path(id);
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("read session meta {}", path.display()))?;
        let meta: SessionMeta = serde_json::from_str(&raw)
            .with_context(|| format!("parse session meta {}", path.display()))?;
        Ok(meta)
    }
}

#[async_trait]
impl SessionLoader<NilsSession> for NilsStore {
    async fn load(&self, session_id: &str) -> Result<NilsSession> {
        let meta = self.load_meta(session_id)?;
        let records = self.read_events(session_id)?;
        let mut messages: Vec<Message> = Vec::new();
        let mut title = meta.title.clone();
        for record in &records {
            match &record.event {
                Event::Message { message } => messages.push(message.clone()),
                Event::Conversation { conversation } => {
                    messages = conversation.messages().clone();
                }
                Event::Title { title: next } => title = Some(next.clone()),
                Event::Usage { .. } => {}
            }
        }
        let max_seq = records.last().map_or(0, |record| record.seq);
        self.seq
            .lock()
            .unwrap()
            .insert(session_id.to_string(), max_seq);
        let mounts = Arc::new(MountTable::new_with_mcp(
            meta.workspace.clone(),
            self.mcp_servers.clone(),
        )?);
        // Loading re-uses the live mount when the registry still holds it
        // (idempotent per session id); after a daemon restart the registry
        // is empty and the mount is created anew.
        let namespace = self
            .namespaces
            .ensure(&meta.id, mounts.clone(), self.ns_root(&meta.id));
        // The /proc/exec launch verb (D24), as in create: the launcher
        // reads the process-wide exec policy lazily at launch time.
        let jobs = Arc::new(JobRegistry::new());
        let launcher = Arc::new(BrokerExecLauncher::new(
            jobs.clone(),
            SessionSandboxCtx {
                session_id: meta.id.clone(),
                workspace: meta.workspace.clone(),
                mounts: mounts.clone(),
                ns_mode: namespace.mode,
                ns_root: namespace.ns_root.clone(),
                mode: ApprovalMode::Ask,
            },
        ));
        let mut session = NilsSession::new_with_launcher(
            meta.id,
            meta.workspace,
            mounts,
            meta.provider,
            meta.model,
            ApprovalMode::Ask,
            namespace,
            jobs,
            launcher,
        );
        session.title = title;
        session.conversation = Some(Conversation::new_unvalidated(messages));
        Ok(session)
    }
}

#[async_trait]
impl EffectHandler<NilsSession, NilsEffect> for NilsStore {
    async fn apply_effects(
        &self,
        session: &NilsSession,
        effects: &mut [NilsEffect],
        _emit: &Emitter,
    ) -> Result<()> {
        for effect in effects.iter_mut() {
            match effect {
                NilsEffect::Conversation(ConversationEffect::AppendMessage(message)) => {
                    self.append_event(
                        &session.id,
                        Event::Message {
                            message: message.clone(),
                        },
                    )?;
                }
                NilsEffect::Conversation(ConversationEffect::ReplaceConversation(conversation)) => {
                    self.append_event(
                        &session.id,
                        Event::Conversation {
                            conversation: conversation.clone(),
                        },
                    )?;
                }
                NilsEffect::Conversation(_) => {}
                NilsEffect::Usage(usage) => {
                    self.append_event(
                        &session.id,
                        Event::Usage {
                            usage: Box::new((**usage).clone()),
                        },
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn write_meta(path: &Path, meta: &SessionMeta) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let raw = serde_json::to_string_pretty(meta)?;
    std::fs::write(&tmp, raw).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename {}", path.display()))?;
    Ok(())
}

/// Removes a session directory without ever descending into an active
/// FUSE mount: a recursive delete through a live projection would delete
/// workspace files through `/work`. A mount that is still active (the
/// registry could not release it) leaves its session directory in place
/// for the daemon-start sweep (D18).
fn remove_session_dir(directory: &Path) -> Result<()> {
    let ns_root = directory.join("ns");
    if mount_active(&ns_root) {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_name() == "ns" {
                continue;
            }
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
        return Ok(());
    }
    std::fs::remove_dir_all(directory)
        .with_context(|| format!("delete session dir {}", directory.display()))?;
    Ok(())
}

impl NilsStore {
    pub fn set_title(&self, id: &str, title: impl Into<String>) -> Result<()> {
        self.append_event(
            id,
            Event::Title {
                title: title.into(),
            },
        )?;
        Ok(())
    }
}
