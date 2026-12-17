use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use nils_core::agent::NilsAgent;
use oi_kit_agent::events::AgentEvent;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub async fn serve_stdio(agent: Arc<NilsAgent>) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::BufWriter::new(tokio::io::stdout());
        while let Some(message) = rx.recv().await {
            let Ok(line) = serde_json::to_string(&message) else {
                break;
            };
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if stdout.write_all(b"\n").await.is_err() {
                break;
            }
            if stdout.flush().await.is_err() {
                break;
            }
        }
    });

    let sessions: Arc<Mutex<HashMap<String, CancellationToken>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(error) => {
                tracing::warn!(%error, "invalid ACP JSON");
                continue;
            }
        };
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
                        sessions
                            .lock()
                            .unwrap()
                            .insert(session.id.clone(), CancellationToken::new());
                        reply(&tx, id, json!({ "sessionId": session.id }));
                    }
                    Err(error) => error_reply(&tx, id, -32000, error.to_string()),
                }
            }
            "session/load" => {
                let session_id = params.get("sessionId").and_then(Value::as_str);
                match session_id {
                    Some(session_id) => {
                        sessions
                            .lock()
                            .unwrap()
                            .insert(session_id.to_string(), CancellationToken::new());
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
                sessions
                    .lock()
                    .unwrap()
                    .insert(session_id.clone(), token.clone());
                let tx = tx.clone();
                let agent = Arc::clone(&agent);
                let sessions = Arc::clone(&sessions);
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
                    sessions.lock().unwrap().remove(&session_id);
                });
            }
            "session/cancel" => {
                if let Some(session_id) = params.get("sessionId").and_then(Value::as_str)
                    && let Some(token) = sessions.lock().unwrap().get(session_id)
                {
                    token.cancel();
                }
            }
            "" => {}
            other => error_reply(&tx, id, -32601, format!("unsupported method {other}")),
        }
    }
    drop(tx);
    let _ = writer.await;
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
