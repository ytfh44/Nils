//! `/proc` device mount: exposes the session job registry as plain files.
//!
//! Every job appears as a directory with four leaves: `status`, `stdout`, and
//! `stderr` are readable, and `kill` is write-only. When the provider
//! is given an [`ExecLauncher`], `/proc` additionally carries the `exec`
//! leaf (D24): write = launch, read = recent launch history. The provider
//! is agnostic about where jobs actually live; the host crate injects a
//! [`Jobs`] (and, for the exec verb, an [`ExecLauncher`]).

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use crate::{
    Backing, Entry, EntryKind, Policy, Provider, ReadResult, Scope, Spec, Stat, VfsError,
    WriteResult,
};

/// One launch request for the `/proc/exec` verb (D24, 0005 section 7).
///
/// The two launch forms never mix: `argv` is the P9-pure form (direct
/// exec, no shell) and `command` is `sh -c` sugar with exec-tier shell
/// semantics; when both are present `argv` takes precedence (the launcher
/// enforces it, so the provider carries both through).
#[derive(Debug, Clone)]
pub struct ExecRequest {
    /// The session the launch belongs to. The `/proc/exec` write payload
    /// carries no session (the leaf belongs to exactly one session); the
    /// launcher's own session context wins for approval routing. The
    /// field exists for in-process callers that know better.
    pub session: Option<String>,
    /// The direct-exec form: `argv[0]` is the program, the rest are its
    /// arguments, and no shell interprets them.
    pub argv: Option<Vec<String>>,
    /// The shell-sugar form: the string runs through `sh -c`.
    pub command: Option<String>,
    /// The child's working directory; `None` uses the session's shell cwd
    /// rule (the launcher resolves it).
    pub cwd: Option<PathBuf>,
    /// The launch timeout in seconds; `None` uses the launcher's default
    /// (60, capped at 300 - the same rule as the shell tool).
    pub timeout_secs: Option<u64>,
}

/// The launch seam for `/proc/exec` (D24): the host crate implements this
/// against its own job registry and approval machinery. nils-vfs never
/// depends on the host's approval or sandbox layers.
#[async_trait]
pub trait ExecLauncher: Send + Sync {
    /// Performs one launch and returns the job id.
    ///
    /// A FUSE write returns a byte count only, so callers read the job id
    /// back from the launch history at `/proc/exec` (documented ergonomics).
    async fn launch(&self, req: ExecRequest) -> Result<String, VfsError>;
}

/// One row of the `/proc/exec` launch history (D24).
///
/// Serde-free on purpose: the record is rendered for humans (one line per
/// launch), never serialized.
#[derive(Debug, Clone)]
pub struct LaunchRecord {
    /// The job id, formatted as `job-N`.
    pub id: String,
    /// When the launch was spawned (RFC 3339, UTC).
    pub created_at: String,
    /// The command line the job was spawned with.
    pub command: String,
    /// The job's status string, for example `running` or `completed`.
    pub status: String,
}

impl std::fmt::Display for LaunchRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} {} {}",
            self.id, self.created_at, self.status, self.command
        )
    }
}

/// Access to job state, supplied by the host crate.
pub trait Jobs: Send + Sync {
    /// All job identifiers, formatted as `job-N`.
    fn list(&self) -> Vec<String>;
    /// Current status string, for example `running` or `completed`.
    fn status(&self, id: &str) -> Option<String>;
    /// Command line the job was spawned with.
    fn command(&self, id: &str) -> Option<String>;
    /// Captured standard output.
    fn stdout(&self, id: &str) -> Option<String>;
    /// Captured standard error.
    fn stderr(&self, id: &str) -> Option<String>;
    /// Requests cancellation; returns whether the job existed.
    fn cancel(&self, id: &str) -> bool;

    /// Recent launch history, newest first (D24): one record per
    /// spawn, each rendered as `id ts status command`.
    ///
    /// The default is empty, so registries that do not track launches
    /// keep compiling unchanged; `/proc/exec` reads then report no
    /// history.
    fn launch_history(&self) -> Vec<LaunchRecord> {
        Vec::new()
    }
}

const JOB_FILES: [&str; 4] = ["status", "stdout", "stderr", "kill"];

/// The `/proc/exec` leaf name (D24).
const EXEC_LEAF: &str = "exec";

/// Exposes jobs as a read-mostly `/proc` tree.
pub struct ProcProvider {
    jobs: Arc<dyn Jobs>,
    launcher: Option<Arc<dyn ExecLauncher>>,
}

impl ProcProvider {
    /// Builds the provider. Without a launcher the `/proc/exec` leaf is
    /// absent and `/proc` behaves exactly as before (D24).
    pub fn new(jobs: Arc<dyn Jobs>, launcher: Option<Arc<dyn ExecLauncher>>) -> Self {
        Self { jobs, launcher }
    }

    /// The mount specification for `/proc`.
    pub fn device_spec() -> Spec {
        Spec {
            backing: Backing::Device,
            immutable: false,
            scope: Scope::Workspace,
            policy: Policy::ReadWrite,
        }
    }

    fn not_found(path: &str) -> VfsError {
        VfsError::NotFound {
            path: path.to_string(),
        }
    }

    fn status_text(&self, id: &str, status: &str) -> String {
        let command = self.jobs.command(id).unwrap_or_default();
        format!("id: {id}\ncommand: {command}\nstatus: {status}\n")
    }

    /// The launch history rendered for `/proc/exec` reads: one line per
    /// launch, newest first. A FUSE write returns a byte count only, so
    /// this read is also how the job id of a launch comes back to the
    /// caller (documented ergonomics, D24).
    fn history_text(&self) -> String {
        let mut text = self
            .jobs
            .launch_history()
            .into_iter()
            .map(|record| record.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        text
    }
}

fn segments(path: &str) -> Vec<&str> {
    path.trim_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
        .collect()
}

fn text_result(text: String) -> ReadResult {
    ReadResult {
        bytes: text.into_bytes(),
        mime: "text/plain".to_string(),
        version: None,
    }
}

/// The `InvalidInput` error for a bad `/proc/exec` payload. The message
/// carries the detail and the next step (0002 rule 7): at the tool
/// layer the message surfaces through the write tool, while the FUSE
/// layer maps [`VfsError::InvalidInput`] to EINVAL because the kernel
/// has no message channel. The split is deliberate, not an oversight.
fn invalid_launch_input(path: &str, detail: &str) -> VfsError {
    VfsError::InvalidInput {
        path: path.to_string(),
        message: format!(
            "{detail}; next: write a JSON object with either \"argv\": [\"program\", \"arg\", ...] (direct exec, no shell) or \"command\": \"...\" (sh -c)"
        ),
    }
}

/// Parses the JSON payload of an `/proc/exec` write into an
/// [`ExecRequest`]. Only the typed launch fields are extracted; unknown
/// fields are ignored so the payload stays forward-compatible. The
/// session is not part of the payload: the leaf belongs to exactly one
/// session and the launcher's context knows it.
fn parse_exec_request(path: &str, bytes: &[u8]) -> Result<ExecRequest, VfsError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| invalid_launch_input(path, "payload is not valid UTF-8"))?;
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| invalid_launch_input(path, &format!("malformed JSON: {error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid_launch_input(path, "payload is not a JSON object"))?;
    let argv = match object.get("argv") {
        None => None,
        Some(serde_json::Value::Array(items)) => {
            let mut argv = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let Some(argument) = item.as_str() else {
                    return Err(invalid_launch_input(
                        path,
                        &format!("argv[{index}] is not a string"),
                    ));
                };
                argv.push(argument.to_string());
            }
            Some(argv)
        }
        Some(_) => {
            return Err(invalid_launch_input(
                path,
                "\"argv\" is not an array of strings",
            ));
        }
    };
    let command = match object.get("command") {
        None => None,
        Some(serde_json::Value::String(command)) => Some(command.clone()),
        Some(_) => return Err(invalid_launch_input(path, "\"command\" is not a string")),
    };
    let cwd = match object.get("cwd") {
        None => None,
        Some(serde_json::Value::String(cwd)) => Some(PathBuf::from(cwd)),
        Some(_) => return Err(invalid_launch_input(path, "\"cwd\" is not a string")),
    };
    let timeout_secs = match object.get("timeout_secs") {
        None => None,
        Some(serde_json::Value::Number(number)) => Some(number.as_u64().ok_or_else(|| {
            invalid_launch_input(path, "\"timeout_secs\" is not a non-negative integer")
        })?),
        Some(_) => {
            return Err(invalid_launch_input(
                path,
                "\"timeout_secs\" is not an integer",
            ));
        }
    };
    Ok(ExecRequest {
        session: None,
        argv,
        command,
        cwd,
        timeout_secs,
    })
}

#[async_trait]
impl Provider for ProcProvider {
    fn scheme(&self) -> &'static str {
        "proc"
    }

    fn spec(&self) -> Spec {
        Self::device_spec()
    }

    async fn list(&self, path: &str) -> Result<Vec<Entry>, VfsError> {
        let segments = segments(path);
        match segments.as_slice() {
            [] => {
                let mut ids = self.jobs.list();
                ids.sort();
                let mut entries: Vec<Entry> = ids
                    .into_iter()
                    .map(|name| Entry {
                        name,
                        kind: EntryKind::Directory,
                    })
                    .collect();
                // The exec leaf (D24): present only when a launcher is
                // attached, so `/proc` without one is byte-identical to
                // the pre-D24 listing.
                if self.launcher.is_some() {
                    entries.push(Entry {
                        name: EXEC_LEAF.to_string(),
                        kind: EntryKind::File,
                    });
                    entries.sort_by(|left, right| left.name.cmp(&right.name));
                }
                Ok(entries)
            }
            [EXEC_LEAF] if self.launcher.is_some() => Err(VfsError::NotDirectory {
                path: path.to_string(),
            }),
            [id] => {
                if self.jobs.status(id).is_none() {
                    return Err(Self::not_found(path));
                }
                Ok(JOB_FILES
                    .iter()
                    .map(|name| Entry {
                        name: (*name).to_string(),
                        kind: EntryKind::File,
                    })
                    .collect())
            }
            _ => Err(Self::not_found(path)),
        }
    }

    async fn read(&self, path: &str) -> Result<ReadResult, VfsError> {
        let segments = segments(path);
        // The exec leaf (D24): read = recent launch history, newest
        // first. Because a FUSE write returns a byte count only, this
        // read is also how the job id of a launch comes back.
        if self.launcher.is_some() && segments.as_slice() == [EXEC_LEAF] {
            return Ok(text_result(self.history_text()));
        }
        let Some(id) = segments.first().copied() else {
            return Err(VfsError::NotDirectory {
                path: path.to_string(),
            });
        };
        if self.jobs.status(id).is_none() {
            return Err(Self::not_found(path));
        }
        if segments.len() == 1 {
            return Err(VfsError::NotDirectory {
                path: path.to_string(),
            });
        }
        if segments.len() != 2 {
            return Err(Self::not_found(path));
        }
        match segments[1] {
            "status" => {
                let status = self.jobs.status(id).unwrap_or_default();
                Ok(text_result(self.status_text(id, &status)))
            }
            "stdout" => Ok(text_result(self.jobs.stdout(id).unwrap_or_default())),
            "stderr" => Ok(text_result(self.jobs.stderr(id).unwrap_or_default())),
            "kill" => Err(VfsError::ReadOnly {
                path: format!("{path} (write-only)"),
            }),
            _ => Err(Self::not_found(path)),
        }
    }

    async fn write(&self, path: &str, bytes: &[u8]) -> Result<WriteResult, VfsError> {
        let segments = segments(path);
        // The exec leaf (D24): write = launch. The payload is the JSON
        // launch spec; malformed input is `InvalidInput` - the tool
        // layer surfaces its next-step message, the FUSE layer maps it
        // to EINVAL (the kernel has no message channel).
        if segments.as_slice() == [EXEC_LEAF]
            && let Some(launcher) = self.launcher.as_ref()
        {
            let request = parse_exec_request(path, bytes)?;
            // The write returns the byte count only (the FUSE
            // contract), so the job id is read back from the history.
            launcher.launch(request).await?;
            return Ok(WriteResult {
                bytes: bytes.len(),
                version: None,
            });
        }
        let Some(id) = segments.first().copied() else {
            return Err(VfsError::ReadOnly {
                path: path.to_string(),
            });
        };
        if self.jobs.status(id).is_none() {
            return Err(Self::not_found(path));
        }
        if segments.len() == 2 && segments[1] == "kill" {
            if self.jobs.cancel(id) {
                return Ok(WriteResult {
                    bytes: bytes.len(),
                    version: None,
                });
            }
            return Err(Self::not_found(path));
        }
        Err(VfsError::ReadOnly {
            path: path.to_string(),
        })
    }

    async fn stat(&self, path: &str) -> Result<Stat, VfsError> {
        let segments = segments(path);
        if segments.is_empty() {
            return Ok(Stat {
                kind: EntryKind::Directory,
                size: 0,
                version: None,
            });
        }
        if self.launcher.is_some() && segments.as_slice() == [EXEC_LEAF] {
            return Ok(Stat {
                kind: EntryKind::File,
                size: self.history_text().len() as u64,
                version: None,
            });
        }
        let id = segments[0];
        if self.jobs.status(id).is_none() {
            return Err(Self::not_found(path));
        }
        if segments.len() == 1 {
            return Ok(Stat {
                kind: EntryKind::Directory,
                size: 0,
                version: None,
            });
        }
        if segments.len() != 2 {
            return Err(Self::not_found(path));
        }
        let size = match segments[1] {
            "status" => {
                let status = self.jobs.status(id).unwrap_or_default();
                self.status_text(id, &status).len()
            }
            "stdout" => self.jobs.stdout(id).unwrap_or_default().len(),
            "stderr" => self.jobs.stderr(id).unwrap_or_default().len(),
            "kill" => 0,
            _ => return Err(Self::not_found(path)),
        };
        Ok(Stat {
            kind: EntryKind::File,
            size: size as u64,
            version: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    struct FakeJob {
        command: String,
        status: String,
        stdout: String,
        stderr: String,
        cancelled: bool,
    }

    struct FakeJobs {
        jobs: Mutex<HashMap<String, FakeJob>>,
        history: Vec<LaunchRecord>,
    }

    fn fake_jobs() -> FakeJobs {
        let mut jobs = HashMap::new();
        jobs.insert(
            "job-2".to_string(),
            FakeJob {
                command: "sleep 5".to_string(),
                status: "running".to_string(),
                stdout: String::new(),
                stderr: String::new(),
                cancelled: false,
            },
        );
        jobs.insert(
            "job-1".to_string(),
            FakeJob {
                command: "echo hello".to_string(),
                status: "completed".to_string(),
                stdout: "hello\n".to_string(),
                stderr: "warn\n".to_string(),
                cancelled: false,
            },
        );
        FakeJobs {
            jobs: Mutex::new(jobs),
            history: Vec::new(),
        }
    }

    impl Jobs for FakeJobs {
        fn list(&self) -> Vec<String> {
            self.jobs.lock().unwrap().keys().cloned().collect()
        }

        fn status(&self, id: &str) -> Option<String> {
            self.jobs
                .lock()
                .unwrap()
                .get(id)
                .map(|job| job.status.clone())
        }

        fn command(&self, id: &str) -> Option<String> {
            self.jobs
                .lock()
                .unwrap()
                .get(id)
                .map(|job| job.command.clone())
        }

        fn stdout(&self, id: &str) -> Option<String> {
            self.jobs
                .lock()
                .unwrap()
                .get(id)
                .map(|job| job.stdout.clone())
        }

        fn stderr(&self, id: &str) -> Option<String> {
            self.jobs
                .lock()
                .unwrap()
                .get(id)
                .map(|job| job.stderr.clone())
        }

        fn cancel(&self, id: &str) -> bool {
            let mut jobs = self.jobs.lock().unwrap();
            let Some(job) = jobs.get_mut(id) else {
                return false;
            };
            job.cancelled = true;
            job.status = "cancelled".to_string();
            true
        }

        fn launch_history(&self) -> Vec<LaunchRecord> {
            self.history.clone()
        }
    }

    fn provider() -> ProcProvider {
        ProcProvider::new(Arc::new(fake_jobs()), None)
    }

    #[test]
    fn spec_is_a_read_write_device() {
        let provider = provider();
        assert_eq!(provider.scheme(), "proc");
        let spec = provider.spec();
        assert_eq!(spec.backing, Backing::Device);
        assert_eq!(spec.scope, Scope::Workspace);
        assert_eq!(spec.policy, Policy::ReadWrite);
        assert!(!spec.immutable);
    }

    #[tokio::test]
    async fn list_root_lists_job_directories() {
        let provider = provider();
        let names: Vec<String> = provider
            .list("")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, ["job-1", "job-2"]);
        let entries = provider.list("").await.unwrap();
        assert!(
            entries
                .iter()
                .all(|entry| entry.kind == EntryKind::Directory)
        );
    }

    #[tokio::test]
    async fn list_job_directory_exposes_four_files() {
        let provider = provider();
        let entries = provider.list("job-1").await.unwrap();
        let names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
        assert_eq!(names, JOB_FILES);
        assert!(entries.iter().all(|entry| entry.kind == EntryKind::File));
    }

    #[tokio::test]
    async fn read_status_lists_id_command_and_status() {
        let provider = provider();
        let read = provider.read("job-1/status").await.unwrap();
        assert_eq!(read.mime, "text/plain");
        assert!(read.version.is_none());
        let text = String::from_utf8(read.bytes).unwrap();
        assert!(text.contains("id: job-1"), "{text}");
        assert!(text.contains("command: echo hello"), "{text}");
        assert!(text.contains("status: completed"), "{text}");
    }

    #[tokio::test]
    async fn read_stdout_and_stderr_return_captured_text() {
        let provider = provider();
        let stdout = provider.read("job-1/stdout").await.unwrap();
        assert_eq!(stdout.bytes, b"hello\n");
        let stderr = provider.read("job-1/stderr").await.unwrap();
        assert_eq!(stderr.bytes, b"warn\n");
        let empty = provider.read("job-2/stdout").await.unwrap();
        assert!(empty.bytes.is_empty());
    }

    #[tokio::test]
    async fn write_kill_cancels_the_job() {
        let jobs = Arc::new(fake_jobs());
        let provider = ProcProvider::new(jobs.clone(), None);
        let result = provider.write("job-1/kill", b"").await.unwrap();
        assert_eq!(result.bytes, 0);
        assert!(jobs.jobs.lock().unwrap()["job-1"].cancelled);
        let status = provider.read("job-1/status").await.unwrap();
        let text = String::from_utf8(status.bytes).unwrap();
        assert!(text.contains("status: cancelled"), "{text}");
    }

    #[tokio::test]
    async fn read_kill_is_write_only() {
        let provider = provider();
        match provider.read("job-1/kill").await {
            Err(VfsError::ReadOnly { path }) => {
                assert!(path.contains("write-only"), "{path}");
            }
            other => panic!("expected a read-only error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn write_other_paths_is_read_only() {
        let provider = provider();
        for path in ["", "job-1", "job-1/status", "job-1/stdout", "job-1/stderr"] {
            assert!(
                matches!(
                    provider.write(path, b"x").await,
                    Err(VfsError::ReadOnly { .. })
                ),
                "write {path}"
            );
        }
    }

    #[tokio::test]
    async fn unknown_job_is_not_found() {
        let provider = provider();
        for path in [
            "job-404",
            "job-404/status",
            "job-404/stdout",
            "job-404/kill",
        ] {
            assert!(
                matches!(provider.read(path).await, Err(VfsError::NotFound { .. })),
                "read {path}"
            );
        }
        assert!(matches!(
            provider.list("job-404").await,
            Err(VfsError::NotFound { .. })
        ));
        assert!(matches!(
            provider.stat("job-404").await,
            Err(VfsError::NotFound { .. })
        ));
        for path in ["job-404/kill", "job-404/stdout"] {
            assert!(
                matches!(
                    provider.write(path, b"x").await,
                    Err(VfsError::NotFound { .. })
                ),
                "write {path}"
            );
        }
    }

    #[tokio::test]
    async fn stat_reports_directories_and_file_sizes() {
        let provider = provider();
        let root = provider.stat("").await.unwrap();
        assert_eq!(root.kind, EntryKind::Directory);
        let job = provider.stat("job-1").await.unwrap();
        assert_eq!(job.kind, EntryKind::Directory);
        let stdout = provider.stat("job-1/stdout").await.unwrap();
        assert_eq!(stdout.kind, EntryKind::File);
        assert_eq!(stdout.size, "hello\n".len() as u64);
        let status = provider.stat("job-1/status").await.unwrap();
        assert_eq!(
            status.size,
            provider.read("job-1/status").await.unwrap().bytes.len() as u64
        );
        let stderr = provider.stat("job-1/stderr").await.unwrap();
        assert_eq!(stderr.size, "warn\n".len() as u64);
        let kill = provider.stat("job-1/kill").await.unwrap();
        assert_eq!(kill.size, 0);
    }

    // ---- The /proc/exec launch verb (D24) ----

    /// A launcher that records every request and answers with a fixed
    /// job id.
    struct MockLauncher {
        requests: Mutex<Vec<ExecRequest>>,
        id: String,
    }

    impl MockLauncher {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                id: "job-9".to_string(),
            })
        }

        fn recorded(&self) -> Vec<ExecRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ExecLauncher for MockLauncher {
        async fn launch(&self, req: ExecRequest) -> Result<String, VfsError> {
            self.requests.lock().unwrap().push(req);
            Ok(self.id.clone())
        }
    }

    /// Jobs whose launch history the test controls (newest first, as
    /// the trait prescribes).
    fn history_jobs(records: Vec<LaunchRecord>) -> FakeJobs {
        FakeJobs {
            jobs: Mutex::new(HashMap::new()),
            history: records,
        }
    }

    fn record(id: &str, status: &str, command: &str) -> LaunchRecord {
        LaunchRecord {
            id: id.to_string(),
            created_at: "2026-12-19T00:00:00+00:00".to_string(),
            command: command.to_string(),
            status: status.to_string(),
        }
    }

    #[tokio::test]
    async fn exec_leaf_is_visible_only_with_a_launcher() {
        let without = provider();
        let names: Vec<String> = without
            .list("")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, ["job-1", "job-2"], "no launcher: no exec leaf");
        assert!(matches!(
            without.read("exec").await,
            Err(VfsError::NotFound { .. })
        ));

        let with = ProcProvider::new(Arc::new(fake_jobs()), Some(MockLauncher::new()));
        let entries = with.list("").await.unwrap();
        let exec = entries
            .iter()
            .find(|entry| entry.name == "exec")
            .expect("the exec leaf is listed");
        assert_eq!(exec.kind, EntryKind::File);
        // The leaf is a file, not a directory.
        assert!(matches!(
            with.list("exec").await,
            Err(VfsError::NotDirectory { .. })
        ));
        let stat = with.stat("exec").await.unwrap();
        assert_eq!(stat.kind, EntryKind::File);
    }

    #[tokio::test]
    async fn exec_write_calls_the_launcher_and_returns_the_byte_count() {
        let launcher = MockLauncher::new();
        let provider = ProcProvider::new(Arc::new(fake_jobs()), Some(launcher.clone()));
        let payload = br#"{"command": "echo hi", "cwd": "/tmp", "timeout_secs": 5}"#;
        let result = provider.write("exec", payload).await.unwrap();
        // A FUSE write returns a byte count only: the job id is read
        // back from the history (documented ergonomics).
        assert_eq!(result.bytes, payload.len());
        let recorded = launcher.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].command.as_deref(), Some("echo hi"));
        assert_eq!(recorded[0].argv, None);
        assert_eq!(recorded[0].session, None);
        assert_eq!(
            recorded[0].cwd.as_deref(),
            Some(std::path::Path::new("/tmp"))
        );
        assert_eq!(recorded[0].timeout_secs, Some(5));
    }

    #[tokio::test]
    async fn exec_write_with_both_forms_carries_both_through() {
        let launcher = MockLauncher::new();
        let provider = ProcProvider::new(Arc::new(fake_jobs()), Some(launcher.clone()));
        let payload = br#"{"argv": ["echo", "hi"], "command": "echo bye"}"#;
        provider.write("exec", payload).await.unwrap();
        let recorded = launcher.recorded();
        // The provider carries both forms through; the launcher enforces
        // the argv precedence (never mix).
        assert_eq!(
            recorded[0].argv,
            Some(vec!["echo".to_string(), "hi".to_string()])
        );
        assert_eq!(recorded[0].command.as_deref(), Some("echo bye"));
    }

    #[tokio::test]
    async fn exec_malformed_payload_is_invalid_input_with_a_next_step() {
        let provider = ProcProvider::new(Arc::new(fake_jobs()), Some(MockLauncher::new()));
        for payload in [
            b"not json".as_slice(),
            b"{",
            b"[]",
            br#"{"argv": 5}"#,
            br#"{"argv": [1]}"#,
            br#"{"command": 5}"#,
            br#"{"cwd": 5}"#,
            br#"{"timeout_secs": "5"}"#,
            b"\xff\xfe",
        ] {
            let error = provider.write("exec", payload).await.unwrap_err();
            match &error {
                VfsError::InvalidInput { path, message } => {
                    assert_eq!(path, "exec", "{error}");
                    // 0002 rule 7: the message carries the next step.
                    assert!(message.contains("next:"), "{message}");
                }
                other => panic!("expected InvalidInput for {payload:?}, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn exec_read_reports_history_newest_first() {
        let jobs = history_jobs(vec![
            record("job-2", "running", "sleep 5"),
            record("job-1", "completed", "echo hello"),
        ]);
        let provider = ProcProvider::new(Arc::new(jobs), Some(MockLauncher::new()));
        let read = provider.read("exec").await.unwrap();
        let text = String::from_utf8(read.bytes).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        // Newest first: the job-2 record leads, one line per launch.
        assert!(lines[0].starts_with("job-2 "), "{text}");
        assert!(lines[0].contains("running"), "{text}");
        assert!(lines[0].contains("sleep 5"), "{text}");
        assert!(lines[1].starts_with("job-1 "), "{text}");
        assert!(lines[1].contains("completed"), "{text}");
        assert!(text.ends_with('\n'), "{text}");
        // An empty history reads as an empty file.
        let provider = ProcProvider::new(
            Arc::new(history_jobs(Vec::new())),
            Some(MockLauncher::new()),
        );
        assert!(provider.read("exec").await.unwrap().bytes.is_empty());
    }

    #[tokio::test]
    async fn exec_launcher_failure_surfaces_to_the_writer() {
        struct FailingLauncher;

        #[async_trait]
        impl ExecLauncher for FailingLauncher {
            async fn launch(&self, _req: ExecRequest) -> Result<String, VfsError> {
                Err(VfsError::Io("launch refused".to_string()))
            }
        }

        let provider = ProcProvider::new(Arc::new(fake_jobs()), Some(Arc::new(FailingLauncher)));
        let error = provider
            .write("exec", br#"{"command": "true"}"#)
            .await
            .unwrap_err();
        assert!(matches!(error, VfsError::Io(_)), "{error:?}");
    }
}
