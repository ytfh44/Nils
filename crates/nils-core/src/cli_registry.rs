//! Discovered CLI tools (D23, 0005 section 6): config-declared CLIs become
//! broker tools.
//!
//! The registry TYPES live here (`nils-core`) because `nils-tools` depends
//! on `nils-core` and never the reverse: `nils_tools::register` parses
//! the `[cli.tools.*]` config entries and returns a [`CliToolRegistry`],
//! which the startup paths install via [`set_registry`]. The broker reads
//! the process-wide [`registry`] for every non-builtin tool name.
//!
//! Layering facts (0005 section 6):
//! - the source is config-only; PATH scanning is rejected (unauditable,
//!   unpinnable);
//! - exposure is broker-tools-only: discovered CLIs never enter the model
//!   schema list (the schema-overload argument); they are discoverable via
//!   the help tool and `nils/tool/list`;
//! - granularity is top-level `--help` -> a subcommand list with raw argv
//!   arguments; parse failure degrades the command to a single raw-argv
//!   tool.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// A validated approval-tier string for a discovered CLI entry: one of
/// "read", "write", "exec". The config parse rejects anything else
/// ([`crate::config::CliToolConfig`]); the registry stores the validated
/// form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierString(String);

impl TierString {
    /// Validates a raw tier string: only "read", "write", and "exec" pass.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "read" | "write" | "exec" => Some(Self(raw.to_string())),
            _ => None,
        }
    }

    /// The lowercase wire name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TierString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One subcommand discovered from a tool's top-level `--help` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliSubcommand {
    /// The subcommand name as it appears in the help text.
    pub name: String,
    /// The summary line from the help text, when the parser found one.
    pub summary: Option<String>,
}

/// One registered discovered CLI tool (D23).
#[derive(Debug, Clone)]
pub struct CliToolEntry {
    /// The tool name (unique per registry; collisions with the builtin
    /// names are rejected at registration, never registered).
    pub name: String,
    /// The resolved command binary (absolute path).
    pub command: PathBuf,
    /// Arguments inserted before every invocation (the config `args`).
    pub args_prefix: Vec<String>,
    /// The subcommands parsed from the top-level `--help`; empty means the
    /// tool registers as raw-argv (parse failure or no subcommands found).
    pub subcommands: Vec<CliSubcommand>,
    /// The approval tier override; absent means exec (the safe default).
    pub tier: Option<TierString>,
    /// The description override surfaced by help and `nils/tool/list`.
    pub description: Option<String>,
    /// The sha256 pin: the config value verbatim when set, otherwise the
    /// hash of the resolved binary recorded at registration. Re-verified
    /// on every broker call (0005 section 6).
    pub pin: Option<String>,
}

impl CliToolEntry {
    /// Whether the tool exposes parsed subcommands (false = raw-argv).
    pub fn has_subcommands(&self) -> bool {
        !self.subcommands.is_empty()
    }

    /// The effective approval tier: the entry tier when set, else exec
    /// (the safe default for an unparsed command, D23).
    pub fn effective_tier(&self) -> &'static str {
        match self.tier.as_ref().map(TierString::as_str) {
            Some("read") => "read",
            Some("write") => "write",
            _ => "exec",
        }
    }
}

/// The process-wide registry of discovered CLI tools. First init wins (the
/// same pattern as [`nils_sandbox::SandboxRuntime`]): startup calls
/// [`set_registry`] once; a second init is ignored with a log line.
#[derive(Debug, Clone, Default)]
pub struct CliToolRegistry {
    /// The registered entries, sorted by name for deterministic output.
    pub entries: Vec<CliToolEntry>,
}

impl CliToolRegistry {
    /// Builds a registry, sorting entries by name for deterministic output.
    pub fn new(mut entries: Vec<CliToolEntry>) -> Self {
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        Self { entries }
    }

    /// Looks up one entry by tool name.
    pub fn resolve(&self, name: &str) -> Option<&CliToolEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    /// Resolves a tool name plus one of its subcommands.
    pub fn resolve_subcommand(
        &self,
        name: &str,
        sub: &str,
    ) -> Option<(&CliToolEntry, &CliSubcommand)> {
        let entry = self.resolve(name)?;
        let subcommand = entry
            .subcommands
            .iter()
            .find(|subcommand| subcommand.name == sub)?;
        Some((entry, subcommand))
    }

    /// Whether the registry holds no entries (the help tool and
    /// `nils/tool/list` then stay byte-identical to the builtin-only
    /// baseline).
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The one-line summary for the help tool and `nils/tool/list`:
    /// `<name> (<n> subcommands|raw-argv, <tier>)`, comma-joined. This is
    /// the display helper the two discovery surfaces share (0005 section
    /// 6: help + `nils/tool/list`; never the model schema list).
    pub fn summary(&self) -> String {
        self.entries
            .iter()
            .map(|entry| {
                let count = entry.subcommands.len();
                let granularity = match count {
                    0 => "raw-argv".to_string(),
                    1 => "1 subcommand".to_string(),
                    count => format!("{count} subcommands"),
                };
                format!(
                    "{} ({}, {})",
                    entry.name,
                    granularity,
                    entry.effective_tier()
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The process-wide registry slot: first init wins.
static REGISTRY: OnceLock<CliToolRegistry> = OnceLock::new();

/// Installs the process-wide registry. First init wins (the daemon and the
/// CLI each call this once at startup); a second init is ignored with a log
/// line. Returns whether the install happened.
pub fn set_registry(registry: CliToolRegistry) -> bool {
    match REGISTRY.set(registry) {
        Ok(()) => true,
        Err(existing) => {
            tracing::warn!(
                entries = existing.entries.len(),
                "cli tool registry already initialized; ignoring the second init"
            );
            false
        }
    }
}

/// The initialized registry, when [`set_registry`] ran.
///
/// `None` means the process never installed one: no discovered tools exist
/// and every non-builtin broker call keeps the unknown-tool error path.
pub fn registry() -> Option<&'static CliToolRegistry> {
    REGISTRY.get()
}

/// The sha256 hex digest of a file, streamed (0005 section 6 pin).
///
/// Used by the broker to re-verify an entry's pin on every call; the
/// registration path in `nils-tools` records the same digest.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 16 * 1024];
    loop {
        let read = std::io::Read::read(&mut reader, &mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, subcommands: &[&str], tier: Option<&str>) -> CliToolEntry {
        CliToolEntry {
            name: name.to_string(),
            command: PathBuf::from("/usr/bin/demo"),
            args_prefix: Vec::new(),
            subcommands: subcommands
                .iter()
                .map(|name| CliSubcommand {
                    name: (*name).to_string(),
                    summary: None,
                })
                .collect(),
            tier: tier.and_then(TierString::parse),
            description: None,
            pin: Some("deadbeef".to_string()),
        }
    }

    #[test]
    fn tier_string_accepts_only_the_three_known_values() {
        assert_eq!(TierString::parse("read").unwrap().as_str(), "read");
        assert_eq!(TierString::parse("write").unwrap().as_str(), "write");
        assert_eq!(TierString::parse("exec").unwrap().as_str(), "exec");
        assert_eq!(TierString::parse("Read"), None);
        assert_eq!(TierString::parse("superuser"), None);
        assert_eq!(TierString::parse(""), None);
    }

    #[test]
    fn effective_tier_defaults_to_exec() {
        assert_eq!(entry("demo", &[], None).effective_tier(), "exec");
        assert_eq!(entry("demo", &[], Some("read")).effective_tier(), "read");
        assert_eq!(entry("demo", &[], Some("exec")).effective_tier(), "exec");
    }

    #[test]
    fn registry_sorts_entries_and_resolves_by_name_and_subcommand() {
        let registry = CliToolRegistry::new(vec![
            entry("zeta", &[], None),
            entry("alpha", &["run", "build"], Some("write")),
        ]);
        let names: Vec<&str> = registry
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["alpha", "zeta"], "entries sort by name");
        assert!(registry.resolve("alpha").is_some());
        assert!(registry.resolve("missing").is_none());
        let (found, subcommand) = registry
            .resolve_subcommand("alpha", "build")
            .expect("alpha build resolves");
        assert_eq!(found.name, "alpha");
        assert_eq!(subcommand.name, "build");
        assert!(registry.resolve_subcommand("alpha", "missing").is_none());
        assert!(registry.resolve_subcommand("missing", "run").is_none());
    }

    #[test]
    fn summary_renders_name_count_and_tier() {
        let registry = CliToolRegistry::new(vec![
            entry("demo", &["one", "two"], Some("write")),
            entry("plain", &[], None),
            entry("solo", &["only"], None),
        ]);
        assert_eq!(
            registry.summary(),
            "demo (2 subcommands, write), plain (raw-argv, exec), solo (1 subcommand, exec)"
        );
        assert!(!registry.is_empty());
        assert!(CliToolRegistry::default().is_empty());
    }

    #[test]
    fn sha256_file_hashes_known_content() {
        // The digest of "abc" is the canonical SHA-256 test vector.
        let dir =
            std::env::temp_dir().join(format!("nils-cli-registry-test-{}-sha", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("abc.txt");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(sha256_file(&dir.join("missing.txt")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
