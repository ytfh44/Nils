//! Per-session FUSE namespace lifecycle (D18, implementing D10).
//!
//! One [`NamespaceRegistry`] belongs to one [`crate::store::NilsStore`]; it
//! is deliberately not process-global. The registry owns the live
//! [`FuseMount`] handles so that [`crate::session::NilsSession`] (which is
//! `Clone`) never carries a FUSE handle: [`NamespaceState`] is the plain
//! data the session needs (mode, mount root, degradation reason).
//!
//! The mountpoint of session `<id>` is `state_dir/sessions/<id>/ns`,
//! created `0700`: a subdirectory of the session dir, so the JSONL store
//! (`meta.json`, `events.jsonl`) is never shadowed by the projection
//! (0005 section 3.1).
//!
//! Mounting happens lazily on session create/load and is idempotent per
//! session id; unmounting is best effort on session delete. A mount that
//! cannot be released (a shell still runs inside it) is left for the
//! daemon-start [`sweep_stale`]: one `nilsd` runs per user (D5), so any
//! nils mount present at a fresh daemon start belongs to a dead previous
//! daemon.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
use nils_vfs::FuseMount;
use nils_vfs::{Mode, MountTable};

const MOUNTINFO: &str = "/proc/self/mountinfo";

/// The resolved namespace of one session.
///
/// This is the data [`crate::session::NilsSession`] carries: the FUSE
/// handle itself stays in the [`NamespaceRegistry`].
#[derive(Debug, Clone)]
pub struct NamespaceState {
    /// How the namespace is served (D10).
    pub mode: Mode,
    /// The FUSE mountpoint (`state_dir/sessions/<id>/ns`); `None` in
    /// [`Mode::Vfs`].
    pub ns_root: Option<PathBuf>,
    /// Why the session degraded to [`Mode::Vfs`], when it did.
    pub degraded: Option<String>,
}

impl NamespaceState {
    /// The degraded state (D10): no FUSE projection, the session keeps
    /// today's host-workspace behavior.
    pub fn vfs(degraded: Option<String>) -> Self {
        Self {
            mode: Mode::Vfs,
            ns_root: None,
            degraded,
        }
    }

    /// The live FUSE projection state.
    fn fuse(ns_root: PathBuf) -> Self {
        Self {
            mode: Mode::Fuse,
            ns_root: Some(ns_root),
            degraded: None,
        }
    }
}

/// What happened when a session's namespace was unmounted.
#[derive(Debug)]
pub enum UnmountOutcome {
    /// The registry held no mount for the session (a [`Mode::Vfs`]
    /// session or an id it never saw): nothing to unmount.
    Absent,
    /// The mount was released (or was already gone at the kernel level).
    Unmounted,
    /// The mount is still active - typically a shell still runs inside
    /// it. The caller must leave it for the daemon-start sweep instead of
    /// failing (D18: jobs die with the session, the mount is swept).
    Busy(String),
}

struct RegistryInner {
    states: HashMap<String, NamespaceState>,
    /// Live FUSE handles, keyed by session id. Gated because
    /// [`FuseMount`] only exists on Linux (D11); off Linux every session
    /// is [`Mode::Vfs`] and this map stays empty.
    #[cfg(target_os = "linux")]
    handles: HashMap<String, FuseMount>,
}

/// Maps session ids to their live namespace: the resolved
/// [`NamespaceState`] plus the [`FuseMount`] handle that serves it.
///
/// The registry is a single-owner structure guarded by its own mutex.
/// The fuser session behind [`FuseMount`] is `Send` but not `Sync`, and
/// the mutex makes the registry itself `Send + Sync` so `NilsStore` can
/// share it across threads; no `unsafe` is needed because
/// [`FuseMount`] is already `Send` (fuser forwards it for its session).
pub struct NamespaceRegistry {
    inner: Mutex<RegistryInner>,
}

impl NamespaceRegistry {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(RegistryInner {
                states: HashMap::new(),
                #[cfg(target_os = "linux")]
                handles: HashMap::new(),
            }),
        }
    }

    /// Ensures the session's namespace is live at `ns_root`, idempotently.
    ///
    /// The first call for a session id mounts the session's
    /// [`MountTable`] with FUSE when the environment allows it; later
    /// calls return the state recorded by the first one without touching
    /// the kernel. A FUSE failure never fails the call and never panics:
    /// the session degrades to [`Mode::Vfs`] with a recorded reason (D10)
    /// and session creation continues.
    pub fn ensure(
        &self,
        session_id: &str,
        mounts: Arc<MountTable>,
        ns_root: PathBuf,
    ) -> NamespaceState {
        let mut inner = self.inner.lock().unwrap();
        if let Some(state) = inner.states.get(session_id) {
            return state.clone();
        }
        #[cfg(target_os = "linux")]
        {
            let (state, handle) = mount_session(&ns_root, mounts);
            if let Some(handle) = handle {
                inner.handles.insert(session_id.to_string(), handle);
            }
            inner.states.insert(session_id.to_string(), state.clone());
            state
        }
        #[cfg(not(target_os = "linux"))]
        {
            let state = mount_session(&ns_root, mounts);
            inner.states.insert(session_id.to_string(), state.clone());
            state
        }
    }

    /// The resolved state of one session, when the registry saw it.
    pub fn state(&self, session_id: &str) -> Option<NamespaceState> {
        self.inner.lock().unwrap().states.get(session_id).cloned()
    }

    /// Best-effort unmount of the session's live mount, for session
    /// delete.
    ///
    /// [`UnmountOutcome::Busy`] means the mount is still active: the
    /// caller must leave it for the daemon-start sweep instead of failing
    /// the delete (D18).
    pub fn unmount(&self, session_id: &str) -> UnmountOutcome {
        let mut inner = self.inner.lock().unwrap();
        #[cfg(target_os = "linux")]
        {
            let Some(handle) = inner.handles.remove(session_id) else {
                // A Vfs entry (or an id the registry never saw) has no
                // handle; drop the bookkeeping either way.
                inner.states.remove(session_id);
                return UnmountOutcome::Absent;
            };
            match handle.unmount() {
                Ok(()) => {
                    inner.states.remove(session_id);
                    UnmountOutcome::Unmounted
                }
                Err(error) => UnmountOutcome::Busy(error.to_string()),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            inner.states.remove(session_id);
            UnmountOutcome::Absent
        }
    }
}

impl Default for NamespaceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Mounts `mounts` at `ns_root` and reports the resulting state.
///
/// The mountpoint is created `0700` (D18): the projection must not be
/// listable by other users. Every failure degrades to [`Mode::Vfs`] with
/// a reason instead of failing: session creation must never hard-fail
/// because of FUSE.
#[cfg(target_os = "linux")]
fn mount_session(ns_root: &Path, mounts: Arc<MountTable>) -> (NamespaceState, Option<FuseMount>) {
    if let Err(error) = prepare_mountpoint(ns_root) {
        return (
            NamespaceState::vfs(Some(format!("mountpoint {}: {error}", ns_root.display()))),
            None,
        );
    }
    if !Path::new("/dev/fuse").exists() {
        return (
            NamespaceState::vfs(Some("/dev/fuse missing".to_string())),
            None,
        );
    }
    // FuseMount::mount captures the current tokio runtime to serve FUSE
    // callbacks; without one the mount could not be served, so degrade
    // instead of panicking.
    if tokio::runtime::Handle::try_current().is_err() {
        return (
            NamespaceState::vfs(Some("no async runtime to serve the mount".to_string())),
            None,
        );
    }
    match FuseMount::mount(mounts, ns_root) {
        Ok(handle) => (NamespaceState::fuse(ns_root.to_path_buf()), Some(handle)),
        Err(error) => (
            NamespaceState::vfs(Some(format!("fuse mount failed: {error}"))),
            None,
        ),
    }
}

/// Off Linux (D11) there is no FUSE: every session runs [`Mode::Vfs`].
#[cfg(not(target_os = "linux"))]
fn mount_session(_ns_root: &Path, _mounts: Arc<MountTable>) -> NamespaceState {
    NamespaceState::vfs(Some("FUSE requires Linux (D11)".to_string()))
}

/// Creates the mountpoint directory `0700` if missing.
fn prepare_mountpoint(ns_root: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(ns_root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(ns_root, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Whether `path` is currently a mount point, per `/proc/self/mountinfo`.
///
/// Used by session delete to refuse descending into an active FUSE mount:
/// a recursive delete through a live projection would delete workspace
/// files through `/work`.
pub fn mount_active(path: &Path) -> bool {
    let Ok(target) = path.canonicalize() else {
        return false;
    };
    let Ok(raw) = std::fs::read_to_string(MOUNTINFO) else {
        return false;
    };
    mount_points(&raw)
        .into_iter()
        .any(|point| point.canonicalize().is_ok_and(|point| point == target))
}

/// Parses the mount points out of `/proc/self/mountinfo` content.
///
/// The mount point is field 5 of each line; the kernel escapes space,
/// tab, newline and backslash inside it as `\040`, `\041`, `\042` and
/// `\134`.
fn mount_points(raw: &str) -> Vec<PathBuf> {
    raw.lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            for _ in 0..4 {
                fields.next()?;
            }
            let mount_point = fields.next()?;
            Some(decode_mount_path(mount_point))
        })
        .collect()
}

/// Decodes the kernel's octal escapes in a mountinfo path field. A `\`
/// that does not introduce three octal digits is kept literally.
fn decode_mount_path(raw: &str) -> PathBuf {
    let mut decoded = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            decoded.push(character);
            continue;
        }
        let mut digits = String::new();
        let mut complete = true;
        for _ in 0..3 {
            match chars.next() {
                Some(digit @ '0'..='7') => digits.push(digit),
                _ => {
                    complete = false;
                    break;
                }
            }
        }
        if complete {
            let value = u32::from_str_radix(&digits, 8).unwrap_or(b'\\' as u32);
            decoded.push(char::from_u32(value).unwrap_or('\\'));
        } else {
            decoded.push('\\');
            decoded.push_str(&digits);
        }
    }
    PathBuf::from(decoded)
}

/// Removes FUSE mounts left behind by a dead daemon (D18 lifecycle).
///
/// One `nilsd` runs per user (D5), so any nils mount present at a fresh
/// daemon start belongs to a previous, dead daemon. For every
/// `state_dir/sessions/*/ns` with an active mount, the mount is released
/// with `fusermount3 -u`, falling back to a lazy `umount -l`, and every
/// action is logged. A missing state dir or mountinfo is a no-op.
pub fn sweep_stale(state_dir: &Path) {
    let sessions_dir = state_dir.join("sessions");
    let Ok(entries) = std::fs::read_dir(&sessions_dir) else {
        return;
    };
    let Ok(raw) = std::fs::read_to_string(MOUNTINFO) else {
        return;
    };
    let active: Vec<PathBuf> = mount_points(&raw)
        .into_iter()
        .filter_map(|point| point.canonicalize().ok())
        .collect();
    for entry in entries.flatten() {
        let ns_root = entry.path().join("ns");
        let Ok(target) = ns_root.canonicalize() else {
            continue;
        };
        if !active.contains(&target) {
            continue;
        }
        sweep_one(&ns_root);
    }
}

/// Unmounts one stale mountpoint: `fusermount3 -u` first (the same
/// helper the mount used), lazy `umount -l` as the fallback for a mount
/// the helper cannot release. Every action is logged.
fn sweep_one(ns_root: &Path) {
    match std::process::Command::new("fusermount3")
        .arg("-u")
        .arg(ns_root)
        .output()
    {
        Ok(output) if output.status.success() => {
            tracing::info!(
                mountpoint = %ns_root.display(),
                "swept stale nils mount"
            );
            return;
        }
        Ok(output) => {
            let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
            tracing::warn!(
                mountpoint = %ns_root.display(),
                %message,
                "fusermount3 -u failed; falling back to umount -l"
            );
        }
        Err(error) => {
            tracing::warn!(
                mountpoint = %ns_root.display(),
                %error,
                "fusermount3 unavailable; falling back to umount -l"
            );
        }
    }
    match std::process::Command::new("umount")
        .arg("-l")
        .arg(ns_root)
        .output()
    {
        Ok(output) if output.status.success() => {
            tracing::info!(
                mountpoint = %ns_root.display(),
                "swept stale nils mount (lazy umount)"
            );
        }
        Ok(output) => {
            let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
            tracing::error!(
                mountpoint = %ns_root.display(),
                %message,
                "could not sweep stale nils mount"
            );
        }
        Err(error) => {
            tracing::error!(
                mountpoint = %ns_root.display(),
                %error,
                "could not sweep stale nils mount"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique directory under the system temp dir, for tests that need
    /// real paths (the nils-core crate has no tempfile dev-dependency).
    fn unique_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "nils-ns-test-{}-{}-{}",
            std::process::id(),
            tag,
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test dir");
        path
    }

    #[test]
    fn registry_is_send_and_sync() {
        // The fuser session behind FuseMount is Send but not Sync; the
        // registry's mutex must make the whole registry shareable (D18).
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<NamespaceRegistry>();
        assert_send_sync::<Arc<NamespaceRegistry>>();
    }

    #[test]
    fn mountinfo_parsing_decodes_mount_points() {
        let raw = concat!(
            "36 35 98:0 /mnt1 /mnt/one rw,noatime shared:1 - ext3 /dev/root rw\n",
            "37 36 0:38 / /mnt/two\\040spaces rw shared:2 - fuse.fuse3 nils rw\n",
            "garbage line\n",
            "38 36 0:39 / /mnt/three\\134back rw - fuse.fuse3 nils rw\n",
        );
        let points = mount_points(raw);
        assert_eq!(points.len(), 3, "{points:?}");
        assert_eq!(points[0], PathBuf::from("/mnt/one"));
        assert_eq!(points[1], PathBuf::from("/mnt/two spaces"));
        assert_eq!(points[2], PathBuf::from("/mnt/three\\back"));
    }

    #[test]
    fn sweep_on_missing_state_dir_is_a_noop() {
        sweep_stale(Path::new("/nonexistent/nils-state-dir"));
    }

    #[test]
    fn ensure_without_a_runtime_degrades_to_vfs() {
        // A plain #[test] has no tokio runtime: the mount cannot be
        // served, so the session degrades instead of failing (D10). This
        // holds with or without /dev/fuse.
        let root = unique_dir("ensure-vfs");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let ns_root = root.join("sessions").join("s-1").join("ns");
        let registry = NamespaceRegistry::new();
        let mounts = Arc::new(MountTable::new(&workspace).unwrap());
        let state = registry.ensure("s-1", mounts.clone(), ns_root.clone());
        assert_eq!(state.mode, Mode::Vfs);
        assert_eq!(state.ns_root, None);
        assert!(
            state.degraded.is_some(),
            "a reason is recorded: {:?}",
            state.degraded
        );
        // Idempotent per session id: the second call returns the
        // recorded state without touching the kernel.
        let again = registry.ensure("s-1", mounts, ns_root);
        assert_eq!(again.mode, Mode::Vfs);
        assert_eq!(again.degraded, state.degraded);
        // Unmounting a Vfs session is Absent, and the entry is gone.
        assert!(matches!(registry.unmount("s-1"), UnmountOutcome::Absent));
        assert!(registry.state("s-1").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn namespace_lifecycle_mounts_work_and_unmounts() {
        if !Path::new("/dev/fuse").exists() {
            return;
        }
        let root = unique_dir("lifecycle");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("seed.txt"), b"seed").unwrap();
        // Simulate the store layout: state_dir/sessions/<id>/ns.
        let session_dir = root.join("sessions").join("s-fuse");
        std::fs::create_dir_all(&session_dir).unwrap();
        let ns_root = session_dir.join("ns");
        let registry = NamespaceRegistry::new();
        let mounts = Arc::new(MountTable::new(&workspace).unwrap());
        let state = registry.ensure("s-fuse", mounts.clone(), ns_root.clone());
        if state.mode != Mode::Fuse {
            // The mount failed in this environment (restricted /dev/fuse):
            // the degradation is still recorded, nothing else to assert.
            assert!(state.degraded.is_some());
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        assert_eq!(state.ns_root.as_deref(), Some(ns_root.as_path()));
        // The projection shows the workspace through /work, and writes
        // through the mount land in the workspace.
        assert_eq!(
            std::fs::read_to_string(ns_root.join("work/seed.txt")).unwrap(),
            "seed"
        );
        std::fs::write(ns_root.join("work/new.txt"), b"via-fuse").unwrap();
        // The write buffer commits in RELEASE, which the kernel sends
        // asynchronously to close(); poll briefly for the workspace landing.
        let mut landed = None;
        for _ in 0..40 {
            if let Ok(content) = std::fs::read_to_string(workspace.join("new.txt")) {
                landed = Some(content);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(
            landed.as_deref(),
            Some("via-fuse"),
            "the write through the mount lands in the workspace"
        );
        assert!(mount_active(&ns_root), "the mount is in mountinfo");
        // Idempotent per session id: the second call returns the same
        // state without remounting.
        let again = registry.ensure("s-fuse", mounts.clone(), ns_root.clone());
        assert_eq!(again.mode, Mode::Fuse);
        assert_eq!(again.ns_root, state.ns_root);
        // Unmount releases the mount.
        assert!(
            matches!(registry.unmount("s-fuse"), UnmountOutcome::Unmounted),
            "the registry releases the mount"
        );
        assert!(!mount_active(&ns_root), "the mount is gone from mountinfo");
        assert!(registry.state("s-fuse").is_none());
        // The underlying mountpoint is 0700 (D18). While mounted, stat goes
        // through the projection and reports the FUSE root's own bits, so
        // the check runs after the unmount.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&ns_root).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "mountpoint is 0700");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sweep_stale_removes_an_orphaned_mount() {
        if !Path::new("/dev/fuse").exists() {
            return;
        }
        let root = unique_dir("sweep");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let session_dir = root.join("sessions").join("s-orphan");
        std::fs::create_dir_all(&session_dir).unwrap();
        let ns_root = session_dir.join("ns");
        let mounts = Arc::new(MountTable::new(&workspace).unwrap());
        // Mount directly and leak the handle: that is what a dead daemon
        // leaves behind. (Dropping the FuseMount would unmount cleanly.)
        let Some(handle) = FuseMount::mount(mounts, &ns_root).ok() else {
            // Restricted environment: the mount did not come up.
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        std::mem::forget(handle);
        assert!(mount_active(&ns_root), "the orphan is mounted");
        sweep_stale(&root);
        assert!(!mount_active(&ns_root), "the sweep removed the orphan");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn store_lifecycle_mounts_loads_and_deletes() {
        if !Path::new("/dev/fuse").exists() {
            return;
        }
        use crate::config::ApprovalMode;
        use crate::store::NilsStore;
        use oi_kit_agent::machine::SessionLoader;
        let root = unique_dir("store");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let state_root = root.join("state");
        let store = NilsStore::new(&state_root);
        let session = store
            .create(
                workspace.clone(),
                "mock",
                "mock-model",
                ApprovalMode::Auto,
                None,
            )
            .expect("session creation never hard-fails on FUSE");
        if session.ns_mode != Mode::Fuse {
            // Restricted environment: the degradation is still recorded.
            assert!(session.ns_degraded.is_some());
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let ns_root = session.ns_root.clone().expect("Fuse has an ns root");
        // The mount never shadows the JSONL store: meta.json and events
        // live beside ns/, not under it.
        let session_dir = state_root.join("sessions").join(&session.id);
        assert!(session_dir.join("meta.json").exists());
        assert!(session_dir.join("events.jsonl").exists());
        assert!(ns_root.join("work").is_dir());
        // Load re-uses the live mount (idempotent per session id).
        let loaded = store.load(&session.id).await.expect("session loads");
        assert_eq!(loaded.ns_mode, Mode::Fuse);
        assert_eq!(loaded.ns_root, session.ns_root);
        // Delete unmounts and removes the session dir.
        store.delete(&session.id).expect("session deletes");
        assert!(!session_dir.exists(), "the session dir is gone");
        assert!(!mount_active(&ns_root), "the mount is gone");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A delete whose mount the registry cannot release (the owning daemon
    /// is gone and the handle was leaked) must delete the session's files
    /// but never descend into the active mount; the sweep then releases it.
    #[tokio::test(flavor = "multi_thread")]
    async fn delete_leaves_an_unreleasable_mount_to_the_sweep() {
        if !Path::new("/dev/fuse").exists() {
            return;
        }
        use crate::store::NilsStore;
        let root = unique_dir("delete-orphan");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let state_root = root.join("state");
        // An orphaned mount: the handle is leaked, so no registry holds it.
        let session_id = "s-orphan-delete";
        let session_dir = state_root.join("sessions").join(session_id);
        std::fs::create_dir_all(&session_dir).unwrap();
        let ns_root = session_dir.join("ns");
        std::fs::write(session_dir.join("meta.json"), b"{}").unwrap();
        std::fs::write(session_dir.join("events.jsonl"), b"").unwrap();
        let mounts = Arc::new(MountTable::new(&workspace).unwrap());
        let Some(handle) = FuseMount::mount(mounts, &ns_root).ok() else {
            // Restricted environment: the mount did not come up.
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        std::mem::forget(handle);
        // The store's registry is empty (the daemon that owned the mount is
        // gone), so the unmount is Absent and the active mount must survive
        // the delete for the sweep.
        let store = NilsStore::new(&state_root);
        store.delete(session_id).expect("delete continues");
        assert!(
            !session_dir.join("meta.json").exists(),
            "the session meta is deleted"
        );
        assert!(
            !session_dir.join("events.jsonl").exists(),
            "the session events are deleted"
        );
        assert!(ns_root.is_dir(), "the mounted ns/ survives");
        assert!(mount_active(&ns_root), "the orphan is still mounted");
        // The sweep then releases it.
        sweep_stale(&state_root);
        assert!(!mount_active(&ns_root), "the sweep removes the orphan");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn store_session_without_a_runtime_still_works() {
        use crate::config::ApprovalMode;
        use crate::store::NilsStore;
        let root = unique_dir("store-vfs");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let store = NilsStore::new(root.join("state"));
        // A plain #[test] has no tokio runtime, so the session degrades
        // to Vfs (D10) and creation still succeeds.
        let session = store
            .create(workspace, "mock", "mock-model", ApprovalMode::Auto, None)
            .expect("degraded session creation succeeds");
        assert_eq!(session.ns_mode, Mode::Vfs);
        assert_eq!(session.ns_root, None);
        assert!(session.ns_degraded.is_some());
        // The degraded session behaves like today: tools address the
        // MountTable directly.
        assert!(session.mounts.is_mount_point("/work"));
        let _ = std::fs::remove_dir_all(root.join("state").parent().unwrap());
    }
}
