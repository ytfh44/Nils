//! Network namespace containment (D22, 0005 section 5.2).
//!
//! For `network = loopback` or `none`, the child is put into a fresh network
//! namespace in its `pre_exec` hook. For `loopback`, the loopback interface
//! is then brought up best-effort (failure ignored and documented: the child
//! stays isolated either way).

use std::io;

use crate::SandboxNetwork;

/// Puts the calling thread (the child, between fork and exec) into the
/// network namespace `network` asks for. `host` is a no-op.
///
/// On unprivileged hosts `CLONE_NEWNET` alone requires `CAP_SYS_ADMIN` and
/// fails with `EPERM`; the fallback adds `CLONE_NEWUSER`, which grants the
/// capability inside the freshly created user namespace and lets the network
/// namespace come up. File access is unaffected: the kernel compares the
/// child's global kernel uid with the file owner, independent of user
/// namespace nesting (verified empirically on the reference host), so the
/// landlock rules derived from the mount specs keep working.
pub fn enter(network: SandboxNetwork) -> io::Result<()> {
    if !network.isolates() {
        return Ok(());
    }
    unshare_netns()?;
    if network == SandboxNetwork::Loopback {
        bring_up_loopback();
    }
    Ok(())
}

/// `unshare(CLONE_NEWNET)`, with the `CLONE_NEWUSER` fallback for
/// unprivileged hosts (see [`enter`]).
#[allow(unsafe_code)] // FFI: unshare(CLONE_NEWNET) creates the network namespace.
fn unshare_netns() -> io::Result<()> {
    // SAFETY: unshare acts on the calling thread; CLONE_NEWNET/CLONE_NEWUSER
    // are constant flags, no pointers involved.
    unsafe {
        if libc::unshare(libc::CLONE_NEWNET) == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EPERM) {
            // Unprivileged host: retry inside a fresh user namespace.
            if libc::unshare(libc::CLONE_NEWNET | libc::CLONE_NEWUSER) == 0 {
                return Ok(());
            }
            return Err(io::Error::last_os_error());
        }
        Err(error)
    }
}

/// Brings the loopback interface up in the current network namespace.
///
/// Best effort, failure ignored (0005 task contract): the ioctl needs no
/// privileges inside a namespace the child owns, but a kernel that refuses
/// it leaves `lo` down - the child is still fully isolated, it just cannot
/// reach 127.0.0.1. A failed bring-up is therefore a usability issue, never
/// a containment issue, and is not worth failing the exec over.
#[allow(unsafe_code)] // FFI: AF_INET socket + SIOCSIFFLAGS|IFF_UP ioctl on lo.
fn bring_up_loopback() {
    // SAFETY: the socket fd and the ifreq live on this stack for the whole
    // block; the ioctl reads the interface flags from it.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return;
        }
        let mut request: libc::ifreq = std::mem::zeroed();
        // "lo" into the 16-byte interface name field (already zeroed).
        request.ifr_name[0] = b'l' as libc::c_char;
        request.ifr_name[1] = b'o' as libc::c_char;
        request.ifr_ifru.ifru_flags = libc::IFF_UP as libc::c_short;
        let _ = libc::ioctl(
            fd,
            libc::SIOCSIFFLAGS as libc::c_ulong,
            &mut request as *mut libc::ifreq,
        );
        libc::close(fd);
    }
}
