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

use crate::{SessionRegistry, serve_peer};

#[derive(Clone)]
struct AppState {
    agent: Arc<NilsAgent>,
    token: String,
    sessions: SessionRegistry,
}

pub async fn serve_ws(
    agent: Arc<NilsAgent>,
    token: String,
    ready: oneshot::Sender<std::net::SocketAddr>,
) -> Result<()> {
    let state = AppState {
        agent,
        token,
        sessions: SessionRegistry::default(),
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
    let _ = serve_peer(state.agent, &mut incoming_rx, outgoing_tx, state.sessions).await;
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
}
