//! The broker approval channel on the ACP side (D21, 0005 sections 4.3/4.6).
//!
//! nils-core must not depend on nils-acp, so the broker crosses the seam
//! through the BrokerApproval trait. BrokerRouter implements it and routes
//! each approval question, in the order D21 prescribes:
//!
//! 1. the caller's TTY: when the call carries tty and the connection that
//!    made it is registered, the question is pushed to that connection as
//!    nils/tool/approval and answered with nils/tool/approval_response;
//! 2. the attached session's interactive client, through the existing
//!    session/request_permission oneshot mechanism;
//! 3. otherwise an error, which the broker turns into deny + next-step.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use nils_core::broker::{ApprovalRequest, BrokerApproval};
use oi_kit_provider_types::permission::Permission;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::SessionRegistry;
use crate::permission_from;

/// How long the caller-TTY round-trip waits before rejecting. A human may
/// take a while to answer; the backstop only guards a live-but-silent peer.
const CALLER_TIMEOUT: Duration = Duration::from_secs(300);

/// How long the session-client round-trip waits, matching the existing
/// session/request_permission mechanism.
const SESSION_TIMEOUT: Duration = Duration::from_secs(60);

/// A caller registration plus the answer channel for an in-flight question.
struct Pending {
    /// The connection the question was pushed to, when it has one.
    caller_id: Option<String>,
    answer: oneshot::Sender<Permission>,
}

/// Routes broker approval questions to the connections that can answer them
/// (D21). One router per daemon (or stdio peer): the caller registry maps
/// caller ids to the outbound channel of the connection that made the call,
/// and the session registry routes to the session's interactive client.
pub struct BrokerRouter {
    /// caller_id -> the outbound channel of the connection that made the call.
    callers: Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>,
    /// request_id -> the pending answer, for caller-TTY questions.
    pending: Mutex<HashMap<String, Pending>>,
    sessions: SessionRegistry,
}

impl BrokerRouter {
    pub fn new(sessions: SessionRegistry) -> Self {
        Self {
            callers: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            sessions,
        }
    }

    /// Registers the outbound channel of a connection under a caller id.
    pub fn register_caller(&self, caller_id: &str, tx: mpsc::UnboundedSender<Value>) {
        self.callers
            .lock()
            .unwrap()
            .insert(caller_id.to_string(), tx);
    }

    /// Deregisters a caller and rejects any question still pending for it:
    /// a disconnect defaults to reject (D21).
    pub fn remove_caller(&self, caller_id: &str) {
        self.callers.lock().unwrap().remove(caller_id);
        let mut pending = self.pending.lock().unwrap();
        let stale: Vec<String> = pending
            .iter()
            .filter(|(_, entry)| entry.caller_id.as_deref() == Some(caller_id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            if let Some(entry) = pending.remove(&id) {
                let _ = entry.answer.send(Permission::DenyOnce);
            }
        }
    }

    /// Maps a nils/tool/approval_response decision to a Permission and
    /// resolves the pending question. Returns false when the request id is
    /// unknown (already answered or never asked).
    pub fn resolve_caller_approval(&self, request_id: &str, decision: &str) -> bool {
        let permission = match decision {
            "allow_once" => Permission::AllowOnce,
            "allow_always" => Permission::AlwaysAllow,
            "reject_once" => Permission::DenyOnce,
            "reject_always" => Permission::AlwaysDeny,
            _ => Permission::DenyOnce,
        };
        match self.pending.lock().unwrap().remove(request_id) {
            Some(entry) => {
                let _ = entry.answer.send(permission);
                true
            }
            None => false,
        }
    }

    fn caller_channel(&self, caller_id: &str) -> Option<mpsc::UnboundedSender<Value>> {
        self.callers.lock().unwrap().get(caller_id).cloned()
    }

    /// Pushes the question to the caller's connection and waits for the
    /// answer (D21 path 1).
    async fn ask_caller(
        &self,
        tx: &mpsc::UnboundedSender<Value>,
        caller_id: &str,
        req: &ApprovalRequest,
    ) -> Permission {
        let request_id = format!("broker-{}", uuid::Uuid::new_v4());
        let (answer, answered) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            request_id.clone(),
            Pending {
                caller_id: Some(caller_id.to_string()),
                answer,
            },
        );
        let _ = tx.send(json!({
            "jsonrpc": "2.0",
            "method": "nils/tool/approval",
            "params": {
                "request_id": request_id,
                "tool": req.tool,
                "args_pretty": req.args_pretty,
                "prompt": req.prompt,
                "session": req.session,
            }
        }));
        let result = tokio::time::timeout(CALLER_TIMEOUT, answered).await;
        // Clean up the pending entry if it is still there (timeout path);
        // a normal answer or a disconnect already removed it.
        self.pending.lock().unwrap().remove(&request_id);
        match result {
            Ok(Ok(permission)) => permission,
            // The connection went away or the wait timed out: reject.
            _ => Permission::DenyOnce,
        }
    }

    /// Routes the question to the session's interactive client through the
    /// existing session/request_permission oneshot mechanism (D21 path 2).
    async fn ask_session(
        &self,
        tx: mpsc::UnboundedSender<Value>,
        session_id: &str,
        req: &ApprovalRequest,
    ) -> Permission {
        let request_id = format!("perm-{}", uuid::Uuid::new_v4());
        let answered = self.sessions.register_permission(&request_id);
        let _ = tx.send(json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": request_id,
                    "title": req.tool,
                    "kind": "other",
                    "status": "pending"
                },
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "allow_always", "name": "Always allow", "kind": "allow_always"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                    {"optionId": "reject_always", "name": "Always deny", "kind": "reject_always"}
                ]
            }
        }));
        match tokio::time::timeout(SESSION_TIMEOUT, answered).await {
            Ok(Ok(value)) => permission_from(&value),
            _ => Permission::DenyOnce,
        }
    }
}

#[async_trait]
impl BrokerApproval for BrokerRouter {
    async fn request(&self, req: ApprovalRequest) -> Result<Permission> {
        // Path 1: the caller's TTY (D21). Push the question to the
        // connection that made the call and wait for the answer.
        if req.tty
            && let Some(caller_id) = req.caller_id.as_deref()
            && let Some(tx) = self.caller_channel(caller_id)
        {
            return Ok(self.ask_caller(&tx, caller_id, &req).await);
        }
        // Path 2: the attached session's interactive client.
        if let Some(session_id) = req.session.as_deref()
            && let Some(tx) = self.sessions.channel(session_id)
        {
            return Ok(self.ask_session(tx, session_id, &req).await);
        }
        // Path 3: no channel could carry the question; the broker denies
        // with a next-step.
        anyhow::bail!("neither a caller tty nor a session client is attached")
    }
}
