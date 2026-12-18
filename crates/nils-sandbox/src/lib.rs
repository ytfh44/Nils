//! Nils sandbox (D22, 0005 section 5): landlock + seccomp + netns containment
//! for every agent-spawned child.
//!
//! The crate owns three pieces:
//!
//! - [`SandboxRuntime`]: the process-wide runtime, probed once at startup
//!   (`nilsd` main and the `nils` CLI) from the `[sandbox]` config section.
//! - [`SandboxPolicy`]: the rule set derived from a session's
//!   [`nils_vfs::MountTable`] (the "Spec grows teeth" derivation of 0005
//!   section 5.2).
//! - [`apply_sandbox`]: wires the containment into a `tokio::process::Command`
//!   through a `pre_exec` hook (NO_NEW_PRIVS -> landlock -> seccomp -> netns,
//!   0005 section 5.3). A setup failure aborts the exec: a partially
//!   sandboxed child never runs.
//!
//! Degradation is loud, never silent (0005 section 5.4): when the sandbox is
//! enabled but landlock is unavailable, [`unsandboxed_warning`] returns the
//! first line the shell tool must prepend to its output, and `nils doctor`
//! reports `UNSANDBOXED (<reason>)`. Off Linux, or when the runtime was never
//! initialized, every path is a no-op and behavior is byte-identical to the
//! unsandboxed v0 baseline.

pub mod policy;
mod runtime;

#[cfg(target_os = "linux")]
mod apply;
#[cfg(target_os = "linux")]
mod netns;
#[cfg(target_os = "linux")]
mod seccomp;

pub use policy::{RuleAccess, SandboxPolicy, SandboxRule};
pub use runtime::{SandboxRuntime, landlock_probe, probe_seccomp};

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The network isolation mode of a sandboxed child (0005 section 5.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxNetwork {
    /// No network namespace: the child shares the host network stack.
    /// The default.
    #[default]
    Host,
    /// A fresh network namespace whose only interface is the loopback.
    Loopback,
    /// A fresh network namespace with no interfaces at all.
    None,
}

impl SandboxNetwork {
    /// The lowercase wire name used by doctor and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Loopback => "loopback",
            Self::None => "none",
        }
    }

    /// Whether this mode puts the child into its own network namespace.
    pub fn isolates(self) -> bool {
        !matches!(self, Self::Host)
    }
}

/// The `[sandbox]` configuration section (D22, 0005 section 5.4).
///
/// Absent config means enabled + host network (strictly additive defaults):
/// a config file written before this section existed keeps the v0 network
/// behavior, with the sandbox on.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    /// Master switch: `false` disables the sandbox entirely (v0 behavior).
    pub enabled: bool,
    /// Network isolation: `host` / `loopback` / `none` (0005 section 5.2).
    pub network: SandboxNetwork,
    /// Extra paths the sandboxed child may write (beyond the derived set).
    pub writable_extra: Vec<PathBuf>,
    /// Extra paths the sandboxed child may read (read-only).
    pub read_extra: Vec<PathBuf>,
    /// Extra syscall names to add to the seccomp deny list. Names resolve
    /// through the same symbolic table as the baseline; unknown names are
    /// ignored with a warning.
    pub seccomp_deny_extra: Vec<String>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            network: SandboxNetwork::Host,
            writable_extra: Vec::new(),
            read_extra: Vec::new(),
            seccomp_deny_extra: Vec::new(),
        }
    }
}

/// The loud-degradation warning line (0005 section 5.4).
///
/// Returns the first line the shell tool prepends to its output when the
/// sandbox is enabled but landlock is unavailable, so the model - and the
/// broker audit content - carry the fact that this child ran unsandboxed.
/// `None` when the runtime is absent, disabled, or landlock is available.
pub fn unsandboxed_warning() -> Option<String> {
    SandboxRuntime::get()
        .and_then(SandboxRuntime::unsandboxed_reason)
        .map(|reason| format!("warning: UNSANDBOXED - landlock unavailable ({reason})"))
}

/// Wires the sandbox containment into `cmd` (D22, 0005 section 5.3).
///
/// The `pre_exec` hook applies, in order: NO_NEW_PRIVS -> landlock
/// `restrict_self` -> seccomp baseline -> netns. Any failure returns `Err`,
/// which aborts the exec: a partially sandboxed child never runs when the
/// sandbox is enabled and available. When the runtime is disabled or landlock
/// is unavailable this is a no-op (the v0 behavior, byte-identical).
#[cfg(target_os = "linux")]
pub fn apply_sandbox(
    cmd: &mut tokio::process::Command,
    policy: &SandboxPolicy,
    runtime: &SandboxRuntime,
) -> std::io::Result<()> {
    apply::apply_sandbox(cmd, policy, runtime)
}

/// Off Linux there is no landlock, no seccomp baseline, and no netns:
/// applying the sandbox is a no-op (D11 pattern, same as nils-vfs FUSE).
#[cfg(not(target_os = "linux"))]
pub fn apply_sandbox(
    _cmd: &mut tokio::process::Command,
    _policy: &SandboxPolicy,
    _runtime: &SandboxRuntime,
) -> std::io::Result<()> {
    Ok(())
}
