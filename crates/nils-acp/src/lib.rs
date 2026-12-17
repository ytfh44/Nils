use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use nils_core::agent::NilsAgent;
use oi_kit_agent::events::AgentEvent;
use oi_kit_agent::machine::SessionLoader;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub mod daemon;
pub mod ws;

#[derive(Clone, Default)]
pub struct SessionRegistry {
    inner: Arc<Mutex<HashMap<String, CancellationToken>>>,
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
                    let result = agent.prompt(&session_id, &text, token).await;
                    match result {
                        Ok(turn) => {
                            for event in &turn.events {
                                if let Some(update) = event_update(&session_id, event) {
                                    notify(&tx, "session/update", update);
                                }
                            }
                            reply(&tx, id, json!({ "stopReason": "end_turn" }));
                        }
                        Err(error) => error_reply(&tx, id, -32000, error.to_string()),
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
                        let mounts = session
                            .mounts
                            .list()
                            .into_iter()
                            .map(|mount| {
                                json!({
                                    "point": mount.point,
                                    "scheme": mount.scheme,
                                    "policy": if mount.policy == nils_vfs::Policy::ReadOnly { "ro" } else { "rw" }
                                })
                            })
                            .collect::<Vec<_>>();
                        reply(
                            &tx,
                            id,
                            json!({
                                "mounts": mounts,
                                "generation": session.mounts.generation()
                            }),
                        );
                    }
                    Err(error) => error_reply(&tx, id, -32000, error.to_string()),
                }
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

fn event_update(session_id: &str, event: &AgentEvent) -> Option<Value> {
    let AgentEvent::Message(message) = event else {
        return None;
    };
    let text = message.user_visible_content().as_concat_text();
    if text.is_empty() {
        return None;
    }
    Some(json!({
        "sessionId": session_id,
        "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text }
        }
    }))
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
