use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use nils_core::{ApprovalMode, NilsAgent, NilsConfig};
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
        Some(Command::Sessions { action }) => println!("nils sessions {action} is not wired yet"),
        Some(Command::Config { action }) => println!("nils config {action} is not wired yet"),
        Some(Command::Doctor) => println!("nils doctor is not wired yet"),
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
