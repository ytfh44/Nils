use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use oi_kit_agent::operation::Emitter;
use oi_kit_agent::tool::ToolProvider;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, ErrorData, JsonObject, Tool,
};
use serde_json::{Value, json};

use crate::jobs::SpawnSpec;
use crate::session::NilsSession;

use nils_sandbox::SandboxPolicy;

pub struct NilsToolProvider;

fn schema(value: Value) -> Arc<JsonObject> {
    Arc::new(
        value
            .as_object()
            .cloned()
            .expect("tool schema is an object"),
    )
}

fn tool(name: &'static str, description: &'static str, input: Value) -> Tool {
    Tool::new(name, description, schema(input))
}

fn definitions() -> Vec<Tool> {
    vec![
        tool(
            "read",
            "Read a UTF-8 text file from /work, /mem, /res or /help.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {"type": "integer", "minimum": 0},
                    "limit": {"type": "integer", "minimum": 1},
                    "selector": {"type": "string"}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        ),
        tool(
            "write",
            "Create or overwrite a file under /work or /mem.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        ),
        tool(
            "edit",
            "Replace an exact old_string with new_string in a file under /work or /mem.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string"},
                    "new_string": {"type": "string"},
                    "replace_all": {"type": "boolean"}
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        ),
        tool(
            "ls",
            "List a directory under /work, /mem, /res or /help.",
            json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "additionalProperties": false
            }),
        ),
        tool(
            "grep",
            "Search file contents with a regex under /work.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string"},
                    "include": {"type": "string"}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        ),
        tool(
            "glob",
            "Find files by glob under /work.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string"}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        ),
        tool(
            "shell",
            "Run a shell command in the workspace. Approval is required; the command's child is sandboxed (landlock + seccomp, D22) when the sandbox is enabled and available. Pass background=true to run it as a managed job readable at /proc/<id>.",
            json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout_secs": {"type": "integer", "minimum": 1},
                    "background": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true the command runs as a managed job readable at /proc/<id>."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        ),
        tool(
            "ns",
            "Show the session namespace: mode, generation, and every mount's spec.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        tool(
            "help",
            "Describe the available Nils tools and mounts.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
    ]
}

#[async_trait]
impl ToolProvider<NilsSession> for NilsToolProvider {
    async fn tools(&self, _session: &NilsSession) -> anyhow::Result<Vec<Tool>> {
        Ok(definitions())
    }

    async fn call(
        &self,
        session: &NilsSession,
        _request_id: &str,
        call: CallToolRequestParams,
        _emit: &Emitter,
    ) -> Result<CallToolResult, ErrorData> {
        let args = call.arguments.unwrap_or_default();
        let result = match call.name.as_ref() {
            "read" => read(session, &args).await,
            "write" => write(session, &args).await,
            "edit" => edit(session, &args).await,
            "ls" => ls(session, &args).await,
            "grep" => grep(session, &args).await,
            "glob" => glob(session, &args).await,
            "shell" => shell(session, &args).await,
            "ns" => Ok(ns(session)),
            "help" => Ok(help(session)),
            other => Err(ErrorData::invalid_params(
                format!("unknown tool {other}"),
                None,
            )),
        }?;
        Ok(CallToolResult::success(vec![ContentBlock::text(result)]))
    }
}

fn text_arg(args: &JsonObject, name: &str) -> Result<String, ErrorData> {
    args.get(name)
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| ErrorData::invalid_params(format!("missing string argument {name}"), None))
}

fn vfs_path(session: &NilsSession, raw: &str) -> Result<String, ErrorData> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "." {
        return Ok("/work".to_string());
    }
    if raw.starts_with('/') {
        let mount_points = session.mounts.mount_points();
        let known = mount_points
            .iter()
            .any(|point| raw == point || raw.starts_with(&format!("{}/", point)));
        if !known {
            return Err(ErrorData::invalid_params(
                format!(
                    "unknown mount: {raw}; use one of {}",
                    mount_points.join(", ")
                ),
                None,
            ));
        }
        return Ok(raw.to_string());
    }
    Ok(format!("/work/{}", raw.trim_start_matches("./")))
}

fn vfs_error(error: nils_vfs::VfsError) -> ErrorData {
    ErrorData::invalid_params(error.to_string(), None)
}

async fn read(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let path = vfs_path(session, &text_arg(args, "path")?)?;
    let result = session.mounts.read(&path).await.map_err(vfs_error)?;
    if result.bytes.len() > 1024 * 1024 {
        return Err(ErrorData::invalid_params(
            "file is larger than 1 MB; use grep or a range",
            None,
        ));
    }
    let text = String::from_utf8(result.bytes).map_err(|_| {
        ErrorData::invalid_params(
            "file is not valid UTF-8; binary reads are not supported yet",
            None,
        )
    })?;
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(2000) as usize;
    let selector_str = args
        .get("selector")
        .and_then(Value::as_str)
        .unwrap_or("raw");
    let selector = crate::selector::parse_selector(selector_str)
        .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
    let all_lines: Vec<&str> = text.lines().collect();
    let selected: Vec<&str> = match selector {
        crate::selector::Selector::Raw => all_lines,
        crate::selector::Selector::None => Vec::new(),
        crate::selector::Selector::Tail { n } => {
            let start = all_lines.len().saturating_sub(n);
            all_lines[start..].to_vec()
        }
        crate::selector::Selector::Lines { start, end } => {
            let start = start.unwrap_or(1);
            let end = end.unwrap_or(all_lines.len());
            if all_lines.is_empty() {
                Vec::new()
            } else {
                let start_idx = start.saturating_sub(1).min(all_lines.len());
                let end_idx = end.min(all_lines.len());
                if start_idx >= end_idx {
                    Vec::new()
                } else {
                    all_lines[start_idx..end_idx].to_vec()
                }
            }
        }
    };
    let body = selected
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(body)
}

async fn write(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let path = vfs_path(session, &text_arg(args, "path")?)?;
    let content = text_arg(args, "content")?;
    let spec = session.mounts.spec(&path);
    if !spec.is_read_write() {
        return Err(vfs_error(nils_vfs::VfsError::ReadOnly {
            path: path.clone(),
        }));
    }
    let result = session
        .mounts
        .write(&path, content.as_bytes())
        .await
        .map_err(vfs_error)?;
    Ok(format!("wrote {} bytes to {}", result.bytes, path))
}

async fn edit(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let path = vfs_path(session, &text_arg(args, "path")?)?;
    let old_string = text_arg(args, "old_string")?;
    let new_string = text_arg(args, "new_string")?;
    if old_string.is_empty() {
        return Err(ErrorData::invalid_params(
            "old_string must not be empty",
            None,
        ));
    }
    let spec = session.mounts.spec(&path);
    if !spec.is_read_write() {
        return Err(vfs_error(nils_vfs::VfsError::ReadOnly {
            path: path.clone(),
        }));
    }
    let result = session.mounts.read(&path).await.map_err(vfs_error)?;
    if result.bytes.len() > 1024 * 1024 {
        return Err(ErrorData::invalid_params(
            "file is larger than 1 MB; edit is not supported",
            None,
        ));
    }
    let content = String::from_utf8(result.bytes).map_err(|_| {
        ErrorData::invalid_params(
            "file is not valid UTF-8; edit is not supported for binary files",
            None,
        )
    })?;
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let occurrences = content.matches(&old_string).count();
    if occurrences == 0 {
        return Err(ErrorData::invalid_params(
            format!("old_string not found in {path}"),
            None,
        ));
    }
    if occurrences > 1 && !replace_all {
        return Err(ErrorData::invalid_params(
            format!(
                "old_string matches {occurrences} places in {path}; pass replace_all to replace all of them"
            ),
            None,
        ));
    }
    let updated = if replace_all {
        content.replace(&old_string, &new_string)
    } else {
        content.replacen(&old_string, &new_string, 1)
    };
    session
        .mounts
        .write(&path, updated.as_bytes())
        .await
        .map_err(vfs_error)?;
    let count = if replace_all { occurrences } else { 1 };
    Ok(format!("edited {path}: replaced {count} occurrence(s)"))
}

async fn ls(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let raw = args.get("path").and_then(Value::as_str).unwrap_or("/work");
    let path = vfs_path(session, raw)?;
    let mut names: Vec<String> = session
        .mounts
        .list_path(&path)
        .await
        .map_err(vfs_error)?
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    names.sort();
    Ok(names.join("\n"))
}

fn local_path(session: &NilsSession, raw: &str) -> Result<PathBuf, ErrorData> {
    let raw = raw.trim();
    let workspace = session
        .workspace
        .canonicalize()
        .map_err(|error| ErrorData::internal_error(format!("workspace: {error}"), None))?;
    let relative = if let Some(rest) = raw.strip_prefix("/work") {
        rest.trim_start_matches('/')
    } else if raw.starts_with('/') {
        return Err(ErrorData::invalid_params(
            "grep and glob only support /work",
            None,
        ));
    } else {
        raw
    };
    if Path::new(relative).components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir | std::path::Component::RootDir
        )
    }) {
        return Err(ErrorData::invalid_params(
            "path traversal is not allowed",
            None,
        ));
    }
    Ok(workspace.join(relative))
}

async fn grep(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let pattern = text_arg(args, "pattern")?;
    let regex = regex::Regex::new(&pattern)
        .map_err(|error| ErrorData::invalid_params(format!("regex: {error}"), None))?;
    let raw = args.get("path").and_then(Value::as_str).unwrap_or("/work");
    let root = session
        .workspace
        .canonicalize()
        .map_err(|error| ErrorData::internal_error(format!("workspace: {error}"), None))?;
    let start = local_path(session, raw)?;
    let mut lines = Vec::new();
    let mut builder = ignore::WalkBuilder::new(&start);
    builder
        .standard_filters(true)
        .hidden(false)
        .max_depth(Some(8));
    for entry in builder.build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        for (number, line) in text.lines().enumerate() {
            if regex.is_match(line) {
                lines.push(format!(
                    "{}:{}: {}",
                    entry
                        .path()
                        .strip_prefix(&root)
                        .unwrap_or(entry.path())
                        .display(),
                    number + 1,
                    line
                ));
            }
            if lines.len() >= 250 {
                return Ok(lines.join("\n"));
            }
        }
    }
    Ok(lines.join("\n"))
}

async fn glob(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let pattern = text_arg(args, "pattern")?;
    let raw = args.get("path").and_then(Value::as_str).unwrap_or("/work");
    let root = session
        .workspace
        .canonicalize()
        .map_err(|error| ErrorData::internal_error(format!("workspace: {error}"), None))?;
    let start = local_path(session, raw)?;
    let matcher = globset::Glob::new(&pattern)
        .map_err(|error| ErrorData::invalid_params(format!("glob: {error}"), None))?
        .compile_matcher();
    let mut paths = Vec::new();
    let mut builder = ignore::WalkBuilder::new(&start);
    builder
        .standard_filters(true)
        .hidden(false)
        .max_depth(Some(12));
    for entry in builder.build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        let relative = path.strip_prefix(&root).unwrap_or(path);
        if matcher.is_match(relative) || matcher.is_match(path) {
            paths.push(relative.display().to_string());
            if paths.len() >= 100 {
                break;
            }
        }
    }
    paths.sort();
    Ok(paths.join("\n"))
}

/// The sandbox containment for this session's children (D22, 0005 section
/// 5.3).
///
/// Derived from the session's namespace state (the Fuse ns root or the Vfs
/// workspace) and the [`nils_vfs::MountTable`] specs, through the
/// process-wide [`nils_sandbox::SandboxRuntime`]. `None` when the runtime
/// was never initialized, is disabled, or landlock is unavailable: the
/// children then run exactly as in v0 (strictly additive).
///
/// Reusable by future increments - discovered CLIs (increment 3) and
/// `/proc/exec` launches (increment 4) call the same builder.
pub fn session_sandbox_policy(session: &NilsSession) -> Option<SandboxPolicy> {
    let runtime = nils_sandbox::SandboxRuntime::get()?;
    if !runtime.active() {
        return None;
    }
    Some(SandboxPolicy::build(
        &session.mounts,
        session.ns_root.as_deref(),
        &session.workspace,
        runtime,
    ))
}

async fn shell(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let command = text_arg(args, "command")?;
    if args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return shell_background(session, &command).await;
    }
    let timeout = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(60)
        .min(300);
    let mut process = tokio::process::Command::new("sh");
    process
        .arg("-c")
        .arg(&command)
        .current_dir(shell_cwd(session))
        .kill_on_drop(true)
        .env_clear()
        .envs(shell_env(session));
    // Sandbox (D22, 0005 section 5.3): the policy derives from the session's
    // namespace state; a setup failure aborts the spawn - a partially
    // sandboxed child never runs.
    let mut sandboxed = false;
    if let Some(policy) = session_sandbox_policy(session)
        && let Some(runtime) = nils_sandbox::SandboxRuntime::get()
    {
        nils_sandbox::apply_sandbox(&mut process, &policy, runtime).map_err(|error| {
            ErrorData::internal_error(
                format!(
                    "sandbox: {error}; next: check `nils doctor`, or disable with [sandbox] enabled = false"
                ),
                None,
            )
        })?;
        sandboxed = true;
    }
    let output = tokio::time::timeout(std::time::Duration::from_secs(timeout), process.output())
        .await
        .map_err(|_| {
            ErrorData::internal_error(format!("command timed out after {timeout}s"), None)
        })?
        .map_err(|error| ErrorData::internal_error(format!("spawn: {error}"), None))?;
    let exit_code = output.status.code().unwrap_or(-1);
    let mut text = String::new();
    // Loud degradation (0005 section 5.4): when the sandbox is enabled but
    // landlock is unavailable, the first line records that this child ran
    // unsandboxed - the broker audit content carries it too.
    if let Some(warning) = nils_sandbox::unsandboxed_warning() {
        text.push_str(&warning);
        text.push('\n');
    }
    text.push_str(&format!("exit: {exit_code}\n"));
    if !output.stdout.is_empty() {
        text.push_str("stdout:\n");
        text.push_str(&truncate_bytes(
            &String::from_utf8_lossy(&output.stdout),
            50_000,
        ));
        text.push('\n');
    }
    if !output.stderr.is_empty() {
        text.push_str("stderr:\n");
        text.push_str(&truncate_bytes(
            &String::from_utf8_lossy(&output.stderr),
            20_000,
        ));
        text.push('\n');
    }
    // 0002 rule 7: errors carry the next step - when the sandbox was active
    // and the command failed, the denied-path knob is named.
    if sandboxed && exit_code != 0 {
        text.push_str(
            "next: if the sandbox denied a path the command needs, add it to [sandbox] writable_extra / read_extra; `nils doctor` shows the sandbox state\n",
        );
    }
    Ok(text)
}

/// Starts a managed job instead of waiting for the command to finish.
///
/// The job runs with the same cwd rule and filtered environment as the
/// foreground shell (D25): `spawn_with` injects them, so the `cd` prefix
/// workaround is gone and the job no longer inherits the daemon
/// environment.
async fn shell_background(session: &NilsSession, command: &str) -> Result<String, ErrorData> {
    let id = session
        .jobs
        .spawn_with(SpawnSpec {
            command: command.to_string(),
            cwd: Some(shell_cwd(session)),
            env: shell_env(session),
            sandbox: session_sandbox_policy(session),
        })
        .await
        .map_err(|error| ErrorData::internal_error(format!("spawn: {error}"), None))?;
    let status = session
        .jobs
        .status(id)
        .map(|status| status.as_str())
        .unwrap_or("running");
    Ok(format!(
        "started {id} (status {status}); read /proc/{id}/status, /proc/{id}/stdout, /proc/{id}/stderr; cancel with write to /proc/{id}/kill"
    ))
}

/// The shell's working directory (0005 section 3.3): `ns/work` inside the
/// FUSE projection in [`nils_vfs::Mode::Fuse`], the host workspace in
/// [`nils_vfs::Mode::Vfs`] (today's behavior verbatim).
pub(crate) fn shell_cwd(session: &NilsSession) -> PathBuf {
    match session.ns_mode {
        nils_vfs::Mode::Fuse => session
            .ns_root
            .as_deref()
            .unwrap_or(&session.workspace)
            .join("work"),
        nils_vfs::Mode::Vfs => session.workspace.clone(),
    }
}

/// The shell's environment: the historical filtered set (HOME, PATH, USER,
/// LANG, TERM) plus the broker identity variables (0005 sections 3.3 and
/// 4.4): `NILS_SESSION_ID` attaches broker calls to the session's world,
/// `NILS_BROKER_DEPTH=1` guards the broker against nested-shell recursion.
pub(crate) fn shell_env(session: &NilsSession) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| matches!(key.as_str(), "HOME" | "PATH" | "USER" | "LANG" | "TERM"))
        .collect();
    env.push(("NILS_SESSION_ID".to_string(), session.id.clone()));
    env.push(("NILS_BROKER_DEPTH".to_string(), "1".to_string()));
    env
}

fn policy_name(policy: nils_vfs::Policy) -> &'static str {
    match policy {
        nils_vfs::Policy::ReadOnly => "ro",
        nils_vfs::Policy::ReadWrite => "rw",
    }
}

fn backing_name(backing: nils_vfs::Backing) -> &'static str {
    match backing {
        nils_vfs::Backing::File => "file",
        nils_vfs::Backing::Virtual => "virtual",
        nils_vfs::Backing::Remote => "remote",
        nils_vfs::Backing::Device => "device",
    }
}

fn scope_name(scope: nils_vfs::Scope) -> &'static str {
    match scope {
        nils_vfs::Scope::Workspace => "workspace",
        nils_vfs::Scope::Sandbox => "sandbox",
        nils_vfs::Scope::Coordination => "coordination",
    }
}

/// The `ns` tool (D19): mode, generation, and every mount with the same
/// field set the ACP `nils/ns/list` extension serializes. Read tier;
/// `classify` already maps `ns` to it.
fn ns(session: &NilsSession) -> String {
    let mut lines = vec![
        format!("mode: {}", session.ns_mode.as_str()),
        format!("generation: {}", session.mounts.generation()),
    ];
    if session.ns_mode == nils_vfs::Mode::Vfs
        && let Some(reason) = &session.ns_degraded
    {
        lines.push(format!("degraded: {reason}"));
    }
    for mount in session.mounts.list() {
        let spec = mount.spec;
        lines.push(format!(
            "{} {} backing={} immutable={} scope={} policy={}",
            mount.point,
            mount.scheme,
            backing_name(spec.backing),
            spec.immutable,
            scope_name(spec.scope),
            policy_name(spec.policy),
        ));
    }
    lines.join("\n")
}

pub(crate) fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

fn help(session: &NilsSession) -> String {
    let mounts = session
        .mounts
        .list()
        .into_iter()
        .map(|mount| format!("{} ({})", mount.point, mount.scheme))
        .collect::<Vec<_>>()
        .join("\n");
    let docs = session
        .mounts
        .enumerate()
        .map(|entries| {
            entries
                .into_iter()
                .map(|(path, content)| {
                    let summary = content.lines().next().unwrap_or("").trim();
                    if summary.is_empty() {
                        path
                    } else {
                        format!("{path}: {summary}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|docs| !docs.is_empty())
        .unwrap_or_else(|| "(none)".to_string());
    let mut output = format!(
        "Nils tools:\nread, write, ls, grep, glob, shell, ns, help\n\nMounts:\n{mounts}\n\n\
         Documents:\n{docs}\n\n\
         /work is the workspace, /mem is session memory, /res holds read-only resources, \
         /help has generated documentation."
    );
    // Discovered CLI tools (D23, 0005 section 6): the help tool is one of
    // the two discovery surfaces (the other is `nils/tool/list`). Strictly
    // additive: without [cli.tools.*] config the registry is empty and the
    // output is byte-identical to the builtin-only baseline.
    if let Some(line) = cli_tools_line() {
        output.push_str("\n\n");
        output.push_str(&line);
    }
    output
}

/// The "cli tools: ..." help line, when the process-wide registry holds
/// entries (D23). `None` when the registry is absent or empty.
fn cli_tools_line() -> Option<String> {
    let registry = crate::cli_registry::registry()?;
    if registry.is_empty() {
        return None;
    }
    Some(format!("cli tools: {}", registry.summary()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "alpha\nbravo\ncharlie\ndelta\n";

    struct TempWorkspace {
        path: PathBuf,
    }

    impl TempWorkspace {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};

            static COUNTER: AtomicU64 = AtomicU64::new(0);

            let tag = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("nils-core-tools-test-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temporary workspace");
            Self { path }
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn test_session(workspace: &Path) -> NilsSession {
        let mounts = Arc::new(nils_vfs::MountTable::new(workspace).expect("build mount table"));
        NilsSession::new(
            "tools-test",
            workspace.to_path_buf(),
            mounts,
            "test-provider",
            "test-model",
            crate::config::ApprovalMode::Ask,
            crate::namespace::NamespaceState::vfs(None),
        )
    }

    fn object(pairs: &[(&str, Value)]) -> JsonObject {
        let mut object = JsonObject::new();
        for (key, value) in pairs {
            object.insert((*key).to_string(), value.clone());
        }
        object
    }

    async fn read_sample(content: &str, pairs: &[(&str, Value)]) -> Result<String, ErrorData> {
        let workspace = TempWorkspace::new();
        std::fs::write(workspace.path.join("sample.txt"), content).expect("write sample file");
        let session = test_session(&workspace.path);
        let mut pairs = pairs.to_vec();
        pairs.push(("path", json!("/work/sample.txt")));
        read(&session, &object(&pairs)).await
    }

    async fn read_selector(selector: &str) -> Result<String, ErrorData> {
        read_sample(SAMPLE, &[("selector", json!(selector))]).await
    }

    #[tokio::test]
    async fn raw_returns_entire_file() {
        assert_eq!(
            read_sample(SAMPLE, &[]).await.unwrap(),
            "alpha\nbravo\ncharlie\ndelta"
        );
        assert_eq!(
            read_selector("raw").await.unwrap(),
            "alpha\nbravo\ncharlie\ndelta"
        );
    }

    #[tokio::test]
    async fn line_range_is_inclusive() {
        assert_eq!(read_selector("2-3").await.unwrap(), "bravo\ncharlie");
    }

    #[tokio::test]
    async fn open_ended_line_ranges() {
        assert_eq!(read_selector("3-").await.unwrap(), "charlie\ndelta");
        assert_eq!(read_selector("-2").await.unwrap(), "alpha\nbravo");
    }

    #[tokio::test]
    async fn single_line_selector() {
        assert_eq!(read_selector("3").await.unwrap(), "charlie");
    }

    #[tokio::test]
    async fn ranges_are_clamped_to_the_file() {
        assert_eq!(read_selector("3-99").await.unwrap(), "charlie\ndelta");
        assert_eq!(read_selector("99-").await.unwrap(), "");
        assert_eq!(read_selector("99-120").await.unwrap(), "");
    }

    #[tokio::test]
    async fn tail_returns_last_lines() {
        assert_eq!(read_selector("tail:2").await.unwrap(), "charlie\ndelta");
        assert_eq!(
            read_selector("tail:99").await.unwrap(),
            "alpha\nbravo\ncharlie\ndelta"
        );
    }

    #[tokio::test]
    async fn none_returns_no_content() {
        assert_eq!(read_selector("none").await.unwrap(), "");
        assert_eq!(read_selector("").await.unwrap(), "");
    }

    #[tokio::test]
    async fn offset_and_limit_slice_raw_selection() {
        assert_eq!(
            read_sample(SAMPLE, &[("offset", json!(1)), ("limit", json!(2))])
                .await
                .unwrap(),
            "bravo\ncharlie"
        );
    }

    #[tokio::test]
    async fn offset_and_limit_apply_after_selector() {
        assert_eq!(
            read_sample(
                SAMPLE,
                &[
                    ("selector", json!("2-4")),
                    ("offset", json!(1)),
                    ("limit", json!(2)),
                ],
            )
            .await
            .unwrap(),
            "charlie\ndelta"
        );
    }

    #[tokio::test]
    async fn offset_and_limit_apply_after_tail() {
        assert_eq!(
            read_sample(
                SAMPLE,
                &[
                    ("selector", json!("tail:3")),
                    ("offset", json!(1)),
                    ("limit", json!(1)),
                ],
            )
            .await
            .unwrap(),
            "charlie"
        );
    }

    #[tokio::test]
    async fn offset_past_selection_returns_empty() {
        assert_eq!(
            read_sample(SAMPLE, &[("offset", json!(10))]).await.unwrap(),
            ""
        );
    }

    #[tokio::test]
    async fn zero_limit_returns_empty() {
        assert_eq!(
            read_sample(SAMPLE, &[("limit", json!(0))]).await.unwrap(),
            ""
        );
    }

    #[tokio::test]
    async fn empty_file_returns_empty_for_all_selectors() {
        assert_eq!(read_sample("", &[]).await.unwrap(), "");
        assert_eq!(
            read_sample("", &[("selector", json!("1-3"))])
                .await
                .unwrap(),
            ""
        );
        assert_eq!(
            read_sample("", &[("selector", json!("tail:3"))])
                .await
                .unwrap(),
            ""
        );
    }

    #[tokio::test]
    async fn invalid_selector_is_invalid_params() {
        let error = read_selector("bogus").await.unwrap_err();
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(error.message.contains("invalid selector"), "{error:?}");
    }

    #[test]
    fn help_lists_enumerated_docs_with_first_line_summaries() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        let text = help(&session);
        assert!(text.contains("Mounts:"), "{text}");
        assert!(text.contains("Documents:"), "{text}");
        assert!(text.contains("/help/README.md: Nils help"), "{text}");
        assert!(
            text.contains(
                "/help/tools.md: read, write, ls, grep, glob, shell, help: local tools (M1)"
            ),
            "{text}"
        );
        assert!(
            text.contains("read, write, ls, grep, glob, shell, ns, help"),
            "the help tool lists ns among the tools: {text}"
        );
    }

    /// The help tool appends the "cli tools: ..." discovery line exactly
    /// when the process-wide registry is non-empty (D23, 0005 section 6).
    /// The registry slot is first-init-wins, so the assertion reads the
    /// live state instead of assuming one: the output and the registry can
    /// never disagree.
    #[test]
    fn help_output_matches_the_cli_registry_state() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        let text = help(&session);
        match crate::cli_registry::registry() {
            Some(registry) if !registry.is_empty() => {
                assert!(text.contains("cli tools: "), "the line appears: {text}");
                assert!(
                    text.contains(&registry.summary()),
                    "the line carries the registry summary: {text}"
                );
            }
            _ => {
                assert!(
                    !text.contains("cli tools:"),
                    "no registry means no line: {text}"
                );
            }
        }
    }

    #[test]
    fn shell_schema_exposes_background_flag() {
        let tools = definitions();
        let shell_tool = tools
            .iter()
            .find(|tool| tool.name.as_ref() == "shell")
            .expect("shell tool is defined");
        let properties = shell_tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("shell schema has properties");
        let background = properties
            .get("background")
            .expect("shell schema exposes background");
        assert_eq!(background.get("type"), Some(&json!("boolean")));
        assert_eq!(background.get("default"), Some(&json!(false)));
        assert!(
            background
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .contains("/proc/<id>")
        );
        let required = shell_tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .expect("shell schema has required");
        assert!(required.iter().any(|name| name == "command"));
        assert!(!required.iter().any(|name| name == "background"));
    }

    #[tokio::test]
    async fn background_shell_starts_a_managed_job() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        let text = shell(
            &session,
            &object(&[
                ("command", json!("echo hello")),
                ("background", json!(true)),
            ]),
        )
        .await
        .expect("background shell starts");
        assert!(text.starts_with("started job-"), "{text}");
        assert!(text.contains("read /proc/job-"), "{text}");
        assert!(text.contains("cancel with write to /proc/job-"), "{text}");
        let ids = session.jobs.list();
        assert_eq!(ids.len(), 1, "{ids:?}");
        let id = ids[0].to_string();
        assert!(text.contains(&id), "{text}");
        let status = session
            .mounts
            .read(&format!("/proc/{id}/status"))
            .await
            .expect("managed job is readable at /proc");
        let status = String::from_utf8(status.bytes).expect("status is UTF-8");
        assert!(status.contains(&format!("id: {id}")), "{status}");
    }

    #[tokio::test]
    async fn background_shell_runs_in_the_session_workspace() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        shell(
            &session,
            &object(&[("command", json!("pwd -P")), ("background", json!(true))]),
        )
        .await
        .expect("background shell starts");
        let ids = session.jobs.list();
        assert_eq!(ids.len(), 1, "{ids:?}");
        let id = ids[0];
        let status = session.jobs.wait(id).await.expect("job finishes");
        assert!(status.is_completed(), "{status:?}");
        let stdout = session.jobs.stdout(id).expect("stdout is captured");
        let expected = workspace
            .path
            .canonicalize()
            .expect("canonicalize temporary workspace");
        assert_eq!(stdout.trim(), expected.to_string_lossy());
    }

    #[tokio::test]
    async fn foreground_shell_still_waits_and_reports_capture() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        let text = shell(&session, &object(&[("command", json!("echo hello"))]))
            .await
            .expect("foreground shell runs");
        assert!(text.starts_with("exit: 0"), "{text}");
        assert!(text.contains("stdout:\nhello"), "{text}");
        assert!(
            session.jobs.is_empty(),
            "foreground commands must not create jobs"
        );
    }

    fn write_file(workspace: &TempWorkspace, name: &str, content: &str) {
        std::fs::write(workspace.path.join(name), content).expect("seed workspace file");
    }

    #[tokio::test]
    async fn edit_replaces_a_single_unique_occurrence_on_work() {
        let workspace = TempWorkspace::new();
        write_file(&workspace, "notes.txt", "alpha beta gamma\n");
        let session = test_session(&workspace.path);
        let text = edit(
            &session,
            &object(&[
                ("path", json!("/work/notes.txt")),
                ("old_string", json!("beta")),
                ("new_string", json!("BETA")),
            ]),
        )
        .await
        .expect("unique replacement succeeds");
        assert_eq!(text, "edited /work/notes.txt: replaced 1 occurrence(s)");
        assert_eq!(
            std::fs::read_to_string(workspace.path.join("notes.txt")).expect("read edited file"),
            "alpha BETA gamma\n"
        );
    }

    #[tokio::test]
    async fn edit_ambiguous_old_string_requires_replace_all() {
        let workspace = TempWorkspace::new();
        write_file(&workspace, "twice.txt", "one two one\n");
        let session = test_session(&workspace.path);
        let error = edit(
            &session,
            &object(&[
                ("path", json!("/work/twice.txt")),
                ("old_string", json!("one")),
                ("new_string", json!("1")),
            ]),
        )
        .await
        .expect_err("ambiguous replacement is refused");
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(error.message.contains("2 places"), "{error:?}");
        assert!(error.message.contains("replace_all"), "{error:?}");
        assert_eq!(
            std::fs::read_to_string(workspace.path.join("twice.txt")).expect("read unchanged file"),
            "one two one\n",
            "a refused edit must not write"
        );
    }

    #[tokio::test]
    async fn edit_replace_all_replaces_every_occurrence() {
        let workspace = TempWorkspace::new();
        write_file(&workspace, "many.txt", "one two one three one\n");
        let session = test_session(&workspace.path);
        let text = edit(
            &session,
            &object(&[
                ("path", json!("/work/many.txt")),
                ("old_string", json!("one")),
                ("new_string", json!("1")),
                ("replace_all", json!(true)),
            ]),
        )
        .await
        .expect("replace_all succeeds");
        assert_eq!(text, "edited /work/many.txt: replaced 3 occurrence(s)");
        assert_eq!(
            std::fs::read_to_string(workspace.path.join("many.txt")).expect("read edited file"),
            "1 two 1 three 1\n"
        );
    }

    #[tokio::test]
    async fn edit_missing_old_string_is_an_error() {
        let workspace = TempWorkspace::new();
        write_file(&workspace, "missing.txt", "alpha beta gamma\n");
        let session = test_session(&workspace.path);
        let error = edit(
            &session,
            &object(&[
                ("path", json!("/work/missing.txt")),
                ("old_string", json!("delta")),
                ("new_string", json!("DELTA")),
            ]),
        )
        .await
        .expect_err("missing old_string is refused");
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(
            error
                .message
                .contains("old_string not found in /work/missing.txt"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn edit_is_visible_to_a_subsequent_read() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        write(
            &session,
            &object(&[
                ("path", json!("/work/visible.txt")),
                ("content", json!("hello world\n")),
            ]),
        )
        .await
        .expect("write the seed file");
        edit(
            &session,
            &object(&[
                ("path", json!("/work/visible.txt")),
                ("old_string", json!("hello")),
                ("new_string", json!("goodbye")),
            ]),
        )
        .await
        .expect("edit succeeds");
        let text = read(&session, &object(&[("path", json!("/work/visible.txt"))]))
            .await
            .expect("read the edited file");
        assert_eq!(text, "goodbye world");
    }

    #[tokio::test]
    async fn edit_round_trips_on_the_memory_mount() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        write(
            &session,
            &object(&[
                ("path", json!("/mem/note")),
                ("content", json!("remember me")),
            ]),
        )
        .await
        .expect("write memory note");
        edit(
            &session,
            &object(&[
                ("path", json!("/mem/note")),
                ("old_string", json!("remember me")),
                ("new_string", json!("remember this")),
            ]),
        )
        .await
        .expect("edit memory note");
        let text = read(&session, &object(&[("path", json!("/mem/note"))]))
            .await
            .expect("read memory note");
        assert_eq!(text, "remember this");
    }

    #[tokio::test]
    async fn read_only_mounts_refuse_writes_and_edits() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        let error = edit(
            &session,
            &object(&[
                ("path", json!("/help/README.md")),
                ("old_string", json!("Nils")),
                ("new_string", json!("Nil")),
            ]),
        )
        .await
        .expect_err("editing /help is refused");
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(
            error.message.contains("read-only mount: /help/README.md"),
            "{error:?}"
        );
        let error = write(
            &session,
            &object(&[("path", json!("/help/tools.md")), ("content", json!("x"))]),
        )
        .await
        .expect_err("writing /help is refused");
        assert!(
            error.message.contains("read-only mount: /help/tools.md"),
            "{error:?}"
        );
        let error = write(
            &session,
            &object(&[
                ("path", json!("/res/mcp/demo/resource")),
                ("content", json!("x")),
            ]),
        )
        .await
        .expect_err("writing /res/mcp is refused");
        assert!(
            error.message.contains("MCP resources have no write API"),
            "{error:?}"
        );
        assert!(error.message.contains("/work"), "{error:?}");
    }

    #[tokio::test]
    async fn proc_lifecycle_completes_and_exposes_stdout() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        let started = shell(
            &session,
            &object(&[
                ("command", json!("echo proc-lifecycle-ok")),
                ("background", json!(true)),
            ]),
        )
        .await
        .expect("background shell starts");
        let ids = session.jobs.list();
        assert_eq!(ids.len(), 1, "{ids:?}");
        let id = ids[0].to_string();
        assert!(started.contains(&id), "{started}");
        let listed = ls(&session, &object(&[("path", json!("/proc"))]))
            .await
            .expect("list /proc");
        assert!(listed.lines().any(|line| line == id), "{listed}");
        let status_path = format!("/proc/{id}/status");
        let initial = read(&session, &object(&[("path", json!(status_path))]))
            .await
            .expect("read /proc status");
        assert!(initial.contains(&format!("id: {id}")), "{initial}");
        let status = session.jobs.wait(ids[0]).await.expect("job finishes");
        assert!(status.is_completed(), "{status:?}");
        let final_status = read(
            &session,
            &object(&[("path", json!(format!("/proc/{id}/status")))]),
        )
        .await
        .expect("read completed status");
        assert!(final_status.contains("status: completed"), "{final_status}");
        let stdout = read(
            &session,
            &object(&[("path", json!(format!("/proc/{id}/stdout")))]),
        )
        .await
        .expect("read /proc stdout");
        assert!(stdout.contains("proc-lifecycle-ok"), "{stdout}");
    }

    #[tokio::test]
    async fn proc_lifecycle_kill_write_cancels_a_running_job() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        shell(
            &session,
            &object(&[("command", json!("sleep 5")), ("background", json!(true))]),
        )
        .await
        .expect("background shell starts");
        let ids = session.jobs.list();
        assert_eq!(ids.len(), 1, "{ids:?}");
        let id = ids[0].to_string();
        let running = read(
            &session,
            &object(&[("path", json!(format!("/proc/{id}/status")))]),
        )
        .await
        .expect("read running status");
        assert!(running.contains("status: running"), "{running}");
        let written = session
            .mounts
            .write(&format!("/proc/{id}/kill"), b"cancel")
            .await
            .expect("write to /proc kill succeeds");
        assert_eq!(written.bytes, b"cancel".len());
        let cancelled = read(
            &session,
            &object(&[("path", json!(format!("/proc/{id}/status")))]),
        )
        .await
        .expect("read cancelled status");
        assert!(cancelled.contains("status: cancelled"), "{cancelled}");
        assert!(session.jobs.status(ids[0]).unwrap().is_cancelled());
    }

    #[test]
    fn ns_tool_reports_mode_generation_and_every_mount() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        let text = ns(&session);
        assert!(text.contains("mode: vfs"), "{text}");
        assert!(text.contains("generation: "), "{text}");
        // The five mounts with the same field set as the ACP
        // nils/ns/list serialization.
        assert!(
            text.contains("/work local backing=file immutable=false scope=workspace policy=rw"),
            "{text}"
        );
        assert!(
            text.contains("/mem mem backing=file immutable=false scope=workspace policy=rw"),
            "{text}"
        );
        assert!(
            text.contains("/help help backing=virtual immutable=false scope=workspace policy=ro"),
            "{text}"
        );
        assert!(
            text.contains("/res res backing=remote immutable=false scope=workspace policy=rw"),
            "{text}"
        );
        assert!(
            text.contains("/proc proc backing=device immutable=false scope=workspace policy=rw"),
            "{text}"
        );
        // A degraded Vfs session reports the reason.
        let mounts = Arc::new(nils_vfs::MountTable::new(&workspace.path).unwrap());
        let degraded = NilsSession::new(
            "tools-test-degraded",
            workspace.path.clone(),
            mounts,
            "test-provider",
            "test-model",
            crate::config::ApprovalMode::Ask,
            crate::namespace::NamespaceState::vfs(Some("/dev/fuse missing".to_string())),
        );
        let text = ns(&degraded);
        assert!(text.contains("degraded: /dev/fuse missing"), "{text}");
    }

    #[test]
    fn ns_schema_takes_no_arguments() {
        let tools = definitions();
        let ns_tool = tools
            .iter()
            .find(|tool| tool.name.as_ref() == "ns")
            .expect("ns tool is defined");
        let properties = ns_tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("ns schema has properties");
        assert!(properties.is_empty());
        assert_eq!(
            ns_tool.input_schema.get("additionalProperties"),
            Some(&json!(false))
        );
    }

    #[tokio::test]
    async fn foreground_shell_cwd_is_workspace_and_env_carries_broker_vars() {
        let workspace = TempWorkspace::new();
        let session = test_session(&workspace.path);
        let text = shell(
            &session,
            &object(&[(
                "command",
                json!("pwd -P; echo $NILS_SESSION_ID/$NILS_BROKER_DEPTH"),
            )]),
        )
        .await
        .expect("foreground shell runs");
        let expected = workspace
            .path
            .canonicalize()
            .expect("canonicalize workspace");
        assert!(
            text.contains(&expected.to_string_lossy().to_string()),
            "Vfs cwd is the workspace: {text}"
        );
        assert!(text.contains("tools-test/1"), "broker env: {text}");
    }

    /// In Fuse mode the shell's cwd is `ns/work` and the broker env vars
    /// are set (0005 section 3.3). Skipped without /dev/fuse.
    #[tokio::test(flavor = "multi_thread")]
    async fn foreground_shell_cwd_is_ns_work_in_fuse_mode() {
        if !Path::new("/dev/fuse").exists() {
            return;
        }
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let workspace = TempWorkspace::new();
        let ns_root = std::env::temp_dir().join(format!(
            "nils-core-tools-fuse-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&ns_root);
        std::fs::create_dir_all(&ns_root).unwrap();
        let registry = crate::namespace::NamespaceRegistry::new();
        let mounts = Arc::new(nils_vfs::MountTable::new(&workspace.path).expect("mount table"));
        let state = registry.ensure("fuse-tools-test", mounts.clone(), ns_root.clone());
        if state.mode != nils_vfs::Mode::Fuse {
            // Restricted environment: the mount did not come up.
            let _ = std::fs::remove_dir_all(&ns_root);
            return;
        }
        let session = NilsSession::new(
            "fuse-tools-test",
            workspace.path.clone(),
            mounts,
            "test-provider",
            "test-model",
            crate::config::ApprovalMode::Ask,
            state,
        );
        let text = shell(
            &session,
            &object(&[(
                "command",
                json!("pwd -P; echo $NILS_SESSION_ID/$NILS_BROKER_DEPTH"),
            )]),
        )
        .await
        .expect("foreground shell runs");
        let expected_work = session
            .ns_root
            .as_ref()
            .unwrap()
            .join("work")
            .canonicalize()
            .expect("canonicalize ns/work");
        assert!(
            text.contains(&expected_work.to_string_lossy().to_string()),
            "Fuse cwd is ns/work: {text}"
        );
        assert!(text.contains("fuse-tools-test/1"), "broker env: {text}");
        assert!(
            matches!(
                registry.unmount("fuse-tools-test"),
                crate::namespace::UnmountOutcome::Unmounted
            ),
            "the mount is released"
        );
        let _ = std::fs::remove_dir_all(&ns_root);
    }
}
