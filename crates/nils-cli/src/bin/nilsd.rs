use std::sync::Arc;

use anyhow::{Context, Result};
use nils_acp::daemon::{self, DaemonInfo};
use nils_core::config::state_dir;
use nils_core::namespace::sweep_stale;
use nils_core::{NilsAgent, NilsConfig};

#[tokio::main]
async fn main() -> Result<()> {
    // The daemon logs to stderr, which the spawning shell redirects to
    // nilsd.log (nils_acp::daemon::spawn). Default to info; override with
    // RUST_LOG.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    let config = NilsConfig::load(None)?;
    // Initialize the process-wide sandbox runtime before anything spawns
    // (D22, 0005 section 5.4): every agent-spawned child this daemon starts
    // is then contained; the daemon itself stays unsandboxed (it is the
    // enforcer, 0005 section 5.3).
    nils_sandbox::SandboxRuntime::try_init(&config.sandbox);
    for (name, server) in &config.mcp.servers {
        if server.unsandboxed {
            tracing::warn!(
                server = %name,
                "MCP server runs UNSANDBOXED (unsandboxed = true in [mcp.servers])"
            );
        }
    }
    // Discovered CLI tools (D23, 0005 section 6): register the
    // [cli.tools.*] entries and install the process-wide registry. Best-
    // effort: a failure warns and never blocks serving - the builtin
    // tools are unaffected.
    match nils_tools::register(&config) {
        Ok(registry) => {
            nils_core::cli_registry::set_registry(registry);
        }
        Err(error) => {
            eprintln!("nilsd: cli tool registration failed: {error}");
        }
    }
    // One daemon per user (D5): a nils mount present at a fresh start
    // belongs to a dead previous daemon, so sweep it before serving (D18).
    sweep_stale(&state_dir());
    let agent = Arc::new(NilsAgent::from_config(&config, None, None)?);
    let token = std::env::var("NILS_TOKEN").unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(nils_acp::ws::serve_ws(agent, token.clone(), ready_tx));
    let address = ready_rx.await.context("nilsd failed to bind")?;
    let info = DaemonInfo {
        pid: std::process::id(),
        port: address.port(),
        token,
        started_at: chrono::Utc::now().to_rfc3339(),
    };
    daemon::write(&info)?;
    println!("{}", info.url());
    tokio::signal::ctrl_c().await?;
    server.abort();
    daemon::remove();
    Ok(())
}
