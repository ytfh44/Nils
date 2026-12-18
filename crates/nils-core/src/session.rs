use std::path::PathBuf;
use std::sync::Arc;

use nils_vfs::{Mode, MountTable};
use oi_kit_agent::machine::MachineSession;
use oi_kit_provider_types::conversation::Conversation;

use crate::config::ApprovalMode;
use crate::jobs::JobRegistry;
use crate::namespace::NamespaceState;

#[derive(Clone)]
pub struct NilsSession {
    pub id: String,
    pub workspace: PathBuf,
    pub mounts: Arc<MountTable>,
    pub jobs: Arc<JobRegistry>,
    pub provider: String,
    pub model: String,
    pub mode: ApprovalMode,
    pub title: Option<String>,
    pub conversation: Option<Conversation>,
    /// How the namespace is served (D10/D18): [`Mode::Fuse`] projects the
    /// mounts at `ns_root`; [`Mode::Vfs`] is the degraded fallback. The
    /// field is named `ns_mode` because `mode` already carries the
    /// approval mode.
    pub ns_mode: Mode,
    /// The FUSE mountpoint (`state_dir/sessions/<id>/ns`); `None` in
    /// [`Mode::Vfs`].
    pub ns_root: Option<PathBuf>,
    /// Why the session degraded to [`Mode::Vfs`], when it did.
    pub ns_degraded: Option<String>,
}

impl NilsSession {
    pub fn new(
        id: impl Into<String>,
        workspace: PathBuf,
        mounts: Arc<MountTable>,
        provider: impl Into<String>,
        model: impl Into<String>,
        mode: ApprovalMode,
        namespace: NamespaceState,
    ) -> Self {
        let jobs = Arc::new(JobRegistry::new());
        mounts.attach_jobs(jobs.clone());
        Self {
            id: id.into(),
            workspace,
            mounts,
            jobs,
            provider: provider.into(),
            model: model.into(),
            mode,
            title: None,
            conversation: Some(Conversation::new_unvalidated(Vec::new())),
            ns_mode: namespace.mode,
            ns_root: namespace.ns_root,
            ns_degraded: namespace.degraded,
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
