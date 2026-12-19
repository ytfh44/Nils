use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::{SinkExt, StreamExt};
use nils_core::agent::NilsAgent;
use tokio::sync::{mpsc, oneshot};

use crate::{BrokerRouter, SessionRegistry, serve_peer};

#[derive(Clone)]
struct AppState {
    agent: Arc<NilsAgent>,
    token: String,
    sessions: SessionRegistry,
    broker: Arc<BrokerRouter>,
}

pub async fn serve_ws(
    agent: Arc<NilsAgent>,
    token: String,
    ready: oneshot::Sender<std::net::SocketAddr>,
) -> Result<()> {
    let sessions = SessionRegistry::default();
    // Inject the real approval channel (0005 section 4.6): nilsd builds the
    // agent before it serves, so the router arrives here and pushes broker
    // approval questions to the connection that made each call (D21).
    let broker = Arc::new(BrokerRouter::new(sessions.clone()));
    agent.broker().set_approval(broker.clone());
    // The /proc/exec launch policy (D24): the SAME router Arc the broker
    // uses (single source of truth), installed at the same injection
    // point. First init wins.
    nils_core::exec::init_exec_policy(agent.mode(), agent.matrix().clone(), broker.clone());
    let state = AppState {
        agent,
        token,
        sessions,
        broker,
    };
    let router = Router::new()
        .route("/acp", get(acp_socket))
        .route("/health", get(|| async { "ok" }))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let _ = ready.send(address);
    axum::serve(listener, router).await?;
    Ok(())
}

async fn acp_socket(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let token = query.get("token").cloned().or_else(|| {
        headers
            .get("x-nils-token")
            .and_then(|value| value.to_str().ok())
            .map(ToString::to_string)
    });
    if token.as_deref() != Some(state.token.as_str()) {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: AppState) {
    let (mut sink, mut stream) = socket.split();
    let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel();
    let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded_channel();
    let reader = tokio::spawn(async move {
        while let Some(Ok(message)) = stream.next().await {
            if let Message::Text(text) = message
                && let Ok(value) = serde_json::from_str(&text)
                && incoming_tx.send(value).is_err()
            {
                break;
            }
        }
    });
    let writer = tokio::spawn(async move {
        while let Some(value) = outgoing_rx.recv().await {
            let Ok(text) = serde_json::to_string(&value) else {
                break;
            };
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });
    let _ = serve_peer(
        state.agent,
        &mut incoming_rx,
        outgoing_tx,
        state.sessions,
        state.broker,
    )
    .await;
    reader.abort();
    writer.abort();
}
#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use nils_core::config::ApprovalMode;
    use nils_core::provider::MockProvider;
    use nils_core::{NilsAgent, NilsStore};
    use oi_kit_provider_types::model::ModelConfig;
    use serde_json::json;
    use std::sync::Arc;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_initialize() {
        let dir = tempfile::tempdir().unwrap();
        let agent = Arc::new(NilsAgent::new(
            Arc::new(NilsStore::new(dir.path())),
            Arc::new(MockProvider),
            ModelConfig::new("mock"),
            ApprovalMode::Auto,
            nils_core::ApprovalMatrix::default(),
            4,
        ));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let token = "test-token".to_string();
        let server = tokio::spawn(serve_ws(Arc::clone(&agent), token.clone(), ready_tx));
        let address = ready_rx.await.unwrap();
        let url = format!("ws://127.0.0.1:{}/acp?token={token}", address.port());
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        });
        socket
            .send(WsMessage::Text(request.to_string().into()))
            .await
            .unwrap();
        let reply = socket.next().await.unwrap().unwrap();
        let text = reply.into_text().unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["result"]["agentInfo"]["name"], "nils");
        server.abort();
    }

    fn mock_agent(state_root: std::path::PathBuf, mode: ApprovalMode) -> Arc<NilsAgent> {
        Arc::new(NilsAgent::new(
            Arc::new(NilsStore::new(state_root)),
            Arc::new(MockProvider),
            ModelConfig::new("mock"),
            mode,
            nils_core::ApprovalMatrix::default(),
            4,
        ))
    }

    /// The nils/tool/list payload carries the nine builtin tools with their
    /// tiers, and the method does not require initialize (additive).
    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_tool_list() {
        let dir = tempfile::tempdir().unwrap();
        let agent = mock_agent(dir.path().join("state"), ApprovalMode::Auto);
        let (server, mut socket) = {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(serve_ws(
                Arc::clone(&agent),
                "test-token".to_string(),
                ready_tx,
            ));
            let address = ready_rx.await.unwrap();
            let url = format!("ws://127.0.0.1:{}/acp?token=test-token", address.port());
            let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            (server, socket)
        };
        socket
            .send(WsMessage::Text(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "nils/tool/list", "params": {} })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let reply = socket.next().await.unwrap().unwrap();
        let value: serde_json::Value = serde_json::from_str(&reply.into_text().unwrap()).unwrap();
        let tools = value["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 9, "the nine builtin tools: {value}");
        let tier = |name: &str| {
            tools
                .iter()
                .find(|tool| tool["name"].as_str() == Some(name))
                .unwrap_or_else(|| panic!("{name} missing from the tool list"))
                .get("tier")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(tier("read"), "read");
        assert_eq!(tier("ls"), "read");
        assert_eq!(tier("ns"), "read");
        assert_eq!(tier("write"), "write");
        assert_eq!(tier("edit"), "write");
        assert_eq!(tier("shell"), "exec");
        for tool in tools {
            assert_eq!(tool["source"], "builtin");
        }
        server.abort();
    }

    /// nils/tool/call read succeeds under an auto-mode agent and the audit
    /// file gains a record.
    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_tool_call_read_succeeds_and_audits() {
        let dir = tempfile::tempdir().unwrap();
        let state_root = dir.path().join("state");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("seed.txt"), "seed-content").unwrap();
        let agent = mock_agent(state_root.clone(), ApprovalMode::Auto);
        let session = agent.create_session(workspace, None).unwrap();
        let (server, mut socket) = {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(serve_ws(
                Arc::clone(&agent),
                "test-token".to_string(),
                ready_tx,
            ));
            let address = ready_rx.await.unwrap();
            let url = format!("ws://127.0.0.1:{}/acp?token=test-token", address.port());
            let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            (server, socket)
        };
        socket
            .send(WsMessage::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "nils/tool/call",
                    "params": {
                        "tool": "read",
                        "args": { "path": "/work/seed.txt" },
                        "session": session.id
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let reply = socket.next().await.unwrap().unwrap();
        let value: serde_json::Value = serde_json::from_str(&reply.into_text().unwrap()).unwrap();
        assert_eq!(value["result"]["status"], "ok", "{value}");
        assert_eq!(value["result"]["content"], "seed-content");
        assert_eq!(value["result"]["decision"], "allow");
        // The audit file gains a record.
        let audit = std::fs::read_to_string(state_root.join("audit").join("broker.jsonl")).unwrap();
        let record: serde_json::Value =
            serde_json::from_str(audit.lines().next().unwrap()).unwrap();
        assert_eq!(record["tool"], "read");
        assert_eq!(record["status"], "ok");
        assert_eq!(record["session"], session.id.as_str());
        server.abort();
    }

    /// An ask-mode write with tty=false and no session client is denied with
    /// a next-step (D21 path 3).
    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_tool_call_ask_denied_without_a_channel() {
        let dir = tempfile::tempdir().unwrap();
        let agent = mock_agent(dir.path().join("state"), ApprovalMode::Ask);
        let (server, mut socket) = {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(serve_ws(
                Arc::clone(&agent),
                "test-token".to_string(),
                ready_tx,
            ));
            let address = ready_rx.await.unwrap();
            let url = format!("ws://127.0.0.1:{}/acp?token=test-token", address.port());
            let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            (server, socket)
        };
        socket
            .send(WsMessage::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "nils/tool/call",
                    "params": {
                        "tool": "write",
                        "args": { "path": "/work/x.txt", "content": "y" },
                        "tty": false
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let reply = socket.next().await.unwrap().unwrap();
        let value: serde_json::Value = serde_json::from_str(&reply.into_text().unwrap()).unwrap();
        assert_eq!(value["result"]["status"], "denied", "{value}");
        assert_eq!(value["result"]["decision"], "deny");
        let content = value["result"]["content"].as_str().unwrap();
        assert!(
            content.contains("no approval channel available"),
            "{content}"
        );
        assert!(content.contains("next:"), "{content}");
        server.abort();
    }

    /// The caller-TTY approval round-trip (D21 path 1): an ask-mode write
    /// with tty=true pushes nils/tool/approval to the calling connection;
    /// answering allow_once executes the tool.
    #[tokio::test(flavor = "multi_thread")]
    async fn websocket_tool_call_tty_approval_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let agent = mock_agent(dir.path().join("state"), ApprovalMode::Ask);
        let (server, mut socket) = {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(serve_ws(
                Arc::clone(&agent),
                "test-token".to_string(),
                ready_tx,
            ));
            let address = ready_rx.await.unwrap();
            let url = format!("ws://127.0.0.1:{}/acp?token=test-token", address.port());
            let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            (server, socket)
        };
        socket
            .send(WsMessage::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "nils/tool/call",
                    "params": {
                        "tool": "write",
                        "args": { "path": "/work/ok.txt", "content": "via-broker" },
                        "workspace": workspace.to_string_lossy().to_string(),
                        "tty": true
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        // The daemon pushes the approval question to this connection.
        let notification = socket.next().await.unwrap().unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&notification.into_text().unwrap()).unwrap();
        assert_eq!(value["method"], "nils/tool/approval", "{value}");
        let request_id = value["params"]["request_id"].as_str().unwrap();
        assert_eq!(value["params"]["tool"], "write");
        assert!(
            value["params"]["args_pretty"]
                .as_str()
                .unwrap()
                .contains("ok.txt")
        );
        // Answer allow_once: the tool then executes.
        socket
            .send(WsMessage::Text(
                json!({
                    "jsonrpc": "2.0",
                    "method": "nils/tool/approval_response",
                    "params": { "request_id": request_id, "decision": "allow_once" }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let reply = socket.next().await.unwrap().unwrap();
        let value: serde_json::Value = serde_json::from_str(&reply.into_text().unwrap()).unwrap();
        assert_eq!(value["result"]["status"], "ok", "{value}");
        assert_eq!(value["result"]["decision"], "allow_once");
        assert_eq!(
            std::fs::read_to_string(workspace.join("ok.txt")).unwrap(),
            "via-broker"
        );
        server.abort();
    }
}
