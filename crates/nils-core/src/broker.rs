//! The broker: typed tool calls from the control plane (D20, D21).
//!
//! The broker is the hinge between the control plane (the `nils tool` CLI
//! and the WS daemon) and the typed tool set: one entry point that resolves
//! the call's context (session-scoped or ephemeral), reuses the existing
//! classify/tier/matrix approval machinery unchanged, executes through
//! `crate::tools::NilsToolProvider`, and audits every call to
//! `state_dir/audit/broker.jsonl` (0005 sections 4.2, 4.5).
//!
//! Layering (0005 section 4.6): the broker lives in `nils-core` and never
//! depends on `nils-acp`. The approval round-trip crosses that seam through
//! the `BrokerApproval` trait, implemented on the ACP side and injected at
//! daemon start via `NilsBroker::set_approval`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Result;
use async_trait::async_trait;
use nils_vfs::MountTable;
use oi_kit_agent::events::AgentEvent;
use oi_kit_agent::machine::SessionLoader;
use oi_kit_agent::operation::Emitter;
use oi_kit_agent::tool::ToolProvider;
use oi_kit_agent::tool_approval::{ApprovalDecision, ToolApproval};
use oi_kit_provider_types::conversation::Conversation;
use oi_kit_provider_types::conversation::message::ToolRequest;
use oi_kit_provider_types::permission::Permission;
use rmcp::model::{CallToolRequestParams, CallToolResult, JsonObject};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::approval::{NilsToolApproval, ToolTier, classify};
use crate::config::{ApprovalMatrix, ApprovalMode};
use crate::namespace::NamespaceState;
use crate::session::NilsSession;
use crate::store::NilsStore;
use crate::tools::NilsToolProvider;

/// The nine builtin tools, in schema order. `nils/tool/list` serializes
/// them; increment 3 appends discovered CLI tools with `source: "cli"`.
pub const BUILTIN_TOOLS: &[&str] = &[
    "read", "write", "edit", "ls", "grep", "glob", "shell", "ns", "help",
];

/// The audit log file under the audit dir (0005 section 4.5).
const AUDIT_FILE: &str = "broker.jsonl";

/// The audit record version.
const AUDIT_VERSION: u8 = 1;

/// The audit `args` field is a serde_json string truncated to this many
/// bytes on a char boundary.
const AUDIT_ARGS_LIMIT: usize = 4096;

/// A tool call arriving at the broker from the control plane (0005 section
/// 4.1): the `nils/tool/call` WS params, in typed form.
#[derive(Debug, Clone)]
pub struct BrokerRequest {
    /// The tool name (one of `BUILTIN_TOOLS` today; discovered CLIs in
    /// increment 3).
    pub tool: String,
    /// The tool arguments as received from the control plane.
    pub args: Value,
    /// The session the call attaches to (`NILS_SESSION_ID` or
    /// `--session`): the call resolves against that session's MountTable,
    /// jobs, and workspace (0005 section 4.2).
    pub session: Option<String>,
    /// The workspace for an ephemeral call; ignored for session-scoped calls.
    pub workspace: Option<PathBuf>,
    /// The recursion depth (0005 section 4.4): `shell` is denied at depth
    /// >= 1.
    pub depth: u32,
    /// Whether the caller has a terminal (stdin is a tty): the approval
    /// routing prefers the caller's TTY (D21).
    pub tty: bool,
    /// The caller's working directory (audited).
    pub cwd: Option<PathBuf>,
    /// The caller's process id (audited).
    pub pid: Option<u32>,
    /// The caller's parent process id (audited).
    pub ppid: Option<u32>,
}

/// The outcome of one broker call. `status`, `decision`, and `content`
/// are the stable wire contract the CLI and WS clients depend on.
#[derive(Debug, Clone)]
pub struct BrokerOutcome {
    /// `"ok"`, `"error"`, or `"denied"`.
    pub status: &'static str,
    /// The tool output, the tool error, or the denial reason with a next
    /// step (0002 rule 7).
    pub content: String,
    /// The approval decision that led here: `"allow"`, `"deny"`, `"none"`
    /// (no decision reached), or one of the mapped permissions
    /// (`"allow_once"`, `"always_allow"`, `"deny_once"`, `"always_deny"`,
    /// `"cancel"`).
    pub decision: String,
    /// The audit sequence number, when the audit write succeeded.
    pub audit_seq: Option<u64>,
}

/// One approval question routed out of the broker (D21).
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    /// The tool the call targets.
    pub tool: String,
    /// The arguments as pretty JSON, for a human reader.
    pub args_pretty: String,
    /// The prompt produced by the approval machinery, when it has one.
    pub prompt: Option<String>,
    /// The session the call is attached to, for session-client routing.
    pub session: Option<String>,
    /// The connection that made the call, for caller-channel routing.
    pub caller_id: Option<String>,
    /// Whether the caller has a terminal.
    pub tty: bool,
}

/// The approval channel seam (0005 section 4.6): `nils-core` never depends
/// on `nils-acp`, so the round-trip is a trait the ACP side implements and
/// injects at daemon start.
#[async_trait]
pub trait BrokerApproval: Send + Sync {
    /// Routes one approval question. An `Err` means no channel could carry
    /// it; the broker then denies with a next-step.
    async fn request(&self, req: ApprovalRequest) -> Result<Permission>;
}

/// The default channel: nothing is wired, so every question fails and the
/// broker denies with a next-step (D21's last resort). The daemon and stdio
/// peers replace it with their real router at startup.
pub struct NoApprovalChannel;

#[async_trait]
impl BrokerApproval for NoApprovalChannel {
    async fn request(&self, _req: ApprovalRequest) -> Result<Permission> {
        anyhow::bail!("no approval channel available")
    }
}

/// The broker (D20): context resolution, approval, execution, and audit for
/// one tool call.
pub struct NilsBroker {
    store: Arc<NilsStore>,
    mode: ApprovalMode,
    matrix: ApprovalMatrix,
    /// The approval channel. Swappable at daemon start: `nilsd` builds the
    /// agent before it serves, so the real channel is injected afterwards
    /// (0005 section 4.6).
    approval: Mutex<Arc<dyn BrokerApproval>>,
    /// `state_dir/audit`, created 0700 on the first write.
    audit_dir: PathBuf,
    /// Per-process audit sequence, seeded at the first write from the
    /// current line count of the file.
    audit_seq: AtomicU64,
    audit_seeded: Mutex<bool>,
}

impl NilsBroker {
    pub fn new(
        store: Arc<NilsStore>,
        mode: ApprovalMode,
        matrix: ApprovalMatrix,
        approval: Arc<dyn BrokerApproval>,
        audit_dir: PathBuf,
    ) -> Self {
        Self {
            store,
            mode,
            matrix,
            approval: Mutex::new(approval),
            audit_dir,
            audit_seq: AtomicU64::new(0),
            audit_seeded: Mutex::new(false),
        }
    }

    /// Swaps the approval channel (daemon/stdio startup injection).
    pub fn set_approval(&self, approval: Arc<dyn BrokerApproval>) {
        *self.approval.lock().unwrap() = approval;
    }

    pub fn mode(&self) -> ApprovalMode {
        self.mode
    }

    pub fn audit_dir(&self) -> &Path {
        &self.audit_dir
    }

    /// Runs one broker call through the full pipeline (0005 section 4):
    /// recursion guard, context resolution, approval, execution, audit.
    ///
    /// `caller_id` identifies the connection that made the call, so an
    /// `Ask` decision can be routed back to it (D21).
    pub async fn call(&self, req: BrokerRequest, caller_id: Option<String>) -> BrokerOutcome {
        let started = Instant::now();
        let tier = classify(&req.tool);

        // (a) Recursion guard first (0005 section 4.4): a shell nested
        // inside a shell hop is denied before anything else runs.
        if req.depth >= 1 && req.tool == "shell" {
            return self
                .record(
                    &req,
                    tier,
                    "deny",
                    "denied",
                    "nested shell is denied by the broker\nnext: run it via the outer shell tool"
                        .to_string(),
                    started,
                )
                .await;
        }

        // (b) Context resolution (0005 section 4.2).
        let session = match self.resolve_context(&req).await {
            Ok(session) => session,
            Err((status, content)) => {
                let decision = if status == "denied" { "deny" } else { "none" };
                return self
                    .record(&req, tier, decision, status, content, started)
                    .await;
            }
        };

        // (c) Tier + approval: the existing machinery, reused unchanged
        // (D21). An Ask decision routes through the injected channel.
        let gate = self.gate(&req, &session, caller_id).await;

        // (d) Execute, then (e) audit (always, success or failure).
        match gate {
            Gate::Denied { content, decision } => {
                self.record(&req, tier, &decision, "denied", content, started)
                    .await
            }
            Gate::Allowed { decision } => {
                let (tx, mut rx) = mpsc::unbounded_channel::<AgentEvent>();
                let emit = Emitter::new(tx, CancellationToken::new());
                let request_id = format!("broker-{}", Uuid::new_v4());
                let call = CallToolRequestParams::new(req.tool.clone())
                    .with_arguments(args_object(&req.args));
                let result = NilsToolProvider
                    .call(&session, &request_id, call, &emit)
                    .await;
                // The broker callers do not consume events; drain and drop.
                drop(emit);
                let mut events = Vec::new();
                while let Ok(event) = rx.try_recv() {
                    events.push(event);
                }
                drop(events);
                match result {
                    Ok(tool_result) => {
                        let content = result_text(&tool_result);
                        self.record(&req, tier, &decision, "ok", content, started)
                            .await
                    }
                    Err(error) => {
                        let content = error.message.to_string();
                        self.record(&req, tier, &decision, "error", content, started)
                            .await
                    }
                }
            }
        }
    }

    /// Consults the approval machinery and routes an `Ask` through the
    /// injected channel.
    async fn gate(
        &self,
        req: &BrokerRequest,
        session: &NilsSession,
        caller_id: Option<String>,
    ) -> Gate {
        let approval = NilsToolApproval::new(self.mode, self.matrix.clone());
        let tool_request = ToolRequest {
            id: format!("broker-{}", Uuid::new_v4()),
            tool_call: Ok(
                CallToolRequestParams::new(req.tool.clone()).with_arguments(args_object(&req.args))
            ),
            metadata: None,
            tool_meta: None,
        };
        let conversation = Conversation::new_unvalidated(Vec::new());
        let requests = [&tool_request];
        let decision = match approval.check(session, &conversation, &requests).await {
            Ok(decisions) => decisions.into_iter().next(),
            Err(error) => {
                return Gate::Denied {
                    content: format!("approval check failed: {error}"),
                    decision: "deny".to_string(),
                };
            }
        };
        match decision {
            Some(ApprovalDecision::Allow) => Gate::Allowed {
                decision: "allow".to_string(),
            },
            Some(ApprovalDecision::Deny { reason }) => Gate::Denied {
                content: reason,
                decision: "deny".to_string(),
            },
            Some(ApprovalDecision::Ask { prompt }) => {
                let channel = self.approval.lock().unwrap().clone();
                let question = ApprovalRequest {
                    tool: req.tool.clone(),
                    args_pretty: pretty_args(&req.args),
                    prompt,
                    session: req.session.clone(),
                    caller_id,
                    tty: req.tty,
                };
                match channel.request(question).await {
                    Ok(permission) => match permission {
                        Permission::AllowOnce | Permission::AlwaysAllow => Gate::Allowed {
                            decision: permission_name(&permission).to_string(),
                        },
                        Permission::DenyOnce | Permission::AlwaysDeny | Permission::Cancel => {
                            Gate::Denied {
                                content: format!(
                                    "tool {} was denied by approval ({})",
                                    req.tool,
                                    permission_name(&permission)
                                ),
                                decision: permission_name(&permission).to_string(),
                            }
                        }
                    },
                    Err(error) => Gate::Denied {
                        content: format!(
                            "no approval channel available: {error}\nnext: rerun from an interactive terminal (stdin is a tty) or attach a session client"
                        ),
                        decision: "deny".to_string(),
                    },
                }
            }
            None => Gate::Denied {
                content: "approval produced no decision".to_string(),
                decision: "deny".to_string(),
            },
        }
    }

    /// Resolves the call's context (0005 section 4.2): the session's world
    /// when a session id is given, a throwaway workspace context otherwise.
    async fn resolve_context(
        &self,
        req: &BrokerRequest,
    ) -> std::result::Result<NilsSession, (&'static str, String)> {
        if let Some(id) = req.session.as_deref() {
            return self.store.load(id).await.map_err(|_| {
                (
                    "denied",
                    format!("no such session: {id}\nnext: run nils sessions list"),
                )
            });
        }
        let workspace = req
            .workspace
            .clone()
            .or_else(|| req.cwd.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let mounts = Arc::new(MountTable::new(&workspace).map_err(|error| {
            (
                "error",
                format!(
                    "workspace {}: {error}\nnext: pass an existing directory with --workspace",
                    workspace.display()
                ),
            )
        })?);
        Ok(NilsSession::new(
            format!("broker-{}", Uuid::new_v4()),
            workspace,
            mounts,
            "broker",
            "broker",
            self.mode,
            NamespaceState::vfs(None),
        ))
    }

    /// Writes the audit record and builds the outcome (0005 section 4.5).
    /// An audit failure never fails the call: it is logged and the outcome
    /// carries `audit_seq: None`.
    async fn record(
        &self,
        req: &BrokerRequest,
        tier: Option<ToolTier>,
        decision: &str,
        status: &'static str,
        content: String,
        started: Instant,
    ) -> BrokerOutcome {
        let audit_seq = self.write_audit(req, tier, decision, status, started);
        BrokerOutcome {
            status,
            content,
            decision: decision.to_string(),
            audit_seq,
        }
    }

    fn write_audit(
        &self,
        req: &BrokerRequest,
        tier: Option<ToolTier>,
        decision: &str,
        status: &str,
        started: Instant,
    ) -> Option<u64> {
        let cwd = req
            .cwd
            .clone()
            .or_else(|| req.workspace.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let record = json!({
            "v": AUDIT_VERSION,
            "ts": chrono::Utc::now().to_rfc3339(),
            "seq": self.next_audit_seq(),
            "pid": req.pid,
            "ppid": req.ppid,
            "cwd": cwd,
            "session": req.session,
            "tool": req.tool,
            "args": truncate_args(&req.args),
            "mode": mode_name(self.mode),
            "tier": tier_name(tier),
            "decision": decision,
            "status": status,
            "duration_ms": started.elapsed().as_millis().min(u64::MAX as u128) as u64,
        });
        let Ok(line) = serde_json::to_string(&record) else {
            tracing::warn!("broker audit record did not serialize");
            return None;
        };
        match append_audit_line(&self.audit_dir, &line) {
            Ok(()) => record.get("seq").and_then(Value::as_u64),
            Err(error) => {
                tracing::warn!(%error, "broker audit write failed");
                None
            }
        }
    }

    /// The next audit sequence number: an `AtomicU64` seeded at the first
    /// write from the current line count of the file.
    fn next_audit_seq(&self) -> u64 {
        let mut seeded = self.audit_seeded.lock().unwrap();
        if !*seeded {
            let existing = std::fs::read_to_string(self.audit_dir.join(AUDIT_FILE))
                .map(|raw| raw.lines().count())
                .unwrap_or(0);
            self.audit_seq.store(existing as u64, Ordering::Relaxed);
            *seeded = true;
        }
        drop(seeded);
        // The counter holds the last sequence already in the file (the seed),
        // so the next record is one past it.
        self.audit_seq.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// The outcome of the approval gate.
enum Gate {
    /// The call may execute, with the decision string for the audit.
    Allowed { decision: String },
    /// The call is denied, with the reason (and next step) for the caller.
    Denied { content: String, decision: String },
}

fn mode_name(mode: ApprovalMode) -> &'static str {
    match mode {
        ApprovalMode::Ask => "ask",
        ApprovalMode::Auto => "auto",
    }
}

fn tier_name(tier: Option<ToolTier>) -> &'static str {
    match tier {
        Some(ToolTier::Read) => "read",
        Some(ToolTier::Write) => "write",
        Some(ToolTier::Exec) => "exec",
        None => "unknown",
    }
}

fn permission_name(permission: &Permission) -> &'static str {
    match permission {
        Permission::AllowOnce => "allow_once",
        Permission::AlwaysAllow => "always_allow",
        Permission::DenyOnce => "deny_once",
        Permission::AlwaysDeny => "always_deny",
        Permission::Cancel => "cancel",
    }
}

fn args_object(args: &Value) -> JsonObject {
    match args {
        Value::Object(map) => map.clone(),
        _ => JsonObject::new(),
    }
}

fn pretty_args(args: &Value) -> String {
    serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string())
}

/// The audit `args` field: the JSON string, truncated to 4096 bytes on a
/// char boundary.
fn truncate_args(args: &Value) -> String {
    let raw = args.to_string();
    if raw.len() <= AUDIT_ARGS_LIMIT {
        return raw;
    }
    let mut end = AUDIT_ARGS_LIMIT.saturating_sub(3);
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &raw[..end])
}

/// Extracts the text of a tool result (the builtins return one text block).
fn result_text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text())
        .map(|text| text.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Appends one JSON line to `audit_dir/broker.jsonl`, creating the dir
/// 0700 and the file 0600 (0005 section 4.5).
fn append_audit_line(audit_dir: &Path, line: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(audit_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(audit_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = audit_dir.join(AUDIT_FILE);
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    writeln!(file, "{line}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ApprovalTier;

    /// A unique directory under the system temp dir, for tests that need
    /// real paths (the nils-core crate has no tempfile dev-dependency).
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "nils-broker-test-{}-{tag}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn join(&self, rel: &str) -> PathBuf {
            self.path.join(rel)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    enum FakeOutcome {
        Grant(Permission),
        Refuse(String),
    }

    /// A fake approval channel: returns a preset permission (or an error)
    /// and records every question it received.
    struct FakeApproval {
        outcome: std::sync::Mutex<FakeOutcome>,
        requests: std::sync::Mutex<Vec<ApprovalRequest>>,
    }

    impl FakeApproval {
        fn new(outcome: FakeOutcome) -> Self {
            Self {
                outcome: std::sync::Mutex::new(outcome),
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn recorded(&self) -> Vec<ApprovalRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl BrokerApproval for FakeApproval {
        async fn request(&self, req: ApprovalRequest) -> Result<Permission> {
            self.requests.lock().unwrap().push(req);
            match &*self.outcome.lock().unwrap() {
                FakeOutcome::Grant(permission) => Ok(permission.clone()),
                FakeOutcome::Refuse(message) => anyhow::bail!("{message}"),
            }
        }
    }

    fn matrix(read: ApprovalTier, write: ApprovalTier, exec: ApprovalTier) -> ApprovalMatrix {
        ApprovalMatrix { read, write, exec }
    }

    /// Builds a broker over a fresh store rooted at root/state, with the
    /// given mode/matrix and approval channel.
    fn broker_for(
        root: &TempDir,
        mode: ApprovalMode,
        matrix: ApprovalMatrix,
        approval: Arc<dyn BrokerApproval>,
    ) -> (Arc<NilsStore>, NilsBroker) {
        let store = Arc::new(NilsStore::new(root.join("state")));
        let broker = NilsBroker::new(
            store.clone(),
            mode,
            matrix,
            approval,
            root.join("state").join("audit"),
        );
        (store, broker)
    }

    fn request(tool: &str, args: Value) -> BrokerRequest {
        BrokerRequest {
            tool: tool.to_string(),
            args,
            session: None,
            workspace: None,
            depth: 0,
            tty: false,
            cwd: None,
            pid: None,
            ppid: None,
        }
    }

    fn audit_path(root: &TempDir) -> PathBuf {
        root.join("state").join("audit").join("broker.jsonl")
    }

    fn audit_records(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .expect("audit file exists")
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("well-formed audit record"))
            .collect()
    }

    /// The recursion guard denies a nested shell (depth >= 1) and audits it.
    #[tokio::test]
    async fn guard_denies_nested_shell_and_audits_it() {
        let root = TempDir::new("guard");
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(NoApprovalChannel),
        );
        let mut req = request("shell", json!({ "command": "echo hi" }));
        req.depth = 1;
        req.pid = Some(4242);
        req.ppid = Some(1);
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "denied");
        assert_eq!(outcome.decision, "deny");
        assert!(
            outcome
                .content
                .contains("nested shell is denied by the broker"),
            "{}",
            outcome.content
        );
        assert!(
            outcome
                .content
                .contains("next: run it via the outer shell tool"),
            "{}",
            outcome.content
        );
        let records = audit_records(&audit_path(&root));
        assert_eq!(records.len(), 1, "the denial is audited");
        assert_eq!(records[0]["tool"], "shell");
        assert_eq!(records[0]["tier"], "exec");
        assert_eq!(records[0]["decision"], "deny");
        assert_eq!(records[0]["status"], "denied");
        assert_eq!(records[0]["pid"], 4242);
        assert_eq!(records[0]["seq"], 1);
    }

    /// The allow path executes a real builtin tool against a temp workspace.
    #[tokio::test]
    async fn allow_path_executes_a_builtin_tool() {
        let root = TempDir::new("allow");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("seed.txt"), "alpha\nbeta\n").unwrap();
        // Auto mode + default matrix: the read tier is allowed, so the call
        // executes without touching the approval channel.
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(NoApprovalChannel),
        );
        let mut req = request("read", json!({ "path": "/work/seed.txt" }));
        req.workspace = Some(workspace);
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "ok", "{}", outcome.content);
        assert_eq!(outcome.content, "alpha\nbeta");
        assert_eq!(outcome.decision, "allow");
        let records = audit_records(&audit_path(&root));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["status"], "ok");
        assert_eq!(records[0]["tier"], "read");
    }

    /// A matrix deny is honoured and audited.
    #[tokio::test]
    async fn matrix_deny_is_audited() {
        let root = TempDir::new("deny");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        // The write tier is denied, even in auto mode.
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            matrix(ApprovalTier::Allow, ApprovalTier::Deny, ApprovalTier::Ask),
            Arc::new(NoApprovalChannel),
        );
        let mut req = request("write", json!({ "path": "/work/x.txt", "content": "y" }));
        req.workspace = Some(workspace);
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "denied");
        assert_eq!(outcome.decision, "deny");
        assert!(
            outcome.content.contains("denied by policy"),
            "{}",
            outcome.content
        );
        let records = audit_records(&audit_path(&root));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["decision"], "deny");
        assert_eq!(records[0]["status"], "denied");
        assert_eq!(records[0]["tier"], "write");
    }

    /// An Ask decision routes to the approval channel; both an allow and a
    /// deny outcome work, and the question carries the tool and arguments.
    #[tokio::test]
    async fn ask_routes_to_the_channel_for_allow_and_deny() {
        for (permission, expected_status, expected_decision) in [
            (Permission::AllowOnce, "ok", "allow_once"),
            (Permission::DenyOnce, "denied", "deny_once"),
        ] {
            let root = TempDir::new("ask");
            let workspace = root.join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            let fake = Arc::new(FakeApproval::new(FakeOutcome::Grant(permission.clone())));
            // Ask mode + default matrix: the write tier asks.
            let (_store, broker) = broker_for(
                &root,
                ApprovalMode::Ask,
                ApprovalMatrix::default(),
                Arc::clone(&fake) as Arc<dyn BrokerApproval>,
            );
            let mut req = request(
                "write",
                json!({ "path": "/work/out.txt", "content": "hello" }),
            );
            req.workspace = Some(workspace.clone());
            req.tty = true;
            let outcome = broker.call(req, Some("caller-1".to_string())).await;
            assert_eq!(outcome.status, expected_status, "{}", outcome.content);
            assert_eq!(outcome.decision, expected_decision);
            // The channel received exactly one question describing the call.
            let recorded = fake.recorded();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].tool, "write");
            assert!(recorded[0].tty);
            assert_eq!(recorded[0].caller_id.as_deref(), Some("caller-1"));
            assert!(recorded[0].args_pretty.contains("out.txt"));
            if permission == Permission::AllowOnce {
                // The write actually landed in the workspace.
                assert_eq!(
                    std::fs::read_to_string(workspace.join("out.txt")).unwrap(),
                    "hello"
                );
            }
        }
    }

    /// A channel error denies with a next-step.
    #[tokio::test]
    async fn channel_error_denies_with_next_step() {
        let root = TempDir::new("err");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let fake = Arc::new(FakeApproval::new(FakeOutcome::Refuse(
            "channel closed".to_string(),
        )));
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Ask,
            ApprovalMatrix::default(),
            Arc::clone(&fake) as Arc<dyn BrokerApproval>,
        );
        let mut req = request("write", json!({ "path": "/work/x.txt", "content": "y" }));
        req.workspace = Some(workspace);
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "denied");
        assert!(
            outcome.content.contains("no approval channel available"),
            "{}",
            outcome.content
        );
        assert!(outcome.content.contains("next:"), "{}", outcome.content);
    }

    /// The audit file is created 0600 with one well-formed record per call,
    /// and the sequence seeds from the existing line count.
    #[tokio::test]
    async fn audit_file_permissions_and_seq_seeding() {
        let root = TempDir::new("audit");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("seed.txt"), "x").unwrap();
        let audit_dir = root.join("state").join("audit");
        // Pre-seed the audit file with one foreign record: the first broker
        // write must seed its sequence from the line count (seq 2).
        std::fs::create_dir_all(&audit_dir).unwrap();
        let seed_line = json!({ "v": 1, "seq": 1, "tool": "pre-existing" }).to_string();
        std::fs::write(audit_dir.join("broker.jsonl"), format!("{seed_line}\n")).unwrap();
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(NoApprovalChannel),
        );
        let mut req = request("read", json!({ "path": "/work/seed.txt" }));
        req.workspace = Some(workspace);
        broker.call(req, None).await;
        let records = audit_records(&audit_path(&root));
        assert_eq!(records.len(), 2, "one foreign + one broker record");
        assert_eq!(
            records[1]["seq"], 2,
            "the sequence seeds from the line count"
        );
        // Every field the design requires is present.
        for field in [
            "v",
            "ts",
            "seq",
            "pid",
            "ppid",
            "cwd",
            "session",
            "tool",
            "args",
            "mode",
            "tier",
            "decision",
            "status",
            "duration_ms",
        ] {
            assert!(
                records[1].get(field).is_some(),
                "audit record lacks {field}"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&audit_dir).unwrap().permissions().mode();
            assert_eq!(dir_mode & 0o777, 0o700, "the audit dir is 0700");
            let file_mode = std::fs::metadata(audit_dir.join("broker.jsonl"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(file_mode & 0o777, 0o600, "the audit file is 0600");
        }
    }

    /// A session-scoped call reads from the session's workspace.
    #[tokio::test]
    async fn session_scoped_call_reads_session_workspace() {
        let root = TempDir::new("session");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("seed.txt"), "from-session").unwrap();
        let (store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(NoApprovalChannel),
        );
        let session = store
            .create(
                workspace.clone(),
                "mock",
                "mock-model",
                ApprovalMode::Auto,
                None,
            )
            .unwrap();
        let mut req = request("read", json!({ "path": "/work/seed.txt" }));
        req.session = Some(session.id.clone());
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "ok", "{}", outcome.content);
        assert_eq!(outcome.content, "from-session");
        let records = audit_records(&audit_path(&root));
        assert_eq!(records[0]["session"], session.id.as_str());
    }

    /// An ephemeral call with a workspace reads from that workspace, proving
    /// the context resolution differs from the session-scoped one.
    #[tokio::test]
    async fn ephemeral_call_reads_the_given_workspace() {
        let root = TempDir::new("ephemeral");
        let workspace_a = root.join("a");
        let workspace_b = root.join("b");
        std::fs::create_dir_all(&workspace_a).unwrap();
        std::fs::create_dir_all(&workspace_b).unwrap();
        std::fs::write(workspace_a.join("marker.txt"), "workspace-a").unwrap();
        std::fs::write(workspace_b.join("marker.txt"), "workspace-b").unwrap();
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(NoApprovalChannel),
        );
        let mut req_a = request("read", json!({ "path": "/work/marker.txt" }));
        req_a.workspace = Some(workspace_a);
        let outcome_a = broker.call(req_a, None).await;
        assert_eq!(outcome_a.status, "ok");
        assert_eq!(outcome_a.content, "workspace-a");
        // The same tool against a different workspace reads a different file.
        let mut req_b = request("read", json!({ "path": "/work/marker.txt" }));
        req_b.workspace = Some(workspace_b);
        let outcome_b = broker.call(req_b, None).await;
        assert_eq!(outcome_b.content, "workspace-b");
    }

    /// An unknown session id denies with a next-step.
    #[tokio::test]
    async fn unknown_session_denies_with_next_step() {
        let root = TempDir::new("unknown");
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(NoApprovalChannel),
        );
        let mut req = request("read", json!({ "path": "/work/x" }));
        req.session = Some("does-not-exist".to_string());
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "denied");
        assert!(
            outcome.content.contains("no such session"),
            "{}",
            outcome.content
        );
        assert!(
            outcome.content.contains("next: run nils sessions list"),
            "{}",
            outcome.content
        );
    }
}
