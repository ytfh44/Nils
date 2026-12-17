use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "nils", version, about = "Nils coding agent harness")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run one prompt without the TUI
    Run { prompt: Option<String> },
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

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => println!("nils {} (bootstrap; TUI not wired yet)", nils_cli::VERSION),
        Some(Command::Run { prompt }) => {
            println!("nils run is not wired yet (prompt: {prompt:?})");
        }
        Some(Command::Acp) => println!("nils acp is not wired yet"),
        Some(Command::Daemon { action }) => {
            println!("nils daemon {action} is not wired yet");
        }
        Some(Command::Sessions { action }) => {
            println!("nils sessions {action} is not wired yet");
        }
        Some(Command::Config { action }) => {
            println!("nils config {action} is not wired yet");
        }
        Some(Command::Doctor) => println!("nils doctor is not wired yet"),
    }
    Ok(())
}
