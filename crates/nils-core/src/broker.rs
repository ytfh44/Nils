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
use crate::cli_registry::{self, CliToolEntry};
use crate::config::{ApprovalMatrix, ApprovalMode, ApprovalTier};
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
/// Lock file serializing the audit max-seq read and the append across
/// processes (stdlib `File::lock`, 1.89+).
const AUDIT_LOCK_FILE: &str = "broker.jsonl.lock";

/// The audit record version.
const AUDIT_VERSION: u8 = 1;

/// The audit `args` field is a serde_json string truncated to this many
/// bytes on a char boundary.
const AUDIT_ARGS_LIMIT: usize = 4096;

/// A tool call arriving at the broker from the control plane (0005 section
/// 4.1): the `nils/tool/call` WS params, in typed form.
#[derive(Debug, Clone)]
pub struct BrokerRequest {
    /// The tool name: one of `BUILTIN_TOOLS`, or a discovered CLI tool
    /// from the process-wide registry (D23, 0005 section 6).
    pub tool: String,
    /// The tool arguments as received from the control plane.
    pub args: Value,
    /// The raw argv for a discovered CLI tool (D23, 0005 section 6):
    /// everything after the tool name, passed through to the resolved
    /// command (a leading element naming a subcommand carries it through).
    /// `None` for the builtin tools, which keep using `args`.
    pub argv: Option<Vec<String>>,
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

        // Discovered CLI tools (D23, 0005 section 6): a tool name outside
        // the nine builtins resolves against the process-wide registry.
        // The recursion guard above applies to the shell TOOL name only -
        // a discovered CLI is never "shell", and one that itself invokes
        // `nils tool` carries depth via the NILS_BROKER_DEPTH environment
        // the spawn injects, so no extra guard is needed here. An unknown
        // name (or no registry) keeps the existing error path below, so
        // the builtin behavior is byte-identical when nothing is
        // configured.
        if !BUILTIN_TOOLS.contains(&req.tool.as_str())
            && let Some(registry) = cli_registry::registry()
            && let Some(entry) = registry.resolve(&req.tool)
        {
            return self.call_cli(entry, &req, caller_id, started).await;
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
                self.route_ask(req, prompt, pretty_args(&req.args), caller_id)
                    .await
            }
            None => Gate::Denied {
                content: "approval produced no decision".to_string(),
                decision: "deny".to_string(),
            },
        }
    }

    /// Routes one Ask decision through the injected approval channel
    /// (D21): the caller's TTY, the session's interactive client, or deny
    /// with a next-step. Shared by the builtin gate and the discovered-CLI
    /// gate so both use the SAME channel (0005 section 4.3).
    async fn route_ask(
        &self,
        req: &BrokerRequest,
        prompt: Option<String>,
        args_pretty: String,
        caller_id: Option<String>,
    ) -> Gate {
        let channel = self.approval.lock().unwrap().clone();
        let question = ApprovalRequest {
            tool: req.tool.clone(),
            args_pretty,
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

    /// The approval gate for a discovered CLI tool (D23, 0005 section 6):
    /// the matrix slot for the entry's tier under the session mode,
    /// mirroring [`NilsToolApproval`] semantics (auto skips ask; an
    /// explicit deny wins).
    ///
    /// Deviation from the builtin path (documented): the read-only-mount
    /// path check is skipped - discovered tools take host paths, and the
    /// sandbox contains them.
    async fn gate_cli(
        &self,
        req: &BrokerRequest,
        tier: ToolTier,
        caller_id: Option<String>,
    ) -> Gate {
        let slot = match tier {
            ToolTier::Read => self.matrix.read,
            ToolTier::Write => self.matrix.write,
            ToolTier::Exec => self.matrix.exec,
        };
        let decision = match self.mode {
            ApprovalMode::Auto => match slot {
                ApprovalTier::Deny => ApprovalDecision::Deny {
                    reason: format!("tool {} is denied by policy", req.tool),
                },
                _ => ApprovalDecision::Allow,
            },
            ApprovalMode::Ask => match slot {
                ApprovalTier::Allow => ApprovalDecision::Allow,
                ApprovalTier::Ask => ApprovalDecision::Ask {
                    prompt: Some(format!("Allow tool {}?", req.tool)),
                },
                ApprovalTier::Deny => ApprovalDecision::Deny {
                    reason: format!("tool {} is denied by policy", req.tool),
                },
            },
        };
        match decision {
            ApprovalDecision::Allow => Gate::Allowed {
                decision: "allow".to_string(),
            },
            ApprovalDecision::Deny { reason } => Gate::Denied {
                content: reason,
                decision: "deny".to_string(),
            },
            ApprovalDecision::Ask { prompt } => {
                self.route_ask(req, prompt, pretty_cli_args(req), caller_id)
                    .await
            }
        }
    }

    /// Runs one discovered CLI tool call (D23, 0005 section 6): pin
    /// verification, context resolution, tier/matrix approval, sandboxed
    /// execution, audit. Every step mirrors the builtin pipeline; the
    /// approval question uses the SAME [`BrokerApproval`] channel.
    async fn call_cli(
        &self,
        entry: &CliToolEntry,
        req: &BrokerRequest,
        caller_id: Option<String>,
        started: Instant,
    ) -> BrokerOutcome {
        let tier = entry_tier(entry);
        // Pin (0005 section 6): re-verify the resolved binary's sha256 on
        // every call; the registration-time hash (or the config pin
        // verbatim) must still match. Mismatch -> deny with a re-register
        // next-step, before any approval is spent.
        if let Some(pin) = &entry.pin {
            match cli_registry::sha256_file(&entry.command) {
                Ok(actual) if actual.eq_ignore_ascii_case(pin) => {}
                Ok(actual) => {
                    return self
                        .record(
                            req,
                            Some(tier),
                            "deny",
                            "denied",
                            format!(
                                "pin mismatch: {} binary changed (expected {pin}, got {actual})\nnext: re-register the tool (binary changed)",
                                req.tool
                            ),
                            started,
                        )
                        .await;
                }
                Err(error) => {
                    return self
                        .record(
                            req,
                            Some(tier),
                            "deny",
                            "denied",
                            format!(
                                "cannot verify the pin of {}: {error}\nnext: re-register the tool (binary changed)",
                                req.tool
                            ),
                            started,
                        )
                        .await;
                }
            }
        }
        // Context resolution (0005 section 4.2): the same session/ephemeral
        // rule as the builtins.
        let session = match self.resolve_context(req).await {
            Ok(session) => session,
            Err((status, content)) => {
                let decision = if status == "denied" { "deny" } else { "none" };
                return self
                    .record(req, Some(tier), decision, status, content, started)
                    .await;
            }
        };
        // Tier + approval: the matrix slot for the entry tier under the
        // session mode; an Ask routes through the injected channel (D21).
        let gate = self.gate_cli(req, tier, caller_id).await;
        // Execute, then audit (always, success or failure).
        match gate {
            Gate::Denied { content, decision } => {
                self.record(req, Some(tier), &decision, "denied", content, started)
                    .await
            }
            Gate::Allowed { decision } => match self.execute_cli(entry, req, &session).await {
                Ok(content) => {
                    self.record(req, Some(tier), &decision, "ok", content, started)
                        .await
                }
                Err(content) => {
                    self.record(req, Some(tier), &decision, "error", content, started)
                        .await
                }
            },
        }
    }

    /// Executes one discovered CLI tool (D23): argv = resolved command +
    /// args_prefix + [subcommand when given] + raw argv. A raw argv whose
    /// first element names a subcommand of the entry carries it through
    /// (the subcommand is the first raw element, so the pass-through and
    /// the resolved form are the same argv). The child runs under the
    /// session's sandbox policy (increment 2 reused exactly) with the
    /// shell tool's timeout, truncation, and degradation rules.
    async fn execute_cli(
        &self,
        entry: &CliToolEntry,
        req: &BrokerRequest,
        session: &NilsSession,
    ) -> std::result::Result<String, String> {
        // The timeout follows the shell tool: default 60s, cap 300s, taken
        // from the args object when the caller supplies one.
        let timeout = req
            .args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(60)
            .min(300);
        let raw: &[String] = req.argv.as_deref().unwrap_or(&[]);
        let mut process = tokio::process::Command::new(&entry.command);
        process
            .args(entry.args_prefix.iter().cloned().chain(raw.iter().cloned()))
            .current_dir(crate::tools::shell_cwd(session))
            .kill_on_drop(true)
            .env_clear()
            .envs(crate::tools::shell_env(session));
        // Carry the recursion depth through the CLI's own environment
        // (0005 section 6): a discovered CLI that invokes `nils tool`
        // reports the incremented depth, so a nested shell hop stays
        // guarded without an extra guard here.
        process.env("NILS_BROKER_DEPTH", (req.depth + 1).to_string());
        // Sandbox (D22, 0005 section 5.3): the same policy derivation and
        // application as the shell tool (increment 2 reused exactly). A
        // setup failure aborts the spawn: a partially sandboxed child
        // never runs.
        let mut sandboxed = false;
        if let Some(policy) = crate::session_sandbox_policy(session)
            && let Some(runtime) = nils_sandbox::SandboxRuntime::get()
        {
            nils_sandbox::apply_sandbox(&mut process, &policy, runtime).map_err(|error| {
                format!(
                    "sandbox: {error}; next: check `nils doctor`, or disable with [sandbox] enabled = false"
                )
            })?;
            sandboxed = true;
        }
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(timeout), process.output())
                .await
                .map_err(|_| format!("command timed out after {timeout}s"))?
                .map_err(|error| format!("spawn: {error}"))?;
        let exit_code = output.status.code().unwrap_or(-1);
        let mut text = String::new();
        // Loud degradation (0005 section 5.4), same rule as the shell
        // tool: the first line records an UNSANDBOXED child.
        if let Some(warning) = nils_sandbox::unsandboxed_warning() {
            text.push_str(&warning);
            text.push('\n');
        }
        text.push_str(&format!("exit: {exit_code}\n"));
        if !output.stdout.is_empty() {
            text.push_str("stdout:\n");
            text.push_str(&crate::tools::truncate_bytes(
                &String::from_utf8_lossy(&output.stdout),
                50_000,
            ));
            text.push('\n');
        }
        if !output.stderr.is_empty() {
            text.push_str("stderr:\n");
            text.push_str(&crate::tools::truncate_bytes(
                &String::from_utf8_lossy(&output.stderr),
                20_000,
            ));
            text.push('\n');
        }
        // 0002 rule 7: errors carry the next step - when the sandbox was
        // active and the command failed, the denied-path knob is named.
        if sandboxed && exit_code != 0 {
            text.push_str(
                "next: if the sandbox denied a path the command needs, add it to [sandbox] writable_extra / read_extra; `nils doctor` shows the sandbox state\n",
            );
        }
        Ok(text)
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
        if std::fs::create_dir_all(&self.audit_dir).is_err() {
            tracing::warn!("broker audit dir could not be created");
            return None;
        }
        let lock_path = self.audit_dir.join(AUDIT_LOCK_FILE);
        let lock_file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(%error, "broker audit lock could not be opened");
                return None;
            }
        };
        if let Err(error) = lock_file.lock() {
            tracing::warn!(%error, "broker audit lock could not be taken");
            return None;
        }
        let seq = match self.next_audit_seq(&lock_file) {
            Ok(seq) => seq,
            Err(error) => {
                tracing::warn!(%error, "broker audit sequence could not be read");
                return None;
            }
        };
        let record = json!({
            "v": AUDIT_VERSION,
            "ts": chrono::Utc::now().to_rfc3339(),
            "seq": seq,
            "pid": req.pid,
            "ppid": req.ppid,
            "cwd": cwd,
            "session": req.session,
            "tool": req.tool,
            "args": audit_args(req),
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

    /// The next audit sequence number, allocated under an exclusive lock on
    /// `broker.jsonl.lock`: the highest `seq` present in the file plus one.
    /// The lock makes the read-max-then-append pair atomic across processes
    /// (nilsd, nils run, tests), so sequences are unique even when two
    /// processes write concurrently. Malformed lines are ignored.
    fn next_audit_seq(&self, guard: &std::fs::File) -> std::io::Result<u64> {
        let _ = guard; // held by the caller for the whole read-modify-append
        let path = self.audit_dir.join(AUDIT_FILE);
        let max = std::fs::read_to_string(&path)
            .map(|raw| {
                raw.lines()
                    .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                    .filter_map(|value| value.get("seq").and_then(serde_json::Value::as_u64))
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        Ok(max + 1)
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

/// The approval tier of a discovered entry: the entry tier when set, else
/// exec (the safe default for an unparsed command, D23).
fn entry_tier(entry: &CliToolEntry) -> ToolTier {
    match entry
        .tier
        .as_ref()
        .map(crate::cli_registry::TierString::as_str)
    {
        Some("read") => ToolTier::Read,
        Some("write") => ToolTier::Write,
        _ => ToolTier::Exec,
    }
}

/// The human-readable arguments for an approval question: the raw argv
/// when the call carries one (discovered CLI tools, D23), the args object
/// otherwise.
fn pretty_cli_args(req: &BrokerRequest) -> String {
    if let Some(argv) = &req.argv {
        let value = Value::Array(argv.iter().cloned().map(Value::String).collect());
        return serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
    }
    pretty_args(&req.args)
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

/// The audit `args` field: the raw argv for a discovered CLI call (D23 -
/// the call stays replayable from the audit record alone), the args JSON
/// for the builtins.
fn audit_args(req: &BrokerRequest) -> String {
    match &req.argv {
        Some(argv) => truncate_args(&Value::Array(
            argv.iter().cloned().map(Value::String).collect(),
        )),
        None => truncate_args(&req.args),
    }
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
    use crate::cli_registry::{CliSubcommand, CliToolEntry, CliToolRegistry};
    use crate::config::ApprovalTier;
    use std::sync::atomic::{AtomicU64, Ordering};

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
            argv: None,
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
    // ---- Discovered CLI tools (D23, 0005 section 6) ----

    /// The shared fixture set for the CLI-tool broker tests: the
    /// process-wide registry is first-init-wins, so every test in this
    /// binary that exercises a discovered CLI shares one registry built
    /// from these fixtures. Created once, kept for the process lifetime
    /// (the OS cleans the temp dir).
    struct CliFixtures {
        demo: PathBuf,
        tamper: PathBuf,
        probe: PathBuf,
    }

    /// A clap-style help text: a Commands section corroborated by a Usage
    /// line carrying COMMAND.
    const DEMO_HELP: &str = "A demo CLI for the broker tests.\n\n\
Usage: demo [OPTIONS] <COMMAND>\n\n\
Commands:\n  \
sub-one    The first subcommand echoes its arguments\n  \
sub-two    The second subcommand echoes its arguments\n  \
help       Print this message or the help of the given subcommand(s)\n\n\
Options:\n  \
-h, --help  Print help\n";

    fn write_script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn demo_body() -> String {
        format!(
            "if [ \"$1\" = \"--help\" ]; then\n  cat <<'HELP'\n{DEMO_HELP}HELP\n  exit 0\nfi\necho \"demo called: $*\"\n"
        )
    }

    fn fixtures() -> &'static CliFixtures {
        static FIXTURES: std::sync::OnceLock<CliFixtures> = std::sync::OnceLock::new();
        FIXTURES.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!(
                "nils-broker-cli-fixtures-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let demo = dir.join("demo");
            write_script(&demo, &demo_body());
            let tamper = dir.join("tamper");
            write_script(&tamper, &demo_body());
            let probe = dir.join("probe");
            write_script(
                &probe,
                "if [ \"$1\" = \"--help\" ]; then\n  echo \"probe: raw argv tool\"\n  exit 0\nfi\ntouch \"$1\" && echo touched || echo denied\n",
            );
            CliFixtures {
                demo,
                tamper,
                probe,
            }
        })
    }

    /// Installs the shared fixture registry (first init wins, like the
    /// production slot); every CLI test in this binary shares it.
    fn install_shared_registry() {
        static INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        INSTALLED.get_or_init(|| {
            let fixtures = fixtures();
            let entry = |name: &str, command: PathBuf, subcommands: &[(&str, Option<&str>)]| {
                let pin = crate::cli_registry::sha256_file(&command).ok();
                CliToolEntry {
                    name: name.to_string(),
                    command,
                    args_prefix: Vec::new(),
                    subcommands: subcommands
                        .iter()
                        .map(|(name, summary)| CliSubcommand {
                            name: (*name).to_string(),
                            summary: summary.map(str::to_string),
                        })
                        .collect(),
                    tier: None,
                    description: Some(format!("the {name} fixture")),
                    pin,
                }
            };
            let registry = CliToolRegistry::new(vec![
                entry(
                    "demo",
                    fixtures.demo.clone(),
                    &[("sub-one", Some("echoes its arguments")), ("sub-two", None)],
                ),
                entry("tamper", fixtures.tamper.clone(), &[("sub-one", None)]),
                entry("probe", fixtures.probe.clone(), &[]),
            ]);
            assert!(
                crate::cli_registry::set_registry(registry),
                "the first install wins"
            );
        });
    }

    /// A discovered CLI executes through the broker: the raw argv passes
    /// through, the outcome carries the shell-style output, and the call
    /// is audited with the argv as its args (D23, 0005 sections 4.5, 6).
    #[tokio::test]
    async fn cli_tool_executes_with_raw_argv_and_audits() {
        let root = TempDir::new("cli-run");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        install_shared_registry();
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(NoApprovalChannel),
        );
        let mut req = request("demo", json!({}));
        req.argv = Some(vec!["sub-one".to_string(), "x".to_string()]);
        req.workspace = Some(workspace);
        req.pid = Some(4242);
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "ok", "{}", outcome.content);
        assert_eq!(outcome.decision, "allow");
        assert!(outcome.content.contains("exit: 0"), "{}", outcome.content);
        assert!(
            outcome.content.contains("demo called: sub-one x"),
            "{}",
            outcome.content
        );
        let records = audit_records(&audit_path(&root));
        assert_eq!(records.len(), 1, "the call is audited");
        assert_eq!(records[0]["tool"], "demo");
        assert_eq!(records[0]["tier"], "exec");
        assert_eq!(records[0]["decision"], "allow");
        assert_eq!(records[0]["status"], "ok");
        assert_eq!(records[0]["args"], json!(["sub-one", "x"]).to_string());
    }

    /// An Ask decision for a discovered CLI routes through the SAME
    /// BrokerApproval channel as the builtins (D21, D23); the question
    /// carries the raw argv for the human reader.
    #[tokio::test]
    async fn cli_tool_ask_routes_through_the_channel() {
        let root = TempDir::new("cli-ask");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        install_shared_registry();
        let fake = Arc::new(FakeApproval::new(FakeOutcome::Grant(Permission::AllowOnce)));
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Ask,
            ApprovalMatrix::default(),
            Arc::clone(&fake) as Arc<dyn BrokerApproval>,
        );
        let mut req = request("demo", json!({}));
        req.argv = Some(vec!["sub-two".to_string()]);
        req.workspace = Some(workspace);
        req.tty = true;
        let outcome = broker.call(req, Some("caller-1".to_string())).await;
        assert_eq!(outcome.status, "ok", "{}", outcome.content);
        assert_eq!(outcome.decision, "allow_once");
        let recorded = fake.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].tool, "demo");
        assert_eq!(recorded[0].caller_id.as_deref(), Some("caller-1"));
        assert!(
            recorded[0].args_pretty.contains("sub-two"),
            "{}",
            recorded[0].args_pretty
        );
    }

    /// An explicit matrix deny wins for a discovered CLI, even in auto
    /// mode (D23 mirrors NilsToolApproval semantics).
    #[tokio::test]
    async fn cli_tool_matrix_deny_is_honoured() {
        let root = TempDir::new("cli-deny");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        install_shared_registry();
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            matrix(ApprovalTier::Allow, ApprovalTier::Allow, ApprovalTier::Deny),
            Arc::new(NoApprovalChannel),
        );
        let mut req = request("demo", json!({}));
        req.argv = Some(vec!["sub-one".to_string()]);
        req.workspace = Some(workspace);
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "denied", "{}", outcome.content);
        assert_eq!(outcome.decision, "deny");
        assert!(
            outcome.content.contains("denied by policy"),
            "{}",
            outcome.content
        );
        let records = audit_records(&audit_path(&root));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["tier"], "exec");
        assert_eq!(records[0]["decision"], "deny");
    }

    /// A tool name outside the builtins that the registry does not know
    /// keeps the existing error path (strictly additive).
    #[tokio::test]
    async fn unknown_cli_tool_keeps_the_error_path() {
        let root = TempDir::new("cli-unknown");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        install_shared_registry();
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(NoApprovalChannel),
        );
        let mut req = request("no-such-cli", json!({}));
        req.workspace = Some(workspace);
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "error", "{}", outcome.content);
        assert!(
            outcome.content.contains("unknown tool"),
            "{}",
            outcome.content
        );
    }

    /// Tampering with a registered binary after registration makes the
    /// next call deny with the re-register next-step (0005 section 6).
    #[tokio::test]
    async fn pin_mismatch_denies_with_re_register_next_step() {
        let root = TempDir::new("cli-pin");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        install_shared_registry();
        let fixtures = fixtures();
        let original = std::fs::read(&fixtures.tamper).unwrap();
        // Tamper: append a byte so the hash changes.
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&fixtures.tamper)
            .unwrap()
            .write_all(b"# tampered\n")
            .unwrap();
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(NoApprovalChannel),
        );
        let mut req = request("tamper", json!({}));
        req.argv = Some(vec!["sub-one".to_string()]);
        req.workspace = Some(workspace);
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "denied", "{}", outcome.content);
        assert_eq!(outcome.decision, "deny");
        assert!(
            outcome.content.contains("pin mismatch"),
            "{}",
            outcome.content
        );
        assert!(
            outcome
                .content
                .contains("next: re-register the tool (binary changed)"),
            "{}",
            outcome.content
        );
        let records = audit_records(&audit_path(&root));
        assert_eq!(records.len(), 1, "the denial is audited");
        assert_eq!(records[0]["tool"], "tamper");
        assert_eq!(records[0]["decision"], "deny");
        // Restore the binary so the fixture set stays usable.
        std::fs::write(&fixtures.tamper, original).unwrap();
    }

    /// The discovered CLI child is sandboxed (D22 reused): a fixture that
    /// writes outside the workspace fails when the sandbox is active.
    /// Skip pattern: the nils-sandbox integration tests (without landlock
    /// there is no enforcement to assert).
    #[tokio::test(flavor = "multi_thread")]
    async fn cli_tool_is_sandboxed_against_outside_writes() {
        if !cfg!(target_os = "linux") {
            eprintln!("skip: not Linux");
            return;
        }
        match nils_sandbox::landlock_probe() {
            (Some(_), None) => {}
            (None, Some(reason)) => {
                eprintln!("skip: landlock unavailable ({reason})");
                return;
            }
            (None, None) => {
                eprintln!("skip: landlock unavailable (no reason recorded)");
                return;
            }
            (Some(_), Some(reason)) => {
                eprintln!("skip: inconsistent probe state ({reason})");
                return;
            }
        }
        // The policy derives from the process-wide runtime (increment 2):
        // initialize it as production does, then assert it is active.
        nils_sandbox::SandboxRuntime::try_init(&nils_sandbox::SandboxConfig::default());
        if !nils_sandbox::SandboxRuntime::get().is_some_and(|runtime| runtime.active()) {
            eprintln!("skip: sandbox not active");
            return;
        }
        let root = TempDir::new("cli-sandbox");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        install_shared_registry();
        let (_store, broker) = broker_for(
            &root,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(NoApprovalChannel),
        );
        // The probe path lives outside the workspace (and outside /tmp,
        // which the policy always grants): landlock must deny it.
        let probe = crate::config::home_dir()
            .join(format!("nils-sandbox-probe-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&probe);
        let mut req = request("probe", json!({}));
        req.argv = Some(vec![probe.to_string_lossy().to_string()]);
        req.workspace = Some(workspace);
        let outcome = broker.call(req, None).await;
        assert_eq!(outcome.status, "ok", "{}", outcome.content);
        assert!(
            outcome.content.contains("denied"),
            "the write is denied: {}",
            outcome.content
        );
        assert!(!probe.exists(), "the sandbox blocked the write");
        let _ = std::fs::remove_file(&probe);
    }

    #[test]
    fn audit_seq_is_seeded_from_max_existing_seq_and_unique_across_brokers() {
        let root = TempDir::new("audit-seed");
        let audit_dir = root.join("state").join("audit");
        std::fs::create_dir_all(&audit_dir).expect("audit dir");
        // Non-contiguous seqs plus a malformed line: the seed must be max+1,
        // not the line count.
        std::fs::write(
            audit_dir.join(AUDIT_FILE),
            concat!(
                "{\"v\":1,\"seq\":4}\n",
                "not-json\n",
                "{\"v\":1,\"seq\":9}\n"
            ),
        )
        .expect("seed audit file");

        let (s1, broker1) = broker_for(
            &root,
            ApprovalMode::Auto,
            matrix(
                ApprovalTier::Allow,
                ApprovalTier::Allow,
                ApprovalTier::Allow,
            ),
            Arc::new(FakeApproval::new(FakeOutcome::Grant(Permission::AllowOnce))),
        );
        let (s2, broker2) = broker_for(
            &root,
            ApprovalMode::Auto,
            matrix(
                ApprovalTier::Allow,
                ApprovalTier::Allow,
                ApprovalTier::Allow,
            ),
            Arc::new(FakeApproval::new(FakeOutcome::Grant(Permission::AllowOnce))),
        );
        let _ = (s1, s2);
        let mut seen = Vec::new();
        for broker in [&broker1, &broker2, &broker1, &broker2] {
            let req = request("read", json!({ "path": "x" }));
            broker.write_audit(&req, None, "allow", "ok", std::time::Instant::now());
            let raw = std::fs::read_to_string(audit_path(&root)).expect("audit file");
            let last = raw
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .next_back()
                .expect("at least one record");
            seen.push(last["seq"].as_u64().unwrap());
        }
        assert_eq!(seen, vec![10, 11, 12, 13]);
        assert_eq!(
            seen.iter().collect::<std::collections::HashSet<_>>().len(),
            seen.len(),
            "every record carries a unique seq"
        );
    }
}
