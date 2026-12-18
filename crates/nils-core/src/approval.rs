use async_trait::async_trait;
use oi_kit_agent::tool_approval::{ApprovalDecision, ToolApproval};
use oi_kit_provider_types::conversation::Conversation;
use oi_kit_provider_types::conversation::message::ToolRequest;
use oi_kit_provider_types::permission::Permission;
use rmcp::model::CallToolRequestParams;

use crate::config::{ApprovalMatrix, ApprovalMode, ApprovalTier};

impl From<&ApprovalMatrix> for ApprovalMatrix {
    fn from(value: &ApprovalMatrix) -> Self {
        value.clone()
    }
}
use crate::session::NilsSession;

/// Tools whose approval tier is "read". Derived from the VFS spec: a tool is
/// auto-allowed in ask mode when its tier resolves to read and the matrix
/// permits reads.
pub const AUTO_TOOLS: &[&str] = &[
    "read", "ls", "grep", "glob", "help", "ns",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolTier {
    Read,
    Write,
    Exec,
}

fn classify(name: &str) -> Option<ToolTier> {
    match name {
        "read" | "ls" | "grep" | "glob" | "help" | "ns" => Some(ToolTier::Read),
        "write" => Some(ToolTier::Write),
        "shell" => Some(ToolTier::Exec),
        _ => None,
    }
}

fn target_path(call: &CallToolRequestParams) -> Option<&str> {
    call.arguments
        .as_ref()?
        .get("path")
        .and_then(|value| value.as_str())
}

pub struct NilsToolApproval {
    pub mode: ApprovalMode,
    pub matrix: ApprovalMatrix,
}

impl NilsToolApproval {
    pub fn new<M>(mode: ApprovalMode, matrix: M) -> Self
    where
        M: Into<ApprovalMatrix>,
    {
        Self {
            mode,
            matrix: matrix.into(),
        }
    }

    /// Convenience constructor using the default matrix for the given mode.
    pub fn new_with_default(mode: ApprovalMode) -> Self {
        Self {
            mode,
            matrix: ApprovalMatrix::default(),
        }
    }

    pub fn new_with_matrix(mode: ApprovalMode, matrix: ApprovalMatrix) -> Self {
        Self::new(mode, matrix)
    }

    pub fn from_matrix(mode: ApprovalMode, matrix: ApprovalMatrix) -> Self {
        Self::new(mode, matrix)
    }

    pub fn from_config(config: &crate::config::ApprovalConfig) -> Self {
        Self::new(config.mode, config.matrix.clone())
    }

    pub fn from_approval_config(config: crate::config::ApprovalConfig) -> Self {
        Self::new(config.mode, config.matrix)
    }

    pub fn mode(&self) -> ApprovalMode {
        self.mode
    }

    pub fn matrix(&self) -> &ApprovalMatrix {
        &self.matrix
    }
}

impl Default for NilsToolApproval {
    fn default() -> Self {
        Self {
            mode: ApprovalMode::default(),
            matrix: ApprovalMatrix::default(),
        }
    }
}

#[async_trait]
impl ToolApproval<NilsSession> for NilsToolApproval {
    async fn check(
        &self,
        session: &NilsSession,
        _conversation: &Conversation,
        requests: &[&ToolRequest],
    ) -> anyhow::Result<Vec<ApprovalDecision>> {
        let mut decisions = Vec::with_capacity(requests.len());
        for request in requests {
            let call = match &request.tool_call {
                Ok(call) => call,
                Err(_) => {
                    decisions.push(ApprovalDecision::Allow);
                    continue;
                }
            };
            let name = call.name.to_string();

            let tier = classify(&name);
            let matrix_value = match tier {
                Some(ToolTier::Read) => self.matrix.read,
                Some(ToolTier::Write) => self.matrix.write,
                Some(ToolTier::Exec) => self.matrix.exec,
                None => ApprovalTier::Ask,
            };

            // Shared target: consult the VFS spec for the call's target path.
            if let Some(ToolTier::Write) = tier {
                if let Some(path) = target_path(call) {
                    let spec = session.mounts.spec(path);
                    if !spec.is_read_write() {
                        decisions.push(ApprovalDecision::Deny {
                            reason: format!("read-only mount: {path}"),
                        });
                        continue;
                    }
                }
            }

            let decision = match self.mode {
                ApprovalMode::Auto => match matrix_value {
                    ApprovalTier::Deny => ApprovalDecision::Deny {
                        reason: format!("tool {name} is denied by policy"),
                    },
                    _ => ApprovalDecision::Allow,
                },
                ApprovalMode::Ask => match matrix_value {
                    ApprovalTier::Allow => ApprovalDecision::Allow,
                    ApprovalTier::Ask => ApprovalDecision::Ask {
                        prompt: Some(format!("Allow tool {name}?")),
                    },
                    ApprovalTier::Deny => ApprovalDecision::Deny {
                        reason: format!("tool {name} is denied by policy"),
                    },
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
