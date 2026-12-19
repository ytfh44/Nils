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

/// Host-side sandbox injection for MCP stdio children (D22, 0005 section
/// 5.5): an agent-spawned MCP server gets the same containment as the
/// shell's children — workspace writable, system read-only, /tmp writable,
/// per the [sandbox] network/extras config. The policy is derived once at
/// mount-table build time; the runtime is read live so an uninitialized
/// runtime means "no-op", never an error.
struct McpSpawner {
    policy: nils_sandbox::SandboxPolicy,
}

impl nils_vfs::SpawnSandbox for McpSpawner {
    fn apply(&self, command: &mut tokio::process::Command) -> std::io::Result<()> {
        let Some(runtime) = nils_sandbox::SandboxRuntime::get() else {
            return Ok(());
        };
        nils_sandbox::apply_sandbox(command, &self.policy, runtime)
    }
}

fn mcp_spawner(workspace: &Path) -> Option<Arc<dyn nils_vfs::SpawnSandbox>> {
    let runtime = nils_sandbox::SandboxRuntime::get()?;
    if !runtime.active() {
        return None;
    }
    Some(Arc::new(McpSpawner {
        policy: nils_sandbox::SandboxPolicy::for_workspace(workspace, runtime),
    }))
}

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
    #[serde(default)]
    mode: ApprovalMode,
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
    /// The shared (MountTable, JobRegistry) per session, kept for the
    /// lifetime of the session so every load sees the same in-memory state:
    /// /mem persists across loads and /proc keeps background jobs. Created
    /// once per session id, evicted on delete.
    contexts: Mutex<HashMap<String, SessionContext>>,
    /// Per-session FUSE namespace handles (D18). One registry per store:
    /// it is not process-global, and `NilsSession` never carries a
    /// handle.
    namespaces: Arc<NamespaceRegistry>,
}

struct SessionContext {
    mounts: Arc<MountTable>,
    jobs: Arc<JobRegistry>,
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
            contexts: Mutex::new(HashMap::new()),
            namespaces: Arc::new(NamespaceRegistry::new()),
        }
    }

    /// Returns the session's shared (mount table, job registry), reusing
    /// the cached pair when this session id is already known. The first
    /// call (create or first post-restart load) builds them and caches.
    fn session_context(
        &self,
        id: &str,
        workspace: &Path,
    ) -> Result<(Arc<MountTable>, Arc<JobRegistry>)> {
        if let Some(ctx) = self.contexts.lock().unwrap().get(id) {
            return Ok((ctx.mounts.clone(), ctx.jobs.clone()));
        }
        let mcp_sandbox = mcp_spawner(workspace);
        let mounts = Arc::new(MountTable::new_with_mcp_sandboxed(
            workspace.to_path_buf(),
            self.mcp_servers.clone(),
            mcp_sandbox,
        )?);
        let jobs = Arc::new(JobRegistry::new());
        self.contexts.lock().unwrap().insert(
            id.to_string(),
            SessionContext {
                mounts: mounts.clone(),
                jobs: jobs.clone(),
            },
        );
        Ok((mounts, jobs))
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
        // Release the cached table/jobs for this session.
        self.contexts.lock().unwrap().remove(id);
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
            mode,
        };
        write_meta(&self.meta_path(&id), &meta)?;
        std::fs::write(self.events_path(&id), b"")
            .with_context(|| format!("create events file for {id}"))?;
        self.seq.lock().unwrap().insert(id.clone(), 0);
        let (mounts, jobs) = self.session_context(&id, &workspace)?;
        // Mount the per-session namespace (D18): idempotent per session id,
        // degrading to Vfs instead of failing session creation.
        let namespace = self
            .namespaces
            .ensure(&id, mounts.clone(), self.ns_root(&id));
        // The /proc/exec launch verb (D24): the session owns the job
        // registry (shared via the session context) and the launcher; the
        // launcher reads the process-wide exec policy lazily at launch time
        // (the approval router may be injected after session construction).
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
        // Loading re-uses the cached (mounts, jobs) pair when this session
        // id is known to this store; the namespace registry is idempotent
        // per session id, so the FUSE projection and the /mem view stay
        // consistent across loads.
        let (mounts, jobs) = self.session_context(&meta.id, &meta.workspace)?;
        let namespace = self
            .namespaces
            .ensure(&meta.id, mounts.clone(), self.ns_root(&meta.id));
        let launcher = Arc::new(BrokerExecLauncher::new(
            jobs.clone(),
            SessionSandboxCtx {
                session_id: meta.id.clone(),
                workspace: meta.workspace.clone(),
                mounts: mounts.clone(),
                ns_mode: namespace.mode,
                ns_root: namespace.ns_root.clone(),
                mode: meta.mode,
            },
        ));
        let mut session = NilsSession::new_with_launcher(
            meta.id,
            meta.workspace,
            mounts,
            meta.provider,
            meta.model,
            meta.mode,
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

#[cfg(test)]
mod tests {
    use super::*;
    use oi_kit_agent::machine::SessionLoader;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn path(&self) -> &Path {
            &self.path
        }

        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "nils-store-test-{}-{tag}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp root");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn temp_workspace() -> TempDir {
        TempDir::new("ws")
    }

    #[tokio::test]
    async fn mem_survives_reload_within_store() {
        let dir = temp_workspace();
        let store = NilsStore::new(dir.path());
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let created = store
            .create(&ws, "mock", "m", ApprovalMode::Ask, None)
            .expect("create");
        created
            .mounts
            .write("/mem/note.txt", b"hello mem")
            .await
            .expect("write to /mem");
        let id = created.id.clone();
        let before = created.conversation.clone();
        let _ = before;
        drop(created);
        let reloaded = store.load(&id).await.expect("load");
        let bytes = reloaded
            .mounts
            .read("/mem/note.txt")
            .await
            .expect("read from /mem after reload");
        assert_eq!(bytes.bytes, b"hello mem");
    }

    #[tokio::test]
    async fn background_jobs_survive_reload() {
        let dir = temp_workspace();
        let store = NilsStore::new(dir.path());
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let created = store
            .create(&ws, "mock", "m", ApprovalMode::Ask, None)
            .expect("create");
        let job = created
            .jobs
            .spawn_shell("sleep 30".to_string())
            .await
            .expect("spawn background job");
        let id = created.id.clone();
        drop(created);
        let reloaded = store.load(&id).await.expect("load");
        assert!(
            reloaded.jobs.status(job).is_some(),
            "the reloaded session sees the background job"
        );
        let _ = reloaded.jobs.cancel(job);
    }

    #[tokio::test]
    async fn load_restores_persisted_approval_mode() {
        let dir = temp_workspace();
        let store = NilsStore::new(dir.path());
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let created = store
            .create(&ws, "mock", "m", ApprovalMode::Auto, None)
            .expect("create");
        let id = created.id.clone();
        let reloaded = store.load(&id).await.expect("load");
        assert_eq!(reloaded.mode, ApprovalMode::Auto);
    }

    #[test]
    fn meta_without_mode_parses_as_ask() {
        let raw = r#"{"version":1,"id":"abc","workspace":"/tmp/ws","provider":"mock","model":"m","created_at":"2026-01-01T00:00:00Z","title":null}"#;
        let meta: SessionMeta = serde_json::from_str(raw).expect("legacy meta parses");
        assert_eq!(meta.mode, ApprovalMode::Ask);
    }
}
