use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use oi_kit_agent::events::AgentEvent;
use oi_kit_agent::machine::SessionLoader;
use oi_kit_agent::operation::Emitter;
use oi_kit_agent::tool_approval::confirmation_response_message;
use oi_kit_provider_types::base::Provider;
use oi_kit_provider_types::conversation::Conversation;
use oi_kit_provider_types::conversation::message::{ActionRequiredData, Message, MessageContent};
use oi_kit_provider_types::model::ModelConfig;
use oi_kit_provider_types::permission::Permission;
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::broker::{NilsBroker, NoApprovalChannel};
use crate::config::{ApprovalMatrix, ApprovalMode, NilsConfig, state_dir};
use crate::machine::build_machine;
use crate::provider::build_provider;
use crate::session::NilsSession;
use crate::store::NilsStore;

pub struct TurnResult {
    pub session_id: String,
    pub text: String,
    pub events: Vec<AgentEvent>,
}

#[derive(Debug, Clone)]
pub struct PendingConfirmation {
    pub id: String,
    pub tool_name: String,
    pub arguments: Map<String, Value>,
    pub prompt: Option<String>,
}

pub struct NilsAgent {
    store: Arc<NilsStore>,
    provider: Arc<dyn Provider>,
    model_config: ModelConfig,
    mode: ApprovalMode,
    matrix: ApprovalMatrix,
    max_turns: u32,
    /// The broker (D20): typed tool calls from the control plane. The
    /// approval channel is a seam (0005 section 4.6) injected at startup.
    broker: Arc<NilsBroker>,
}

impl NilsAgent {
    pub fn new(
        store: Arc<NilsStore>,
        provider: Arc<dyn Provider>,
        model_config: ModelConfig,
        mode: ApprovalMode,
        matrix: ApprovalMatrix,
        max_turns: u32,
    ) -> Self {
        // The broker starts with a closed approval channel: nils-core
        // cannot reach the ACP router, so the daemon/stdio peer injects the
        // real one at startup via `broker().set_approval` (0005 4.6). The
        // audit dir is the store root's `audit` subdir, which is
        // `state_dir/audit` in production.
        let broker = Arc::new(NilsBroker::new(
            store.clone(),
            mode,
            matrix.clone(),
            Arc::new(NoApprovalChannel),
            store.root().join("audit"),
        ));
        Self {
            store,
            provider,
            model_config,
            mode,
            matrix,
            max_turns,
            broker,
        }
    }

    pub fn from_config(
        config: &NilsConfig,
        provider_name: Option<&str>,
        model: Option<&str>,
    ) -> Result<Self> {
        let name = provider_name.unwrap_or(&config.provider);
        let model = model.unwrap_or(&config.model);
        let (provider, model_config) = build_provider(config, name, model, None)?;
        let mcp_servers = config.mcp.servers.clone().into_iter().collect();
        Ok(Self::new(
            Arc::new(NilsStore::with_mcp(state_dir(), mcp_servers)),
            provider,
            model_config,
            config.approval.mode,
            config.approval.matrix.clone(),
            config.max_turns(),
        ))
    }

    pub fn store(&self) -> &Arc<NilsStore> {
        &self.store
    }

    pub fn mode(&self) -> ApprovalMode {
        self.mode
    }

    /// The approval matrix the agent's broker (and the /proc/exec launch
    /// policy, D24) consults.
    pub fn matrix(&self) -> &ApprovalMatrix {
        &self.matrix
    }

    pub fn broker(&self) -> &Arc<NilsBroker> {
        &self.broker
    }

    pub fn provider_name(&self) -> &str {
        self.provider.get_name()
    }

    pub fn model_name(&self) -> &str {
        &self.model_config.model_name
    }

    pub fn create_session(&self, workspace: PathBuf, title: Option<String>) -> Result<NilsSession> {
        self.store.create(
            workspace,
            self.provider.get_name(),
            self.model_config.model_name.clone(),
            self.mode,
            title,
        )
    }

    pub fn append_user_message(&self, session_id: &str, text: &str) -> Result<()> {
        let message = Message::user()
            .with_text(text)
            .with_generated_id_if_missing();
        self.store.append_message(session_id, message)?;
        Ok(())
    }

    pub async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<TurnResult> {
        self.append_user_message(session_id, text)?;
        let (session, events) = self.run_pass(session_id, cancel).await?;
        if !pending_from(session.conversation.as_ref()).is_empty() {
            anyhow::bail!(
                "approval required but the session is non-interactive; rerun with --mode auto or use the TUI"
            );
        }
        let text = last_assistant_text(&events);
        self.store
            .set_title(session_id, text.chars().take(80).collect::<String>())
            .ok();
        Ok(TurnResult {
            session_id: session_id.to_string(),
            text,
            events,
        })
    }

    pub async fn run_pass(
        &self,
        session_id: &str,
        cancel: CancellationToken,
    ) -> Result<(NilsSession, Vec<AgentEvent>)> {
        self.store.load(session_id).await?;
        let context_limit = self
            .provider
            .get_context_limit(&self.model_config.model_name, None)
            .await;
        let machine = build_machine(
            self.provider.clone(),
            self.model_config.clone(),
            self.mode,
            self.matrix.clone(),
            self.max_turns,
            context_limit,
            cancel.clone(),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let emit = Emitter::new(tx, cancel.clone());
        let mut events = Vec::new();
        let session = {
            let run = machine.run(self.store.as_ref(), session_id, &emit);
            tokio::pin!(run);
            loop {
                tokio::select! {
                    maybe = rx.recv() => {
                        if let Some(event) = maybe {
                            events.push(event);
                        }
                    }
                    result = &mut run => {
                        break result?;
                    }
                }
            }
        };
        drop(emit);
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        Ok((session, events))
    }

    pub async fn pending_confirmations(
        &self,
        session_id: &str,
    ) -> Result<Vec<PendingConfirmation>> {
        let session = self.store.load(session_id).await?;
        Ok(pending_from(session.conversation.as_ref()))
    }

    pub fn append_confirmation(
        &self,
        session_id: &str,
        request_id: &str,
        permission: Permission,
    ) -> Result<()> {
        self.store.append_message(
            session_id,
            confirmation_response_message(request_id, permission),
        )?;
        Ok(())
    }
}

impl NilsConfig {
    pub fn max_turns(&self) -> u32 {
        32
    }
}

fn last_assistant_text(events: &[AgentEvent]) -> String {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            AgentEvent::Message(message) if message.role == rmcp::model::Role::Assistant => {
                let text = message.user_visible_content().as_concat_text();
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        })
        .unwrap_or_default()
}

fn pending_from(conversation: Option<&Conversation>) -> Vec<PendingConfirmation> {
    let Some(conversation) = conversation else {
        return Vec::new();
    };
    let answered: HashSet<String> = conversation
        .messages()
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            MessageContent::ActionRequired(action) => match &action.data {
                ActionRequiredData::ToolConfirmationResponse { id, .. } => Some(id.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    conversation
        .messages()
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            MessageContent::ActionRequired(action) => match &action.data {
                ActionRequiredData::ToolConfirmation {
                    id,
                    tool_name,
                    arguments,
                    prompt,
                } if !answered.contains(id) => Some(PendingConfirmation {
                    id: id.clone(),
                    tool_name: tool_name.clone(),
                    arguments: arguments.clone(),
                    prompt: prompt.clone(),
                }),
                _ => None,
            },
            _ => None,
        })
        .collect()
}
