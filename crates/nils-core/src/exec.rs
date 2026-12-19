//! The `/proc/exec` launch verb (D24, 0005 section 7): write = launch,
//! read = history.
//!
//! Every launch is an independent exec-tier event: approval consults the
//! matrix exec slot per launch, even when the writer is the `write` tool
//! (whose own write-tier approval already passed) or a nested caller -
//! that closes the `echo ... > /proc/exec` bypass. `auto` skips ask;
//! an explicit deny wins.
//!
//! [`BrokerExecLauncher`] is the host-side implementation of the nils-vfs
//! [`ExecLauncher`] seam: it owns the exec-tier decision, the containment
//! (the same session policy + `apply_sandbox` as the shell tool, 0005
//! section 5.3), and the registration through [`JobRegistry`], so
//! `/proc/<id>/{status,stdout,stderr,kill}` work unchanged.
//!
//! The approval policy is process-wide ([`ExecPolicy`], first-init-wins
//! like `SandboxRuntime` and the CLI registry) and read LAZILY at launch
//! time: the ACP side injects the approval router after the agent (and
//! any session) exists, so a launcher that captured the policy at
//! construction would miss it.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use nils_vfs::proc::{ExecLauncher, ExecRequest};
use nils_vfs::{Mode, MountTable, VfsError};
use oi_kit_provider_types::permission::Permission;
use serde_json::json;

use crate::broker::{ApprovalRequest, BrokerApproval};
use crate::config::{ApprovalMatrix, ApprovalMode, ApprovalTier};
use crate::jobs::{JobError, JobId, JobRegistry, SpawnSpec};

/// The tool name the approval question carries for a launch.
const EXEC_TOOL: &str = "/proc/exec";

/// The default launch timeout in seconds (mirrors the shell tool).
const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// The launch timeout cap in seconds (mirrors the shell tool).
const MAX_TIMEOUT_SECS: u64 = 300;

/// The process-wide exec approval policy (D24): the mode and matrix the
/// launch decisions consult, plus the approval channel for `Ask`
/// decisions. The channel is the SAME [`BrokerApproval`] router the
/// broker uses (single source of truth): the daemon/stdio peers inject it
/// at startup via [`init_exec_policy`], right where the broker's router
/// arrives.
pub struct ExecPolicy {
    /// The approval mode launches consult (the config mode at init).
    pub mode: ApprovalMode,
    /// The approval matrix; the `exec` slot is the launch slot.
    pub matrix: ApprovalMatrix,
    /// The approval channel for `Ask` decisions.
    pub approval: Arc<dyn BrokerApproval>,
}

static EXEC_POLICY: OnceLock<ExecPolicy> = OnceLock::new();

/// Installs the process-wide exec policy. First init wins (like
/// [`nils_sandbox::SandboxRuntime`] and the CLI registry): a later
/// initialization - e.g. a subcommand whose config differs from the one
/// that already won - leaves the installed policy untouched. Returns
/// whether this call installed it.
pub fn init_exec_policy(
    mode: ApprovalMode,
    matrix: ApprovalMatrix,
    approval: Arc<dyn BrokerApproval>,
) -> bool {
    EXEC_POLICY
        .set(ExecPolicy {
            mode,
            matrix,
            approval,
        })
        .is_ok()
}

/// The installed exec policy, when one was initialized.
pub fn exec_policy() -> Option<&'static ExecPolicy> {
    EXEC_POLICY.get()
}

/// The session context a launch needs for containment and approval
/// routing (captured at launcher construction, 0005 section 5.3).
pub struct SessionSandboxCtx {
    /// The session id: `NILS_SESSION_ID` for the child, and the routing
    /// key for an `Ask` decision (the attached session client answers).
    pub session_id: String,
    /// The session workspace: the Vfs-mode cwd and the sandbox write root.
    pub workspace: PathBuf,
    /// The session mount table: the sandbox policy derives from its specs.
    pub mounts: Arc<MountTable>,
    /// How the namespace is served (D10/D18).
    pub ns_mode: Mode,
    /// The FUSE mountpoint (`None` in [`Mode::Vfs`]).
    pub ns_root: Option<PathBuf>,
    /// The session's approval mode: with no process-wide policy installed,
    /// launches consult the matrix exec slot under it.
    pub mode: ApprovalMode,
}

/// The broker-side [`ExecLauncher`]: the session's job registry plus the
/// session context, reading the [`ExecPolicy`] lazily at launch time.
pub struct BrokerExecLauncher {
    jobs: Arc<JobRegistry>,
    ctx: SessionSandboxCtx,
    /// An explicit policy (tests): the launch never reads the
    /// process-wide slot. `None` reads [`ExecPolicy`] lazily at launch.
    policy: Option<Arc<ExecPolicy>>,
}

impl BrokerExecLauncher {
    /// Builds the launcher reading the process-wide [`ExecPolicy`] lazily
    /// at launch time (the production path: the store/agent constructs
    /// it, the ACP side may inject the policy afterwards).
    pub fn new(jobs: Arc<JobRegistry>, ctx: SessionSandboxCtx) -> Self {
        Self {
            jobs,
            ctx,
            policy: None,
        }
    }

    /// Builds the launcher with an explicit policy (tests): the launch
    /// never reads the process-wide slot.
    pub fn with_policy(
        jobs: Arc<JobRegistry>,
        ctx: SessionSandboxCtx,
        policy: Arc<ExecPolicy>,
    ) -> Self {
        Self {
            jobs,
            ctx,
            policy: Some(policy),
        }
    }

    /// The session's job registry the launcher spawns through.
    pub fn jobs(&self) -> &Arc<JobRegistry> {
        &self.jobs
    }

    /// The launch working directory (0005 section 3.3, mirroring the
    /// shell tool's rule): `ns/work` inside the FUSE projection, the host
    /// workspace in [`Mode::Vfs`].
    fn launch_cwd(&self) -> PathBuf {
        match self.ctx.ns_mode {
            Mode::Fuse => self
                .ctx
                .ns_root
                .as_deref()
                .unwrap_or(&self.ctx.workspace)
                .join("work"),
            Mode::Vfs => self.ctx.workspace.clone(),
        }
    }

    /// The launch environment: the shell tool's filtered set plus the
    /// broker identity variables (0005 sections 3.3 and 4.4), with the
    /// launcher's session id.
    fn launch_env(&self) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = std::env::vars()
            .filter(|(key, _)| matches!(key.as_str(), "HOME" | "PATH" | "USER" | "LANG" | "TERM"))
            .collect();
        env.push(("NILS_SESSION_ID".to_string(), self.ctx.session_id.clone()));
        env.push(("NILS_BROKER_DEPTH".to_string(), "1".to_string()));
        env
    }

    /// The containment for a launch (D22, 0005 section 5.3): the same
    /// derivation as the shell tool's children. `None` when the runtime
    /// was never initialized, is disabled, or landlock is unavailable -
    /// the launch then runs exactly as in v0 (strictly additive).
    fn sandbox_policy(&self) -> Option<nils_sandbox::SandboxPolicy> {
        let runtime = nils_sandbox::SandboxRuntime::get()?;
        if !runtime.active() {
            return None;
        }
        Some(nils_sandbox::SandboxPolicy::build(
            &self.ctx.mounts,
            self.ctx.ns_root.as_deref(),
            &self.ctx.workspace,
            runtime,
        ))
    }
}

/// The outcome of the exec-tier decision.
enum LaunchDecision {
    /// The launch may proceed.
    Allow,
    /// The launch must route through the approval channel.
    Ask,
    /// The launch is denied; the reason carries the next step.
    Deny(String),
}

#[async_trait]
impl ExecLauncher for BrokerExecLauncher {
    /// Performs one launch: the launch spec is validated, the exec-tier
    /// decision is made per launch (0005 section 7), and the child is
    /// contained and registered like a shell job. Returns the job id -
    /// the FUSE write itself returns a byte count only, so callers read
    /// the id back from the `/proc/exec` history.
    async fn launch(&self, req: ExecRequest) -> Result<String, VfsError> {
        // (1) The launch spec. argv is the P9-pure form (direct exec, no
        // shell); command is sh -c sugar with exec-tier shell semantics.
        // Never mix: argv takes precedence when both are present.
        let argv = match &req.argv {
            Some(argv) if argv.is_empty() => {
                return Err(invalid_spec("\"argv\" is empty"));
            }
            Some(argv) => Some(argv.clone()),
            None => None,
        };
        let command = match &req.command {
            Some(command) if command.trim().is_empty() => {
                return Err(invalid_spec("\"command\" is empty"));
            }
            command => command.clone(),
        };
        if argv.is_none() && command.is_none() {
            return Err(invalid_spec(
                "no launch spec: \"argv\" and \"command\" are both missing",
            ));
        }

        // (2) The policy, read LAZILY at launch time: the approval router
        // is injected after session construction (serve_ws/serve_stdio),
        // so a launcher that captured the policy here would miss it. With
        // no policy installed the launch degrades to the default matrix
        // and no channel, under the session's own mode: auto still
        // allows, ask denies with a next-step.
        let (policy_mode, matrix, approval) = if let Some(policy) = self.policy.as_deref() {
            (
                policy.mode,
                policy.matrix.clone(),
                Some(Arc::clone(&policy.approval)),
            )
        } else if let Some(policy) = exec_policy() {
            (
                policy.mode,
                policy.matrix.clone(),
                Some(Arc::clone(&policy.approval)),
            )
        } else {
            (self.ctx.mode, ApprovalMatrix::default(), None)
        };

        // (3) The exec-tier decision (0005 section 7): the matrix exec
        // slot under the policy mode, per launch. auto skips ask; an
        // explicit deny wins. The writer's own approval (the write tool's
        // write-tier check, or a nested caller's) does not carry over.
        let slot = matrix.exec;
        let decision = match policy_mode {
            ApprovalMode::Auto => match slot {
                ApprovalTier::Deny => LaunchDecision::Deny(policy_deny_reason()),
                _ => LaunchDecision::Allow,
            },
            ApprovalMode::Ask => match slot {
                ApprovalTier::Allow => LaunchDecision::Allow,
                ApprovalTier::Ask => LaunchDecision::Ask,
                ApprovalTier::Deny => LaunchDecision::Deny(policy_deny_reason()),
            },
        };
        match decision {
            LaunchDecision::Allow => {}
            LaunchDecision::Deny(reason) => return Err(launch_denied(&reason)),
            LaunchDecision::Ask => {
                // The writer is a tool call (no TTY), so the question
                // routes to the attached session client through the SAME
                // BrokerApproval channel the broker uses (D21); no
                // channel -> deny with a next-step.
                let Some(approval) = approval else {
                    return Err(launch_denied(
                        "no approval channel available: the exec policy carries no channel\nnext: rerun from an interactive terminal (stdin is a tty) or attach a session client",
                    ));
                };
                let question = ApprovalRequest {
                    tool: EXEC_TOOL.to_string(),
                    args_pretty: pretty_spec(&argv, &command, &req),
                    prompt: Some(format!("Allow tool {EXEC_TOOL}?")),
                    session: Some(
                        req.session
                            .clone()
                            .unwrap_or_else(|| self.ctx.session_id.clone()),
                    ),
                    caller_id: None,
                    tty: false,
                };
                match approval.request(question).await {
                    Ok(Permission::AllowOnce) | Ok(Permission::AlwaysAllow) => {}
                    Ok(permission) => {
                        return Err(launch_denied(&format!(
                            "tool {EXEC_TOOL} was denied by approval ({})\nnext: rerun with an approval policy that allows exec",
                            permission_name(&permission)
                        )));
                    }
                    Err(error) => {
                        return Err(launch_denied(&format!(
                            "no approval channel available: {error}\nnext: rerun from an interactive terminal (stdin is a tty) or attach a session client"
                        )));
                    }
                }
            }
        }

        // (4) The child: contained exactly like a shell job (D22, 0005
        // section 5.3) and registered through the session's JobRegistry,
        // so /proc/<id>/{status,stdout,stderr,kill} work unchanged.
        let cwd = match &req.cwd {
            Some(cwd) if cwd.is_absolute() => cwd.clone(),
            // A relative cwd resolves against the session's work dir:
            // the daemon's own cwd is never the base.
            Some(cwd) => self.launch_cwd().join(cwd),
            None => self.launch_cwd(),
        };
        let env = self.launch_env();
        let sandbox = self.sandbox_policy();
        let timeout = req
            .timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .min(MAX_TIMEOUT_SECS);
        let job_id: JobId = if let Some(argv) = argv {
            // argv: direct exec (the P9-pure form, no shell).
            self.jobs
                .spawn_argv(&argv, Some(cwd), env, sandbox)
                .await
                .map_err(|error| spawn_error(&error))?
        } else {
            // command: sh -c sugar with exec-tier shell semantics.
            let command = command.expect("validated in step (1)");
            self.jobs
                .spawn_with(SpawnSpec {
                    command,
                    cwd: Some(cwd),
                    env,
                    sandbox,
                })
                .await
                .map_err(|error| spawn_error(&error))?
        };

        // (5) The timeout (default 60s, cap 300s, mirroring the shell
        // tool): a watchdog finalizes a still-running launch as TimedOut.
        let jobs = Arc::clone(&self.jobs);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(timeout)).await;
            if let Some(status) = jobs.status(job_id)
                && !status.is_finished()
                && let Err(error) = jobs.timeout(job_id)
            {
                tracing::warn!(%error, "exec launch timeout bookkeeping failed");
            }
        });
        Ok(job_id.to_string())
    }
}

/// The `InvalidInput` error for a launch spec the launcher rejects. The
/// message carries the next step (0002 rule 7): the tool layer surfaces
/// it, the FUSE layer maps it to EINVAL (the kernel has no message
/// channel).
fn invalid_spec(detail: &str) -> VfsError {
    VfsError::InvalidInput {
        path: "/proc/exec".to_string(),
        message: format!(
            "{detail}; next: write a JSON object with either \"argv\": [\"program\", \"arg\", ...] (direct exec, no shell) or \"command\": \"...\" (sh -c)"
        ),
    }
}

/// The denial error for a launch the approval machinery refused. The
/// reason carries the next step (0002 rule 7).
fn launch_denied(reason: &str) -> VfsError {
    VfsError::Io(format!("/proc/exec launch denied: {reason}"))
}

fn policy_deny_reason() -> String {
    format!(
        "tool {EXEC_TOOL} is denied by policy\nnext: adjust the [approval] exec tier in the config (`nils config show`)"
    )
}

fn spawn_error(error: &JobError) -> VfsError {
    VfsError::Io(format!(
        "/proc/exec spawn failed: {error}\nnext: check `nils doctor` for the sandbox state, or verify the launch spec"
    ))
}

/// The approval question's arguments: the launch spec as pretty JSON.
fn pretty_spec(argv: &Option<Vec<String>>, command: &Option<String>, req: &ExecRequest) -> String {
    let mut value = serde_json::Map::new();
    if let Some(argv) = argv {
        value.insert("argv".to_string(), json!(argv));
    }
    if let Some(command) = command {
        value.insert("command".to_string(), json!(command));
    }
    if let Some(cwd) = &req.cwd {
        value.insert("cwd".to_string(), json!(cwd.display().to_string()));
    }
    if let Some(timeout_secs) = req.timeout_secs {
        value.insert("timeout_secs".to_string(), json!(timeout_secs));
    }
    serde_json::to_string_pretty(&serde_json::Value::Object(value))
        .unwrap_or_else(|_| "{}".to_string())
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

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use nils_vfs::proc::ExecLauncher;
    use nils_vfs::{Mode, MountTable, VfsError};
    use oi_kit_agent::events::AgentEvent;
    use oi_kit_agent::operation::Emitter;
    use oi_kit_agent::tool::ToolProvider;
    use oi_kit_provider_types::permission::Permission;
    use rmcp::model::CallToolRequestParams;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::BrokerExecLauncher;
    use super::{ExecPolicy, SessionSandboxCtx};
    use crate::broker::{ApprovalRequest, BrokerApproval};
    use crate::config::{ApprovalMatrix, ApprovalMode, ApprovalTier};
    use crate::jobs::{JobId, JobRegistry};
    use crate::namespace::NamespaceState;
    use crate::session::NilsSession;
    use crate::tools::NilsToolProvider;

    /// A unique directory under the system temp dir (the pattern the
    /// broker and tools tests use; nils-core has no tempfile dev-dependency).
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "nils-exec-test-{}-{tag}-{}",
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

    /// A fake approval channel (the increment 1 broker-test pattern):
    /// returns a preset permission (or an error) and records every
    /// question it received.
    struct FakeApproval {
        outcome: Mutex<FakeOutcome>,
        requests: Mutex<Vec<ApprovalRequest>>,
    }

    impl FakeApproval {
        fn new(outcome: FakeOutcome) -> Self {
            Self {
                outcome: Mutex::new(outcome),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn recorded(&self) -> Vec<ApprovalRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl BrokerApproval for FakeApproval {
        async fn request(&self, req: ApprovalRequest) -> anyhow::Result<Permission> {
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

    fn ctx_for(workspace: &TempDir, session_id: &str, mode: ApprovalMode) -> SessionSandboxCtx {
        SessionSandboxCtx {
            session_id: session_id.to_string(),
            workspace: workspace.path.clone(),
            mounts: Arc::new(MountTable::new(&workspace.path).expect("mount table")),
            ns_mode: Mode::Vfs,
            ns_root: None,
            mode,
        }
    }

    fn launcher_with(
        workspace: &TempDir,
        jobs: Arc<JobRegistry>,
        session_id: &str,
        session_mode: ApprovalMode,
        policy_mode: ApprovalMode,
        matrix: ApprovalMatrix,
        approval: Arc<dyn BrokerApproval>,
    ) -> BrokerExecLauncher {
        BrokerExecLauncher::with_policy(
            jobs,
            ctx_for(workspace, session_id, session_mode),
            Arc::new(ExecPolicy {
                mode: policy_mode,
                matrix,
                approval,
            }),
        )
    }

    fn request(command: Option<&str>, argv: Option<Vec<String>>) -> nils_vfs::proc::ExecRequest {
        nils_vfs::proc::ExecRequest {
            session: None,
            argv,
            command: command.map(str::to_string),
            cwd: None,
            timeout_secs: None,
        }
    }

    /// Parses a returned job id string (job-N) back into a JobId.
    fn job_id_from(raw: &str) -> JobId {
        JobId::from(
            raw.strip_prefix("job-")
                .expect("job id")
                .parse::<u64>()
                .expect("job id number"),
        )
    }

    /// Calls the write tool against the session's mount table and returns
    /// its text (or the error message).
    async fn write_tool(
        session: &NilsSession,
        path: &str,
        content: &str,
    ) -> Result<String, String> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        let emit = Emitter::new(tx, CancellationToken::new());
        let call = CallToolRequestParams::new("write").with_arguments(
            json!({ "path": path, "content": content })
                .as_object()
                .expect("object")
                .clone(),
        );
        match NilsToolProvider
            .call(session, "req-exec-test", call, &emit)
            .await
        {
            Ok(result) => Ok(result
                .content
                .iter()
                .filter_map(|block| block.as_text())
                .map(|text| text.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")),
            Err(error) => Err(error.message.to_string()),
        }
    }

    // ---- Unit: the exec-tier decision ----

    /// An allow through the channel spawns the fixture in the workspace
    /// (Vfs mode: the launch cwd is the workspace) and records the
    /// question with the session routing key.
    #[tokio::test]
    async fn allow_spawns_the_fixture_in_the_workspace() {
        let workspace = TempDir::new("allow");
        let jobs = Arc::new(JobRegistry::new());
        let approval = Arc::new(FakeApproval::new(FakeOutcome::Grant(Permission::AllowOnce)));
        let launcher = launcher_with(
            &workspace,
            jobs.clone(),
            "exec-allow",
            ApprovalMode::Ask,
            ApprovalMode::Ask,
            ApprovalMatrix::default(),
            approval.clone(),
        );
        let id = launcher
            .launch(request(Some("printf launched > marker.txt"), None))
            .await
            .expect("the launch is allowed");
        assert!(id.starts_with("job-"), "{id}");
        let job_id = jobs.list().into_iter().next().expect("one job");
        let status = jobs.wait(job_id).await.unwrap();
        assert!(status.is_completed(), "{status:?}");
        assert_eq!(
            std::fs::read_to_string(workspace.join("marker.txt")).unwrap(),
            "launched"
        );
        // The question carried the launch spec and the session id for
        // routing; the writer is a tool call, so there is no TTY.
        let recorded = approval.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].tool, "/proc/exec");
        assert_eq!(recorded[0].session.as_deref(), Some("exec-allow"));
        assert!(!recorded[0].tty);
        assert!(recorded[0].args_pretty.contains("marker.txt"));
        // The history carries the launch, newest first.
        let history = <JobRegistry as nils_vfs::proc::Jobs>::launch_history(&jobs);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, id);
        assert_eq!(history[0].status, "completed");
    }

    /// A deny through the channel prevents the spawn entirely; the error
    /// carries the next step (0002 rule 7).
    #[tokio::test]
    async fn approval_deny_prevents_spawn() {
        let workspace = TempDir::new("deny");
        let jobs = Arc::new(JobRegistry::new());
        let approval = Arc::new(FakeApproval::new(FakeOutcome::Grant(Permission::DenyOnce)));
        let launcher = launcher_with(
            &workspace,
            jobs.clone(),
            "exec-deny",
            ApprovalMode::Ask,
            ApprovalMode::Ask,
            ApprovalMatrix::default(),
            approval.clone(),
        );
        let error = launcher
            .launch(request(Some("printf denied > marker.txt"), None))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("denied by approval"), "{message}");
        assert!(message.contains("deny_once"), "{message}");
        assert!(message.contains("next:"), "{message}");
        assert_eq!(jobs.len(), 0, "no spawn");
        assert!(<JobRegistry as nils_vfs::proc::Jobs>::launch_history(&jobs).is_empty());
        assert!(!workspace.join("marker.txt").exists());
    }

    /// An explicit deny wins over auto mode and never touches the channel.
    #[tokio::test]
    async fn policy_deny_wins_without_touching_channel() {
        let workspace = TempDir::new("policy-deny");
        let jobs = Arc::new(JobRegistry::new());
        let approval = Arc::new(FakeApproval::new(FakeOutcome::Grant(Permission::AllowOnce)));
        let launcher = launcher_with(
            &workspace,
            jobs.clone(),
            "exec-policy-deny",
            ApprovalMode::Ask,
            ApprovalMode::Auto,
            matrix(ApprovalTier::Allow, ApprovalTier::Allow, ApprovalTier::Deny),
            approval.clone(),
        );
        let error = launcher
            .launch(request(Some("true"), None))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("denied by policy"), "{message}");
        assert!(message.contains("next:"), "{message}");
        assert!(
            approval.recorded().is_empty(),
            "the channel is never consulted"
        );
        assert_eq!(jobs.len(), 0);
    }

    /// Auto mode skips the ask tier. The policy mode governs the decision
    /// (the session mode deliberately differs here).
    #[tokio::test]
    async fn auto_mode_skips_ask() {
        let workspace = TempDir::new("auto");
        let jobs = Arc::new(JobRegistry::new());
        let approval = Arc::new(FakeApproval::new(FakeOutcome::Refuse(
            "channel must not be consulted".to_string(),
        )));
        let launcher = launcher_with(
            &workspace,
            jobs.clone(),
            "exec-auto",
            // Session mode Ask, policy mode Auto: the policy governs.
            ApprovalMode::Ask,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            approval.clone(),
        );
        let id = launcher
            .launch(request(Some("printf auto > marker.txt"), None))
            .await
            .expect("auto allows without the channel");
        let job_id = job_id_from(&id);
        jobs.wait(job_id).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.join("marker.txt")).unwrap(),
            "auto"
        );
        assert!(approval.recorded().is_empty());
    }

    /// With no process-wide policy installed (the nils-core test binary
    /// never initializes it - no test in this binary calls
    /// init_exec_policy, so the slot stays empty and the tests below are
    /// order-independent) the launch degrades to the default matrix and
    /// no channel, under the session's own mode: auto still allows, ask
    /// denies with a next-step.
    #[tokio::test]
    async fn no_policy_falls_back_to_the_session_mode() {
        let workspace = TempDir::new("fallback");
        let jobs = Arc::new(JobRegistry::new());
        let launcher = BrokerExecLauncher::new(
            jobs.clone(),
            ctx_for(&workspace, "exec-fallback", ApprovalMode::Auto),
        );
        let id = launcher
            .launch(request(Some("printf fallback > marker.txt"), None))
            .await
            .expect("an auto session allows without a policy");
        jobs.wait(job_id_from(&id)).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.join("marker.txt")).unwrap(),
            "fallback"
        );

        let ask_workspace = TempDir::new("fallback-ask");
        let ask_jobs = Arc::new(JobRegistry::new());
        let ask_launcher = BrokerExecLauncher::new(
            ask_jobs.clone(),
            ctx_for(&ask_workspace, "exec-fallback-ask", ApprovalMode::Ask),
        );
        let error = ask_launcher
            .launch(request(Some("true"), None))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("no approval channel available"),
            "{message}"
        );
        assert!(message.contains("next:"), "{message}");
        assert_eq!(ask_jobs.len(), 0);
    }

    /// A channel error denies with a next-step and never spawns.
    #[tokio::test]
    async fn missing_channel_denies_with_next_step() {
        let workspace = TempDir::new("no-channel");
        let jobs = Arc::new(JobRegistry::new());
        let approval = Arc::new(FakeApproval::new(FakeOutcome::Refuse(
            "channel closed".to_string(),
        )));
        let launcher = launcher_with(
            &workspace,
            jobs.clone(),
            "exec-no-channel",
            ApprovalMode::Ask,
            ApprovalMode::Ask,
            ApprovalMatrix::default(),
            approval,
        );
        let error = launcher
            .launch(request(Some("true"), None))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("no approval channel available: channel closed"),
            "{message}"
        );
        assert!(message.contains("next:"), "{message}");
        assert_eq!(jobs.len(), 0);
    }

    // ---- Unit: the launch forms ----

    /// argv is direct exec (shell metacharacters are data); command is
    /// sh -c sugar; when both are present argv wins.
    #[tokio::test]
    async fn argv_is_direct_exec_and_command_is_shell_sugar() {
        let always_allow = || {
            Arc::new(FakeApproval::new(FakeOutcome::Grant(
                Permission::AlwaysAllow,
            ))) as Arc<dyn BrokerApproval>
        };

        // argv: echo a;b through a shell would run echo a and then fail
        // on b; direct exec echoes a;b verbatim.
        let argv_workspace = TempDir::new("argv");
        let argv_jobs = Arc::new(JobRegistry::new());
        let argv_launcher = launcher_with(
            &argv_workspace,
            argv_jobs.clone(),
            "exec-argv",
            ApprovalMode::Ask,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            always_allow(),
        );
        let id = argv_launcher
            .launch(request(
                None,
                Some(vec!["echo".to_string(), "a;b".to_string()]),
            ))
            .await
            .expect("argv launch");
        argv_jobs.wait(job_id_from(&id)).await.unwrap();
        assert_eq!(argv_jobs.stdout(job_id_from(&id)).unwrap().trim(), "a;b");

        // command: sh -c semantics split on the semicolon.
        let command_workspace = TempDir::new("command");
        let command_jobs = Arc::new(JobRegistry::new());
        let command_launcher = launcher_with(
            &command_workspace,
            command_jobs.clone(),
            "exec-command",
            ApprovalMode::Ask,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            always_allow(),
        );
        let id = command_launcher
            .launch(request(Some("echo a;b"), None))
            .await
            .expect("command launch");
        command_jobs.wait(job_id_from(&id)).await.unwrap();
        assert_eq!(command_jobs.stdout(job_id_from(&id)).unwrap().trim(), "a");

        // Both present: argv takes precedence, never mix.
        let both_workspace = TempDir::new("both");
        let both_jobs = Arc::new(JobRegistry::new());
        let both_launcher = launcher_with(
            &both_workspace,
            both_jobs.clone(),
            "exec-both",
            ApprovalMode::Ask,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            always_allow(),
        );
        let id = both_launcher
            .launch(request(
                Some("echo CMD"),
                Some(vec!["echo".to_string(), "ARGV".to_string()]),
            ))
            .await
            .expect("both launch");
        both_jobs.wait(job_id_from(&id)).await.unwrap();
        assert_eq!(both_jobs.stdout(job_id_from(&id)).unwrap().trim(), "ARGV");
    }

    /// The launch environment carries the session identity variables and
    /// the Vfs cwd rule (the workspace), mirroring the shell tool.
    #[tokio::test]
    async fn launch_env_carries_session_identity_and_cwd_rule() {
        let workspace = TempDir::new("env");
        let jobs = Arc::new(JobRegistry::new());
        let launcher = launcher_with(
            &workspace,
            jobs.clone(),
            "exec-env",
            ApprovalMode::Ask,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(FakeApproval::new(FakeOutcome::Grant(
                Permission::AlwaysAllow,
            ))),
        );
        let id = launcher
            .launch(request(
                Some("pwd -P; echo [$NILS_SESSION_ID/$NILS_BROKER_DEPTH]"),
                None,
            ))
            .await
            .expect("launch");
        jobs.wait(job_id_from(&id)).await.unwrap();
        let stdout = jobs.stdout(job_id_from(&id)).unwrap();
        let expected = workspace.path.canonicalize().unwrap();
        assert!(
            stdout.contains(expected.to_string_lossy().as_ref()),
            "Vfs cwd is the workspace: {stdout}"
        );
        assert!(stdout.contains("[exec-env/1]"), "broker env: {stdout}");
    }

    /// A relative cwd resolves against the session's work dir, never the
    /// daemon's own cwd.
    #[tokio::test]
    async fn relative_cwd_resolves_against_the_work_dir() {
        let workspace = TempDir::new("cwd");
        std::fs::create_dir_all(workspace.join("sub")).unwrap();
        let jobs = Arc::new(JobRegistry::new());
        let launcher = launcher_with(
            &workspace,
            jobs.clone(),
            "exec-cwd",
            ApprovalMode::Ask,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(FakeApproval::new(FakeOutcome::Grant(
                Permission::AlwaysAllow,
            ))),
        );
        let mut req = request(Some("pwd -P"), None);
        req.cwd = Some(PathBuf::from("sub"));
        let id = launcher.launch(req).await.expect("launch");
        jobs.wait(job_id_from(&id)).await.unwrap();
        let stdout = jobs.stdout(job_id_from(&id)).unwrap();
        let expected = workspace.join("sub").canonicalize().unwrap();
        assert!(
            stdout.contains(expected.to_string_lossy().as_ref()),
            "relative cwd: {stdout}"
        );
    }

    /// A still-running launch is finalized as TimedOut by the watchdog
    /// (default 60s, cap 300s; the test uses a 1s timeout).
    #[tokio::test]
    async fn timeout_kills_a_long_running_launch() {
        let workspace = TempDir::new("timeout");
        let jobs = Arc::new(JobRegistry::new());
        let launcher = launcher_with(
            &workspace,
            jobs.clone(),
            "exec-timeout",
            ApprovalMode::Ask,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(FakeApproval::new(FakeOutcome::Grant(
                Permission::AlwaysAllow,
            ))),
        );
        let mut req = request(Some("sleep 30"), None);
        req.timeout_secs = Some(1);
        let id = launcher.launch(req).await.expect("launch");
        let job_id = job_id_from(&id);
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), jobs.wait(job_id))
            .await
            .expect("the watchdog fires")
            .unwrap();
        assert!(status.is_timed_out(), "{status:?}");
    }

    /// A launch spec the launcher rejects is InvalidInput with a next
    /// step (the tool layer surfaces it; FUSE maps it to EINVAL).
    #[tokio::test]
    async fn missing_spec_is_invalid_input_with_a_next_step() {
        let workspace = TempDir::new("spec");
        let jobs = Arc::new(JobRegistry::new());
        let launcher = launcher_with(
            &workspace,
            jobs.clone(),
            "exec-spec",
            ApprovalMode::Ask,
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            Arc::new(FakeApproval::new(FakeOutcome::Grant(
                Permission::AlwaysAllow,
            ))),
        );
        for req in [
            request(None, None),
            request(Some(""), None),
            request(Some("   "), None),
            request(None, Some(Vec::new())),
        ] {
            let error = launcher.launch(req).await.unwrap_err();
            match &error {
                VfsError::InvalidInput { path, message } => {
                    assert_eq!(path, "/proc/exec", "{error}");
                    assert!(message.contains("next:"), "{message}");
                }
                other => panic!("expected InvalidInput, got {other:?}"),
            }
        }
        assert_eq!(jobs.len(), 0);
    }

    // ---- Unit: the sandbox derivation ----

    /// The launcher wires the same session policy as the shell tool. The
    /// nils-core test binary never installs the process-wide runtime (the
    /// baseline tests stay byte-identical), so this test derives the
    /// policy with a locally built runtime - the same derivation - and
    /// checks the rules. Landlock unavailable: skip (the existing
    /// integration skip pattern).
    #[test]
    fn sandbox_policy_denies_writes_outside_the_workspace() {
        let runtime = nils_sandbox::SandboxRuntime::new(&nils_sandbox::SandboxConfig::default());
        if !runtime.active() {
            return;
        }
        let workspace = TempDir::new("sandbox");
        let mounts = Arc::new(MountTable::new(&workspace.path).expect("mount table"));
        let policy = nils_sandbox::SandboxPolicy::build(&mounts, None, &workspace.path, &runtime);
        // The workspace carries a rule; a path outside the workspace (and
        // outside /tmp, the only other default write target) has no rule,
        // which means denied.
        assert!(policy.rule_for(&workspace.path).is_some());
        assert!(
            policy
                .rule_for(Path::new("/var/tmp/nils-exec-probe"))
                .is_none()
        );
    }

    /// End to end containment: a child sandboxed with the launch policy
    /// cannot write outside the workspace, and can write inside it.
    #[tokio::test]
    async fn sandboxed_child_cannot_write_outside_the_workspace() {
        let runtime = nils_sandbox::SandboxRuntime::new(&nils_sandbox::SandboxConfig::default());
        if !runtime.active() {
            return;
        }
        let workspace = TempDir::new("sandbox-e2e");
        let mounts = Arc::new(MountTable::new(&workspace.path).expect("mount table"));
        let policy = nils_sandbox::SandboxPolicy::build(&mounts, None, &workspace.path, &runtime);

        let probe = format!("/var/tmp/nils-exec-probe-{}.txt", std::process::id());
        let _ = std::fs::remove_file(&probe);
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(format!("printf x > {probe}"));
        nils_sandbox::apply_sandbox(&mut cmd, &policy, &runtime).expect("sandbox applies");
        let output = cmd.output().await.unwrap();
        assert!(!output.status.success(), "the sandbox denied the write");
        assert!(
            !Path::new(&probe).exists(),
            "the denied write left a file behind"
        );

        // Inside the workspace the same child succeeds.
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("printf x > marker.txt")
            .current_dir(&workspace.path);
        nils_sandbox::apply_sandbox(&mut cmd, &policy, &runtime).expect("sandbox applies");
        let output = cmd.output().await.unwrap();
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(workspace.join("marker.txt").exists());
    }

    // ---- Integration: the write tool against /proc/exec ----

    /// An auto-mode session: the write tool writes a valid launch spec to
    /// /proc/exec, the job starts, the history shows id/ts/command, and
    /// /proc/<id>/status shows the command. The launcher reads the
    /// (uninitialized) process-wide policy lazily and falls back to the
    /// session's own mode.
    #[tokio::test]
    async fn write_tool_launches_and_history_reports_it() {
        let workspace = TempDir::new("wtool");
        let mounts = Arc::new(MountTable::new(&workspace.path).expect("mount table"));
        let jobs = Arc::new(JobRegistry::new());
        let launcher = Arc::new(BrokerExecLauncher::new(
            jobs.clone(),
            SessionSandboxCtx {
                session_id: "exec-wtool".to_string(),
                workspace: workspace.path.clone(),
                mounts: mounts.clone(),
                ns_mode: Mode::Vfs,
                ns_root: None,
                mode: ApprovalMode::Auto,
            },
        ));
        let session = NilsSession::new_with_launcher(
            "exec-wtool",
            workspace.path.clone(),
            mounts,
            "test-provider",
            "test-model",
            ApprovalMode::Auto,
            NamespaceState::vfs(None),
            jobs.clone(),
            launcher,
        );
        let text = write_tool(&session, "/proc/exec", r#"{"command": "echo exec-launch"}"#)
            .await
            .expect("the write tool accepts the launch");
        assert!(text.starts_with("wrote "), "{text}");

        // The job id is read back from the history: a FUSE write returns
        // a byte count only (documented ergonomics).
        let history = session.mounts.read("/proc/exec").await.unwrap();
        let history_text = String::from_utf8(history.bytes).unwrap();
        let line = history_text.lines().next().expect("one launch record");
        let job_id_raw = line.split(' ').next().expect("job id token").to_string();
        assert!(job_id_raw.starts_with("job-"), "{line}");
        assert!(line.contains("echo exec-launch"), "{line}");

        // The job directory resolves: status shows the command.
        let status = session
            .mounts
            .read(&format!("/proc/{job_id_raw}/status"))
            .await
            .unwrap();
        let status_text = String::from_utf8(status.bytes).unwrap();
        assert!(
            status_text.contains(&format!("id: {job_id_raw}")),
            "{status_text}"
        );
        assert!(
            status_text.contains("command: echo exec-launch"),
            "{status_text}"
        );

        // The /proc root lists both the job directory and the exec leaf.
        let listed = session.mounts.list_path("/proc").await.unwrap();
        assert!(listed.iter().any(|entry| entry.name == "exec"));
        assert!(listed.iter().any(|entry| entry.name == job_id_raw));

        // The child actually ran: stdout captured through the same leaves.
        jobs.wait(job_id_from(&job_id_raw)).await.unwrap();
        let stdout = session
            .mounts
            .read(&format!("/proc/{job_id_raw}/stdout"))
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&stdout.bytes).contains("exec-launch"));
    }

    /// An ask-mode session with a denying channel: the launch is denied,
    /// no job starts, and the write tool surfaces the next-step message.
    #[tokio::test]
    async fn write_tool_denied_channel_launches_no_job() {
        let workspace = TempDir::new("wtool-deny");
        let mounts = Arc::new(MountTable::new(&workspace.path).expect("mount table"));
        let jobs = Arc::new(JobRegistry::new());
        let approval = Arc::new(FakeApproval::new(FakeOutcome::Grant(Permission::DenyOnce)));
        let launcher = Arc::new(BrokerExecLauncher::with_policy(
            jobs.clone(),
            ctx_for(&workspace, "exec-wtool-deny", ApprovalMode::Ask),
            Arc::new(ExecPolicy {
                mode: ApprovalMode::Ask,
                matrix: ApprovalMatrix::default(),
                approval,
            }),
        ));
        let session = NilsSession::new_with_launcher(
            "exec-wtool-deny",
            workspace.path.clone(),
            mounts,
            "test-provider",
            "test-model",
            ApprovalMode::Ask,
            NamespaceState::vfs(None),
            jobs.clone(),
            launcher,
        );
        let message = write_tool(&session, "/proc/exec", r#"{"command": "true"}"#)
            .await
            .expect_err("the launch is denied");
        assert!(message.contains("denied by approval"), "{message}");
        assert!(message.contains("next:"), "{message}");
        assert_eq!(jobs.len(), 0, "no job started");
        let history = session.mounts.read("/proc/exec").await.unwrap();
        assert!(history.bytes.is_empty(), "no history record");
    }

    /// A malformed JSON write through the write tool surfaces the
    /// InvalidInput message with its next step (the write tool formats
    /// VfsError messages, so the split surfaces automatically).
    #[tokio::test]
    async fn write_tool_malformed_json_carries_next_step() {
        let workspace = TempDir::new("wtool-malformed");
        let mounts = Arc::new(MountTable::new(&workspace.path).expect("mount table"));
        let jobs = Arc::new(JobRegistry::new());
        let launcher = Arc::new(BrokerExecLauncher::new(
            jobs.clone(),
            ctx_for(&workspace, "exec-wtool-malformed", ApprovalMode::Auto),
        ));
        let session = NilsSession::new_with_launcher(
            "exec-wtool-malformed",
            workspace.path.clone(),
            mounts,
            "test-provider",
            "test-model",
            ApprovalMode::Auto,
            NamespaceState::vfs(None),
            jobs.clone(),
            launcher,
        );
        let message = write_tool(&session, "/proc/exec", "not json")
            .await
            .expect_err("malformed JSON is refused");
        assert!(message.contains("invalid input"), "{message}");
        assert!(message.contains("next:"), "{message}");
        assert_eq!(jobs.len(), 0);
    }
}
