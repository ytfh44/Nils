use crate::session::NilsSession;

pub fn system_prompt(session: &NilsSession) -> String {
    format!(
        "You are Nils, a coding agent harness built on oi-kit.\n\n         Workspace: {}\n         Session: {}\n         Approval mode: {:?}\n         Approval tiers: read/write/exec (allow/ask/deny); see nils/config/get.\n         Mounts: {}; relative paths resolve under /work and absolute paths must start at a mount point.\n\n         Use the available tools to inspect and change the workspace. Paths are relative to the workspace.\n         Prefer read/grep/glob before edits. Every shell command is executed without a sandbox in v0;\n         do not run destructive commands unless the user asked for them.\n",
        session.workspace.display(),
        session.id,
        session.mode,
        session.mounts.mount_points().join(", ")
    )
}
