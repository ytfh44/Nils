//! `/proc` device mount: exposes the session job registry as plain files.
//!
//! Every job appears as a directory with four leaves: `status`, `stdout`, and
//! `stderr` are readable, and `kill` is write-only. The provider is agnostic
//! about where jobs actually live; the host crate injects a [`Jobs`].

use std::sync::Arc;

use async_trait::async_trait;

use crate::{
    Backing, Entry, EntryKind, Policy, Provider, ReadResult, Scope, Spec, Stat, VfsError,
    WriteResult,
};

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
}

const JOB_FILES: [&str; 4] = ["status", "stdout", "stderr", "kill"];

/// Exposes jobs as a read-mostly `/proc` tree.
pub struct ProcProvider {
    jobs: Arc<dyn Jobs>,
}

impl ProcProvider {
    pub fn new(jobs: Arc<dyn Jobs>) -> Self {
        Self { jobs }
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
                Ok(ids
                    .into_iter()
                    .map(|name| Entry {
                        name,
                        kind: EntryKind::Directory,
                    })
                    .collect())
            }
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
    }

    fn provider() -> ProcProvider {
        ProcProvider::new(Arc::new(fake_jobs()))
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
        let provider = ProcProvider::new(jobs.clone());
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
}
