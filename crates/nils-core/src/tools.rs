use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use oi_kit_agent::operation::Emitter;
use oi_kit_agent::tool::ToolProvider;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, ErrorData, JsonObject, Tool,
};
use serde_json::{Value, json};

use crate::session::NilsSession;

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
            "Read a UTF-8 text file inside the workspace.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {"type": "integer", "minimum": 0},
                    "limit": {"type": "integer", "minimum": 1}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        ),
        tool(
            "write",
            "Create or overwrite a file inside the workspace.",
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
            "ls",
            "List entries of a directory inside the workspace.",
            json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "additionalProperties": false
            }),
        ),
        tool(
            "grep",
            "Search file contents with a regex inside the workspace.",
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
            "Find files by glob inside the workspace.",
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
            "Run a shell command in the workspace. No sandbox in v0; approval is required.",
            json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout_secs": {"type": "integer", "minimum": 1}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        ),
        tool(
            "help",
            "Describe the available Nils tools.",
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
            "ls" => ls(session, &args).await,
            "grep" => grep(session, &args).await,
            "glob" => glob(session, &args).await,
            "shell" => shell(session, &args).await,
            "help" => Ok(help()),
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

fn resolve_path(session: &NilsSession, raw: &str) -> Result<PathBuf, ErrorData> {
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(ErrorData::invalid_params(
            "absolute paths are not allowed; use a workspace-relative path",
            None,
        ));
    }
    if path.components().any(|component| {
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
    let root = session
        .workspace
        .canonicalize()
        .map_err(|error| ErrorData::internal_error(format!("workspace: {error}"), None))?;
    let joined = root.join(path);
    let target = joined.canonicalize().unwrap_or_else(|_| joined.clone());
    if !target.starts_with(&root) {
        return Err(ErrorData::invalid_params(
            "path escapes the workspace",
            None,
        ));
    }
    Ok(joined)
}

async fn read(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let path = resolve_path(session, &text_arg(args, "path")?)?;
    let raw = tokio::fs::read_to_string(&path).await.map_err(|error| {
        ErrorData::internal_error(format!("read {}: {error}", path.display()), None)
    })?;
    if raw.len() > 1024 * 1024 {
        return Err(ErrorData::invalid_params(
            "file is larger than 1 MB; use grep or a range",
            None,
        ));
    }
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(2000) as usize;
    let body = raw
        .lines()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(body)
}

async fn write(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let path = resolve_path(session, &text_arg(args, "path")?)?;
    let content = text_arg(args, "content")?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| ErrorData::internal_error(format!("mkdir: {error}"), None))?;
    }
    let tmp = path.with_extension("nils.tmp");
    tokio::fs::write(&tmp, content.as_bytes())
        .await
        .map_err(|error| ErrorData::internal_error(format!("write: {error}"), None))?;
    tokio::fs::rename(&tmp, &path)
        .await
        .map_err(|error| ErrorData::internal_error(format!("rename: {error}"), None))?;
    Ok(format!(
        "wrote {} bytes to {}",
        content.len(),
        path.display()
    ))
}

async fn ls(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let path = resolve_path(session, raw)?;
    let mut entries = tokio::fs::read_dir(&path)
        .await
        .map_err(|error| ErrorData::internal_error(format!("ls: {error}"), None))?;
    let mut names = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| ErrorData::internal_error(format!("ls: {error}"), None))?
    {
        names.push(entry.file_name().to_string_lossy().to_string());
    }
    names.sort();
    Ok(names.join("\n"))
}

async fn grep(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let pattern = text_arg(args, "pattern")?;
    let regex = regex::Regex::new(&pattern)
        .map_err(|error| ErrorData::invalid_params(format!("regex: {error}"), None))?;
    let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let root = session
        .workspace
        .canonicalize()
        .map_err(|error| ErrorData::internal_error(format!("workspace: {error}"), None))?;
    let start = resolve_path(session, raw)?;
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
    let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let root = session
        .workspace
        .canonicalize()
        .map_err(|error| ErrorData::internal_error(format!("workspace: {error}"), None))?;
    let start = resolve_path(session, raw)?;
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

async fn shell(session: &NilsSession, args: &JsonObject) -> Result<String, ErrorData> {
    let command = text_arg(args, "command")?;
    let timeout = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(60)
        .min(300);
    let mut process = tokio::process::Command::new("sh");
    process
        .arg("-c")
        .arg(&command)
        .current_dir(&session.workspace)
        .kill_on_drop(true)
        .env_clear()
        .envs(
            std::env::vars().filter(|(key, _)| {
                matches!(key.as_str(), "HOME" | "PATH" | "USER" | "LANG" | "TERM")
            }),
        );
    let output = tokio::time::timeout(std::time::Duration::from_secs(timeout), process.output())
        .await
        .map_err(|_| {
            ErrorData::internal_error(format!("command timed out after {timeout}s"), None)
        })?
        .map_err(|error| ErrorData::internal_error(format!("spawn: {error}"), None))?;
    let mut text = String::new();
    text.push_str(&format!("exit: {}\n", output.status.code().unwrap_or(-1)));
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
    Ok(text)
}

fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

fn help() -> String {
    [
        "read: read a workspace file",
        "write: atomically create or overwrite a workspace file",
        "ls: list a workspace directory",
        "grep: regex search workspace contents",
        "glob: find workspace files by glob",
        "shell: run sh -c in the workspace (no sandbox)",
        "help: this list",
    ]
    .join("\n")
}
