use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use nils_core::agent::NilsAgent;
use nils_core::{ApprovalMatrix, ApprovalMode, NilsConfig};
use nils_vfs::{Backing, Mode, MountInfo, MountTable, Policy, Scope};
use oi_kit_agent::events::AgentEvent;
use oi_kit_agent::machine::SessionLoader;
use oi_kit_provider_types::conversation::message::MessageContent;
use oi_kit_provider_types::permission::Permission;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub mod broker_approval;
pub mod daemon;
pub mod ws;

pub use broker_approval::BrokerRouter;

#[derive(Clone, Default)]
pub struct SessionRegistry {
    inner: Arc<Mutex<HashMap<String, CancellationToken>>>,
    permissions: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    /// The outbound channel of the connection most recently attached to a
    /// session, so broker approvals can be routed to its interactive client
    /// (D21).
    channels: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>>,
}

impl SessionRegistry {
    pub fn insert(&self, session_id: impl Into<String>, token: CancellationToken) {
        self.inner.lock().unwrap().insert(session_id.into(), token);
    }

    /// Records the outbound channel of the connection attached to a session.
    pub fn insert_channel(&self, session_id: impl Into<String>, tx: mpsc::UnboundedSender<Value>) {
        self.channels.lock().unwrap().insert(session_id.into(), tx);
    }

    /// The outbound channel of the session's attached connection, when one
    /// is recorded.
    pub fn channel(&self, session_id: &str) -> Option<mpsc::UnboundedSender<Value>> {
        self.channels.lock().unwrap().get(session_id).cloned()
    }

    pub fn cancel(&self, session_id: &str) {
        if let Some(token) = self.inner.lock().unwrap().get(session_id) {
            token.cancel();
        }
    }

    pub fn remove(&self, session_id: &str) {
        self.inner.lock().unwrap().remove(session_id);
    }

    pub(crate) fn register_permission(&self, request_id: &str) -> oneshot::Receiver<Value> {
        let (tx, rx) = oneshot::channel();
        self.permissions
            .lock()
            .unwrap()
            .insert(request_id.to_string(), tx);
        rx
    }

    pub(crate) fn resolve_permission(&self, request_id: &str, value: Value) -> bool {
        if let Some(tx) = self.permissions.lock().unwrap().remove(request_id) {
            let _ = tx.send(value);
            true
        } else {
            false
        }
    }
}

pub async fn serve_stdio(agent: Arc<NilsAgent>) -> Result<()> {
    let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel::<Value>();
    let reader = tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(&line) {
                Ok(message) => {
                    if incoming_tx.send(message).is_err() {
                        break;
                    }
                }
                Err(error) => tracing::warn!(%error, "invalid ACP JSON"),
            }
        }
    });

    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::BufWriter::new(tokio::io::stdout());
        while let Some(message) = rx.recv().await {
            let Ok(line) = serde_json::to_string(&message) else {
                break;
            };
            if stdout.write_all(line.as_bytes()).await.is_err()
                || stdout.write_all(b"\n").await.is_err()
                || stdout.flush().await.is_err()
            {
                break;
            }
        }
    });

    let registry = SessionRegistry::default();
    // Inject the real approval channel (0005 section 4.6): the stdio peer
    // builds it at startup and pushes broker approval questions back to
    // this connection (D21).
    let broker = Arc::new(BrokerRouter::new(registry.clone()));
    agent.broker().set_approval(broker.clone());
    // The /proc/exec launch policy (D24): the SAME router Arc the broker
    // uses (single source of truth), installed at the same injection
    // point. First init wins.
    nils_core::exec::init_exec_policy(agent.mode(), agent.matrix().clone(), broker.clone());
    serve_peer(Arc::clone(&agent), &mut incoming_rx, tx, registry, broker).await?;
    reader.abort();
    let _ = writer.await;
    Ok(())
}

pub async fn serve_peer(
    agent: Arc<NilsAgent>,
    incoming: &mut mpsc::UnboundedReceiver<Value>,
    tx: mpsc::UnboundedSender<Value>,
    sessions: SessionRegistry,
    broker: Arc<BrokerRouter>,
) -> Result<()> {
    // The per-connection caller id: broker approval questions for calls made
    // on this connection are pushed back to it (D21, 0005 section 4.3). The
    // nils/tool/* methods do not require initialize (additive, consistent
    // with the existing nils/* extensions).
    let caller_id = format!("peer-{}", uuid::Uuid::new_v4());
    broker.register_caller(&caller_id, tx.clone());
    while let Some(message) = incoming.recv().await {
        let id = message.get("id").cloned();
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if method.is_empty() {
            if let Some(request_id) = id.as_ref().and_then(Value::as_str) {
                sessions.resolve_permission(request_id, message.clone());
            }
            continue;
        }
        match method {
            "initialize" => {
                let result = json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": true,
                        "promptCapabilities": {
                            "image": false,
                            "audio": false,
                            "embeddedContext": false
                        }
                    },
                    "agentInfo": {
                        "name": "nils",
                        "version": VERSION
                    }
                });
                reply(&tx, id, result);
            }
            "session/new" => {
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
                    .unwrap_or(std::env::current_dir()?);
                match agent.create_session(cwd, None) {
                    Ok(session) => {
                        sessions.insert(session.id.clone(), CancellationToken::new());
                        sessions.insert_channel(session.id.clone(), tx.clone());
                        reply(&tx, id, json!({ "sessionId": session.id }));
                    }
                    Err(error) => error_reply(&tx, id, -32000, error.to_string()),
                }
            }
            "session/load" => {
                let session_id = params.get("sessionId").and_then(Value::as_str);
                match session_id {
                    Some(session_id) => {
                        if let Err(error) = agent.store().load(session_id).await {
                            error_reply(&tx, id, -32000, error.to_string());
                            continue;
                        }
                        sessions.insert(session_id.to_string(), CancellationToken::new());
                        sessions.insert_channel(session_id.to_string(), tx.clone());
                        reply(&tx, id, json!({ "sessionId": session_id }));
                    }
                    None => error_reply(&tx, id, -32602, "missing sessionId".to_string()),
                }
            }
            "session/prompt" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let text = prompt_text(&params);
                let token = CancellationToken::new();
                sessions.insert(session_id.clone(), token.clone());
                sessions.insert_channel(session_id.clone(), tx.clone());
                let tx = tx.clone();
                let agent = Arc::clone(&agent);
                let registry = sessions.clone();
                tokio::spawn(async move {
                    if let Err(error) =
                        drive_prompt(&agent, &registry, &tx, &session_id, &text, token, id).await
                    {
                        error_reply(&tx, None, -32000, error.to_string());
                    }
                    registry.remove(&session_id);
                });
            }
            "session/cancel" => {
                if let Some(session_id) = params.get("sessionId").and_then(Value::as_str) {
                    sessions.cancel(session_id);
                }
            }
            "nils/ns/list" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match agent.store().load(session_id).await {
                    Ok(session) => {
                        reply(&tx, id, ns_list_payload(&session.mounts, session.ns_mode));
                    }
                    Err(error) => error_reply(&tx, id, -32000, error.to_string()),
                }
            }
            "nils/sessions/list" => match agent.store().list() {
                Ok(list) => reply(&tx, id, json!({ "sessions": list })),
                Err(error) => error_reply(&tx, id, -32000, error.to_string()),
            },
            "nils/sessions/delete" => {
                let session_id = params.get("id").and_then(Value::as_str).unwrap_or_default();
                if session_id.is_empty() {
                    error_reply(&tx, id, -32602, "missing session id".to_string());
                } else {
                    // Daemon-side delete: the live namespace mount (if any)
                    // is unmounted through the daemon's own registry, so the
                    // caller does not need unmount privileges.
                    match agent.store().delete(session_id) {
                        Ok(()) => reply(&tx, id, json!({ "ok": true })),
                        Err(error) => error_reply(&tx, id, -32000, error.to_string()),
                    }
                }
            }
            "nils/diff" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match agent.store().load(session_id).await {
                    Ok(session) => {
                        let output = tokio::process::Command::new("git")
                            .args(["diff", "--no-color"])
                            .current_dir(&session.workspace)
                            .output()
                            .await;
                        let diff = match output {
                            Ok(output) if output.status.success() => {
                                String::from_utf8_lossy(&output.stdout).to_string()
                            }
                            Ok(output) => String::from_utf8_lossy(&output.stderr).to_string(),
                            Err(error) => error.to_string(),
                        };
                        reply(&tx, id, json!({ "diff": diff }));
                    }
                    Err(error) => error_reply(&tx, id, -32000, error.to_string()),
                }
            }
            "nils/config/get" => {
                let config = NilsConfig::load(None).unwrap_or_else(|error| {
                    tracing::warn!(%error, "nils/config/get: falling back to defaults");
                    NilsConfig::default()
                });
                reply(
                    &tx,
                    id,
                    config_get_payload(
                        agent.provider_name(),
                        agent.model_name(),
                        agent.mode(),
                        &config.approval.matrix,
                    ),
                );
            }
            "nils/tool/list" => {
                reply(
                    &tx,
                    id,
                    tool_list_payload(nils_core::cli_registry::registry()),
                );
            }
            "nils/tool/call" => {
                let tool = params
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if tool.is_empty() {
                    error_reply(&tx, id, -32602, "missing tool".to_string());
                    continue;
                }
                // The raw argv for a discovered CLI tool (D23, 0005
                // section 6): an array of strings. Builtin calls omit it.
                let argv = match params.get("argv") {
                    None => None,
                    Some(value) if value.is_null() => None,
                    Some(Value::Array(items)) => {
                        let mut argv = Vec::with_capacity(items.len());
                        let mut invalid = false;
                        for item in items {
                            match item.as_str() {
                                Some(value) => argv.push(value.to_string()),
                                None => invalid = true,
                            }
                        }
                        if invalid {
                            error_reply(
                                &tx,
                                id,
                                -32602,
                                "argv must be an array of strings".to_string(),
                            );
                            continue;
                        }
                        Some(argv)
                    }
                    Some(_) => {
                        error_reply(
                            &tx,
                            id,
                            -32602,
                            "argv must be an array of strings".to_string(),
                        );
                        continue;
                    }
                };
                let request = nils_core::broker::BrokerRequest {
                    tool: tool.to_string(),
                    args: params.get("args").cloned().unwrap_or_else(|| json!({})),
                    argv,
                    session: params
                        .get("session")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    workspace: params
                        .get("workspace")
                        .and_then(Value::as_str)
                        .map(PathBuf::from),
                    depth: params.get("depth").and_then(Value::as_u64).unwrap_or(0) as u32,
                    tty: params.get("tty").and_then(Value::as_bool).unwrap_or(false),
                    cwd: params.get("cwd").and_then(Value::as_str).map(PathBuf::from),
                    pid: params
                        .get("pid")
                        .and_then(Value::as_u64)
                        .map(|value| value as u32),
                    ppid: params
                        .get("ppid")
                        .and_then(Value::as_u64)
                        .map(|value| value as u32),
                };
                let caller = caller_id.clone();
                let tx = tx.clone();
                let agent = Arc::clone(&agent);
                // The broker call runs on the peer (0005 section 4.1); the
                // caller channel stays registered for the connection's
                // lifetime so approval questions can return to it.
                tokio::spawn(async move {
                    let outcome = agent.broker().call(request, Some(caller)).await;
                    reply(&tx, id, tool_outcome(&outcome));
                });
            }
            "nils/tool/approval_response" => {
                let request_id = params
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let decision = params
                    .get("decision")
                    .and_then(Value::as_str)
                    .unwrap_or("reject_once");
                if request_id.is_empty() {
                    error_reply(&tx, id, -32602, "missing request_id".to_string());
                } else if !broker.resolve_caller_approval(request_id, decision) {
                    error_reply(
                        &tx,
                        id,
                        -32000,
                        format!("no pending approval for {request_id}"),
                    );
                } else {
                    reply(&tx, id, json!({}));
                }
            }
            "" => {}
            other => error_reply(&tx, id, -32601, format!("unsupported method {other}")),
        }
    }
    broker.remove_caller(&caller_id);
    Ok(())
}

fn reply(tx: &mpsc::UnboundedSender<Value>, id: Option<Value>, result: Value) {
    let Some(id) = id else {
        return;
    };
    let _ = tx.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

fn config_get_payload(
    provider: &str,
    model: &str,
    mode: ApprovalMode,
    matrix: &ApprovalMatrix,
) -> Value {
    let mode = match mode {
        ApprovalMode::Ask => "ask",
        ApprovalMode::Auto => "auto",
    };
    json!({
        "provider": provider,
        "model": model,
        "mode": mode,
        "approval": matrix,
    })
}

fn policy_name(policy: Policy) -> &'static str {
    match policy {
        Policy::ReadOnly => "ro",
        Policy::ReadWrite => "rw",
    }
}

fn backing_name(backing: Backing) -> &'static str {
    match backing {
        Backing::File => "file",
        Backing::Virtual => "virtual",
        Backing::Remote => "remote",
        Backing::Device => "device",
    }
}

fn scope_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Workspace => "workspace",
        Scope::Sandbox => "sandbox",
        Scope::Coordination => "coordination",
    }
}

/// Serializes one mount for `nils/ns/list`, both at the top level and in
/// `spec`, so clients can read either shape.
fn mount_json(mount: &MountInfo) -> Value {
    let spec = mount.spec;
    json!({
        "point": mount.point,
        "scheme": mount.scheme,
        "policy": policy_name(spec.policy),
        "backing": backing_name(spec.backing),
        "scope": scope_name(spec.scope),
        "immutable": spec.immutable,
        "spec": {
            "backing": backing_name(spec.backing),
            "immutable": spec.immutable,
            "scope": scope_name(spec.scope),
            "policy": policy_name(spec.policy),
        }
    })
}

/// `nils/ns/list` result: every mount with its fully resolved spec, plus
/// the session's namespace mode (D18).
fn ns_list_payload(mounts: &MountTable, mode: Mode) -> Value {
    json!({
        "mounts": mounts.list().iter().map(mount_json).collect::<Vec<_>>(),
        "generation": mounts.generation(),
        "mode": mode.as_str(),
    })
}

/// The nils/tool/list result: the nine builtin tools with their tier and
/// source, plus the discovered CLI tools (D23, 0005 section 6) when the
/// process-wide registry holds entries. The builtin entries are unchanged;
/// the cli entries carry their tier, subcommands, and description (the
/// shape is extensible). Discovered CLIs never enter the model schema
/// list - this wire surface and the help tool are the discovery
/// surfaces.
fn tool_list_payload(registry: Option<&nils_core::cli_registry::CliToolRegistry>) -> Value {
    let mut tools = builtin_tool_list();
    if let Some(registry) = registry {
        tools.extend(registry.entries.iter().map(cli_tool_entry_json));
    }
    json!({ "tools": tools })
}

/// One discovered CLI tool for `nils/tool/list` (D23).
fn cli_tool_entry_json(entry: &nils_core::cli_registry::CliToolEntry) -> Value {
    json!({
        "name": entry.name,
        "tier": entry.effective_tier(),
        "source": "cli",
        "subcommands": entry
            .subcommands
            .iter()
            .map(|sub| json!({
                "name": sub.name,
                "summary": sub.summary,
            }))
            .collect::<Vec<_>>(),
        "description": entry.description,
    })
}

/// The builtin half of the nils/tool/list payload: the nine builtin tools
/// with their tier and source.
fn builtin_tool_list() -> Vec<Value> {
    use nils_core::approval::{ToolTier, classify};
    nils_core::broker::BUILTIN_TOOLS
        .iter()
        .map(|name| {
            let tier = match classify(name) {
                Some(ToolTier::Read) => "read",
                Some(ToolTier::Write) => "write",
                Some(ToolTier::Exec) => "exec",
                // Unreachable for the builtin list: every name classifies.
                None => "read",
            };
            json!({ "name": name, "tier": tier, "source": "builtin" })
        })
        .collect()
}

/// The nils/tool/call result payload.
fn tool_outcome(outcome: &nils_core::broker::BrokerOutcome) -> Value {
    let mut payload = json!({
        "status": outcome.status,
        "content": outcome.content,
        "decision": outcome.decision,
    });
    if let Some(seq) = outcome.audit_seq {
        payload["audit_seq"] = json!(seq);
    }
    payload
}

fn error_reply(tx: &mpsc::UnboundedSender<Value>, id: Option<Value>, code: i64, message: String) {
    let Some(id) = id else {
        return;
    };
    let _ = tx.send(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    }));
}

fn notify(tx: &mpsc::UnboundedSender<Value>, method: &str, params: Value) {
    let _ = tx.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
}

fn prompt_text(params: &Value) -> String {
    params
        .get("prompt")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| {
                    (block.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| block.get("text").and_then(Value::as_str))
                        .flatten()
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn event_updates(session_id: &str, event: &AgentEvent) -> Vec<Value> {
    let AgentEvent::Message(message) = event else {
        return Vec::new();
    };
    let mut updates = Vec::new();
    for content in &message.content {
        match content {
            MessageContent::ToolRequest(request) => {
                if let Ok(call) = &request.tool_call {
                    updates.push(json!({
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": request.id,
                            "title": call.name,
                            "kind": "other",
                            "status": "pending"
                        }
                    }));
                }
            }
            MessageContent::ToolResponse(response) => {
                updates.push(json!({
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": response.id,
                        "status": "completed"
                    }
                }));
            }
            _ => {}
        }
    }
    let text = message.user_visible_content().as_concat_text();
    if !text.is_empty() {
        updates.push(json!({
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": text }
            }
        }));
    }
    updates
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
async fn drive_prompt(
    agent: &Arc<NilsAgent>,
    sessions: &SessionRegistry,
    tx: &mpsc::UnboundedSender<Value>,
    session_id: &str,
    text: &str,
    token: CancellationToken,
    response_id: Option<Value>,
) -> Result<()> {
    agent.append_user_message(session_id, text)?;
    loop {
        let (_, events) = agent.run_pass(session_id, token.clone()).await?;
        for event in &events {
            for update in event_updates(session_id, event) {
                notify(tx, "session/update", update);
            }
        }
        let pending = agent.pending_confirmations(session_id).await?;
        if pending.is_empty() {
            break;
        }
        for request in pending {
            let permission = request_permission(sessions, tx, session_id, &request).await;
            agent.append_confirmation(session_id, &request.id, permission)?;
        }
    }
    let stop_reason = if token.is_cancelled() {
        "cancelled"
    } else {
        "end_turn"
    };
    reply(tx, response_id, json!({ "stopReason": stop_reason }));
    Ok(())
}

async fn request_permission(
    sessions: &SessionRegistry,
    tx: &mpsc::UnboundedSender<Value>,
    session_id: &str,
    request: &nils_core::agent::PendingConfirmation,
) -> Permission {
    let request_id = format!("perm-{}", uuid::Uuid::new_v4());
    let receiver = sessions.register_permission(&request_id);
    let params = json!({
        "sessionId": session_id,
        "toolCall": {
            "toolCallId": request.id,
            "title": request.tool_name,
            "kind": "other",
            "status": "pending"
        },
        "options": [
            {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
            {"optionId": "allow_always", "name": "Always allow", "kind": "allow_always"},
            {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
            {"optionId": "reject_always", "name": "Always deny", "kind": "reject_always"}
        ]
    });
    let _ = tx.send(json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/request_permission",
        "params": params
    }));
    match tokio::time::timeout(Duration::from_secs(60), receiver).await {
        Ok(Ok(value)) => permission_from(&value),
        _ => Permission::DenyOnce,
    }
}

pub(crate) fn permission_from(value: &Value) -> Permission {
    let option = value
        .pointer("/result/outcome/optionId")
        .or_else(|| value.pointer("/result/optionId"))
        .and_then(Value::as_str);
    match option {
        Some("allow_always") => Permission::AlwaysAllow,
        Some("allow_once") => Permission::AllowOnce,
        Some("reject_always") => Permission::AlwaysDeny,
        _ => Permission::DenyOnce,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_permission_options() {
        assert_eq!(
            permission_from(&json!({
                "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}
            })),
            Permission::AllowOnce
        );
        assert_eq!(
            permission_from(&json!({
                "result": {"outcome": {"outcome": "selected", "optionId": "reject_always"}}
            })),
            Permission::AlwaysDeny
        );
        assert_eq!(
            permission_from(&json!({
                "result": {"outcome": {"outcome": "cancelled"}}
            })),
            Permission::DenyOnce
        );
    }

    #[test]
    fn joins_text_prompt_blocks() {
        let params = json!({"prompt": [
            {"type": "text", "text": "one"},
            {"type": "image", "data": "x"},
            {"type": "text", "text": "two"}
        ]});
        assert_eq!(prompt_text(&params), "one\ntwo");
    }

    #[test]
    fn config_get_includes_approval_tiers() {
        let matrix = ApprovalMatrix {
            read: nils_core::ApprovalTier::Allow,
            write: nils_core::ApprovalTier::Ask,
            exec: nils_core::ApprovalTier::Deny,
        };
        let payload = config_get_payload("mock", "mock-model", ApprovalMode::Auto, &matrix);
        assert_eq!(
            payload,
            json!({
                "provider": "mock",
                "model": "mock-model",
                "mode": "auto",
                "approval": {
                    "read": "allow",
                    "write": "ask",
                    "exec": "deny"
                }
            })
        );
    }

    #[test]
    fn config_get_uses_default_matrix_from_config() {
        let config = NilsConfig::default();
        let payload = config_get_payload(
            "provider",
            "model",
            ApprovalMode::Ask,
            &config.approval.matrix,
        );
        assert_eq!(payload["approval"]["read"], "allow");
        assert_eq!(payload["approval"]["write"], "ask");
        assert_eq!(payload["approval"]["exec"], "ask");
        assert_eq!(payload["mode"], "ask");
    }

    use nils_core::NilsStore;
    use nils_core::provider::MockProvider;
    use oi_kit_provider_types::model::ModelConfig;

    fn mock_agent(state_root: std::path::PathBuf) -> NilsAgent {
        let store = Arc::new(NilsStore::with_mcp(state_root, Vec::new()));
        NilsAgent::new(
            store,
            Arc::new(MockProvider),
            ModelConfig::new("mock-model"),
            ApprovalMode::Auto,
            ApprovalMatrix::default(),
            1,
        )
    }

    /// A session created through the store attaches a job registry, which
    /// in turn mounts the `/proc` device provider.
    #[test]
    fn ns_list_reports_proc_mount_of_session_with_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let store = NilsStore::with_mcp(dir.path().join("state"), Vec::new());
        let session = store
            .create(workspace, "mock", "mock-model", ApprovalMode::Auto, None)
            .unwrap();

        let payload = ns_list_payload(&session.mounts, session.ns_mode);
        let mounts = payload.get("mounts").and_then(Value::as_array).unwrap();
        let proc_mounts: Vec<&Value> = mounts
            .iter()
            .filter(|mount| mount.get("point").and_then(Value::as_str) == Some("/proc"))
            .collect();
        assert_eq!(proc_mounts.len(), 1, "one /proc mount: {payload}");
        let proc_mount = proc_mounts[0];
        assert_eq!(
            proc_mount.get("scheme").and_then(Value::as_str),
            Some("proc")
        );
        assert_eq!(proc_mount.get("policy").and_then(Value::as_str), Some("rw"));
        assert_eq!(
            proc_mount.get("backing").and_then(Value::as_str),
            Some("device")
        );
        assert_eq!(
            proc_mount.get("scope").and_then(Value::as_str),
            Some("workspace")
        );
        assert_eq!(
            proc_mount.get("immutable").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            proc_mount
                .get("spec")
                .and_then(|spec| spec.get("policy"))
                .and_then(Value::as_str),
            Some("rw")
        );
        assert_eq!(
            proc_mount
                .get("spec")
                .and_then(|spec| spec.get("backing"))
                .and_then(Value::as_str),
            Some("device")
        );
        assert!(
            payload
                .get("generation")
                .and_then(Value::as_u64)
                .is_some_and(|generation| generation >= 2),
            "attaching jobs bumps the mount generation: {payload}"
        );
        // The provider is a real mount point of the session, not a bare
        // list entry.
        assert!(session.mounts.is_mount_point("/proc"));
        assert_eq!(session.mounts.mount_points().len(), 5);
        // The result carries the session's namespace mode; this store
        // was used outside a tokio runtime, so the session is Vfs (D10).
        assert_eq!(
            payload.get("mode").and_then(Value::as_str),
            Some("vfs"),
            "{payload}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ns_list_rpc_returns_proc_device_mount() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let agent = mock_agent(dir.path().join("state"));
        let session_id = agent.create_session(workspace, None).unwrap().id;
        let agent = Arc::new(agent);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel();
        let sessions = SessionRegistry::default();
        let broker = Arc::new(BrokerRouter::new(sessions.clone()));
        let peer =
            tokio::spawn(
                async move { serve_peer(agent, &mut incoming_rx, tx, sessions, broker).await },
            );
        incoming_tx
            .send(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "nils/ns/list",
                "params": { "sessionId": session_id }
            }))
            .unwrap();
        drop(incoming_tx);
        peer.await.unwrap().unwrap();

        let response = rx.recv().await.unwrap();
        assert_eq!(response["id"], json!(7));
        let mounts = response
            .pointer("/result/mounts")
            .and_then(Value::as_array)
            .unwrap();
        let proc_mount = mounts
            .iter()
            .find(|mount| mount.get("point").and_then(Value::as_str) == Some("/proc"))
            .unwrap_or_else(|| panic!("/proc missing from {response}"));
        assert_eq!(
            proc_mount.get("scheme").and_then(Value::as_str),
            Some("proc")
        );
        assert_eq!(proc_mount.get("policy").and_then(Value::as_str), Some("rw"));
        assert_eq!(
            proc_mount.get("backing").and_then(Value::as_str),
            Some("device")
        );
        assert_eq!(
            proc_mount
                .get("spec")
                .and_then(|spec| spec.get("policy"))
                .and_then(Value::as_str),
            Some("rw")
        );
    }

    /// The stdio peer drives the same serve_peer loop as the WS daemon, so
    /// nils/tool/list dispatches identically there (0005 4.1).
    #[tokio::test(flavor = "multi_thread")]
    async fn tool_list_rpc_returns_builtin_tools_over_serve_peer() {
        let dir = tempfile::tempdir().unwrap();
        let agent = Arc::new(mock_agent(dir.path().join("state")));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel();
        let sessions = SessionRegistry::default();
        let broker = Arc::new(BrokerRouter::new(sessions.clone()));
        let peer =
            tokio::spawn(
                async move { serve_peer(agent, &mut incoming_rx, tx, sessions, broker).await },
            );
        incoming_tx
            .send(json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "nils/tool/list",
                "params": {}
            }))
            .unwrap();
        drop(incoming_tx);
        peer.await.unwrap().unwrap();
        let response = rx.recv().await.unwrap();
        assert_eq!(response["id"], json!(8));
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 9, "{response}");
        assert_eq!(tools[0]["name"], json!("read"));
        assert_eq!(tools[0]["tier"], json!("read"));
        assert_eq!(tools[0]["source"], json!("builtin"));
    }

    /// The nils/tool/list payload appends the discovered CLI entries
    /// (D23, 0005 section 6) when the registry holds them, with their
    /// tier, subcommands, and description; the builtin entries stay
    /// unchanged. The registry slot is process-wide and first-init-wins,
    /// so this test exercises the payload builder with a locally built
    /// registry instead of installing one.
    #[test]
    fn tool_list_payload_includes_cli_entries() {
        let entry = nils_core::cli_registry::CliToolEntry {
            name: "demo".to_string(),
            command: std::path::PathBuf::from("/usr/bin/demo"),
            args_prefix: Vec::new(),
            subcommands: vec![
                nils_core::cli_registry::CliSubcommand {
                    name: "sub-one".to_string(),
                    summary: Some("does alpha things".to_string()),
                },
                nils_core::cli_registry::CliSubcommand {
                    name: "sub-two".to_string(),
                    summary: None,
                },
            ],
            tier: nils_core::cli_registry::TierString::parse("write"),
            description: Some("the demo tool".to_string()),
            pin: Some("deadbeef".to_string()),
        };
        let registry = nils_core::cli_registry::CliToolRegistry::new(vec![entry]);

        // No registry: the nine builtins, byte-identical to the baseline.
        let payload = tool_list_payload(None);
        let tools = payload["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 9, "{payload}");
        for tool in tools {
            assert_eq!(tool["source"], json!("builtin"));
        }

        // With the registry: the builtin nine plus the cli entry.
        let payload = tool_list_payload(Some(&registry));
        let tools = payload["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 10, "{payload}");
        let cli = tools
            .iter()
            .find(|tool| tool["source"] == json!("cli"))
            .expect("the cli entry");
        assert_eq!(cli["name"], json!("demo"));
        assert_eq!(cli["tier"], json!("write"));
        assert_eq!(cli["description"], json!("the demo tool"));
        let subcommands = cli["subcommands"].as_array().unwrap();
        assert_eq!(subcommands.len(), 2);
        assert_eq!(subcommands[0]["name"], json!("sub-one"));
        assert_eq!(subcommands[0]["summary"], json!("does alpha things"));
        assert_eq!(subcommands[1]["name"], json!("sub-two"));
        assert!(subcommands[1]["summary"].is_null());
        // The builtin entries are unchanged by the addition.
        assert_eq!(tools[0]["name"], json!("read"));
        assert_eq!(tools[0]["source"], json!("builtin"));
    }

    /// The argv parameter reaches the broker (D23): an unknown tool name
    /// with argv keeps the existing error path - the parameter plumbing
    /// itself never breaks the call. The process-wide registry is not
    /// installed in this test binary (the builtin-count assertions above
    /// depend on that), so the registry lookup misses and the call falls
    /// through to the builtin error path.
    #[tokio::test(flavor = "multi_thread")]
    async fn tool_call_accepts_argv_for_an_unknown_tool() {
        let dir = tempfile::tempdir().unwrap();
        let agent = Arc::new(mock_agent(dir.path().join("state")));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel();
        let sessions = SessionRegistry::default();
        let broker = Arc::new(BrokerRouter::new(sessions.clone()));
        let peer =
            tokio::spawn(
                async move { serve_peer(agent, &mut incoming_rx, tx, sessions, broker).await },
            );
        incoming_tx
            .send(json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "nils/tool/call",
                "params": {
                    "tool": "demo",
                    "argv": ["sub-one", "x"]
                }
            }))
            .unwrap();
        drop(incoming_tx);
        peer.await.unwrap().unwrap();
        let response = rx.recv().await.unwrap();
        assert_eq!(response["id"], json!(9));
        assert_eq!(response["result"]["status"], json!("error"), "{response}");
        assert!(
            response["result"]["content"]
                .as_str()
                .unwrap_or_default()
                .contains("unknown tool"),
            "{response}"
        );
    }

    /// A malformed argv (not an array of strings) is rejected at the
    /// protocol level with an invalid-params error.
    #[tokio::test(flavor = "multi_thread")]
    async fn tool_call_rejects_malformed_argv() {
        let dir = tempfile::tempdir().unwrap();
        let agent = Arc::new(mock_agent(dir.path().join("state")));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel();
        let sessions = SessionRegistry::default();
        let broker = Arc::new(BrokerRouter::new(sessions.clone()));
        let peer =
            tokio::spawn(
                async move { serve_peer(agent, &mut incoming_rx, tx, sessions, broker).await },
            );
        incoming_tx
            .send(json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "nils/tool/call",
                "params": {
                    "tool": "demo",
                    "argv": "sub-one"
                }
            }))
            .unwrap();
        drop(incoming_tx);
        peer.await.unwrap().unwrap();
        let response = rx.recv().await.unwrap();
        assert_eq!(response["id"], json!(10));
        assert_eq!(response["error"]["code"], json!(-32602), "{response}");
        assert_eq!(
            response["error"]["message"],
            json!("argv must be an array of strings")
        );
    }
}
