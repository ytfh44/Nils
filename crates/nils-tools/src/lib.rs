//! Discovered CLI tools (D23, 0005 section 6): parsing and registration.
//!
//! [`register`] reads the `[cli.tools.*]` config entries, resolves each
//! command, runs its top-level `--help`, parses the subcommands (clap and
//! argparse conventions), and returns the registry types that live in
//! [`nils_core::cli_registry`] (nils-tools depends on nils-core, never the
//! reverse). The startup paths install the result via
//! `nils_core::cli_registry::set_registry`.
//!
//! Granularity (0005 section 6): top-level `--help` -> a subcommand list;
//! arguments are raw argv (no per-flag typing - help text is unreliable
//! and flag schemas are a maintenance burden). Any parse failure or zero
//! subcommands degrades the command to a single raw-argv tool with a debug
//! log, never a hard failure.
//!
//! Collisions (0005 section 6): an entry name equal to one of the nine
//! builtin tool names is rejected at registration (warning + next-step),
//! never registered.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use nils_core::cli_registry::{CliSubcommand, CliToolEntry, CliToolRegistry, TierString};
use nils_core::config::{CliToolConfig, NilsConfig};
use regex::Regex;

/// Registers every `[cli.tools.*]` entry into a [`CliToolRegistry`].
///
/// Per-entry failures never fail the whole registration: an unresolvable
/// command warns and skips, a builtin-name collision warns and rejects,
/// and a `--help` parse failure degrades the entry to raw-argv. The
/// startup paths install the result via
/// `nils_core::cli_registry::set_registry` (best-effort: a failure warns
/// and never blocks startup).
pub fn register(config: &NilsConfig) -> Result<CliToolRegistry> {
    // Deterministic order: sort the config names so the registry (and its
    // log output) is stable across runs.
    let mut names: Vec<&String> = config.cli.tools.keys().collect();
    names.sort();
    let mut entries = Vec::new();
    for name in names {
        // Collisions (0005 section 6): a discovered name equal to one of
        // the builtin tools is rejected, never registered.
        if nils_core::broker::BUILTIN_TOOLS.contains(&name.as_str()) {
            tracing::warn!(
                name,
                "cli tool name collides with a builtin tool; entry rejected\
                 next: rename the [cli.tools.*] entry to a name outside the nine builtin tools"
            );
            continue;
        }
        match register_entry(name, &config.cli.tools[name]) {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => {} // skipped with a warning inside
            Err(error) => {
                tracing::warn!(%error, name, "cli tool registration failed; entry skipped");
            }
        }
    }
    Ok(CliToolRegistry::new(entries))
}

/// Registers one entry: resolve the command, pin it, probe `--help`, and
/// parse the subcommands. `Ok(None)` means the entry was skipped (or
/// rejected) with a warning; `Err` means the registration of this entry
/// failed in a way the caller logs and skips.
fn register_entry(name: &str, config: &CliToolConfig) -> Result<Option<CliToolEntry>> {
    // The command: an absolute path verbatim, otherwise a PATH lookup.
    // Missing command -> warning + skip the entry, never fail the whole
    // registration (D23).
    let command = match resolve_command(&config.command) {
        Some(path) => path,
        None => {
            tracing::warn!(
                name,
                command = %config.command,
                "cli tool command not found; entry skipped\
                 next: fix the command (absolute path or a PATH name) in [cli.tools.{name}]"
            );
            return Ok(None);
        }
    };
    // The tier: validated at config parse; re-validated here so the
    // registry only ever holds the three known values (defense in depth
    // for programmatic configs).
    let tier = match config.tier.as_deref() {
        Some(raw) => match TierString::parse(raw) {
            Some(tier) => Some(tier),
            None => {
                tracing::warn!(
                    name,
                    tier = raw,
                    "invalid cli tool tier; entry rejected\
                     next: use read, write, or exec in [cli.tools.{name}]"
                );
                return Ok(None);
            }
        },
        None => None,
    };
    // The pin: the config value verbatim when set; otherwise the sha256 of
    // the resolved binary, recorded now and re-verified on every broker
    // call (0005 section 6).
    let pin = match &config.pin {
        Some(pin) => Some(pin.clone()),
        None => match binary_sha256(&command) {
            Ok(digest) => Some(digest),
            Err(error) => {
                tracing::warn!(
                    %error,
                    name,
                    "cannot hash the cli tool binary; entry rejected\
                     next: check the file permissions"
                );
                return Ok(None);
            }
        },
    };
    // The subcommands: run "<command> --help" (5s timeout) and parse the
    // help text. Any parse failure or zero subcommands degrades the tool
    // to raw-argv (empty subcommands) with a debug log (D23).
    let subcommands = match run_help(&command) {
        Ok(text) => {
            let subcommands = parse_subcommands(&text);
            if subcommands.is_empty() {
                tracing::debug!(
                    name,
                    "no subcommands parsed from --help; registering as raw-argv"
                );
            }
            subcommands
        }
        Err(error) => {
            tracing::debug!(%error, name, "--help probe failed; registering as raw-argv");
            Vec::new()
        }
    };
    Ok(Some(CliToolEntry {
        name: name.to_string(),
        command,
        args_prefix: config.args.clone(),
        subcommands,
        tier,
        description: config.description.clone(),
        pin,
    }))
}

/// Resolves a configured command: an absolute path verbatim (it must
/// exist), otherwise a PATH lookup. `None` when the command cannot be
/// found - the caller warns and skips the entry (D23).
fn resolve_command(raw: &str) -> Option<PathBuf> {
    let path = Path::new(raw);
    if path.is_absolute() {
        if !path.is_file() {
            return None;
        }
        return Some(path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(path);
        if candidate.is_file() {
            return Some(candidate.canonicalize().unwrap_or(candidate));
        }
    }
    None
}

/// The sha256 hex digest of the resolved binary, recorded at registration
/// (0005 section 6 pin). The broker re-verifies the same digest on every
/// call through `nils_core::cli_registry::sha256_file`; the two live in
/// different crates because the layering seam (nils-tools depends on
/// nils-core, never the reverse) keeps each side self-contained.
fn binary_sha256(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 16 * 1024];
    loop {
        let read = std::io::Read::read(&mut reader, &mut buffer)
            .with_context(|| format!("read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Runs "<command> --help" with a 5s timeout and returns the help text
/// (stdout). The timeout kills the child: a hanging --help never blocks
/// registration (D23 granularity probe).
fn run_help(command: &Path) -> Result<String> {
    let mut child = std::process::Command::new(command)
        .arg("--help")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {} --help", command.display()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("wait on {} --help", command.display()))?
        {
            // The child exited: drain the pipes (the data stays buffered
            // after exit; a chatty --help that filled the buffer before
            // exit hits the deadline and degrades to raw-argv).
            let mut stdout_buffer = Vec::new();
            if let Some(mut pipe) = stdout {
                let _ = std::io::Read::read_to_end(
                    &mut std::io::BufReader::new(&mut pipe),
                    &mut stdout_buffer,
                );
            }
            let mut stderr_buffer = Vec::new();
            if let Some(mut pipe) = stderr {
                let _ = std::io::Read::read_to_end(
                    &mut std::io::BufReader::new(&mut pipe),
                    &mut stderr_buffer,
                );
            }
            let text = String::from_utf8_lossy(&stdout_buffer).to_string();
            if text.trim().is_empty() && !stderr_buffer.is_empty() {
                // Some tools print usage to stderr; the parser works on
                // whatever the command produced.
                return Ok(String::from_utf8_lossy(&stderr_buffer).to_string());
            }
            anyhow::ensure!(
                status.success() || !text.trim().is_empty(),
                "{} --help exited with {status} and no help text",
                command.display()
            );
            return Ok(text);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            anyhow::bail!("{} --help timed out after 5s", command.display());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Parses subcommands out of a top-level `--help` text (D23, 0005 section
/// 6 granularity). Two conventions are covered:
///
/// - clap: a "Commands:" (or "Subcommands:") section header followed by
///   two-space-indented "name  summary" lines, corroborated by a Usage
///   line containing COMMAND;
/// - argparse: a "{a,b}" subparser alternation in the usage line, or a
///   listing under "positional arguments:".
///
/// Anything else (or zero names) yields an empty list and the caller
/// degrades the tool to raw-argv.
pub fn parse_subcommands(help: &str) -> Vec<CliSubcommand> {
    if let Some(subcommands) = parse_clap(help) {
        return subcommands;
    }
    parse_argparse(help)
}

/// The clap convention: a "Commands:"/"Subcommands:" section of
/// two-space-indented "name  summary" lines, corroborated by a Usage line
/// carrying COMMAND. `None` when the shape does not match (the caller then
/// tries the argparse convention).
fn parse_clap(help: &str) -> Option<Vec<CliSubcommand>> {
    // The section header: clap prints "Commands:" (older clap and some
    // wrappers print "Subcommands:").
    let mut section_start = None;
    for (index, line) in help.lines().enumerate() {
        let trimmed = line.trim_end();
        if trimmed == "Commands:" || trimmed == "Subcommands:" {
            section_start = Some(index + 1);
            break;
        }
    }
    let section_start = section_start?;
    // Corroboration (0005 section 6): a Usage line naming COMMAND (clap
    // prints "Usage: <bin> [OPTIONS] <COMMAND>" for subcommand tools).
    let corroborated = help.lines().any(|line| {
        let trimmed = line.trim();
        (trimmed.starts_with("Usage:") || trimmed.starts_with("usage:"))
            && trimmed.contains("COMMAND")
    });
    if !corroborated {
        return None;
    }
    let entry = Regex::new(r"^  ([A-Za-z0-9][A-Za-z0-9_-]*)\s{2,}(.*)$").expect("valid regex");
    let bare = Regex::new(r"^  ([A-Za-z0-9][A-Za-z0-9_-]*)\s*$").expect("valid regex");
    let mut subcommands = Vec::new();
    for line in help.lines().skip(section_start) {
        if line.trim().is_empty() {
            // A blank line ends the listing once entries were found (clap
            // separates sections with a blank line).
            if !subcommands.is_empty() {
                break;
            }
            continue;
        }
        if !line.starts_with("  ") {
            // The next section header: stop.
            break;
        }
        if let Some(captures) = entry.captures(line) {
            let summary = captures[2].trim();
            subcommands.push(CliSubcommand {
                name: captures[1].to_string(),
                summary: if summary.is_empty() {
                    None
                } else {
                    Some(summary.to_string())
                },
            });
        } else if let Some(captures) = bare.captures(line) {
            // An entry without a summary: the name alone.
            subcommands.push(CliSubcommand {
                name: captures[1].to_string(),
                summary: None,
            });
        }
        // Lines matching neither (e.g. a wrapped summary continuation)
        // are skipped: the name on the first line is what the broker
        // passes through.
    }
    if subcommands.is_empty() {
        None
    } else {
        Some(subcommands)
    }
}

/// The argparse convention: a "{a,b}" subparser alternation in the usage
/// line, or a "{a,b}" listing under "positional arguments:". Empty when
/// neither shape matches.
fn parse_argparse(help: &str) -> Vec<CliSubcommand> {
    let usage_alternation = Regex::new(r"(?i)^usage:.*\{([^}]+)\}").expect("valid regex");
    let positional_alternation = Regex::new(r"^  \{([^}]+)\}\s*(.*)$").expect("valid regex");
    // Names in first-seen order; summaries keyed by name.
    let mut names: Vec<String> = Vec::new();
    let mut summaries: HashMap<String, String> = HashMap::new();
    if let Some(captures) = usage_alternation.captures(help) {
        for name in captures[1].split(',') {
            let name = name.trim();
            if !name.is_empty() && !names.iter().any(|existing| existing == name) {
                names.push(name.to_string());
            }
        }
    }
    let mut in_section = false;
    for line in help.lines() {
        if line.trim_end() == "positional arguments:" {
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(captures) = positional_alternation.captures(line) {
            let summary = captures[2].trim();
            for name in captures[1].split(',') {
                let name = name.trim();
                if name.is_empty() {
                    continue;
                }
                if !names.iter().any(|existing| existing == name) {
                    names.push(name.to_string());
                }
                if !summary.is_empty()
                    && !summary.starts_with("...")
                    && !summaries.contains_key(name)
                {
                    summaries.insert(name.to_string(), summary.to_string());
                }
            }
        } else if !line.starts_with("  ") && !line.trim().is_empty() {
            // The section ended: the next header is not indented.
            in_section = false;
        }
    }
    names
        .into_iter()
        .map(|name| CliSubcommand {
            summary: summaries.get(&name).cloned(),
            name,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clap-style help: a Commands section corroborated by a Usage line
    /// carrying COMMAND, three subcommands with summaries.
    const CLAP_HELP: &str = r#"A demo tool for tests.

Usage: demo [OPTIONS] <COMMAND>

Commands:
  sub-one    The first subcommand does alpha things
  sub-two    The second subcommand does beta things
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help
"#;

    /// An argparse-style help: a "{a,b}" alternation in the usage line
    /// plus the positional-arguments listing.
    const ARGPARSE_HELP: &str = r#"usage: atool [-h] {alpha,beta} ...

positional arguments:
  {alpha,beta}  subcommand to run

options:
  -h, --help    show this help message and exit
"#;

    /// A help text with no recognizable subcommand structure.
    const GARBAGE_HELP: &str = "wibble wobble\nnot a help text at all\n";

    /// A help text with options but no subcommands section.
    const NO_SUBCOMMANDS_HELP: &str = r#"Usage: plain [OPTIONS]

Options:
  -x, --extra  an option
  -h, --help   Print help
"#;

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn unique_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "nils-tools-test-{}-{}-{}",
            std::process::id(),
            tag,
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test dir");
        path
    }

    fn config_with(name: &str, command: &str, tier: Option<&str>, pin: Option<&str>) -> NilsConfig {
        let mut config = NilsConfig::default();
        config.cli.tools.insert(
            name.to_string(),
            CliToolConfig {
                command: command.to_string(),
                args: Vec::new(),
                tier: tier.map(str::to_string),
                description: None,
                pin: pin.map(str::to_string),
            },
        );
        config
    }

    #[test]
    fn clap_style_help_yields_summaries() {
        let subcommands = parse_subcommands(CLAP_HELP);
        let names: Vec<&str> = subcommands.iter().map(|sub| sub.name.as_str()).collect();
        assert_eq!(names, ["sub-one", "sub-two", "help"]);
        assert_eq!(
            subcommands[0].summary.as_deref(),
            Some("The first subcommand does alpha things")
        );
        assert_eq!(
            subcommands[1].summary.as_deref(),
            Some("The second subcommand does beta things")
        );
    }

    #[test]
    fn argparse_style_help_yields_subparsers() {
        let subcommands = parse_subcommands(ARGPARSE_HELP);
        let names: Vec<&str> = subcommands.iter().map(|sub| sub.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);
        assert_eq!(subcommands[0].summary.as_deref(), Some("subcommand to run"));
        // A usage-line alternation alone (no positional section) works.
        let subcommands = parse_subcommands("usage: gtool [-h] {one,two}\n");
        let names: Vec<&str> = subcommands.iter().map(|sub| sub.name.as_str()).collect();
        assert_eq!(names, ["one", "two"]);
        assert!(subcommands[0].summary.is_none());
    }

    #[test]
    fn garbage_and_subcommandless_help_yield_nothing() {
        assert!(parse_subcommands(GARBAGE_HELP).is_empty());
        assert!(parse_subcommands(NO_SUBCOMMANDS_HELP).is_empty());
        assert!(parse_subcommands("").is_empty());
        // A Commands section without the Usage corroboration is not
        // trusted: the caller degrades to raw-argv instead.
        assert!(parse_subcommands("Commands:\n  sub-one  does things\n").is_empty());
    }

    #[test]
    fn register_parses_clap_help_and_records_the_pin() {
        let dir = unique_dir("register");
        let script = write_script(
            &dir,
            "demo",
            &format!(
                "if [ \"$1\" = \"--help\" ]; then\n  cat <<'HELP'\n{CLAP_HELP}HELP\n  exit 0\nfi\necho \"demo called: $*\"\n"
            ),
        );
        let registry = register(&config_with("demo", script.to_str().unwrap(), None, None))
            .expect("registration succeeds");
        let entry = registry.resolve("demo").expect("demo registered");
        assert!(entry.has_subcommands());
        assert_eq!(entry.subcommands.len(), 3);
        assert_eq!(entry.subcommands[0].name, "sub-one");
        assert!(entry.pin.is_some(), "the pin is recorded at registration");
        assert_eq!(entry.effective_tier(), "exec", "the tier defaults to exec");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_records_the_sha256_of_the_binary() {
        let dir = unique_dir("pin");
        // The known content and its sha256, computed independently of the
        // implementation under test.
        let script = write_script(&dir, "pinned", "echo pinned-fixture\n");
        let registry = register(&config_with("pinned", script.to_str().unwrap(), None, None))
            .expect("registration succeeds");
        let entry = registry.resolve("pinned").expect("pinned registered");
        assert_eq!(
            entry.pin.as_deref(),
            Some("6ba4f0fd0b2e2045b502220d4d171c728a7a3ecf9845634360d7cf98deb40308"),
            "the pin is the sha256 of the resolved binary"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_honors_the_config_pin_verbatim() {
        let dir = unique_dir("pin-override");
        let script = write_script(&dir, "pinned", "echo pinned-fixture\n");
        let registry = register(&config_with(
            "pinned",
            script.to_str().unwrap(),
            None,
            Some("deadbeef"),
        ))
        .expect("registration succeeds");
        let entry = registry.resolve("pinned").expect("pinned registered");
        assert_eq!(
            entry.pin.as_deref(),
            Some("deadbeef"),
            "the config pin wins verbatim"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_rejects_builtin_name_collisions() {
        let dir = unique_dir("collision");
        let script = write_script(&dir, "demo", "echo hi\n");
        // A name equal to one of the nine builtins is never registered.
        let registry = register(&config_with("read", script.to_str().unwrap(), None, None))
            .expect("registration succeeds despite the rejection");
        assert!(
            registry.is_empty(),
            "the builtin-name entry is never registered"
        );
        // A non-colliding sibling still registers.
        let registry = register(&config_with("demo", script.to_str().unwrap(), None, None))
            .expect("registration succeeds");
        assert!(registry.resolve("demo").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_skips_missing_commands_without_failing() {
        let registry = register(&config_with(
            "ghost",
            "/nonexistent/nils-ghost-xyz",
            None,
            None,
        ))
        .expect("a missing command never fails the whole registration");
        assert!(registry.is_empty());
    }

    #[test]
    fn register_degrades_garbage_help_to_raw_argv() {
        let dir = unique_dir("garbage");
        // The script prints a non-help text for every invocation, so the
        // --help probe yields nothing parseable.
        let script = write_script(&dir, "weird", "echo 'wibble wobble'\n");
        let registry = register(&config_with("weird", script.to_str().unwrap(), None, None))
            .expect("registration succeeds");
        let entry = registry.resolve("weird").expect("weird registered");
        assert!(!entry.has_subcommands(), "the raw-argv fallback");
        assert!(entry.pin.is_some(), "the pin is still recorded");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_rejects_invalid_tier() {
        let dir = unique_dir("tier");
        let script = write_script(&dir, "demo", "echo hi\n");
        let mut config = config_with("demo", script.to_str().unwrap(), None, None);
        // Bypass the config parse validation on purpose: the registry only
        // ever holds validated tier values.
        config.cli.tools.get_mut("demo").unwrap().tier = Some("superuser".to_string());
        let registry = register(&config).expect("registration succeeds despite the rejection");
        assert!(registry.is_empty(), "the invalid-tier entry is rejected");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_carries_the_args_prefix_and_tier() {
        let dir = unique_dir("prefix");
        let script = write_script(&dir, "demo", "echo hi\n");
        let mut config = config_with("demo", script.to_str().unwrap(), Some("read"), None);
        config.cli.tools.get_mut("demo").unwrap().args = vec!["--verbose".to_string()];
        let registry = register(&config).expect("registration succeeds");
        let entry = registry.resolve("demo").expect("demo registered");
        assert_eq!(entry.args_prefix, vec!["--verbose".to_string()]);
        assert_eq!(entry.effective_tier(), "read");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The 5s --help timeout: a hanging probe kills the child and the
    /// entry degrades to raw-argv instead of blocking registration.
    #[test]
    fn register_degrades_a_hanging_help_to_raw_argv() {
        let dir = unique_dir("hang");
        let script = write_script(&dir, "hang", "sleep 30\n");
        let started = std::time::Instant::now();
        let registry = register(&config_with("hang", script.to_str().unwrap(), None, None))
            .expect("registration succeeds");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "the 5s timeout bounds the probe"
        );
        let entry = registry.resolve("hang").expect("hang registered");
        assert!(!entry.has_subcommands());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
