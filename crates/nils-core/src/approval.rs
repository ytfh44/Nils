use async_trait::async_trait;
use oi_kit_agent::tool_approval::{ApprovalDecision, ToolApproval};
use oi_kit_provider_types::conversation::Conversation;
use oi_kit_provider_types::conversation::message::ToolRequest;
use oi_kit_provider_types::permission::Permission;

use crate::config::ApprovalMode;
use crate::session::NilsSession;

const AUTO_TOOLS: &[&str] = &["read", "ls", "grep", "glob", "help", "ns"];

pub struct NilsToolApproval {
    mode: ApprovalMode,
}

impl NilsToolApproval {
    pub fn new(mode: ApprovalMode) -> Self {
        Self { mode }
    }
}

#[async_trait]
impl ToolApproval<NilsSession> for NilsToolApproval {
    async fn check(
        &self,
        _session: &NilsSession,
        _conversation: &Conversation,
        requests: &[&ToolRequest],
    ) -> anyhow::Result<Vec<ApprovalDecision>> {
        let mut decisions = Vec::with_capacity(requests.len());
        for request in requests {
            let name = match &request.tool_call {
                Ok(call) => call.name.to_string(),
                Err(_) => {
                    decisions.push(ApprovalDecision::Allow);
                    continue;
                }
            };
            let decision = match self.mode {
                ApprovalMode::Auto => ApprovalDecision::Allow,
                ApprovalMode::Ask if AUTO_TOOLS.contains(&name.as_str()) => ApprovalDecision::Allow,
                ApprovalMode::Ask => ApprovalDecision::Ask {
                    prompt: Some(format!("Allow tool {name}?")),
                },
            };
            decisions.push(decision);
        }
        Ok(decisions)
    }

    async fn on_confirmation(
        &self,
        _session: &NilsSession,
        _request: &ToolRequest,
        _permission: &Permission,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}
