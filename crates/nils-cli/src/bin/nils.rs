use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use nils_core::config::{config_path, default_config_text, state_dir};
use nils_core::{ApprovalMode, NilsAgent, NilsConfig, NilsStore};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(name = "nils", version, about = "Nils coding agent harness")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run one prompt without the TUI
    Run {
        prompt: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, value_parser = ["ask", "auto"])]
        mode: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Speak ACP over stdio (editor mode)
    Acp,
    /// Manage the daemon: start, stop, or status
    Daemon {
        #[arg(default_value = "status")]
        action: String,
    },
    /// List, show, or delete sessions
    Sessions {
        #[arg(default_value = "list")]
        action: String,
        id: Option<String>,
    },
    /// Inspect or initialize configuration
    Config {
        #[arg(default_value = "show")]
        action: String,
    },
    /// Check the local setup
    Doctor,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => {
            if std::io::stdin().is_terminal() {
                nils_tui::run().await?;
            } else {
                let info = nils_acp::daemon::ensure()?;
                println!("nils daemon: {}", info.url());
            }
        }
        Some(Command::Run {
            prompt,
            provider,
            model,
            mode,
            workspace,
            config,
        }) => run(prompt, provider, model, mode, workspace, config).await?,
        Some(Command::Acp) => {
            let config = NilsConfig::load(None)?;
            let agent = NilsAgent::from_config(&config, None, None)?;
            nils_acp::serve_stdio(Arc::new(agent)).await?;
        }
        Some(Command::Daemon { action }) => match action.as_str() {
            "start" => {
                let info = nils_acp::daemon::ensure()?;
                println!("{}", info.url());
            }
            "status" => match nils_acp::daemon::read() {
                Some(info) if nils_acp::daemon::alive(&info) => {
                    println!("running pid={} {}", info.pid, info.url());
                }
                _ => println!("not running"),
            },
            "stop" => {
                nils_acp::daemon::stop()?;
                println!("stopped");
            }
            other => anyhow::bail!("unknown daemon action {other}"),
        },
        Some(Command::Sessions { action, id }) => sessions(&action, id)?,
        Some(Command::Config { action }) => config_command(&action)?,
        Some(Command::Doctor) => doctor()?,
    }
    Ok(())
}

async fn run(
    prompt: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    mode: Option<String>,
    workspace: Option<PathBuf>,
    config_path: Option<PathBuf>,
) -> Result<()> {
    let prompt = prompt.unwrap_or_default();
    anyhow::ensure!(!prompt.trim().is_empty(), "nils run requires a prompt");
    let mut config = NilsConfig::load(config_path.as_deref())?;
    if let Some(provider) = provider {
        config.provider = provider;
    }
    if let Some(model) = model {
        config.model = model;
    }
    if let Some(mode) = mode {
        config.approval.mode = match mode.as_str() {
            "auto" => ApprovalMode::Auto,
            "ask" => ApprovalMode::Ask,
            other => anyhow::bail!("unknown mode {other}"),
        };
    }
    let workspace = workspace.unwrap_or(std::env::current_dir()?);
    let agent = NilsAgent::from_config(&config, None, None)?;
    let session = agent.create_session(workspace, Some(prompt.chars().take(80).collect()))?;
    let cancel = CancellationToken::new();
    let result = agent.prompt(&session.id, &prompt, cancel).await?;
    println!("{}", result.text);
    eprintln!("session: {}", result.session_id);
    Ok(())
}
fn sessions(action: &str, id: Option<String>) -> Result<()> {
    let store = NilsStore::new(state_dir());
    match action {
        "list" => {
            let list = store.list()?;
            if list.is_empty() {
                println!("no sessions");
            }
            for info in list {
                println!(
                    "{}\t{}\t{}\t{}",
                    info.id,
                    info.created_at,
                    info.title.unwrap_or_default(),
                    info.workspace.display()
                );
            }
        }
        "show" => {
            let id = id.context("nils sessions show requires an id")?;
            let path = state_dir().join("sessions").join(&id).join("meta.json");
            println!("{}", std::fs::read_to_string(&path)?);
        }
        "delete" => {
            let id = id.context("nils sessions delete requires an id")?;
            store.delete(&id)?;
            println!("deleted {id}");
        }
        other => anyhow::bail!("unknown sessions action {other}"),
    }
    Ok(())
}

fn config_command(action: &str) -> Result<()> {
    let path = config_path();
    match action {
        "init" => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if path.exists() {
                println!("config already exists: {}", path.display());
            } else {
                std::fs::write(&path, default_config_text())?;
                println!("wrote {}", path.display());
            }
        }
        "show" => {
            if path.exists() {
                print!("{}", std::fs::read_to_string(&path)?);
            } else {
                print!("{}", default_config_text());
            }
        }
        "path" => println!("{}", path.display()),
        other => anyhow::bail!("unknown config action {other}"),
    }
    Ok(())
}

fn doctor() -> Result<()> {
    println!("nils doctor");
    let config = NilsConfig::load(None).ok();
    println!("config   : {}", config_path().display());
    println!("state    : {}", state_dir().display());
    if let Some(config) = &config {
        println!("provider : {}", config.provider);
        println!("model    : {}", config.model);
        let key_env = match config.provider.as_str() {
            "openai" => Some("OPENAI_API_KEY"),
            "anthropic" => Some("ANTHROPIC_API_KEY"),
            _ => None,
        };
        if let Some(key_env) = key_env {
            println!(
                "key      : {} ({})",
                key_env,
                if std::env::var_os(key_env).is_some() {
                    "set"
                } else {
                    "missing"
                }
            );
        }
    }
    let fuse_available = std::path::Path::new("/dev/fuse").exists();
    println!(
        "fuse     : {}",
        if fuse_available {
            "available"
        } else {
            "missing (degraded tool-level VFS)"
        }
    );
    let fusermount_available = std::process::Command::new("fusermount3")
        .arg("--version")
        .output()
        .is_ok();
    println!(
        "fusermount: {}",
        if fusermount_available {
            "available"
        } else {
            "missing"
        }
    );
    // Namespace mode (D10/D18): the doctor probes the environment rather
    // than a live session, so the mode is what a new session would resolve.
    let (mode, degraded) = if fuse_available && fusermount_available {
        ("fuse", None)
    } else if !fuse_available {
        ("vfs", Some("/dev/fuse missing"))
    } else {
        ("vfs", Some("fusermount3 missing"))
    };
    println!("mode     : {mode}");
    if let Some(reason) = degraded {
        println!("degraded : {reason}");
    }
    println!(
        "git      : {}",
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_else(|_| "missing".to_string())
    );
    match nils_acp::daemon::read() {
        Some(info) if nils_acp::daemon::alive(&info) => {
            println!("daemon   : running pid={} {}", info.pid, info.url());
        }
        _ => println!("daemon   : not running"),
    }
    Ok(())
}
