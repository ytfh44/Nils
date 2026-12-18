use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::de;
use serde::{Deserialize, Serialize};

// The `[sandbox]` section (D22, 0005 section 5.4): the type lives in
// nils-sandbox (the runtime consumes it); nils-core re-exports it so the
// config surface stays `nils_core::config::SandboxConfig`.
pub use nils_sandbox::{SandboxConfig, SandboxNetwork};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    #[default]
    Ask,
    Auto,
}

/// Decision applied to a single approval tier (read / write / exec).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalTier {
    #[default]
    Ask,
    Allow,
    Deny,
}

pub type ApprovalLevel = ApprovalTier;
pub type ApprovalAction = ApprovalTier;
pub type ApprovalDecision = ApprovalTier;
pub type TierDecision = ApprovalTier;

/// Per-tier approval matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalMatrix {
    pub read: ApprovalTier,
    pub write: ApprovalTier,
    pub exec: ApprovalTier,
}

impl Default for ApprovalMatrix {
    fn default() -> Self {
        Self {
            read: ApprovalTier::Allow,
            write: ApprovalTier::Ask,
            exec: ApprovalTier::Ask,
        }
    }
}

pub type ApprovalTiers = ApprovalMatrix;
pub type ApprovalPermissions = ApprovalMatrix;
pub type TierMatrix = ApprovalMatrix;
pub type ApprovalLevels = ApprovalMatrix;
pub type PermissionMatrix = ApprovalMatrix;
pub type ApprovalPolicy = ApprovalMatrix;
pub type ApprovalPolicyMatrix = ApprovalMatrix;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NilsConfig {
    pub provider: String,
    pub model: String,
    pub approval: ApprovalConfig,
    pub providers: HashMap<String, ProviderConfig>,
    pub mcp: McpConfig,
    pub ui: UiConfig,
    /// The `[sandbox]` section (D22): containment for agent-spawned
    /// children. Absent config means enabled + host network (strictly
    /// additive: a config written before the section existed keeps working).
    pub sandbox: SandboxConfig,
    /// The `[cli]` section (D23, 0005 section 6): discovered CLI tools
    /// under `[cli.tools.<name>]` the daemon registers as broker tools.
    /// Absent config means no discovered tools (strictly additive).
    #[serde(default)]
    pub cli: CliConfig,
}

impl Default for NilsConfig {
    fn default() -> Self {
        Self {
            provider: "openai".to_string(),
            model: "gpt-6.1-sol".to_string(),
            approval: ApprovalConfig::default(),
            providers: HashMap::new(),
            mcp: McpConfig::default(),
            ui: UiConfig::default(),
            sandbox: SandboxConfig::default(),
            cli: CliConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(default)]
pub struct ApprovalConfig {
    pub mode: ApprovalMode,
    #[serde(default)]
    pub matrix: ApprovalMatrix,
    #[serde(default, skip_serializing)]
    pub tiers: ApprovalMatrix,
    #[serde(default, skip_serializing)]
    pub permissions: ApprovalMatrix,
    #[serde(default, skip_serializing)]
    pub levels: ApprovalMatrix,
    #[serde(default, skip_serializing)]
    pub policy: ApprovalMatrix,
    #[serde(default, skip_serializing)]
    pub read: ApprovalTier,
    #[serde(default, skip_serializing)]
    pub write: ApprovalTier,
    #[serde(default, skip_serializing)]
    pub exec: ApprovalTier,
}

impl Default for ApprovalConfig {
    fn default() -> Self {
        let matrix = ApprovalMatrix::default();
        Self {
            mode: ApprovalMode::default(),
            matrix: matrix.clone(),
            tiers: matrix.clone(),
            permissions: matrix.clone(),
            levels: matrix.clone(),
            policy: matrix.clone(),
            read: matrix.read,
            write: matrix.write,
            exec: matrix.exec,
        }
    }
}

impl<'de> Deserialize<'de> for ApprovalConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        #[derive(Deserialize, Default)]
        struct Raw {
            #[serde(default)]
            mode: Option<ApprovalMode>,
            #[serde(default)]
            matrix: Option<ApprovalMatrix>,
            #[serde(default)]
            tiers: Option<ApprovalMatrix>,
            #[serde(default)]
            permissions: Option<ApprovalMatrix>,
            #[serde(default)]
            levels: Option<ApprovalMatrix>,
            #[serde(default)]
            policy: Option<ApprovalMatrix>,
            #[serde(default)]
            read: Option<ApprovalTier>,
            #[serde(default)]
            write: Option<ApprovalTier>,
            #[serde(default)]
            exec: Option<ApprovalTier>,
        }

        let raw = Raw::deserialize(deserializer)?;
        let mut matrix = raw
            .matrix
            .or(raw.tiers)
            .or(raw.permissions)
            .or(raw.levels)
            .or(raw.policy)
            .unwrap_or_default();
        if let Some(value) = raw.read {
            matrix.read = value;
        }
        if let Some(value) = raw.write {
            matrix.write = value;
        }
        if let Some(value) = raw.exec {
            matrix.exec = value;
        }
        Ok(Self {
            mode: raw.mode.unwrap_or_default(),
            matrix: matrix.clone(),
            tiers: matrix.clone(),
            permissions: matrix.clone(),
            levels: matrix.clone(),
            policy: matrix.clone(),
            read: matrix.read,
            write: matrix.write,
            exec: matrix.exec,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub servers: HashMap<String, nils_vfs::McpServerConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub theme: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub api_key_env: Option<String>,
    pub base_url: Option<String>,
}

/// The `[cli]` config section (D23, 0005 section 6): the discovered CLI
/// tools under `[cli.tools.<name>]`. The section struct follows the
/// [`SandboxConfig`] pattern: an intermediate struct keeps the nested
/// `tools` table of the authoritative TOML surface parseable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CliConfig {
    /// The `[cli.tools.<name>]` entries, keyed by tool name.
    pub tools: HashMap<String, CliToolConfig>,
}

/// One `[cli.tools.<name>]` entry (D23, 0005 section 6): a discovered CLI
/// tool the daemon registers as a broker tool.
///
/// The tier is validated at parse time: only "read", "write", and "exec"
/// are accepted, and anything else is a parse error with a clear message
/// (the same hand-written deserializer pattern [`ApprovalConfig`] uses).
#[derive(Debug, Clone, Serialize)]
pub struct CliToolConfig {
    /// The command to resolve: an absolute path or a PATH name.
    pub command: String,
    /// Arguments inserted before every invocation (e.g. global flags).
    #[serde(default)]
    pub args: Vec<String>,
    /// The approval tier override; absent means exec (the safe default).
    pub tier: Option<String>,
    /// The description override surfaced by help and `nils/tool/list`.
    pub description: Option<String>,
    /// The sha256 pin override; absent means the registration-time hash of
    /// the resolved binary is recorded instead (0005 section 6).
    pub pin: Option<String>,
}

impl<'de> Deserialize<'de> for CliToolConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            command: String,
            #[serde(default)]
            args: Vec<String>,
            #[serde(default)]
            tier: Option<String>,
            #[serde(default)]
            description: Option<String>,
            #[serde(default)]
            pin: Option<String>,
        }

        let raw = Raw::deserialize(deserializer)?;
        if let Some(tier) = &raw.tier
            && !matches!(tier.as_str(), "read" | "write" | "exec")
        {
            return Err(de::Error::custom(format!(
                "invalid cli tool tier {tier:?}: expected one of read, write, exec"
            )));
        }
        Ok(Self {
            command: raw.command,
            args: raw.args,
            tier: raw.tier,
            description: raw.description,
            pin: raw.pin,
        })
    }
}

impl NilsConfig {
    pub fn load(path: Option<&std::path::Path>) -> Result<Self> {
        let path = match path {
            Some(path) => path.to_path_buf(),
            None => config_path(),
        };
        let mut config = if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("read config {}", path.display()))?;
            toml::from_str(&raw).with_context(|| format!("parse config {}", path.display()))?
        } else {
            Self::default()
        };
        if let Ok(provider) = std::env::var("NILS_PROVIDER") {
            config.provider = provider;
        }
        if let Ok(model) = std::env::var("NILS_MODEL") {
            config.model = model;
        }
        if let Ok(mode) = std::env::var("NILS_MODE") {
            config.approval.mode = match mode.as_str() {
                "auto" => ApprovalMode::Auto,
                "ask" => ApprovalMode::Ask,
                other => anyhow::bail!("unknown NILS_MODE: {other}"),
            };
        }
        Ok(config)
    }

    pub fn provider_config(&self, name: &str) -> ProviderConfig {
        self.providers.get(name).cloned().unwrap_or_default()
    }
}

pub fn config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("NILS_CONFIG") {
        return PathBuf::from(path);
    }
    config_dir().join("config.toml")
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join("nils");
    }
    home_dir().join(".config").join("nils")
}

pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("NILS_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(dir).join("nils");
    }
    home_dir().join(".local").join("state").join("nils")
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_config_text() -> &'static str {
    concat!(
        "# Nils configuration\n",
        "provider = \"openai\"\n",
        "model = \"gpt-6.1-sol\"\n",
        "\n",
        "[approval]\n",
        "mode = \"ask\"\n",
        "\n",
        "[approval.matrix]\n",
        "read = \"allow\"\n",
        "write = \"ask\"\n",
        "exec = \"ask\"\n",
        "\n",
        "[providers.openai]\n",
        "api_key_env = \"OPENAI_API_KEY\"\n",
        "\n",
        "[providers.anthropic]\n",
        "api_key_env = \"ANTHROPIC_API_KEY\"\n",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mcp_servers() {
        let config: NilsConfig = toml::from_str(
            r#"
provider = "mock"
model = "mock"
[mcp.servers.demo]
command = "demo-server"
args = ["--stdio"]
"#,
        )
        .unwrap();
        assert_eq!(config.mcp.servers["demo"].command, "demo-server");
        assert_eq!(config.mcp.servers["demo"].args, ["--stdio"]);
    }

    #[test]
    fn absent_sandbox_section_defaults_to_enabled_host() {
        // Strictly additive: a config without [sandbox] parses, and the
        // sandbox is on with the host network (the v0 network behavior).
        let config: NilsConfig = toml::from_str(
            r#"
provider = "mock"
model = "mock"
"#,
        )
        .unwrap();
        assert!(config.sandbox.enabled);
        assert_eq!(config.sandbox.network, SandboxNetwork::Host);
        assert!(config.sandbox.writable_extra.is_empty());
        assert!(config.sandbox.read_extra.is_empty());
        assert!(config.sandbox.seccomp_deny_extra.is_empty());
    }

    #[test]
    fn full_sandbox_section_parses() {
        let config: NilsConfig = toml::from_str(
            r#"
provider = "mock"
model = "mock"

[sandbox]
enabled = false
network = "loopback"
writable_extra = ["/var/tmp/nils"]
read_extra = ["/srv/data"]
seccomp_deny_extra = ["ptrace"]
"#,
        )
        .unwrap();
        assert!(!config.sandbox.enabled);
        assert_eq!(config.sandbox.network, SandboxNetwork::Loopback);
        assert_eq!(
            config.sandbox.writable_extra,
            vec![std::path::PathBuf::from("/var/tmp/nils")]
        );
        assert_eq!(
            config.sandbox.read_extra,
            vec![std::path::PathBuf::from("/srv/data")]
        );
        assert_eq!(
            config.sandbox.seccomp_deny_extra,
            vec!["ptrace".to_string()]
        );
    }

    #[test]
    fn partial_sandbox_section_keeps_field_defaults() {
        // A section with only `enabled = false`: the other fields keep their
        // serde defaults (host network, empty extras).
        let config: NilsConfig = toml::from_str(
            r#"
provider = "mock"
model = "mock"

[sandbox]
enabled = false
"#,
        )
        .unwrap();
        assert!(!config.sandbox.enabled);
        assert_eq!(config.sandbox.network, SandboxNetwork::Host);
    }

    #[test]
    fn absent_cli_tools_section_defaults_to_empty() {
        // Strictly additive: a config without [cli.tools.*] parses, and no
        // discovered tools exist (the builtin-only baseline).
        let config: NilsConfig = toml::from_str(
            r#"
provider = "mock"
model = "mock"
"#,
        )
        .unwrap();
        assert!(config.cli.tools.is_empty());
    }

    #[test]
    fn cli_tools_entry_parses() {
        let config: NilsConfig = toml::from_str(
            r#"
provider = "mock"
model = "mock"

[cli.tools.demo]
command = "demo"
args = ["--verbose"]
tier = "write"
description = "the demo tool"
pin = "abc123"

[cli.tools.minimal]
command = "/usr/bin/jq"
"#,
        )
        .unwrap();
        assert_eq!(config.cli.tools.len(), 2);
        let demo = &config.cli.tools["demo"];
        assert_eq!(demo.command, "demo");
        assert_eq!(demo.args, vec!["--verbose"]);
        assert_eq!(demo.tier.as_deref(), Some("write"));
        assert_eq!(demo.description.as_deref(), Some("the demo tool"));
        assert_eq!(demo.pin.as_deref(), Some("abc123"));
        // Every field except `command` is optional: the minimal entry keeps
        // its serde defaults.
        let minimal = &config.cli.tools["minimal"];
        assert_eq!(minimal.command, "/usr/bin/jq");
        assert!(minimal.args.is_empty());
        assert_eq!(minimal.tier, None);
        assert_eq!(minimal.description, None);
        assert_eq!(minimal.pin, None);
    }

    #[test]
    fn invalid_cli_tool_tier_is_a_parse_error() {
        let error = toml::from_str::<NilsConfig>(
            r#"
[cli.tools.demo]
command = "demo"
tier = "superuser"
"#,
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("invalid cli tool tier"),
            "the message names the problem: {message}"
        );
        assert!(
            message.contains("read, write, exec"),
            "the message names the accepted values: {message}"
        );
    }
}
