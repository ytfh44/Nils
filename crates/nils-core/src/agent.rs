use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use oi_kit_agent::events::AgentEvent;
use oi_kit_agent::machine::SessionLoader;
use oi_kit_agent::operation::Emitter;
use oi_kit_provider_types::base::Provider;
use oi_kit_provider_types::conversation::Conversation;
use oi_kit_provider_types::conversation::message::{ActionRequiredData, Message, MessageContent};
use oi_kit_provider_types::model::ModelConfig;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{ApprovalMode, NilsConfig, state_dir};
use crate::machine::build_machine;
use crate::provider::build_provider;
use crate::session::NilsSession;
use crate::store::NilsStore;

pub struct TurnResult {
    pub session_id: String,
    pub text: String,
    pub events: Vec<AgentEvent>,
}

pub struct NilsAgent {
    store: Arc<NilsStore>,
    provider: Arc<dyn Provider>,
    model_config: ModelConfig,
    mode: ApprovalMode,
    max_turns: u32,
}

impl NilsAgent {
    pub fn new(
        store: Arc<NilsStore>,
        provider: Arc<dyn Provider>,
        model_config: ModelConfig,
        mode: ApprovalMode,
        max_turns: u32,
    ) -> Self {
        Self {
            store,
            provider,
            model_config,
            mode,
            max_turns,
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
            config.max_turns(),
        ))
    }

    pub fn store(&self) -> &Arc<NilsStore> {
        &self.store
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

    pub async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<TurnResult> {
        let message = Message::user()
            .with_text(text)
            .with_generated_id_if_missing();
        self.store.append_message(session_id, message)?;
        let _session = self.store.load(session_id).await?;
        let context_limit = self
            .provider
            .get_context_limit(&self.model_config.model_name, None)
            .await;
        let machine = build_machine(
            self.provider.clone(),
            self.model_config.clone(),
            self.mode,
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
        if has_pending_confirmation(session.conversation.as_ref()) {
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

fn has_pending_confirmation(conversation: Option<&Conversation>) -> bool {
    let Some(conversation) = conversation else {
        return false;
    };
    let answered: HashSet<&str> = conversation
        .messages()
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            MessageContent::ActionRequired(action) => match &action.data {
                ActionRequiredData::ToolConfirmationResponse { id, .. } => Some(id.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    conversation
        .messages()
        .iter()
        .flat_map(|message| &message.content)
        .any(|content| match content {
            MessageContent::ActionRequired(action) => match &action.data {
                ActionRequiredData::ToolConfirmation { id, .. } => !answered.contains(id.as_str()),
                _ => false,
            },
            _ => false,
        })
}
