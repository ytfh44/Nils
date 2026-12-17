use std::path::PathBuf;

use oi_kit_agent::machine::MachineSession;
use oi_kit_provider_types::conversation::Conversation;

use crate::config::ApprovalMode;

#[derive(Debug, Clone)]
pub struct NilsSession {
    pub id: String,
    pub workspace: PathBuf,
    pub provider: String,
    pub model: String,
    pub mode: ApprovalMode,
    pub title: Option<String>,
    pub conversation: Option<Conversation>,
}

impl NilsSession {
    pub fn new(
        id: impl Into<String>,
        workspace: PathBuf,
        provider: impl Into<String>,
        model: impl Into<String>,
        mode: ApprovalMode,
    ) -> Self {
        Self {
            id: id.into(),
            workspace,
            provider: provider.into(),
            model: model.into(),
            mode,
            title: None,
            conversation: Some(Conversation::new_unvalidated(Vec::new())),
        }
    }
}

impl MachineSession for NilsSession {
    fn id(&self) -> &str {
        &self.id
    }

    fn conversation(&self) -> Option<&Conversation> {
        self.conversation.as_ref()
    }
}
