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
        // edit mutates an existing file, so it shares the write tier with
        // write: the same matrix slot and the same read-only mount check.
        "write" | "edit" => Some(ToolTier::Write),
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use nils_vfs::MountTable;
    use rmcp::model::{CallToolRequestParams, JsonObject};
    use serde_json::json;

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Expected {
        Allow,
        Ask,
        Deny,
    }

    fn kind(decision: ApprovalDecision) -> Expected {
        match decision {
            ApprovalDecision::Allow => Expected::Allow,
            ApprovalDecision::Ask { .. } => Expected::Ask,
            ApprovalDecision::Deny { .. } => Expected::Deny,
        }
    }

    fn all_tiers(tier: ApprovalTier) -> ApprovalMatrix {
        ApprovalMatrix {
            read: tier,
            write: tier,
            exec: tier,
        }
    }

    fn tier_matrix(read: ApprovalTier, write: ApprovalTier, exec: ApprovalTier) -> ApprovalMatrix {
        ApprovalMatrix { read, write, exec }
    }

    /// Matrix where only the given tier carries `value`; the rest carry `other`.
    fn matrix_for(tier: ToolTier, value: ApprovalTier, other: ApprovalTier) -> ApprovalMatrix {
        match tier {
            ToolTier::Read => tier_matrix(value, other, other),
            ToolTier::Write => tier_matrix(other, value, other),
            ToolTier::Exec => tier_matrix(other, other, value),
        }
    }

    fn tool_request(name: &str, path: Option<&str>) -> ToolRequest {
        let mut params = CallToolRequestParams::new(name.to_string());
        if let Some(path) = path {
            let mut arguments = JsonObject::new();
            arguments.insert("path".to_string(), json!(path));
            params = params.with_arguments(arguments);
        }
        ToolRequest {
            id: format!("call-{name}"),
            tool_call: Ok(params),
            metadata: None,
            tool_meta: None,
        }
    }

    async fn decide(
        approval: &NilsToolApproval,
        session: &NilsSession,
        request: &ToolRequest,
    ) -> ApprovalDecision {
        let conversation = Conversation::new_unvalidated(Vec::new());
        let requests = [request];
        let decisions = approval
            .check(session, &conversation, &requests)
            .await
            .expect("approval check should succeed");
        assert_eq!(decisions.len(), 1, "one decision per request");
        decisions.into_iter().next().expect("one decision")
    }

    struct TempWorkspace {
        path: PathBuf,
    }

    impl TempWorkspace {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let tag = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nils-core-approval-test-{}-{tag}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temporary workspace");
            Self { path }
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn test_session(mode: ApprovalMode) -> (TempWorkspace, NilsSession) {
        let workspace = TempWorkspace::new();
        let mounts = Arc::new(MountTable::new(&workspace.path).expect("build mount table"));
        let session = NilsSession::new(
            "approval-test",
            workspace.path.clone(),
            mounts,
            "test-provider",
            "test-model",
            mode,
        );
        (workspace, session)
    }

    fn representative_tools() -> [(ToolTier, &'static str, Option<&'static str>); 4] {
        [
            (ToolTier::Read, "read", None),
            (ToolTier::Write, "write", Some("/work/note.txt")),
            (ToolTier::Write, "edit", Some("/work/note.txt")),
            (ToolTier::Exec, "shell", None),
        ]
    }

    /// The full 3x3 tier matrix under `ask` mode: every tier independently
    /// resolves to allow / ask / deny from its own matrix slot.
    #[tokio::test]
    async fn ask_mode_applies_tier_matrix() {
        let (_workspace, session) = test_session(ApprovalMode::Ask);
        let decisions = [
            (ApprovalTier::Allow, Expected::Allow),
            (ApprovalTier::Ask, Expected::Ask),
            (ApprovalTier::Deny, Expected::Deny),
        ];

        for (tier, name, path) in representative_tools() {
            for (value, expected) in decisions {
                // The other tiers carry a different value so the assertion
                // proves the tool consulted its own matrix slot.
                let other = match value {
                    ApprovalTier::Allow => ApprovalTier::Ask,
                    ApprovalTier::Ask | ApprovalTier::Deny => ApprovalTier::Allow,
                };
                let approval = NilsToolApproval::new_with_matrix(
                    ApprovalMode::Ask,
                    matrix_for(tier, value, other),
                );
                let request = tool_request(name, path);
                let decision = decide(&approval, &session, &request).await;
                assert_eq!(
                    kind(decision),
                    expected,
                    "{name} tier {tier:?} with matrix {value:?}"
                );
            }
        }
    }

    /// `auto` mode skips prompting: every tier whose matrix entry permits the
    /// call is allowed, including the default `ask` entries.
    #[tokio::test]
    async fn auto_mode_allows_all_permitted_tiers() {
        let (_workspace, session) = test_session(ApprovalMode::Auto);
        let matrices = [
            ApprovalMatrix::default(),
            all_tiers(ApprovalTier::Ask),
            all_tiers(ApprovalTier::Allow),
            tier_matrix(ApprovalTier::Ask, ApprovalTier::Allow, ApprovalTier::Ask),
        ];

        for matrix in matrices {
            for (tier, name, path) in representative_tools() {
                let approval =
                    NilsToolApproval::new_with_matrix(ApprovalMode::Auto, matrix.clone());
                let request = tool_request(name, path);
                let decision = decide(&approval, &session, &request).await;
                assert_eq!(
                    kind(decision),
                    Expected::Allow,
                    "{name} tier {tier:?} should be allowed in auto mode"
                );
            }
        }
    }

    /// `auto` is not a blanket override of an explicit deny entry.
    #[tokio::test]
    async fn auto_mode_honours_explicit_deny() {
        let (_workspace, session) = test_session(ApprovalMode::Auto);
        let approval =
            NilsToolApproval::new_with_matrix(ApprovalMode::Auto, all_tiers(ApprovalTier::Deny));

        for (tier, name, path) in representative_tools() {
            let request = tool_request(name, path);
            let decision = decide(&approval, &session, &request).await;
            assert_eq!(
                kind(decision),
                Expected::Deny,
                "{name} tier {tier:?} should stay denied in auto mode"
            );
        }
    }

    /// With the default matrix, `ask` mode auto-allows every read-tier tool
    /// while write and exec still prompt.
    #[tokio::test]
    async fn ask_mode_auto_allows_read_tier_tools() {
        let (_workspace, session) = test_session(ApprovalMode::Ask);
        let approval = NilsToolApproval::new_with_default(ApprovalMode::Ask);

        for name in ["read", "ls", "grep", "glob", "help", "ns"] {
            let request = tool_request(name, None);
            let decision = decide(&approval, &session, &request).await;
            assert_eq!(
                kind(decision),
                Expected::Allow,
                "{name} is a read-tier tool and should be auto-allowed"
            );
        }

        for (name, path) in [
            ("write", Some("/work/note.txt")),
            ("edit", Some("/work/note.txt")),
            ("shell", None),
        ] {
            let request = tool_request(name, path);
            let decision = decide(&approval, &session, &request).await;
            assert_eq!(
                kind(decision),
                Expected::Ask,
                "{name} is not read-tier and should still prompt"
            );
        }
    }

    /// edit resolves entirely from the write tier: it prompts under ask
    /// mode, is denied when the write slot denies, and is allowed only when
    /// that slot allows, regardless of the read and exec slots. It is a
    /// mutating tool and must never appear in the read-tier auto list.
    #[tokio::test]
    async fn edit_tool_is_write_tier() {
        let (_workspace, session) = test_session(ApprovalMode::Ask);
        assert!(
            !AUTO_TOOLS.contains(&"edit"),
            "edit mutates files and must not be auto-allowed as a read-tier tool"
        );

        let cases = [
            // Default matrix: the write slot asks, so edit prompts.
            (ApprovalMatrix::default(), ApprovalMode::Ask, Expected::Ask),
            // An explicit write deny is honoured.
            (
                tier_matrix(ApprovalTier::Allow, ApprovalTier::Deny, ApprovalTier::Allow),
                ApprovalMode::Ask,
                Expected::Deny,
            ),
            // With read and exec denied, edit still follows the write slot.
            (
                tier_matrix(ApprovalTier::Deny, ApprovalTier::Allow, ApprovalTier::Deny),
                ApprovalMode::Ask,
                Expected::Allow,
            ),
            // The write deny also wins over auto mode.
            (
                tier_matrix(ApprovalTier::Allow, ApprovalTier::Deny, ApprovalTier::Allow),
                ApprovalMode::Auto,
                Expected::Deny,
            ),
            // Auto mode permits an allowed write slot.
            (
                tier_matrix(ApprovalTier::Deny, ApprovalTier::Allow, ApprovalTier::Deny),
                ApprovalMode::Auto,
                Expected::Allow,
            ),
        ];

        for (matrix, mode, expected) in cases {
            let approval = NilsToolApproval::new_with_matrix(mode, matrix.clone());
            let request = tool_request("edit", Some("/work/note.txt"));
            let decision = decide(&approval, &session, &request).await;
            assert_eq!(
                kind(decision),
                expected,
                "edit under {mode:?} with matrix {matrix:?}"
            );
        }
    }

    /// Unclassified tool names fall back to the ask tier; only known read-tier
    /// tools are auto-allowed without prompting.
    #[tokio::test]
    async fn unclassified_tool_falls_back_to_ask_tier() {
        let (_workspace, session) = test_session(ApprovalMode::Ask);
        let approval = NilsToolApproval::new_with_default(ApprovalMode::Ask);
        let request = tool_request("mount_add", None);
        let decision = decide(&approval, &session, &request).await;
        assert_eq!(kind(decision), Expected::Ask);
    }

    /// A write-tier call targeting a read-only mount is denied before the mode
    /// is consulted, even in `auto` mode, for both file-mutating tools.
    #[tokio::test]
    async fn write_to_read_only_mount_is_denied() {
        let (_workspace, session) = test_session(ApprovalMode::Auto);
        let approval = NilsToolApproval::new_with_default(ApprovalMode::Auto);
        for name in ["write", "edit"] {
            let request = tool_request(name, Some("/help/README.md"));
            let decision = decide(&approval, &session, &request).await;
            match decision {
                ApprovalDecision::Deny { reason } => {
                    assert!(
                        reason.contains("read-only mount"),
                        "unexpected deny reason for {name}: {reason}"
                    );
                }
                other => panic!("{name} to a read-only mount should be denied, got {other:?}"),
            }
        }
    }
}
