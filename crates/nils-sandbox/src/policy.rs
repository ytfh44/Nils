//! The derived rule set (D22, 0005 section 5.2): "the Spec grows teeth".
//!
//! [`SandboxPolicy::build`] derives landlock rules from a session's
//! [`nils_vfs::MountTable`], namespace mode, and workspace. The derivation
//! is pure data - no filesystem access, no landlock types - so it is
//! unit-testable on any host; [`crate::apply_sandbox`] turns the rules into
//! a ruleset at spawn time. Paths that match no rule are denied (landlock
//! is deny-by-default: rules only ever grant).

use std::path::{Path, PathBuf};

use nils_vfs::MountTable;

use crate::SandboxNetwork;
use crate::runtime::SandboxRuntime;

/// What a rule grants on its path (0005 section 5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleAccess {
    /// Read files, list directories.
    ReadOnly,
    /// [`RuleAccess::ReadOnly`] plus execute.
    ReadExec,
    /// Read plus write (special files like `/dev/null`).
    ReadWrite,
    /// A full working directory: read, execute, create, modify, remove.
    Writable,
}

/// One derived rule: a path and what the sandboxed child may do on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxRule {
    pub path: PathBuf,
    pub access: RuleAccess,
}

/// The sandbox containment for one child (D22).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxPolicy {
    /// The derived landlock rules, in derivation order.
    pub rules: Vec<SandboxRule>,
    /// The network isolation mode (0005 section 5.2).
    pub network: SandboxNetwork,
}

/// System paths granted read+exec to every sandboxed child (0005 section
/// 5.2): the interpreter, the shared libraries, and the configuration the
/// dynamic loader and the shell need.
const SYSTEM_READ_EXEC: [&str; 7] = ["/usr", "/etc", "/lib", "/lib64", "/bin", "/sbin", "/opt"];

/// Pseudo-filesystems granted read-only: tools need them (documented
/// refinement of 0005 section 5.2).
const SYSTEM_READ_ONLY: [&str; 2] = ["/proc", "/sys"];

/// Device special files granted read+write (documented refinement): the
/// shell and every program need /dev/null, and the entropy sources. On some
/// kernels landlock does not govern special files at all - the rules are
/// best-effort and verified empirically by the integration tests.
const DEVICES_READ_WRITE: [&str; 5] = [
    "/dev/null",
    "/dev/urandom",
    "/dev/random",
    "/dev/zero",
    "/dev/tty",
];

impl SandboxPolicy {
    /// Derives the rule set for one session's children (0005 section 5.2
    /// plus the documented refinements).
    ///
    /// - **write**: `Mode::Fuse` -> every mount under `ns_root` per its
    ///   [`nils_vfs::Spec`] (`mem`/`res`/`proc` writable, `help` read-only
    ///   even inside a writable namespace); `Mode::Vfs` -> the workspace.
    ///   Always `/tmp`, plus `[sandbox] writable_extra`.
    /// - **read+exec**: the system paths, `$HOME/.cargo` and `$HOME/.rustup`
    ///   when present, the namespace root (or workspace) itself, plus
    ///   `[sandbox] read_extra`.
    /// - **everything else**: no rule, denied.
    ///
    /// Existence is not checked here (the derivation stays pure); the apply
    /// path skips rules whose path cannot be opened.
    pub fn build(
        mount_table: &MountTable,
        ns_root: Option<&Path>,
        workspace: &Path,
        runtime: &SandboxRuntime,
    ) -> SandboxPolicy {
        let mut rules: Vec<SandboxRule> = Vec::new();
        match ns_root {
            Some(root) => {
                // Mode::Fuse: the projection root; each mount's Spec decides
                // writable vs read-only (the Spec grows teeth: help stays
                // read-only even inside a writable namespace).
                for mount in mount_table.list() {
                    let point = mount.point.trim_start_matches('/');
                    if point.is_empty() {
                        continue;
                    }
                    let access = if mount.spec.is_read_write() {
                        RuleAccess::Writable
                    } else {
                        RuleAccess::ReadOnly
                    };
                    rules.push(SandboxRule {
                        path: root.join(point),
                        access,
                    });
                }
                // The ns root itself is readable (documented refinement).
                rules.push(SandboxRule {
                    path: root.to_path_buf(),
                    access: RuleAccess::ReadOnly,
                });
            }
            None => {
                // Mode::Vfs: the workspace is the write target; it is then
                // readable through the writable rule.
                rules.push(SandboxRule {
                    path: workspace.to_path_buf(),
                    access: RuleAccess::Writable,
                });
            }
        }
        Self::common(&mut rules, runtime);
        SandboxPolicy {
            rules,
            network: runtime.network(),
        }
    }

    /// Looks up the rule granting `path`, if any (first match wins).
    #[must_use]
    pub fn rule_for(&self, path: &Path) -> Option<&SandboxRule> {
        self.rules.iter().find(|rule| rule.path == path)
    }

    /// The policy for a plain workspace child (no session namespace), used
    /// for MCP stdio servers, which get the host view of the workspace
    /// (0005 sections 5.2 and 5.5): the workspace writable, the system read,
    /// /tmp writable, same config extras as every sandboxed child.
    #[must_use]
    pub fn for_workspace(workspace: &Path, runtime: &SandboxRuntime) -> SandboxPolicy {
        let mut rules = vec![SandboxRule {
            path: workspace.to_path_buf(),
            access: RuleAccess::Writable,
        }];
        Self::common(&mut rules, runtime);
        SandboxPolicy {
            rules,
            network: runtime.network(),
        }
    }

    /// The shared tail of the policy: /tmp, the system paths, the Rust
    /// toolchain caches, pseudo-filesystems, device special files, and the
    /// config extras. Appended to a mode-specific writable prefix.
    fn common(rules: &mut Vec<SandboxRule>, runtime: &SandboxRuntime) {
        // /tmp is always writable (0005 section 5.2).
        rules.push(SandboxRule {
            path: PathBuf::from("/tmp"),
            access: RuleAccess::Writable,
        });
        // System paths: read+exec.
        for path in SYSTEM_READ_EXEC {
            rules.push(SandboxRule {
                path: PathBuf::from(path),
                access: RuleAccess::ReadExec,
            });
        }
        // The Rust toolchain cache, when present.
        if let Some(home) = std::env::var_os("HOME") {
            for dir in [".cargo", ".rustup"] {
                let path = Path::new(&home).join(dir);
                if path.is_dir() {
                    rules.push(SandboxRule {
                        path,
                        access: RuleAccess::ReadExec,
                    });
                }
            }
        }
        // Pseudo-filesystems: read-only.
        for path in SYSTEM_READ_ONLY {
            rules.push(SandboxRule {
                path: PathBuf::from(path),
                access: RuleAccess::ReadOnly,
            });
        }
        // Device special files: read+write.
        for path in DEVICES_READ_WRITE {
            rules.push(SandboxRule {
                path: PathBuf::from(path),
                access: RuleAccess::ReadWrite,
            });
        }
        // Config extras (0005 section 5.2).
        for path in runtime.writable_extra() {
            rules.push(SandboxRule {
                path: path.clone(),
                access: RuleAccess::Writable,
            });
        }
        for path in runtime.read_extra() {
            rules.push(SandboxRule {
                path: path.clone(),
                access: RuleAccess::ReadOnly,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SandboxConfig;

    /// A runtime with the default config (enabled + host network); the
    /// derivation never touches the kernel, so the probe result is
    /// irrelevant here.
    fn runtime(config: SandboxConfig) -> SandboxRuntime {
        SandboxRuntime::new(&config)
    }

    /// A unique directory under the system temp dir: MountTable canonicalizes
    /// its workspace, so the derivation tests need a real path (the same
    /// pattern the nils-core tests use).
    fn unique_workspace() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "nils-sandbox-policy-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test workspace");
        path
    }

    #[test]
    fn vfs_policy_writes_the_workspace_and_tmp() {
        let workspace = unique_workspace();
        let table = MountTable::new(&workspace).expect("mount table builds");
        let policy =
            SandboxPolicy::build(&table, None, &workspace, &runtime(SandboxConfig::default()));
        let workspace_rule = policy.rule_for(&workspace).expect("workspace has a rule");
        assert_eq!(workspace_rule.access, RuleAccess::Writable);
        let tmp = policy.rule_for(Path::new("/tmp")).expect("/tmp has a rule");
        assert_eq!(tmp.access, RuleAccess::Writable);
        // No mount rules in Vfs mode: the workspace is the only write target.
        assert!(policy.rule_for(Path::new("/mem")).is_none());
        assert!(policy.rule_for(Path::new("/help")).is_none());
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn fuse_policy_grants_per_mount_spec() {
        let workspace = unique_workspace();
        let table = MountTable::new(&workspace).expect("mount table builds");
        // Attach the /proc device mount like a session does, so the
        // derivation sees all five mounts.
        table.attach_jobs(std::sync::Arc::new(StubJobs));
        let root = Path::new("/state/sessions/s-1/ns");
        let policy = SandboxPolicy::build(
            &table,
            Some(root),
            &workspace,
            &runtime(SandboxConfig::default()),
        );
        // work/mem/res/proc are read-write mounts; help is read-only even
        // inside a writable namespace (the Spec grows teeth).
        for point in ["work", "mem", "res", "proc"] {
            let rule = policy
                .rule_for(&root.join(point))
                .unwrap_or_else(|| panic!("/{point} has a rule"));
            assert_eq!(rule.access, RuleAccess::Writable, "/{point}");
        }
        let help = policy
            .rule_for(&root.join("help"))
            .expect("/help has a rule");
        assert_eq!(help.access, RuleAccess::ReadOnly, "/help");
        // The ns root itself is readable.
        let root_rule = policy.rule_for(root).expect("ns root has a rule");
        assert_eq!(root_rule.access, RuleAccess::ReadOnly);
        // The workspace gets no direct rule in Fuse mode: the child reaches
        // it only through the projection.
        assert!(policy.rule_for(&workspace).is_none());
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn system_paths_are_read_exec_and_read_only() {
        let workspace = unique_workspace();
        let table = MountTable::new(&workspace).expect("mount table builds");
        let policy =
            SandboxPolicy::build(&table, None, &workspace, &runtime(SandboxConfig::default()));
        for path in ["/usr", "/etc", "/lib", "/lib64", "/bin", "/sbin", "/opt"] {
            let rule = policy
                .rule_for(Path::new(path))
                .unwrap_or_else(|| panic!("{path}"));
            assert_eq!(rule.access, RuleAccess::ReadExec, "{path}");
        }
        for path in ["/proc", "/sys"] {
            let rule = policy
                .rule_for(Path::new(path))
                .unwrap_or_else(|| panic!("{path}"));
            assert_eq!(rule.access, RuleAccess::ReadOnly, "{path}");
        }
        for path in [
            "/dev/null",
            "/dev/urandom",
            "/dev/random",
            "/dev/zero",
            "/dev/tty",
        ] {
            let rule = policy
                .rule_for(Path::new(path))
                .unwrap_or_else(|| panic!("{path}"));
            assert_eq!(rule.access, RuleAccess::ReadWrite, "{path}");
        }
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn extras_are_granted_and_denied_paths_have_no_rule() {
        let config = SandboxConfig {
            writable_extra: vec![PathBuf::from("/extra-write")],
            read_extra: vec![PathBuf::from("/extra-read")],
            ..SandboxConfig::default()
        };
        let workspace = unique_workspace();
        let table = MountTable::new(&workspace).expect("mount table builds");
        let policy = SandboxPolicy::build(&table, None, &workspace, &runtime(config));
        assert_eq!(
            policy
                .rule_for(Path::new("/extra-write"))
                .map(|rule| rule.access),
            Some(RuleAccess::Writable)
        );
        assert_eq!(
            policy
                .rule_for(Path::new("/extra-read"))
                .map(|rule| rule.access),
            Some(RuleAccess::ReadOnly)
        );
        // Everything else: no rule = denied.
        assert!(policy.rule_for(Path::new("/home")).is_none());
        assert!(policy.rule_for(Path::new("/var")).is_none());
        assert!(policy.rule_for(Path::new("/root")).is_none());
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn policy_carries_the_network_mode() {
        let config = SandboxConfig {
            network: SandboxNetwork::Loopback,
            ..SandboxConfig::default()
        };
        let workspace = unique_workspace();
        let table = MountTable::new(&workspace).expect("mount table builds");
        let policy = SandboxPolicy::build(&table, None, &workspace, &runtime(config));
        assert_eq!(policy.network, SandboxNetwork::Loopback);
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// A jobs stub so the /proc device mount can be attached in derivation
    /// tests (the real registry lives in nils-core; this keeps the sandbox
    /// crate dependency-free).
    struct StubJobs;

    impl nils_vfs::proc::Jobs for StubJobs {
        fn list(&self) -> Vec<String> {
            Vec::new()
        }
        fn status(&self, _id: &str) -> Option<String> {
            None
        }
        fn command(&self, _id: &str) -> Option<String> {
            None
        }
        fn stdout(&self, _id: &str) -> Option<String> {
            None
        }
        fn stderr(&self, _id: &str) -> Option<String> {
            None
        }
        fn cancel(&self, _id: &str) -> bool {
            false
        }
    }
}
