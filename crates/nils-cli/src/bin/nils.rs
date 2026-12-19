use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use futures::{SinkExt, StreamExt};
use nils_core::config::{config_path, default_config_text, state_dir};
use nils_core::{ApprovalMode, NilsAgent, NilsConfig, NilsStore};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;

/// Initializes the process-wide sandbox runtime from the loaded config
/// (D22, 0005 section 5.4). Best-effort: an unreadable config falls back to
/// the defaults (enabled + host network); the subcommand that needs the
/// config surfaces the real error before anything spawns.
fn init_sandbox_runtime(config: Option<&NilsConfig>) {
    match config {
        Some(config) => nils_sandbox::SandboxRuntime::try_init(&config.sandbox),
        None => nils_sandbox::SandboxRuntime::try_init(&nils_sandbox::SandboxConfig::default()),
    };
}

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
    /// Call a broker tool over the daemon
    Tool {
        /// The tool name: one of the nine builtins, or a discovered CLI
        /// tool from [cli.tools.*]
        name: String,
        /// Subcommand path and raw argv for a discovered CLI tool: the
        /// tokens after the tool name, passed through to the resolved
        /// command (e.g. `nils tool git status --short`)
        subcommand: Vec<String>,
        /// The tool arguments: a JSON object for the builtin tools, or a
        /// JSON array of strings passed as raw argv for a discovered CLI
        /// tool (e.g. `--args '["status", "--short"]'`); the two forms
        /// combine for CLI tools (trailing tokens first)
        #[arg(long)]
        args: Option<String>,
        /// Attach the call to a session (defaults to NILS_SESSION_ID)
        #[arg(long)]
        session: Option<String>,
        /// The workspace for an ephemeral call
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Print the full outcome as JSON
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    // Initialize the sandbox runtime once per process, before anything
    // spawns (idempotent). `Run` is excluded: it may carry an explicit
    // `--config` whose `[sandbox]` section differs from the default one, and
    // the first init wins - `run` initializes with the config it loaded.
    if !matches!(cli.command, Some(Command::Run { .. })) {
        let config = NilsConfig::load(None).ok();
        init_sandbox_runtime(config.as_ref());
    }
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
        Some(Command::Sessions { action, id }) => sessions(&action, id).await?,
        Some(Command::Config { action }) => config_command(&action)?,
        Some(Command::Doctor) => doctor()?,
        Some(Command::Tool {
            name,
            subcommand,
            args,
            session,
            workspace,
            json,
        }) => {
            let code = tool_command(&name, subcommand, args, session, workspace, json).await;
            std::process::exit(code);
        }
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
    init_sandbox_runtime(Some(&config));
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
    // The /proc/exec launch policy (D24): daemonless `nils run` builds
    // sessions in-process, so the policy is installed here with the same
    // config the agent uses. The broker's approval channel stays closed
    // in this path (NoApprovalChannel), so an Ask launch denies with a
    // next-step (D21's last resort). First init wins.
    nils_core::exec::init_exec_policy(
        config.approval.mode,
        config.approval.matrix.clone(),
        Arc::new(nils_core::NoApprovalChannel),
    );
    let workspace = workspace.unwrap_or(std::env::current_dir()?);
    let agent = NilsAgent::from_config(&config, None, None)?;
    let session = agent.create_session(workspace, Some(prompt.chars().take(80).collect()))?;
    let cancel = CancellationToken::new();
    let result = agent.prompt(&session.id, &prompt, cancel).await?;
    println!("{}", result.text);
    eprintln!("session: {}", result.session_id);
    Ok(())
}
async fn sessions(action: &str, id: Option<String>) -> Result<()> {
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
            match delete_via_daemon(&id).await {
                Ok(()) => println!("deleted {id}"),
                Err(error) => match nils_acp::daemon::read() {
                    Some(info) if nils_acp::daemon::alive(&info) => {
                        anyhow::bail!(
                            "the daemon rejected the delete: {error:#}; inspect `nils daemon status`"
                        );
                    }
                    _ => {
                        store.delete(&id)?;
                        println!("deleted {id}");
                        eprintln!(
                            "note: the daemon is not running; live mounts (if any) are swept on the next daemon start"
                        );
                    }
                },
            }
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
    // Sandbox state (D22, 0005 section 5.4): probe from the configured
    // section; the runtime is process-wide, so this is what the spawn paths
    // in this process would use.
    init_sandbox_runtime(config.as_ref());
    if let Some(runtime) = nils_sandbox::SandboxRuntime::get() {
        println!(
            "sandbox  : enabled {}",
            if runtime.enabled() { "true" } else { "false" }
        );
        match runtime.landlock_abi() {
            Some(abi) => println!("landlock : ABI {abi}"),
            None => println!(
                "landlock : UNSANDBOXED ({})",
                runtime
                    .unsandboxed_reason()
                    .unwrap_or_else(|| "unknown reason".to_string())
            ),
        }
        match (runtime.seccomp_available(), runtime.seccomp_reason()) {
            (true, _) => println!("seccomp  : installed"),
            (false, Some(reason)) => println!("seccomp  : unavailable ({reason})"),
            (false, None) => println!("seccomp  : unavailable"),
        }
        println!("network  : {}", runtime.network().as_str());
    }
    // MCP stdio children are contained like every other agent-spawned
    // child (D22, 0005 section 5.5); servers explicitly opted out via
    // [mcp.servers.<name>] unsandboxed = true are listed here.
    match &config {
        Some(config) => {
            let opted_out: Vec<&String> = config
                .mcp
                .servers
                .iter()
                .filter(|(_, server)| server.unsandboxed)
                .map(|(name, _)| name)
                .collect();
            if opted_out.is_empty() {
                println!("mcp stdio   : all servers sandboxed (default)");
            } else {
                println!(
                    "mcp stdio   : UNSANDBOXED: {}",
                    opted_out
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        None => println!("mcp stdio   : unknown (config unreadable)"),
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

/// The nils tool subcommand (D20): one broker call over the daemon.
///
/// Exit codes: 0 ok, 1 tool error, 2 denied, 3 daemon/config/connection
/// error. Errors go to stderr with a next step where known (0002 rule 7).
async fn tool_command(
    name: &str,
    subcommand: Vec<String>,
    args: Option<String>,
    session: Option<String>,
    workspace: Option<PathBuf>,
    json_output: bool,
) -> i32 {
    // The sandbox runtime is process-wide (D22); the init keeps every
    // entry point consistent (idempotent - the first init wins). The
    // subcommand surface below comes from the daemon (D23).
    let config = NilsConfig::load(None).ok();
    init_sandbox_runtime(config.as_ref());

    // The daemon owns the tool table (D23): fetch it, then decide how to
    // shape the call. There is exactly one registry in play (the
    // daemon's); a locally-kept copy could disagree with it.
    let info = match nils_acp::daemon::read() {
        Some(info) if nils_acp::daemon::alive(&info) => info,
        _ => match nils_acp::daemon::ensure() {
            Ok(info) => info,
            Err(error) => {
                eprintln!("nils tool: daemon unavailable: {error}");
                eprintln!("next: start it with `nils daemon start`");
                return 3;
            }
        },
    };
    let mut socket = match tokio_tungstenite::connect_async(info.url()).await {
        Ok((socket, _)) => socket,
        Err(error) => {
            eprintln!(
                "nils tool: cannot connect to the daemon at {}: {error}",
                info.url()
            );
            eprintln!("next: check `nils daemon status`");
            return 3;
        }
    };
    let tool_list =
        match rpc_once_on(&mut socket, "nils-tool-list", "nils/tool/list", json!({})).await {
            Ok(value) => value,
            Err(error) => {
                eprintln!("nils tool: cannot reach the daemon's tool list: {error:#}");
                eprintln!("next: check `nils daemon status`");
                return 3;
            }
        };
    if let Some(error) = tool_list.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        eprintln!("nils tool: the daemon rejected nils/tool/list: {message}");
        eprintln!("next: check `nils daemon status`");
        return 3;
    }
    let daemon_tools = parse_tool_list(tool_list.get("result").unwrap_or(&Value::Null));
    let entry = daemon_tools
        .iter()
        .find(|tool| tool.name == name && tool.source == "cli");
    // The raw argv for a discovered CLI tool (D23, 0005 section 6): the
    // trailing tokens plus the --args JSON array form (both documented
    // in the subcommand help). Builtin (or daemon-unknown) tools keep
    // the --args JSON object form.
    let (argv, args_value) = match entry {
        Some(_) => {
            let mut raw_argv = subcommand.clone();
            if let Some(raw) = &args {
                match serde_json::from_str::<Value>(raw) {
                    Ok(Value::Array(items)) => {
                        for item in &items {
                            let Some(text) = item.as_str() else {
                                eprintln!(
                                    "nils tool: --args array items must be strings for CLI tools"
                                );
                                eprintln!(
                                    "next: pass raw argv as a JSON array of strings, or as trailing tokens after the tool name"
                                );
                                return 3;
                            };
                            raw_argv.push(text.to_string());
                        }
                    }
                    Ok(_) => {
                        eprintln!(
                            "nils tool: {name} is a discovered CLI tool; --args must be a JSON array of strings (raw argv)"
                        );
                        eprintln!(
                            "next: pass raw argv as a JSON array of strings, or as trailing tokens after the tool name"
                        );
                        return 3;
                    }
                    Err(error) => {
                        eprintln!("nils tool: invalid --args JSON: {error}");
                        eprintln!(
                            "next: pass raw argv as a JSON array of strings, or as trailing tokens after the tool name"
                        );
                        return 3;
                    }
                }
            }
            // The subcommand surface: a subcommand-bearing tool needs a
            // subcommand (the first argv element), and an unknown one is
            // a next-step error (0002 rule 7).
            if let Some(entry) = &entry
                && !entry.subcommands.is_empty()
            {
                match raw_argv.first() {
                    None => {
                        eprintln!("nils tool: {name} takes a subcommand; none given");
                        print_subcommand_next_step(entry);
                        return 3;
                    }
                    Some(first) => {
                        if !entry.subcommands.iter().any(|sub| sub == first) {
                            eprintln!("nils tool: {name} has no subcommand {first:?}");
                            print_subcommand_next_step(entry);
                            return 3;
                        }
                    }
                }
            }
            (Some(raw_argv), json!({}))
        }
        None => {
            // Builtin (or locally unknown) tool: the trailing-token
            // surface is builtin-free; --args stays the JSON object.
            if !subcommand.is_empty() {
                eprintln!(
                    "nils tool: subcommand passing is only for discovered CLI tools ([cli.tools.*])"
                );
                eprintln!("next: pass tool arguments as a JSON object with --args");
                return 3;
            }
            let args_value: Value = match args {
                Some(raw) => match serde_json::from_str::<Value>(&raw) {
                    Ok(value) if value.is_object() => value,
                    Ok(_) => {
                        eprintln!("nils tool: --args must be a JSON object");
                        eprintln!("next: pass the tool arguments as a JSON object with --args");
                        return 3;
                    }
                    Err(error) => {
                        eprintln!("nils tool: invalid --args JSON: {error}");
                        eprintln!("next: pass the tool arguments as a JSON object with --args");
                        return 3;
                    }
                },
                None => json!({}),
            };
            (None, args_value)
        }
    };
    // The session comes from --session or the shell-injected environment.
    let session = session.or_else(|| std::env::var("NILS_SESSION_ID").ok());
    // The recursion depth comes from the shell-injected environment.
    let depth = std::env::var("NILS_BROKER_DEPTH")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    let tty = std::io::stdin().is_terminal();
    let cwd = std::env::current_dir().ok();
    let pid = Some(std::process::id());
    let ppid = current_ppid();

    // The protocol does not require initialize before nils/tool/* (additive,
    // consistent with the existing nils/* extensions), so the call goes
    // straight out.
    let request_id = "nils-tool-call";
    let mut request = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "nils/tool/call",
        "params": {
            "tool": name,
            "args": args_value,
            "session": session,
            "workspace": workspace.map(|path| path.to_string_lossy().to_string()),
            "depth": depth,
            "tty": tty,
            "cwd": cwd.as_ref().map(|path| path.to_string_lossy().to_string()),
            "pid": pid,
            "ppid": ppid,
        }
    });
    // The raw argv rides along only for discovered CLI tools (D23): the
    // wire shape of builtin calls stays byte-identical.
    if let Some(argv) = &argv {
        request["params"]["argv"] = json!(argv);
    }
    if socket
        .send(WsMessage::Text(request.to_string().into()))
        .await
        .is_err()
    {
        eprintln!("nils tool: the daemon closed the connection");
        eprintln!("next: check `nils daemon status`");
        return 3;
    }
    loop {
        let message = match socket.next().await {
            Some(Ok(message)) => message,
            Some(Err(error)) => {
                eprintln!("nils tool: daemon connection error: {error}");
                eprintln!("next: check `nils daemon status`");
                return 3;
            }
            None => {
                eprintln!("nils tool: the daemon closed the connection before answering");
                eprintln!("next: check `nils daemon status`");
                return 3;
            }
        };
        let text = match message {
            WsMessage::Text(text) => text,
            // Ping/Pong/Close/Binary carry no JSON-RPC payload for us.
            _ => continue,
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if value.get("id").and_then(Value::as_str) == Some(request_id) {
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                eprintln!("nils tool: daemon error: {message}");
                return 3;
            }
            let Some(result) = value.get("result") else {
                eprintln!("nils tool: the daemon sent no result");
                return 3;
            };
            return finish_tool_outcome(result, json_output);
        }
        if value.get("method").and_then(Value::as_str) == Some("nils/tool/approval")
            && let Err(error) = answer_approval(value.get("params"), &mut socket).await
        {
            eprintln!("nils tool: {error}");
            return 3;
        }
        // Any other notification is ignored.
    }
}

/// Parses the `nils/tool/list` result.
struct DaemonCliEntry {
    name: String,
    source: String,
    #[allow(dead_code)]
    tier: String,
    subcommands: Vec<String>,
}

fn parse_tool_list(result: &Value) -> Vec<DaemonCliEntry> {
    result
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .map(|tool| DaemonCliEntry {
                    name: tool
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    source: tool
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("builtin")
                        .to_string(),
                    tier: tool
                        .get("tier")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    subcommands: tool
                        .get("subcommands")
                        .and_then(Value::as_array)
                        .map(|subs| {
                            subs.iter()
                                .filter_map(|sub| sub.get("name").and_then(Value::as_str))
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Sends one request on an established daemon connection and waits for the
/// response with the same id; notifications are ignored.
async fn rpc_once_on<S>(
    socket: &mut S,
    request_id: &str,
    method: &str,
    params: Value,
) -> Result<Value>
where
    S: futures::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error>
        + futures::Stream<
            Item = std::result::Result<WsMessage, tokio_tungstenite::tungstenite::Error>,
        > + Unpin,
{
    let request = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": method,
        "params": params,
    });
    socket
        .send(WsMessage::Text(request.to_string().into()))
        .await
        .with_context(|| "cannot send to the daemon")?;
    loop {
        match socket.next().await {
            Some(Ok(message)) => {
                let WsMessage::Text(text) = message else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if value.get("id").and_then(Value::as_str) == Some(request_id) {
                    return Ok(value);
                }
            }
            Some(Err(error)) => anyhow::bail!("daemon connection error: {error}"),
            None => anyhow::bail!("the daemon closed the connection"),
        }
    }
}

/// Deletes a session through the daemon so the live namespace mount (if
/// any) is unmounted by the daemon's own registry (D18).
async fn delete_via_daemon(id: &str) -> Result<()> {
    let info = nils_acp::daemon::read()
        .filter(nils_acp::daemon::alive)
        .context("daemon not running")?;
    let (mut socket, _) = tokio_tungstenite::connect_async(info.url())
        .await
        .with_context(|| format!("cannot connect to the daemon at {}", info.url()))?;
    let response = rpc_once_on(
        &mut socket,
        &format!("nils-sessions-delete-{id}"),
        "nils/sessions/delete",
        json!({ "id": id }),
    )
    .await?;
    if let Some(error) = response.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        anyhow::bail!("the daemon rejected the delete: {message}");
    }
    Ok(())
}

/// The next-step (0002 rule 7) listing the tool's known subcommands.
fn print_subcommand_next_step(entry: &DaemonCliEntry) {
    let known = entry.subcommands.join(", ");
    eprintln!("next: known subcommands: {known}");
}

/// Answers one nils/tool/approval question (D21): prompts on a terminal,
/// rejects otherwise, then sends nils/tool/approval_response.
async fn answer_approval<S>(params: Option<&Value>, socket: &mut S) -> anyhow::Result<()>
where
    S: futures::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let request_id = params
        .and_then(|params| params.get("request_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let tool = params
        .and_then(|params| params.get("tool"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let decision = if std::io::stdin().is_terminal() {
        eprintln!("nils broker approval: tool {tool}");
        if let Some(args) = params
            .and_then(|params| params.get("args_pretty"))
            .and_then(Value::as_str)
        {
            eprintln!("args:");
            eprintln!("{args}");
        }
        if let Some(prompt) = params
            .and_then(|params| params.get("prompt"))
            .and_then(Value::as_str)
        {
            eprintln!("{prompt}");
        }
        eprint!("Allow? [y]once [a]lways [n]eny: ");
        let line = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            line
        })
        .await
        .unwrap_or_default();
        match line.trim() {
            "y" => "allow_once",
            "a" => "always_allow",
            _ => "reject_once",
        }
    } else {
        // A non-terminal caller cannot answer: reject (the broker denies
        // with a next-step).
        "reject_once"
    };
    let response = json!({
        "jsonrpc": "2.0",
        "method": "nils/tool/approval_response",
        "params": { "request_id": request_id, "decision": decision }
    });
    socket
        .send(WsMessage::Text(response.to_string().into()))
        .await?;
    Ok(())
}

/// Prints the outcome and maps it to the exit-code contract: 0 ok, 1 tool
/// error, 2 denied.
fn finish_tool_outcome(result: &Value, json_output: bool) -> i32 {
    use std::io::Write;
    let status = result
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let content = result
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if json_output {
        println!(
            "{}",
            serde_json::to_string(result).unwrap_or_else(|_| content.to_string())
        );
    } else {
        match status {
            "ok" => {
                if !content.is_empty() {
                    print!("{content}");
                    if !content.ends_with('\n') {
                        println!();
                    }
                    let _ = std::io::stdout().flush();
                }
            }
            // Tool errors and denials go to stderr so stdout stays clean.
            _ => eprintln!("{content}"),
        }
    }
    match status {
        "ok" => 0,
        "denied" => 2,
        _ => 1,
    }
}

/// The caller's parent process id, from /proc on Linux (audited with the
/// call).
fn current_ppid() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(value) = line.strip_prefix("PPid:") {
                return value.trim().parse().ok();
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
