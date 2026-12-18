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

pub mod daemon;
pub mod ws;

#[derive(Clone, Default)]
pub struct SessionRegistry {
    inner: Arc<Mutex<HashMap<String, CancellationToken>>>,
    permissions: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
}

impl SessionRegistry {
    pub fn insert(&self, session_id: impl Into<String>, token: CancellationToken) {
        self.inner.lock().unwrap().insert(session_id.into(), token);
    }

    pub fn cancel(&self, session_id: &str) {
        if let Some(token) = self.inner.lock().unwrap().get(session_id) {
            token.cancel();
        }
    }

    pub fn remove(&self, session_id: &str) {
        self.inner.lock().unwrap().remove(session_id);
    }

    fn register_permission(&self, request_id: &str) -> oneshot::Receiver<Value> {
        let (tx, rx) = oneshot::channel();
        self.permissions
            .lock()
            .unwrap()
            .insert(request_id.to_string(), tx);
        rx
    }

    fn resolve_permission(&self, request_id: &str, value: Value) -> bool {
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
    serve_peer(Arc::clone(&agent), &mut incoming_rx, tx, registry).await?;
    reader.abort();
    let _ = writer.await;
    Ok(())
}

pub async fn serve_peer(
    agent: Arc<NilsAgent>,
    incoming: &mut mpsc::UnboundedReceiver<Value>,
    tx: mpsc::UnboundedSender<Value>,
    sessions: SessionRegistry,
) -> Result<()> {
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
            "" => {}
            other => error_reply(&tx, id, -32601, format!("unsupported method {other}")),
        }
    }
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

fn permission_from(value: &Value) -> Permission {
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
        let peer = tokio::spawn(async move {
            serve_peer(agent, &mut incoming_rx, tx, SessionRegistry::default()).await
        });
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
}
