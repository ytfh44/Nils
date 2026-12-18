use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::de;
use serde::{Deserialize, Serialize};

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
}
