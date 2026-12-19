use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request, SessionACL, WriteFlags,
};
use tokio::runtime::Handle;

use crate::{EntryKind, MountTable, Spec, Stat, VfsError};

const TTL: Duration = Duration::from_secs(0);
const ROOT_INO: u64 = 1;

/// Map a [`VfsError`] to the POSIX errno reported back to the kernel.
///
/// The mapping is intentionally explicit so a mount never leaks Rust-level
/// detail: read-only violations surface as `EROFS`, missing paths as `ENOENT`,
/// wrong file types as `ENOTDIR`, sandbox escapes as `EACCES`, unknown URI
/// schemes as `EINVAL`, malformed payloads (`[`VfsError::InvalidInput`]`,
/// for example a bad `/proc/exec` launch spec) also as `EINVAL` - the
/// kernel has no message channel, so the next-step text lives at the tool
/// layer - and everything else (currently [`VfsError::Io`] and any future
/// variants) as the generic `EIO`.
fn errno(error: &VfsError) -> Errno {
    match error {
        VfsError::ReadOnly { .. } => Errno::EROFS,
        VfsError::NotFound { .. } => Errno::ENOENT,
        VfsError::NotDirectory { .. } => Errno::ENOTDIR,
        VfsError::Escape { .. } => Errno::EACCES,
        VfsError::UnknownScheme { .. } => Errno::EINVAL,
        VfsError::InvalidInput { .. } => Errno::EINVAL,
        _ => Errno::EIO,
    }
}

struct Buffer {
    path: String,
    data: Vec<u8>,
}

/// Permission bits for a path, derived only from the mount [`Spec`].
///
/// Read-only mounts advertise `0o444` so the kernel refuses writes before
/// they ever reach a provider, while writable mounts advertise `0o644`.
/// The `/proc` device mount is read-write, so its files stay writable and a
/// write to the `kill` leaf reaches the provider; writes to the other leaves
/// are rejected by the provider itself. Directories always advertise `0o755`,
/// since traversal is independent of the mount policy. No path prefix is
/// special-cased here: the spec of the longest matching mount decides.
fn perm(directory: bool, spec: &Spec) -> u16 {
    if directory {
        0o755
    } else if spec.is_read_only() {
        0o444
    } else {
        0o644
    }
}

struct State {
    paths: HashMap<u64, String>,
    inos: HashMap<String, u64>,
    next_ino: u64,
    buffers: HashMap<u64, Buffer>,
    next_fh: u64,
}

impl State {
    fn new() -> Self {
        let mut paths = HashMap::new();
        paths.insert(ROOT_INO, "/".to_string());
        let mut inos = HashMap::new();
        inos.insert("/".to_string(), ROOT_INO);
        Self {
            paths,
            inos,
            next_ino: ROOT_INO + 1,
            buffers: HashMap::new(),
            next_fh: 1,
        }
    }

    fn path(&self, ino: u64) -> Option<String> {
        self.paths.get(&ino).cloned()
    }

    fn ino(&mut self, path: &str) -> u64 {
        if let Some(ino) = self.inos.get(path) {
            return *ino;
        }
        let ino = self.next_ino;
        self.next_ino += 1;
        self.paths.insert(ino, path.to_string());
        self.inos.insert(path.to_string(), ino);
        ino
    }

    fn buffered_size(&self, path: &str) -> Option<usize> {
        self.buffered_bytes(path).map(|bytes| bytes.len())
    }

    /// Bytes of an uncommitted write buffer for `path`, the newest content of a
    /// file whose writing handle has not been released yet.
    fn buffered_bytes(&self, path: &str) -> Option<Vec<u8>> {
        self.buffers
            .values()
            .find(|buffer| buffer.path == path)
            .map(|buffer| buffer.data.clone())
    }

    fn buffer(&mut self, path: &str, data: Vec<u8>) -> u64 {
        let fh = self.next_fh;
        self.next_fh += 1;
        self.buffers.insert(
            fh,
            Buffer {
                path: path.to_string(),
                data,
            },
        );
        fh
    }
}

pub struct NilsFs {
    table: Arc<MountTable>,
    runtime: Handle,
    state: Mutex<State>,
}

impl NilsFs {
    fn new(table: Arc<MountTable>, runtime: Handle) -> Self {
        Self {
            table,
            runtime,
            state: Mutex::new(State::new()),
        }
    }

    fn path(&self, ino: u64) -> Option<String> {
        self.state.lock().unwrap().path(ino)
    }

    fn ino(&self, path: &str) -> u64 {
        self.state.lock().unwrap().ino(path)
    }

    fn join(parent: &str, name: &str) -> String {
        if parent == "/" {
            format!("/{name}")
        } else {
            format!("{parent}/{name}")
        }
    }

    async fn stat_path(&self, path: &str) -> Result<Stat, VfsError> {
        if let Some(size) = self.state.lock().unwrap().buffered_size(path) {
            return Ok(Stat {
                kind: EntryKind::File,
                size: size as u64,
                version: None,
            });
        }
        if path == "/" || self.table.is_mount_point(path) {
            return Ok(Stat {
                kind: EntryKind::Directory,
                size: 0,
                version: None,
            });
        }
        self.table.stat(path).await
    }

    fn attr(&self, req: &Request, ino: u64, stat: &Stat, path: &str) -> FileAttr {
        let directory = stat.kind == EntryKind::Directory;
        let spec: Spec = self.table.spec(path);
        let perm = perm(directory, &spec);
        let now = SystemTime::now();
        FileAttr {
            ino: INodeNo(ino),
            size: stat.size,
            blocks: stat.size.div_ceil(512),
            atime: now,
            mtime: now,
            ctime: now,
            crtime: now,
            kind: if directory {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm,
            nlink: 1,
            uid: req.uid().unwrap_or(0),
            gid: req.gid().unwrap_or(0),
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

impl Filesystem for NilsFs {
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(parent_path) = self.path(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let name = name.to_string_lossy();
        if name == "." {
            let ino = parent.0;
            let stat = Stat {
                kind: EntryKind::Directory,
                size: 0,
                version: None,
            };
            reply.entry(
                &TTL,
                &self.attr(req, ino, &stat, &parent_path),
                Generation(0),
            );
            return;
        }
        let child = Self::join(&parent_path, &name);
        let result = self.runtime.block_on(self.stat_path(&child));
        match result {
            Ok(stat) => {
                let ino = self.ino(&child);
                reply.entry(&TTL, &self.attr(req, ino, &stat, &child), Generation(0));
            }
            // Keep lookup misses as ENOENT: providers may surface a missing
            // backing path as `VfsError::Io`, and the kernel relies on ENOENT
            // here to continue with O_CREAT rather than failing the open.
            Err(_) => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let Some(path) = self.path(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        match self.runtime.block_on(self.stat_path(&path)) {
            Ok(stat) => reply.attr(&TTL, &self.attr(req, ino.0, &stat, &path)),
            Err(_) => reply.error(Errno::ENOENT),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let Some(path) = self.path(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let mut entries: Vec<(String, EntryKind)> = vec![
            (".".to_string(), EntryKind::Directory),
            ("..".to_string(), EntryKind::Directory),
        ];
        if path == "/" {
            for point in self.table.mount_points() {
                entries.push((
                    point.trim_start_matches('/').to_string(),
                    EntryKind::Directory,
                ));
            }
        } else {
            match self.runtime.block_on(self.table.list_path(&path)) {
                Ok(listed) => {
                    entries.extend(listed.into_iter().map(|entry| (entry.name, entry.kind)))
                }
                Err(error) => {
                    reply.error(errno(&error));
                    return;
                }
            }
        }
        for (index, (name, kind)) in entries.into_iter().enumerate().skip(offset as usize) {
            let child = if name == "." {
                path.clone()
            } else if name == ".." {
                "/".to_string()
            } else {
                Self::join(&path, &name)
            };
            let child_ino = self.ino(&child);
            let file_type = match kind {
                EntryKind::Directory => FileType::Directory,
                EntryKind::File => FileType::RegularFile,
            };
            if reply.add(INodeNo(child_ino), (index + 1) as u64, file_type, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _flags: OpenFlags,
        _kill: bool,
        reply: ReplyOpen,
    ) {
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if let Some(buffer) = self.state.lock().unwrap().buffers.get(&fh.0) {
            let start = offset as usize;
            if start >= buffer.data.len() {
                reply.data(&[]);
                return;
            }
            let end = (start + size as usize).min(buffer.data.len());
            reply.data(&buffer.data[start..end]);
            return;
        }
        let Some(path) = self.path(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        // A `read` arriving through another handle sees the not-yet-committed
        // bytes of a file some other handle is still writing. Serving the
        // buffer keeps a write-then-read pair consistent with the file's
        // content instead of reporting a file that does not exist yet.
        if let Some(bytes) = self.state.lock().unwrap().buffered_bytes(&path) {
            let start = offset as usize;
            if start >= bytes.len() {
                reply.data(&[]);
            } else {
                let end = (start + size as usize).min(bytes.len());
                reply.data(&bytes[start..end]);
            }
            return;
        }
        match self.runtime.block_on(self.table.read(&path)) {
            Ok(result) => {
                let start = offset as usize;
                if start >= result.bytes.len() {
                    reply.data(&[]);
                } else {
                    let end = (start + size as usize).min(result.bytes.len());
                    reply.data(&result.bytes[start..end]);
                }
            }
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        if let Some(buffer) = self.state.lock().unwrap().buffers.get_mut(&fh.0) {
            let start = offset as usize;
            if buffer.data.len() < start {
                buffer.data.resize(start, 0);
            }
            if buffer.data.len() < start + data.len() {
                buffer.data.resize(start + data.len(), 0);
            }
            buffer.data[start..start + data.len()].copy_from_slice(data);
            reply.written(data.len() as u32);
            return;
        }
        let Some(path) = self.path(ino.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let spec: Spec = self.table.spec(&path);
        if spec.is_read_only() {
            reply.error(Errno::EROFS);
            return;
        }
        let mut bytes = self
            .runtime
            .block_on(self.table.read(&path))
            .map(|result| result.bytes)
            .unwrap_or_default();
        let start = offset as usize;
        if bytes.len() < start {
            bytes.resize(start, 0);
        }
        if bytes.len() < start + data.len() {
            bytes.resize(start + data.len(), 0);
        }
        bytes[start..start + data.len()].copy_from_slice(data);
        match self.runtime.block_on(self.table.write(&path, &bytes)) {
            Ok(_) => reply.written(data.len() as u32),
            // Provider-level rejections (for example a write to a `/proc`
            // status leaf, which the device mount only accepts on `kill`,
            // or an unknown job) map through the same errno helper as every
            // other mount instead of leaking Rust-level error detail.
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        // Commit first, then drop the buffer: removing it before the write
        // leaves a window in which the file exists in neither the table nor
        // the buffer map, which a concurrent reader observes as `ENOENT`.
        let snapshot = {
            let state = self.state.lock().unwrap();
            state
                .buffers
                .get(&fh.0)
                .map(|buffer| (buffer.path.clone(), buffer.data.clone()))
        };
        let Some((path, data)) = snapshot else {
            reply.ok();
            return;
        };
        let result = self.runtime.block_on(self.table.write(&path, &data));
        self.state.lock().unwrap().buffers.remove(&fh.0);
        match result {
            Ok(_) => reply.ok(),
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        _kill: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let Some(parent_path) = self.path(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let child = Self::join(&parent_path, &name.to_string_lossy());
        let spec: Spec = self.table.spec(&child);
        if spec.is_read_only() {
            reply.error(Errno::EROFS);
            return;
        }
        let fh = self.state.lock().unwrap().buffer(&child, Vec::new());
        let stat = Stat {
            kind: EntryKind::File,
            size: 0,
            version: None,
        };
        let ino = self.ino(&child);
        let attr = self.attr(req, ino, &stat, &child);
        reply.created(
            &TTL,
            &attr,
            Generation(0),
            FileHandle(fh),
            FopenFlags::empty(),
        );
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let Some(parent_path) = self.path(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let child = Self::join(&parent_path, &name.to_string_lossy());
        match self.runtime.block_on(self.table.mkdir(&child)) {
            Ok(()) => {
                let ino = self.ino(&child);
                let stat = Stat {
                    kind: EntryKind::Directory,
                    size: 0,
                    version: None,
                };
                reply.entry(&TTL, &self.attr(req, ino, &stat, &child), Generation(0));
            }
            Err(error) => reply.error(errno(&error)),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove_child(parent, name, reply);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove_child(parent, name, reply);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        _flags: fuser::RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        let Some(from_parent) = self.path(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(to_parent) = self.path(newparent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let from = Self::join(&from_parent, &name.to_string_lossy());
        let to = Self::join(&to_parent, &newname.to_string_lossy());
        match self.runtime.block_on(self.table.rename(&from, &to)) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno(&error)),
        }
    }
}

impl NilsFs {
    fn remove_child(&self, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Some(parent_path) = self.path(parent.0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let child = Self::join(&parent_path, &name.to_string_lossy());
        match self.runtime.block_on(self.table.remove(&child)) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno(&error)),
        }
    }
}

pub struct FuseMount {
    _session: BackgroundSession,
    mountpoint: PathBuf,
}

impl FuseMount {
    pub fn mount(table: Arc<MountTable>, mountpoint: impl AsRef<Path>) -> std::io::Result<Self> {
        let mountpoint = mountpoint.as_ref().to_path_buf();
        std::fs::create_dir_all(&mountpoint)?;
        let runtime = Handle::current();
        let mut config = Config::default();
        config.mount_options = vec![
            MountOption::FSName("nils".to_string()),
            MountOption::Subtype("nils".to_string()),
            MountOption::DefaultPermissions,
        ];
        config.acl = SessionACL::Owner;
        config.n_threads = Some(2);
        config.clone_fd = false;
        let filesystem = NilsFs::new(table, runtime);
        let session = fuser::spawn_mount(filesystem, &mountpoint, &config)?;
        Ok(Self {
            _session: session,
            mountpoint,
        })
    }

    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Unmounts the filesystem and ends the session, consuming the handle.
    ///
    /// The first attempt is the fuser session's own `umount_and_join`; if
    /// that fails (for example `EBUSY` while a shell still runs inside the
    /// mount) the fallback drives `fusermount3 -u` directly. A mountpoint
    /// that is no longer a mountpoint counts as success: the mount is
    /// already gone.
    pub fn unmount(self) -> std::io::Result<()> {
        let mountpoint = self.mountpoint.clone();
        match self._session.umount_and_join() {
            Ok(()) => Ok(()),
            Err(error) => unmount_fallback(&mountpoint, error),
        }
    }
}

/// Drives `fusermount3 -u` directly after the fuser session's own unmount
/// failed. A mountpoint the helper does not know ("entry for ... not found
/// in /etc/mtab", "not a mountpoint") means the mount is already gone,
/// which a best-effort unmount treats as success.
fn unmount_fallback(mountpoint: &Path, first: std::io::Error) -> std::io::Result<()> {
    match std::process::Command::new("fusermount3")
        .arg("-u")
        .arg(mountpoint)
        .output()
    {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if message.contains("not found in") || message.contains("not a mountpoint") {
                return Ok(());
            }
            Err(std::io::Error::new(
                first.kind(),
                format!("{first}; fusermount3 -u: {message}"),
            ))
        }
        Err(error) => Err(std::io::Error::new(
            first.kind(),
            format!("{first}; fusermount3 -u: {error}"),
        )),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::MountTable;

    #[test]
    fn errno_read_only_is_erofs() {
        let error = VfsError::ReadOnly {
            path: "mem://note".to_string(),
        };
        assert_eq!(errno(&error), Errno::EROFS);
    }

    #[test]
    fn errno_not_found_is_enoent() {
        let error = VfsError::NotFound {
            path: "work/missing.txt".to_string(),
        };
        assert_eq!(errno(&error), Errno::ENOENT);
    }

    #[test]
    fn errno_not_directory_is_enotdir() {
        let error = VfsError::NotDirectory {
            path: "work/seed.txt/nested".to_string(),
        };
        assert_eq!(errno(&error), Errno::ENOTDIR);
    }

    #[test]
    fn errno_escape_is_eacces() {
        let error = VfsError::Escape {
            path: "../outside".to_string(),
        };
        assert_eq!(errno(&error), Errno::EACCES);
    }

    #[test]
    fn errno_unknown_scheme_is_einval() {
        let error = VfsError::UnknownScheme {
            scheme: "ftp".to_string(),
            known: vec!["mem".to_string(), "work".to_string()],
        };
        assert_eq!(errno(&error), Errno::EINVAL);
    }

    #[test]
    fn errno_invalid_input_is_einval() {
        let error = VfsError::InvalidInput {
            path: "exec".to_string(),
            message: "malformed JSON; next: ...".to_string(),
        };
        assert_eq!(errno(&error), Errno::EINVAL);
    }

    #[test]
    fn errno_io_is_eio() {
        let error = VfsError::Io("disk on fire".to_string());
        assert_eq!(errno(&error), Errno::EIO);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fuse_round_trip() {
        if !std::path::Path::new("/dev/fuse").exists() {
            return;
        }
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("seed.txt"), b"seed").unwrap();
        let table = Arc::new(MountTable::new(workspace.path()).unwrap());
        let mountdir = tempfile::tempdir().unwrap();
        let mountpoint = mountdir.path().join("mnt");
        let Ok(mount) = FuseMount::mount(table, &mountpoint) else {
            return;
        };

        std::fs::write(mountpoint.join("work/new.txt"), b"hello").unwrap();
        assert_eq!(
            std::fs::read_to_string(mountpoint.join("work/new.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(mountpoint.join("work/seed.txt")).unwrap(),
            "seed"
        );
        assert!(
            std::fs::read_to_string(mountpoint.join("help/README.md"))
                .unwrap()
                .contains("Nils")
        );

        std::fs::create_dir(mountpoint.join("work/dir")).unwrap();
        std::fs::rename(
            mountpoint.join("work/new.txt"),
            mountpoint.join("work/dir/moved.txt"),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(mountpoint.join("work/dir/moved.txt")).unwrap(),
            "hello"
        );
        std::fs::remove_file(mountpoint.join("work/dir/moved.txt")).unwrap();
        drop(mount);
    }

    /// A file kept open for writing must stay readable through another handle:
    /// its buffered bytes are the current content, not a missing file.
    #[tokio::test(flavor = "multi_thread")]
    async fn read_sees_a_file_that_is_still_open_for_writing() {
        if !std::path::Path::new("/dev/fuse").exists() {
            return;
        }
        use std::io::Write as _;
        let workspace = tempfile::tempdir().unwrap();
        let table = Arc::new(MountTable::new(workspace.path()).unwrap());
        let mountdir = tempfile::tempdir().unwrap();
        let mountpoint = mountdir.path().join("mnt");
        let Ok(mount) = FuseMount::mount(table, &mountpoint) else {
            return;
        };

        let path = mountpoint.join("work/live.txt");
        let mut open = std::fs::File::create(&path).unwrap();
        open.write_all(b"buffered").unwrap();
        open.flush().unwrap();
        // Same process, different handle: read must serve the live buffer.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "buffered");
        drop(open);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "buffered");
        drop(mount);
    }

    /// Minimal job registry exposing one running job for `/proc`.
    struct FakeJobs;

    impl crate::proc::Jobs for FakeJobs {
        fn list(&self) -> Vec<String> {
            vec!["job-1".to_string()]
        }

        fn status(&self, id: &str) -> Option<String> {
            (id == "job-1").then(|| "running".to_string())
        }

        fn command(&self, id: &str) -> Option<String> {
            (id == "job-1").then(|| "sleep 1".to_string())
        }

        fn stdout(&self, id: &str) -> Option<String> {
            (id == "job-1").then(|| "hello\n".to_string())
        }

        fn stderr(&self, id: &str) -> Option<String> {
            (id == "job-1").then(String::new)
        }

        fn cancel(&self, id: &str) -> bool {
            id == "job-1"
        }
    }

    fn table_with_proc() -> (tempfile::TempDir, MountTable) {
        let workspace = tempfile::tempdir().unwrap();
        let table = MountTable::new(workspace.path()).unwrap();
        table.attach_jobs(Arc::new(FakeJobs));
        (workspace, table)
    }

    #[test]
    fn perms_are_derived_from_mount_specs() {
        let (_workspace, table) = table_with_proc();
        // `/proc` is a read-write device mount: files stay writable so a
        // write to `kill` reaches the provider; the provider rejects writes
        // to the informational leaves and those surface as EROFS.
        assert!(!table.spec("/proc/job-1/kill").is_read_only());
        assert_eq!(perm(false, &table.spec("/proc/job-1/kill")), 0o644);
        assert_eq!(perm(false, &table.spec("/proc/job-1/stdout")), 0o644);
        assert_eq!(perm(true, &table.spec("/proc")), 0o755);
        // Read-only mounts advertise 0o444, independent of the path: the
        // same `ProcProvider` mounted under a read-only policy is blocked.
        table.add(
            "/jobs-ro",
            Arc::new(crate::proc::ProcProvider::new(Arc::new(FakeJobs), None)),
            crate::Policy::ReadOnly,
        );
        assert!(!table.spec("/proc/job-1/kill").is_read_only());
        assert!(table.spec("/jobs-ro/job-1/kill").is_read_only());
        assert_eq!(perm(false, &table.spec("/jobs-ro/job-1/kill")), 0o444);
        assert!(table.spec("/help/README.md").is_read_only());
        assert_eq!(perm(false, &table.spec("/help/README.md")), 0o444);
        // /res is a read-write *mount* only because /res/web supports HTTP
        // PUT write-back; /res/mcp subtrees still refuse writes provider-side.
        assert_eq!(perm(false, &table.spec("/res/web/example")), 0o644);
        // Writable mounts advertise 0o644.
        assert_eq!(perm(false, &table.spec("/work/seed.txt")), 0o644);
        assert_eq!(perm(false, &table.spec("/mem/note")), 0o644);
    }

    #[tokio::test]
    async fn res_mcp_writes_are_refused_provider_side() {
        let workspace = tempfile::tempdir().unwrap();
        let table = MountTable::new(workspace.path()).unwrap();
        // The /res mount is read-write so /res/web can write back; MCP
        // resources still have no write API, which surfaces as EROFS.
        assert_eq!(
            errno(
                &table
                    .write("/res/mcp/demo/resource", b"x")
                    .await
                    .unwrap_err()
            ),
            Errno::EROFS
        );
    }

    #[tokio::test]
    async fn proc_errors_map_through_errno() {
        let (_workspace, table) = table_with_proc();
        // Reading a job leaf works through the device mount.
        assert_eq!(
            table.read("/proc/job-1/stdout").await.unwrap().bytes,
            b"hello\n"
        );
        // `kill` accepts a write because the mount spec is read-write...
        table.write("/proc/job-1/kill", b"").await.unwrap();
        // ...while the informational leaves are read-only at the provider.
        assert_eq!(
            errno(&table.write("/proc/job-1/stdout", b"x").await.unwrap_err()),
            Errno::EROFS
        );
        assert_eq!(
            errno(&table.read("/proc/job-1/kill").await.unwrap_err()),
            Errno::EROFS
        );
        // Unknown jobs surface as ENOENT, never EIO.
        assert_eq!(
            errno(&table.write("/proc/job-404/kill", b"").await.unwrap_err()),
            Errno::ENOENT
        );
        assert_eq!(
            errno(&table.read("/proc/job-404/status").await.unwrap_err()),
            Errno::ENOENT
        );
        // The job tree lists through the same mount table readdir uses.
        let listed = table.list_path("/proc").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "job-1");
        assert_eq!(listed[0].kind, EntryKind::Directory);
    }

    /// `FuseMount::unmount` consumes the handle and releases the kernel
    /// mount; the mountpoint survives as an empty directory.
    /// A malformed `/proc/exec` payload surfaces as EINVAL through the
    /// mount table: the kernel gets the errno only, while the tool layer
    /// carries the next-step message (the split is deliberate - see the
    /// `errno` docs).
    #[tokio::test]
    async fn proc_exec_malformed_write_is_einval() {
        struct CountingLauncher(std::sync::atomic::AtomicUsize);

        #[async_trait::async_trait]
        impl crate::proc::ExecLauncher for CountingLauncher {
            async fn launch(
                &self,
                _req: crate::proc::ExecRequest,
            ) -> Result<String, crate::VfsError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok("job-9".to_string())
            }
        }

        let workspace = tempfile::tempdir().unwrap();
        let table = MountTable::new(workspace.path()).unwrap();
        let launcher = Arc::new(CountingLauncher(std::sync::atomic::AtomicUsize::new(0)));
        table.attach_jobs_with_launcher(Arc::new(FakeJobs), launcher.clone());
        // Malformed JSON: EINVAL, and the launcher is never called.
        let error = table.write("/proc/exec", b"nope").await.unwrap_err();
        assert_eq!(errno(&error), Errno::EINVAL);
        assert_eq!(launcher.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        // A valid payload reaches the launcher and writes succeed.
        table
            .write("/proc/exec", br#"{"command": "true"}"#)
            .await
            .unwrap();
        assert_eq!(launcher.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unmount_releases_the_mount() {
        if !std::path::Path::new("/dev/fuse").exists() {
            return;
        }
        let workspace = tempfile::tempdir().unwrap();
        let table = Arc::new(MountTable::new(workspace.path()).unwrap());
        let mountdir = tempfile::tempdir().unwrap();
        let mountpoint = mountdir.path().join("mnt");
        let Ok(mount) = FuseMount::mount(table, &mountpoint) else {
            return;
        };
        // The projection is live before the unmount.
        assert!(mountpoint.join("work").is_dir());
        mount.unmount().expect("unmount succeeds");
        // The mountpoint survives as an empty directory: the filesystem is
        // gone from the kernel's mount table.
        assert!(
            mountpoint.read_dir().unwrap().next().is_none(),
            "the mountpoint is empty after unmount"
        );
    }

    /// The fallback treats a mountpoint that is no longer a mountpoint
    /// ("already unmounted") as success.
    #[test]
    fn unmount_fallback_treats_a_gone_mount_as_success() {
        if std::process::Command::new("fusermount3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mountpoint = dir.path().join("never-mounted");
        std::fs::create_dir(&mountpoint).unwrap();
        let first = std::io::Error::other("probe failure");
        unmount_fallback(&mountpoint, first).expect("already unmounted is success");
    }
}
