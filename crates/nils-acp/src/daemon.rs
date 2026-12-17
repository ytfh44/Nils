use std::fs::File;
use std::io::Error;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nils_core::config::state_dir;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub started_at: String,
}

impl DaemonInfo {
    pub fn url(&self) -> String {
        format!("ws://127.0.0.1:{}/acp?token={}", self.port, self.token)
    }
}

pub fn path() -> PathBuf {
    state_dir().join("daemon.json")
}

pub fn write(info: &DaemonInfo) -> Result<()> {
    let path = path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    let raw = serde_json::to_string_pretty(info)?;
    std::fs::write(&temporary, raw)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&temporary, &path)?;
    Ok(())
}

pub fn read() -> Option<DaemonInfo> {
    let raw = std::fs::read_to_string(path()).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn remove() {
    let _ = std::fs::remove_file(path());
}

pub fn alive(info: &DaemonInfo) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(info.pid.to_string())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

pub fn ensure() -> Result<DaemonInfo> {
    if let Some(info) = read()
        && alive(&info)
    {
        return Ok(info);
    }
    spawn()?;
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(info) = read()
            && alive(&info)
        {
            return Ok(info);
        }
    }
    bail!("nilsd did not become ready; see {}", log_path().display())
}

fn spawn() -> Result<()> {
    let binary = daemon_binary();
    let log_path = log_path();
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let log = File::create(&log_path).context("create nilsd log")?;
    let error_log = log.try_clone()?;
    Command::new(&binary)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(error_log))
        .spawn()
        .with_context(|| format!("spawn {}", binary.display()))?;
    Ok(())
}

fn daemon_binary() -> PathBuf {
    if let Ok(path) = std::env::var("NILS_DAEMON_BIN") {
        return PathBuf::from(path);
    }
    if let Ok(current) = std::env::current_exe()
        && let Some(parent) = current.parent()
    {
        let sibling = parent.join("nilsd");
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from("nilsd")
}

pub fn log_path() -> PathBuf {
    state_dir().join("nilsd.log")
}

pub fn stop() -> Result<()> {
    if let Some(info) = read() {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(info.pid.to_string())
            .status();
    }
    remove();
    Ok(())
}

#[allow(dead_code)]
fn io_error(error: Error) -> anyhow::Error {
    anyhow::Error::new(error)
}
