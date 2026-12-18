//! The process-wide sandbox runtime (D22, 0005 section 5.4).
//!
//! One [`SandboxRuntime`] belongs to one process: [`SandboxRuntime::try_init`]
//! probes the kernel once from the `[sandbox]` config and records the result
//! for `nils doctor`, the shell tool's UNSANDBOXED warning, and every
//! [`crate::apply_sandbox`] call. Probing never fails the process: an
//! unavailable landlock degrades to the v0 behavior loudly (0005 section
//! 5.4), never silently and never as a hard failure.

use std::path::PathBuf;
use std::sync::OnceLock;

#[cfg(target_os = "linux")]
use crate::seccomp;
use crate::{SandboxConfig, SandboxNetwork};

/// The landlock ABI versions this crate can negotiate, highest first.
///
/// Hard-coded because the landlock crate's `ABI` enum is `non_exhaustive`;
/// a future landlock release adding an ABI beyond V10 only caps the probe
/// below the kernel's real version, which stays safe (the negotiation uses
/// the intersection of kernel and crate knowledge).
#[cfg(target_os = "linux")]
const KNOWN_ABIS: [landlock::ABI; 10] = [
    landlock::ABI::V10,
    landlock::ABI::V9,
    landlock::ABI::V8,
    landlock::ABI::V7,
    landlock::ABI::V6,
    landlock::ABI::V5,
    landlock::ABI::V4,
    landlock::ABI::V3,
    landlock::ABI::V2,
    landlock::ABI::V1,
];

/// The resolved sandbox state of one process.
///
/// Immutable after [`SandboxRuntime::try_init`]: the kernel capabilities do
/// not change under a running daemon, and a stable view keeps doctor, the
/// shell warning, and the enforcement path consistent.
pub struct SandboxRuntime {
    enabled: bool,
    network: SandboxNetwork,
    writable_extra: Vec<PathBuf>,
    read_extra: Vec<PathBuf>,
    /// The seccomp deny set: baseline numbers plus resolved extras.
    seccomp_deny: Vec<u32>,
    /// The probed landlock ABI, when landlock is available.
    landlock_abi: Option<u32>,
    /// Why landlock is unavailable, when the sandbox is enabled.
    landlock_reason: Option<String>,
    seccomp_available: bool,
    seccomp_reason: Option<String>,
}

static RUNTIME: OnceLock<SandboxRuntime> = OnceLock::new();

impl SandboxRuntime {
    /// Initializes the process-wide runtime from `config`, idempotently.
    ///
    /// The first call probes the kernel and wins; later calls return the
    /// already-initialized runtime without re-probing (the daemon and the
    /// CLI both call this from every spawn path).
    pub fn try_init(config: &SandboxConfig) -> &'static SandboxRuntime {
        RUNTIME.get_or_init(|| Self::new(config))
    }

    /// The initialized runtime, when [`SandboxRuntime::try_init`] ran.
    ///
    /// `None` means the process never initialized the runtime (a test
    /// harness, or a path that did not opt in): every containment decision
    /// then keeps the v0 behavior.
    pub fn get() -> Option<&'static SandboxRuntime> {
        RUNTIME.get()
    }

    /// Probes the kernel and builds a runtime from `config` without
    /// touching the process-wide slot. Tests use this for per-case
    /// configurations; production code uses [`SandboxRuntime::try_init`].
    pub fn new(config: &SandboxConfig) -> Self {
        let (landlock_abi, landlock_reason) = landlock_probe();
        let (seccomp_available, seccomp_reason) = probe_seccomp();
        let (seccomp_deny, unknown) = seccomp_deny_set(&config.seccomp_deny_extra);
        for name in &unknown {
            tracing::warn!(
                name,
                "unknown seccomp_deny_extra syscall name ignored; \
                 it is not in the symbolic deny table"
            );
        }
        Self {
            enabled: config.enabled,
            network: config.network,
            writable_extra: config.writable_extra.clone(),
            read_extra: config.read_extra.clone(),
            seccomp_deny,
            landlock_abi,
            landlock_reason,
            seccomp_available,
            seccomp_reason,
        }
    }

    /// Whether the `[sandbox] enabled` switch is on.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Whether containment is actually applied: enabled *and* landlock
    /// available. When false, [`crate::apply_sandbox`] is a no-op.
    pub fn active(&self) -> bool {
        self.enabled && self.landlock_abi.is_some()
    }

    /// The configured network isolation mode.
    pub fn network(&self) -> SandboxNetwork {
        self.network
    }

    /// The `[sandbox] writable_extra` paths.
    pub fn writable_extra(&self) -> &[PathBuf] {
        &self.writable_extra
    }

    /// The `[sandbox] read_extra` paths.
    pub fn read_extra(&self) -> &[PathBuf] {
        &self.read_extra
    }

    /// The resolved seccomp deny set (baseline + extras).
    pub fn seccomp_deny(&self) -> &[u32] {
        &self.seccomp_deny
    }

    /// The probed landlock ABI (1..=10), when available.
    pub fn landlock_abi(&self) -> Option<u32> {
        self.landlock_abi
    }

    /// Whether the seccomp baseline could be probed as installable.
    pub fn seccomp_available(&self) -> bool {
        self.seccomp_available
    }

    /// Why the seccomp probe could not run, when it is unavailable (doctor
    /// prints it next to `unavailable`).
    pub fn seccomp_reason(&self) -> Option<String> {
        self.seccomp_reason.clone()
    }

    /// The loud-degradation reason (0005 section 5.4): `Some` when the
    /// sandbox is enabled but landlock is unavailable. Doctor prints it as
    /// `UNSANDBOXED (<reason>)` and the shell tool as its warning line.
    pub fn unsandboxed_reason(&self) -> Option<String> {
        if self.enabled && self.landlock_abi.is_none() {
            Some(
                self.landlock_reason
                    .clone()
                    .unwrap_or_else(|| "unknown reason".to_string()),
            )
        } else {
            None
        }
    }
}

/// Probes landlock availability and the effective ABI.
///
/// Negotiates from the highest known ABI down: the first ABI whose full
/// file-access set the kernel handles (with
/// [`landlock::CompatLevel::HardRequirement`], any unsupported right is an
/// error) is the effective one. The probe only creates throwaway rulesets -
/// it never restricts the calling process. Returns `(abi, reason)`; `reason`
/// is `Some` exactly when `abi` is `None`.
pub fn landlock_probe() -> (Option<u32>, Option<String>) {
    #[cfg(target_os = "linux")]
    {
        use landlock::{Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr};
        for abi in KNOWN_ABIS {
            let created = Ruleset::default()
                .set_compatibility(CompatLevel::HardRequirement)
                .handle_access(AccessFs::from_all(abi))
                .and_then(Ruleset::create);
            if created.is_ok() {
                return (Some(abi as u32), None);
            }
        }
        (
            None,
            Some(
                "the kernel handles no landlock file-access rights \
                 (ABI v1 unsupported)"
                    .to_string(),
            ),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        (None, Some("landlock requires Linux".to_string()))
    }
}

/// Probes seccomp availability.
///
/// Installs an allow-all filter in a forked child that immediately execs
/// `/bin/true`: the child runs only async-signal-safe operations between
/// fork and exec (prctl, execv, _exit - no allocation), so the fork is safe
/// in a multithreaded process. Exit 0 means the kernel accepted
/// `SECCOMP_MODE_FILTER`. The probe never touches the calling process: a
/// seccomp filter is irreversible and the supervisor must stay unsandboxed
/// (0005 section 5.3).
pub fn probe_seccomp() -> (bool, Option<String>) {
    #[cfg(target_os = "linux")]
    {
        match seccomp::probe_available() {
            Ok(()) => (true, None),
            Err(error) => (false, Some(error.to_string())),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        (false, Some("seccomp requires Linux".to_string()))
    }
}

/// Resolves the `[sandbox] seccomp_deny_extra` names against the symbolic
/// deny table and merges them into the baseline set.
///
/// Returns the deduplicated syscall numbers plus the names that resolved to
/// nothing (unknown names are ignored with a warning by the caller).
fn seccomp_deny_set(extra: &[String]) -> (Vec<u32>, Vec<String>) {
    #[cfg(target_os = "linux")]
    {
        let mut numbers = seccomp::baseline_numbers();
        let mut unknown = Vec::new();
        for name in extra {
            match seccomp::resolve_syscall(name) {
                Some(number) if !numbers.contains(&number) => numbers.push(number),
                Some(_) => {} // already in the baseline
                None => unknown.push(name.clone()),
            }
        }
        (numbers, unknown)
    }
    #[cfg(not(target_os = "linux"))]
    {
        (Vec::new(), extra.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_init_is_idempotent() {
        let first = SandboxRuntime::try_init(&SandboxConfig::default());
        // A second init with a different config returns the same runtime:
        // the process-wide slot is set once (doctor and the spawn paths may
        // each call it).
        let other = SandboxConfig {
            enabled: false,
            network: SandboxNetwork::Loopback,
            ..SandboxConfig::default()
        };
        let second = SandboxRuntime::try_init(&other);
        assert!(std::ptr::eq(first, second));
        assert_eq!(first.network(), SandboxNetwork::Host);
        assert!(first.enabled());
    }

    #[test]
    fn probe_results_are_self_consistent() {
        let runtime = SandboxRuntime::new(&SandboxConfig::default());
        // An ABI is only reported when landlock is available, and the
        // UNSANDBOXED reason exists exactly for enabled + unavailable.
        match runtime.landlock_abi() {
            Some(abi) => assert!((1..=10).contains(&abi), "abi {abi}"),
            None => assert!(runtime.unsandboxed_reason().is_some()),
        }
        // The baseline deny set is never empty (19 syscalls at minimum).
        assert!(runtime.seccomp_deny().len() >= 19);
    }

    #[test]
    fn disabled_runtime_has_no_unsandboxed_warning() {
        let config = SandboxConfig {
            enabled: false,
            ..SandboxConfig::default()
        };
        let runtime = SandboxRuntime::new(&config);
        assert!(!runtime.active());
        assert_eq!(runtime.unsandboxed_reason(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn deny_extra_resolves_known_and_flags_unknown() {
        let (numbers, unknown) = seccomp_deny_set(&[
            "ptrace".to_string(), // baseline: deduplicated
            "definitely-not-a-syscall".to_string(),
        ]);
        assert!(numbers.contains(&(libc::SYS_ptrace as u32)));
        assert_eq!(unknown, vec!["definitely-not-a-syscall".to_string()]);
    }
}
