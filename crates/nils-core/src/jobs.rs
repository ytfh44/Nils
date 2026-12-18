use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;

use nils_sandbox::SandboxPolicy;

/// Identifier for a spawned job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobId(pub u64);

impl JobId {
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for JobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "job-{}", self.0)
    }
}

impl From<u64> for JobId {
    fn from(v: u64) -> Self {
        Self(v)
    }
}

impl From<JobId> for u64 {
    fn from(v: JobId) -> Self {
        v.0
    }
}

impl std::ops::Deref for JobId {
    type Target = u64;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl PartialEq<u64> for JobId {
    fn eq(&self, other: &u64) -> bool {
        self.0 == *other
    }
}

impl PartialEq<JobId> for u64 {
    fn eq(&self, other: &JobId) -> bool {
        *self == other.0
    }
}

/// Status of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Pending,
    Running,
    Completed { code: i32 },
    Failed { code: Option<i32> },
    Cancelled,
    TimedOut,
}

impl JobStatus {
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }
    pub fn is_completed(&self) -> bool {
        matches!(self, Self::Completed { .. })
    }
    pub fn is_failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
    pub fn is_timed_out(&self) -> bool {
        matches!(self, Self::TimedOut)
    }
    pub fn is_finished(&self) -> bool {
        matches!(
            self,
            Self::Completed { .. } | Self::Failed { .. } | Self::Cancelled | Self::TimedOut
        )
    }
    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Completed { code } => Some(*code),
            Self::Failed { code } => *code,
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed { .. } => "completed",
            Self::Failed { .. } => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }
}

/// Backwards-compatible aliases.
pub type JobState = JobStatus;
pub type JobPhase = JobStatus;
pub type JobStateKind = JobStatus;

/// A ring buffer of captured output lines.
#[derive(Debug, Clone)]
pub struct RingBuffer {
    capacity: usize,
    lines: std::collections::VecDeque<String>,
}

impl RingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            lines: std::collections::VecDeque::new(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn push(&mut self, line: impl Into<String>) {
        if self.lines.len() >= self.capacity {
            self.lines.pop_front();
        }
        self.lines.push_back(line.into());
    }

    pub fn lines(&self) -> Vec<String> {
        self.lines.iter().cloned().collect()
    }

    pub fn text(&self) -> String {
        self.lines.iter().cloned().collect::<Vec<_>>().join("\n")
    }

    pub fn as_str(&self) -> String {
        self.text()
    }

    pub fn snapshot(&self) -> String {
        self.text()
    }

    pub fn clear(&mut self) {
        self.lines.clear();
    }
}

impl Default for RingBuffer {
    fn default() -> Self {
        Self::new(1000)
    }
}

impl std::fmt::Display for RingBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.text())
    }
}

/// Error returned by registry operations.
#[derive(Debug, Error)]
pub enum JobError {
    #[error("job not found: {0}")]
    NotFound(JobId),
    #[error("spawn failed: {0}")]
    Spawn(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Alias.
pub type JobRegistryError = JobError;

/// A spawn request with an explicit working directory and environment
/// (D25).
///
/// `cwd` overrides the daemon's working directory for the child. `env`
/// **replaces** the inherited environment when non-empty: the child sees
/// exactly these variables and nothing else - the foreground shell's
/// filtered environment, which resolves the 0004 section 9 limitation
/// that managed jobs inherited the daemon environment. An empty `env`
/// inherits the daemon environment, which keeps
/// [`JobRegistry::spawn_shell`]'s historical behavior.
///
/// `sandbox` carries the D22 containment for this child (the policy the
/// session's shell would apply). `None` runs it unsandboxed: the sandbox is
/// disabled, landlock is unavailable, or the process never initialized the
/// runtime - the v0 behavior, byte-identical.
#[derive(Debug, Clone, Default)]
pub struct SpawnSpec {
    /// The command string, run through `sh -c`.
    pub command: String,
    /// The child's working directory; `None` inherits the daemon's.
    pub cwd: Option<PathBuf>,
    /// The child's environment; see the type docs for the replacement
    /// semantics.
    pub env: Vec<(String, String)>,
    /// The sandbox containment for this child (D22); see the type docs.
    pub sandbox: Option<SandboxPolicy>,
}

pub struct JobRegistry {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    jobs: HashMap<JobId, Arc<Job>>,
    next: u64,
    capacity: usize,
}

pub struct Job {
    pub id: JobId,
    pub command: String,
    status: Arc<Mutex<JobStatus>>,
    stdout: Arc<Mutex<RingBuffer>>,
    stderr: Arc<Mutex<RingBuffer>>,
    child: Arc<Mutex<Option<tokio::process::Child>>>,
    task: Arc<Mutex<Option<JoinHandle<()>>>>,
    cancelled: Arc<AtomicBool>,
}

impl Job {
    pub fn id(&self) -> JobId {
        self.id
    }
    pub fn status(&self) -> JobStatus {
        *self.status.lock().unwrap()
    }
    pub fn stdout(&self) -> String {
        self.stdout.lock().unwrap().text()
    }
    pub fn stderr(&self) -> String {
        self.stderr.lock().unwrap().text()
    }
    pub fn output(&self) -> String {
        let mut s = self.stdout();
        let e = self.stderr();
        if !e.is_empty() {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(&e);
        }
        s
    }
    pub fn stdout_lines(&self) -> Vec<String> {
        self.stdout.lock().unwrap().lines()
    }
    pub fn stderr_lines(&self) -> Vec<String> {
        self.stderr.lock().unwrap().lines()
    }
    pub fn ring_stdout(&self) -> Arc<Mutex<RingBuffer>> {
        self.stdout.clone()
    }
    pub fn ring_stderr(&self) -> Arc<Mutex<RingBuffer>> {
        self.stderr.clone()
    }
    pub fn is_running(&self) -> bool {
        self.status().is_running() || self.status().is_pending()
    }
    pub fn is_finished(&self) -> bool {
        self.status().is_finished()
    }
    pub fn exit_code(&self) -> Option<i32> {
        self.status().exit_code()
    }
}

impl JobRegistry {
    pub fn new() -> Self {
        Self::with_capacity(1000)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                jobs: HashMap::new(),
                next: 1,
                capacity: capacity.max(1),
            })),
        }
    }

    pub fn default_capacity() -> usize {
        1000
    }

    fn capacity(&self) -> usize {
        self.inner.lock().unwrap().capacity
    }

    pub async fn spawn(&self, command: impl Into<String>) -> Result<JobId, JobError> {
        self.spawn_shell(command.into()).await
    }

    pub async fn spawn_shell(&self, command: String) -> Result<JobId, JobError> {
        self.spawn_with(SpawnSpec {
            command,
            cwd: None,
            env: Vec::new(),
            sandbox: None,
        })
        .await
    }

    /// Spawns [`SpawnSpec::command`] through `sh -c` with an explicit cwd
    /// and environment (D25).
    ///
    /// See [`SpawnSpec`] for the environment semantics: a non-empty `env`
    /// replaces the inherited environment, an empty one inherits it.
    ///
    /// A `sandbox` policy is applied through the process-wide
    /// [`nils_sandbox::SandboxRuntime`]: a containment setup failure aborts
    /// the spawn (a partially sandboxed child never runs, D22).
    pub async fn spawn_with(&self, spec: SpawnSpec) -> Result<JobId, JobError> {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(&spec.command);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        if !spec.env.is_empty() {
            cmd.env_clear();
            cmd.envs(spec.env.iter().cloned());
        }
        if let Some(policy) = &spec.sandbox
            && let Some(runtime) = nils_sandbox::SandboxRuntime::get()
        {
            nils_sandbox::apply_sandbox(&mut cmd, policy, runtime)
                .map_err(|error| JobError::Spawn(format!("sandbox: {error}")))?;
        }
        self.spawn_command_inner(cmd, spec.command).await
    }

    pub async fn spawn_command<I>(
        &self,
        program: impl AsRef<str>,
        args: I,
    ) -> Result<JobId, JobError>
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let program = program.as_ref().to_string();
        let collected: Vec<String> = args.into_iter().map(|a| a.as_ref().to_string()).collect();
        let mut cmd = Command::new(&program);
        cmd.args(&collected);
        let desc = if collected.is_empty() {
            program.clone()
        } else {
            format!("{} {}", program, collected.join(" "))
        };
        self.spawn_command_inner(cmd, desc).await
    }

    async fn spawn_command_inner(&self, mut cmd: Command, desc: String) -> Result<JobId, JobError> {
        let capacity = self.capacity();
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let child = Arc::new(Mutex::new(Some(child)));

        let id = {
            let mut inner = self.inner.lock().unwrap();
            let id = JobId(inner.next);
            inner.next += 1;
            id
        };

        let status = Arc::new(Mutex::new(JobStatus::Running));
        let stdout_ring = Arc::new(Mutex::new(RingBuffer::new(capacity)));
        let stderr_ring = Arc::new(Mutex::new(RingBuffer::new(capacity)));
        let cancelled = Arc::new(AtomicBool::new(false));

        let status_t = status.clone();
        let stdout_t = stdout_ring.clone();
        let stderr_t = stderr_ring.clone();
        let child_t = child.clone();
        let cancelled_t = cancelled.clone();

        let task = tokio::spawn(async move {
            async fn read_stream(
                stream: Option<tokio::process::ChildStdout>,
                buf: Arc<Mutex<RingBuffer>>,
            ) {
                if let Some(s) = stream {
                    let mut lines = BufReader::new(s).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        buf.lock().unwrap().push(line);
                    }
                }
            }
            // handle stderr type
            let stderr_stream = stderr; // Option<ChildStderr>
            let stdout_fut = read_stream(stdout, stdout_t.clone());
            let stderr_fut = async {
                if let Some(s) = stderr_stream {
                    let mut lines = BufReader::new(s).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        stderr_t.lock().unwrap().push(line);
                    }
                }
            };
            tokio::join!(stdout_fut, stderr_fut);

            let exit_status = {
                let child_opt = child_t.lock().unwrap().take();
                if let Some(mut c) = child_opt {
                    c.wait().await.ok()
                } else {
                    None
                }
            };

            if cancelled_t.load(Ordering::SeqCst) {
                *status_t.lock().unwrap() = JobStatus::Cancelled;
                return;
            }
            match exit_status {
                Some(s) if s.success() => {
                    *status_t.lock().unwrap() = JobStatus::Completed {
                        code: s.code().unwrap_or(0),
                    };
                }
                Some(s) => {
                    *status_t.lock().unwrap() = JobStatus::Failed { code: s.code() };
                }
                None => {
                    if cancelled_t.load(Ordering::SeqCst) {
                        *status_t.lock().unwrap() = JobStatus::Cancelled;
                    } else {
                        *status_t.lock().unwrap() = JobStatus::Failed { code: None };
                    }
                }
            }
        });

        let task_handle = Arc::new(Mutex::new(Some(task)));

        let job = Arc::new(Job {
            id,
            command: desc,
            status,
            stdout: stdout_ring,
            stderr: stderr_ring,
            child,
            task: task_handle,
            cancelled,
        });

        self.inner.lock().unwrap().jobs.insert(id, job);
        Ok(id)
    }

    pub fn get(&self, id: JobId) -> Result<Arc<Job>, JobError> {
        self.inner
            .lock()
            .unwrap()
            .jobs
            .get(&id)
            .cloned()
            .ok_or(JobError::NotFound(id))
    }

    pub fn status(&self, id: JobId) -> Option<JobStatus> {
        self.get(id).ok().map(|j| j.status())
    }

    pub fn stdout(&self, id: JobId) -> Option<String> {
        self.get(id).ok().map(|j| j.stdout())
    }

    pub fn stderr(&self, id: JobId) -> Option<String> {
        self.get(id).ok().map(|j| j.stderr())
    }

    pub fn output(&self, id: JobId) -> Option<String> {
        self.get(id).ok().map(|j| j.output())
    }

    pub fn cancel(&self, id: JobId) -> Result<(), JobError> {
        let job = self.get(id)?;
        job.cancelled.store(true, Ordering::SeqCst);
        {
            let mut guard = job.child.lock().unwrap();
            if let Some(child) = guard.as_mut() {
                let _ = child.start_kill();
            }
        }
        {
            let mut guard = job.task.lock().unwrap();
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
        *job.status.lock().unwrap() = JobStatus::Cancelled;
        Ok(())
    }

    pub fn kill(&self, id: JobId) -> Result<(), JobError> {
        self.cancel(id)
    }

    pub fn terminate(&self, id: JobId) -> Result<(), JobError> {
        self.cancel(id)
    }

    pub async fn cancel_async(&self, id: JobId) -> Result<(), JobError> {
        self.cancel(id)
    }

    pub async fn kill_async(&self, id: JobId) -> Result<(), JobError> {
        self.cancel(id)
    }

    pub fn remove(&self, id: JobId) -> bool {
        self.inner.lock().unwrap().jobs.remove(&id).is_some()
    }

    pub fn list(&self) -> Vec<JobId> {
        self.inner.lock().unwrap().jobs.keys().copied().collect()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn contains(&self, id: JobId) -> bool {
        self.inner.lock().unwrap().jobs.contains_key(&id)
    }

    pub async fn wait(&self, id: JobId) -> Result<JobStatus, JobError> {
        // poll until finished
        loop {
            let status = self.status(id).ok_or(JobError::NotFound(id))?;
            if status.is_finished() {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn join(&self, id: JobId) -> Result<JobStatus, JobError> {
        self.wait(id).await
    }

    pub fn job(&self, id: JobId) -> Option<Arc<Job>> {
        self.get(id).ok()
    }

    pub fn get_job(&self, id: JobId) -> Option<Arc<Job>> {
        self.job(id)
    }
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for JobRegistry {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

fn parse_job_id(raw: &str) -> Option<JobId> {
    raw.strip_prefix("job-")?.parse().ok().map(JobId)
}

impl nils_vfs::proc::Jobs for JobRegistry {
    fn list(&self) -> Vec<String> {
        JobRegistry::list(self)
            .into_iter()
            .map(|id| id.to_string())
            .collect()
    }

    fn status(&self, id: &str) -> Option<String> {
        JobRegistry::status(self, parse_job_id(id)?).map(|status| status.as_str().to_string())
    }

    fn command(&self, id: &str) -> Option<String> {
        JobRegistry::job(self, parse_job_id(id)?).map(|job| job.command.clone())
    }

    fn stdout(&self, id: &str) -> Option<String> {
        JobRegistry::stdout(self, parse_job_id(id)?)
    }

    fn stderr(&self, id: &str) -> Option<String> {
        JobRegistry::stderr(self, parse_job_id(id)?)
    }

    fn cancel(&self, id: &str) -> bool {
        let Some(id) = parse_job_id(id) else {
            return false;
        };
        JobRegistry::cancel(self, id).is_ok()
    }
}

// Free functions? None.

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawn_captures_stdout() {
        let reg = JobRegistry::new();
        let id = reg.spawn("echo hello").await.unwrap();
        let status = reg.wait(id).await.unwrap();
        assert!(status.is_completed(), "{:?}", status);
        let out = reg.stdout(id).unwrap();
        assert!(out.contains("hello"), "out={}", out);
    }

    #[tokio::test]
    async fn spawn_command_captures() {
        let reg = JobRegistry::new();
        let id = reg.spawn_command("echo", &["world"]).await.unwrap();
        let status = reg.wait(id).await.unwrap();
        assert!(status.is_completed());
        assert!(reg.stdout(id).unwrap().contains("world"));
    }

    #[tokio::test]
    async fn spawn_with_honors_cwd_and_replaces_env() {
        let reg = JobRegistry::new();
        let dir = std::env::temp_dir().join(format!("nils-jobs-test-{}-cwd", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create cwd dir");
        let id = reg
            .spawn_with(SpawnSpec {
                command: "pwd -P; echo [$NILS_TEST_VAR]; echo [${HOME-NOHOME}]".to_string(),
                cwd: Some(dir.clone()),
                env: vec![
                    (
                        "PATH".to_string(),
                        std::env::var("PATH").unwrap_or_default(),
                    ),
                    ("NILS_TEST_VAR".to_string(), "nils-value".to_string()),
                ],
                sandbox: None,
            })
            .await
            .expect("spawn_with succeeds");
        let status = reg.wait(id).await.expect("job finishes");
        assert!(status.is_completed(), "{status:?}");
        let out = reg.stdout(id).expect("stdout is captured");
        let expected = dir.canonicalize().expect("canonicalize cwd");
        assert!(
            out.contains(expected.to_string_lossy().as_ref()),
            "cwd: {out}"
        );
        assert!(out.contains("[nils-value]"), "env is injected: {out}");
        // A non-empty env replaces the inherited environment: HOME is
        // not part of the spec, so the child does not see it.
        assert!(out.contains("[NOHOME]"), "env replaces: {out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn spawn_with_empty_env_inherits() {
        let reg = JobRegistry::new();
        let id = reg
            .spawn_with(SpawnSpec {
                command: "echo [${PATH:+PATH-INHERITED}]".to_string(),
                cwd: None,
                env: Vec::new(),
                sandbox: None,
            })
            .await
            .unwrap();
        reg.wait(id).await.unwrap();
        let out = reg.stdout(id).unwrap();
        // An empty env inherits the daemon environment (spawn_shell
        // compatibility).
        assert!(out.contains("[PATH-INHERITED]"), "inheritance: {out}");
    }

    #[tokio::test]
    async fn cancel_running_job() {
        let reg = JobRegistry::new();
        let id = reg.spawn("sleep 5").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        reg.cancel(id).unwrap();
        let status = reg.status(id).unwrap();
        assert!(status.is_cancelled(), "{:?}", status);
    }

    #[tokio::test]
    async fn stderr_capture() {
        let reg = JobRegistry::new();
        let id = reg.spawn("sh -c 'echo err 1>&2'").await.unwrap();
        reg.wait(id).await.unwrap();
        assert!(reg.stderr(id).unwrap().contains("err"));
    }

    #[tokio::test]
    async fn ring_buffer_bounds() {
        let mut rb = RingBuffer::new(2);
        rb.push("a");
        rb.push("b");
        rb.push("c");
        assert_eq!(rb.lines(), vec!["b".to_string(), "c".to_string()]);
    }

    #[tokio::test]
    async fn failed_status_on_nonzero() {
        let reg = JobRegistry::new();
        let id = reg.spawn("sh -c 'exit 3'").await.unwrap();
        let status = reg.wait(id).await.unwrap();
        assert!(status.is_failed());
        assert_eq!(status.exit_code(), Some(3));
    }

    #[tokio::test]
    async fn proc_jobs_maps_registry_state() {
        let reg = JobRegistry::new();
        let id = reg.spawn("echo hello").await.unwrap();
        reg.wait(id).await.unwrap();
        let raw = id.to_string();
        assert_eq!(raw, "job-1");
        assert_eq!(
            <JobRegistry as nils_vfs::proc::Jobs>::list(&reg),
            std::slice::from_ref(&raw)
        );
        assert_eq!(
            <JobRegistry as nils_vfs::proc::Jobs>::status(&reg, &raw).as_deref(),
            Some("completed")
        );
        assert_eq!(
            <JobRegistry as nils_vfs::proc::Jobs>::command(&reg, &raw).as_deref(),
            Some("echo hello")
        );
        assert!(
            <JobRegistry as nils_vfs::proc::Jobs>::stdout(&reg, &raw)
                .unwrap()
                .contains("hello")
        );
        assert_eq!(
            <JobRegistry as nils_vfs::proc::Jobs>::stdout(&reg, "job-404"),
            None
        );
        assert!(!<JobRegistry as nils_vfs::proc::Jobs>::cancel(
            &reg, "job-404"
        ));
        assert!(<JobRegistry as nils_vfs::proc::Jobs>::cancel(&reg, &raw));
        assert_eq!(
            <JobRegistry as nils_vfs::proc::Jobs>::status(&reg, &raw).as_deref(),
            Some("cancelled")
        );
    }
}
