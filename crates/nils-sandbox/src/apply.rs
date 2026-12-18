//! Wiring the containment into a child command (D22, 0005 section 5.3).
//!
//! [`apply_sandbox`] builds the landlock ruleset in the parent (the syscalls
//! happen here, off the fork path) and registers a `pre_exec` hook that, in
//! the child, applies the containment in the order 0005 section 5.3 fixes:
//! NO_NEW_PRIVS -> landlock `restrict_self` -> seccomp baseline -> netns.
//! Any failure returns `Err`, which aborts the exec: a partially sandboxed
//! child never runs when the sandbox is enabled and available.

use std::io;

use landlock::{
    ABI, Access, AccessFs, BitFlags, CompatLevel, Compatible, PathBeneath, PathFd,
    RestrictionStatus, Ruleset, RulesetAttr, RulesetCreated, RulesetCreatedAttr, RulesetStatus,
};

use crate::policy::{RuleAccess, SandboxPolicy};
use crate::runtime::SandboxRuntime;
use crate::{netns, seccomp};

/// Applies the sandbox containment to `cmd` (see the crate docs and
/// [`SandboxRuntime::active`]).
#[allow(unsafe_code)] // FFI item: registers the tokio pre_exec hook that installs the sandbox in the child.
pub fn apply_sandbox(
    cmd: &mut tokio::process::Command,
    policy: &SandboxPolicy,
    runtime: &SandboxRuntime,
) -> io::Result<()> {
    if !runtime.active() {
        // Disabled, or landlock unavailable: the v0 behavior, byte-identical.
        return Ok(());
    }
    let abi = match runtime.landlock_abi() {
        Some(abi) => ABI::from(abi as i32),
        None => {
            return Err(io::Error::other(
                "landlock unavailable while the sandbox is enabled",
            ));
        }
    };
    // The ruleset is built in the parent: creating it and adding the rules
    // are syscalls that must not run on the fork path. The child only calls
    // restrict_self, which is a single syscall on the inherited fd.
    let ruleset = build_ruleset(policy, abi)?;
    let denied = runtime.seccomp_deny().to_vec();
    let program = seccomp::build_program(&denied);
    let network = policy.network;
    // SAFETY (tokio::process::Command::pre_exec): the closure runs in the
    // child between fork and exec; it only performs direct syscalls (prctl,
    // landlock_restrict_self, seccomp install, unshare, ioctl) and never
    // allocates or locks, so it is safe on the fork path. The ruleset is
    // taken once: a second call would find nothing to restrict (and spawn
    // consumes the command anyway).
    let mut ruleset = Some(ruleset);
    unsafe {
        cmd.pre_exec(move || {
            // 1. NO_NEW_PRIVS: required by seccomp below, and re-asserted by
            // landlock's restrict_self (the repeat is harmless).
            seccomp::set_no_new_privs()?;
            // 2. Landlock: restrict this child to the derived rules.
            if let Some(ruleset) = ruleset.take() {
                let status: RestrictionStatus = ruleset.restrict_self().map_err(|error| {
                    io::Error::other(format!("landlock restrict_self: {error}"))
                })?;
                if status.ruleset != RulesetStatus::FullyEnforced {
                    // Fail closed: a partially sandboxed child must not run.
                    return Err(io::Error::other(format!(
                        "landlock not fully enforced: {:?}",
                        status.ruleset
                    )));
                }
            }
            // 3. Seccomp baseline: the kernel-syscall deny list.
            seccomp::install(&program)?;
            // 4. Network namespace (host: no-op).
            netns::enter(network)?;
            Ok(())
        });
    }
    Ok(())
}

/// Builds the landlock ruleset for `policy` against `abi` in the parent.
///
/// Rules whose access set ends up empty for this ABI are skipped, as are
/// rules whose path cannot be opened (optional system paths like `/opt` may
/// not exist on every host).
fn build_ruleset(policy: &SandboxPolicy, abi: ABI) -> io::Result<RulesetCreated> {
    let handled = AccessFs::from_all(abi);
    let ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(handled)
        .map_err(|error| io::Error::other(format!("landlock handle_access: {error}")))?
        .create()
        .map_err(|error| io::Error::other(format!("landlock create: {error}")))?;
    let mut ruleset = ruleset;
    for rule in &policy.rules {
        // Intersect with what this ABI handles: rights the kernel does not
        // know (e.g. Truncate before ABI v3) drop out instead of failing the
        // rule add.
        let access = rule_access(rule.access) & handled;
        if access.is_empty() {
            continue;
        }
        let Ok(parent) = PathFd::new(&rule.path) else {
            tracing::debug!(path = %rule.path.display(), "skipping landlock rule: path unavailable");
            continue;
        };
        ruleset = ruleset
            .add_rule(PathBeneath::new(parent, access))
            .map_err(|error| {
                io::Error::other(format!(
                    "landlock add_rule {}: {error}",
                    rule.path.display()
                ))
            })?;
    }
    Ok(ruleset)
}

/// Maps a [`RuleAccess`] to the landlock access rights it grants.
fn rule_access(access: RuleAccess) -> BitFlags<AccessFs> {
    match access {
        RuleAccess::ReadOnly => AccessFs::ReadFile | AccessFs::ReadDir,
        RuleAccess::ReadExec => AccessFs::ReadFile | AccessFs::ReadDir | AccessFs::Execute,
        // Special files (/dev/null & friends) are not directories: the
        // kernel rejects directory-only rights (ReadDir) on them, so the
        // read-write set is the file rights only.
        RuleAccess::ReadWrite => AccessFs::ReadFile | AccessFs::WriteFile,
        RuleAccess::Writable => {
            AccessFs::ReadFile
                | AccessFs::ReadDir
                | AccessFs::Execute
                | AccessFs::WriteFile
                | AccessFs::MakeDir
                | AccessFs::MakeReg
                | AccessFs::RemoveFile
                | AccessFs::RemoveDir
                | AccessFs::MakeSym
                | AccessFs::Truncate
        }
    }
}
