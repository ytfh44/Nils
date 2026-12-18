//! The seccomp-bpf syscall baseline (D22, 0005 section 5.2).
//!
//! A classic BPF program (loaded with `prctl(PR_SET_SECCOMP,
//! SECCOMP_MODE_FILTER)`) denies the privilege-escalation and kernel
//! tampering syscalls with `SECCOMP_RET_ERRNO|EPERM` and allows everything
//! else. The program is built in the parent and installed in the child
//! between fork and exec; [`probe_available`] verifies the kernel accepts it
//! without ever touching the supervisor process (0005 section 5.3: the
//! supervisor is the enforcer and stays unsandboxed).

use std::io;

use libc::{c_void, sock_filter, sock_fprog};

// BPF instruction classes/opcodes (linux/bpf_common.h). libc exports them as
// __u32; the sock_filter code field is __u16, so every combination is cast.
const BPF_LOAD_SYSCALL_NR: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16; // load seccomp_data.nr (offset 0)
const BPF_JUMP_EQ_K: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
const BPF_RETURN_K: u16 = (libc::BPF_RET | libc::BPF_K) as u16;

/// The `SECCOMP_RET_ERRNO` data field: the errno the denied syscall returns.
const DENIED_ERRNO: u32 = libc::EPERM as u32;

/// Every baseline-denied syscall, as (name, number) pairs.
///
/// The numbers come from libc's symbolic `SYS_*` constants - never
/// hand-written. All 19 were verified to exist for the target architecture
/// (x86_64 primary, libc 0.2); an architecture missing one of them fails the
/// build here, and the missing entry must then be dropped with a comment.
pub fn baseline_denied() -> Vec<(&'static str, u32)> {
    vec![
        ("ptrace", libc::SYS_ptrace as u32),
        ("mount", libc::SYS_mount as u32),
        ("umount2", libc::SYS_umount2 as u32),
        ("pivot_root", libc::SYS_pivot_root as u32),
        ("bpf", libc::SYS_bpf as u32),
        ("init_module", libc::SYS_init_module as u32),
        ("finit_module", libc::SYS_finit_module as u32),
        ("delete_module", libc::SYS_delete_module as u32),
        ("kexec_load", libc::SYS_kexec_load as u32),
        ("kexec_file_load", libc::SYS_kexec_file_load as u32),
        ("acct", libc::SYS_acct as u32),
        ("keyctl", libc::SYS_keyctl as u32),
        ("add_key", libc::SYS_add_key as u32),
        ("request_key", libc::SYS_request_key as u32),
        ("iopl", libc::SYS_iopl as u32),
        ("ioperm", libc::SYS_ioperm as u32),
        ("modify_ldt", libc::SYS_modify_ldt as u32),
        ("perf_event_open", libc::SYS_perf_event_open as u32),
        ("userfaultfd", libc::SYS_userfaultfd as u32),
    ]
}

/// The baseline syscall numbers, without names.
pub fn baseline_numbers() -> Vec<u32> {
    baseline_denied()
        .into_iter()
        .map(|(_, number)| number)
        .collect()
}

/// Resolves one syscall name through the same symbolic table as the
/// baseline. `None` for names the table does not know (the caller ignores
/// them with a warning).
pub fn resolve_syscall(name: &str) -> Option<u32> {
    baseline_denied()
        .into_iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(name))
        .map(|(_, number)| number)
}

/// Builds the classic BPF program: load the syscall number, one
/// `JEQ -> RET EPERM` pair per denied syscall, and a final `RET ALLOW`.
///
/// The shape is stable (unit-tested): length `2 * denied + 2`, instruction 0
/// loads `seccomp_data.nr`, and the last instruction allows everything else.
#[must_use]
pub fn build_program(denied: &[u32]) -> Vec<sock_filter> {
    let mut program = Vec::with_capacity(2 * denied.len() + 2);
    // acc = seccomp_data.nr (the syscall number at offset 0)
    program.push(sock_filter {
        code: BPF_LOAD_SYSCALL_NR,
        jt: 0,
        jf: 0,
        k: 0,
    });
    for number in denied {
        // Match: fall through (jt=0) to the EPERM return...
        program.push(sock_filter {
            code: BPF_JUMP_EQ_K,
            jt: 0,
            jf: 1, // ...no match: skip it (jf=1)
            k: *number,
        });
        program.push(sock_filter {
            code: BPF_RETURN_K,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ERRNO | (DENIED_ERRNO & 0xffff),
        });
    }
    // Everything else is allowed.
    program.push(sock_filter {
        code: BPF_RETURN_K,
        jt: 0,
        jf: 0,
        k: libc::SECCOMP_RET_ALLOW,
    });
    program
}

/// Sets `NO_NEW_PRIVS` on the calling thread.
///
/// Required before `SECCOMP_MODE_FILTER` without `CAP_SYS_ADMIN`, and part
/// of the install order in 0005 section 5.3 (the landlock crate sets it
/// again inside `restrict_self`; the repeat is harmless).
#[allow(unsafe_code)] // FFI: prctl(PR_SET_NO_NEW_PRIVS, 1) - the first install step.
pub fn set_no_new_privs() -> io::Result<()> {
    // SAFETY: prctl with a constant option and literal arguments; no
    // pointers, no lifetime concerns.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Installs the deny filter on the calling thread: NO_NEW_PRIVS first, then
/// `PR_SET_SECCOMP, SECCOMP_MODE_FILTER` with `program`.
///
/// Must run in the child between fork and exec (the filter is irreversible
/// and inherited across exec). Returns `Err` when the kernel refuses: the
/// `pre_exec` hook turns that into an aborted exec, so a child without the
/// baseline never runs (0005 section 5.3).
#[allow(unsafe_code)] // FFI: prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &fprog) installs the BPF program.
pub fn install(program: &[sock_filter]) -> io::Result<()> {
    set_no_new_privs()?;
    let fprog = sock_fprog {
        len: program.len() as libc::c_ushort,
        filter: program.as_ptr() as *mut sock_filter,
    };
    // SAFETY: prctl reads the sock_fprog during the call; `program` and
    // `fprog` live on this stack until the syscall returns.
    unsafe {
        if libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as libc::c_uint,
            &fprog as *const sock_fprog as *const c_void,
            0,
            0,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Probes seccomp availability by forking a child that installs an allow-all
/// filter and execs `/bin/true`.
///
/// The child runs only async-signal-safe operations between fork and exec
/// (prctl, execv, _exit - no allocation, no locks), which is the safe fork
/// pattern for multithreaded processes. Exit 0: the kernel accepted the
/// filter. Exit 42: the kernel refused it. Anything else: the probe could
/// not run (missing /bin/true, fork failure) - reported as unavailable,
/// because an unverifiable baseline must not be claimed as installed.
#[allow(unsafe_code)] // FFI: fork/execv/waitpid probe child; only async-signal-safe calls before exec.
pub fn probe_available() -> io::Result<()> {
    // SAFETY: fork() in a multithreaded process is safe here because the
    // child only calls prctl/execv/_exit before exec replaces the image.
    unsafe {
        let pid = libc::fork();
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // Child: one instruction that allows everything, installed as a
            // stack array - no allocation between fork and exec.
            let program = [sock_filter {
                code: BPF_RETURN_K,
                jt: 0,
                jf: 0,
                k: libc::SECCOMP_RET_ALLOW,
            }];
            let fprog = sock_fprog {
                len: 1,
                filter: program.as_ptr() as *mut sock_filter,
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER as libc::c_uint,
                    &fprog as *const sock_fprog as *const c_void,
                    0,
                    0,
                ) != 0
            {
                libc::_exit(42);
            }
            let path = b"/bin/true\0";
            let argv: [*const libc::c_char; 2] = [path.as_ptr().cast(), std::ptr::null()];
            libc::execv(path.as_ptr().cast(), argv.as_ptr());
            libc::_exit(43);
        }
        let mut status: libc::c_int = 0;
        if libc::waitpid(pid, &mut status, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
        // wait status: the low 7 bits are the terminating signal; a normal
        // exit carries the code in the high byte.
        if status & 0x7f == 0 {
            match (status >> 8) & 0xff {
                0 => Ok(()),
                42 => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the kernel refused the seccomp filter",
                )),
                _ => Err(io::Error::other(
                    "the seccomp probe could not exec /bin/true",
                )),
            }
        } else {
            Err(io::Error::other(format!(
                "the seccomp probe child was killed by signal {}",
                status & 0x7f
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_covers_the_full_denied_list() {
        let names: Vec<&str> = baseline_denied().iter().map(|(name, _)| *name).collect();
        for expected in [
            "ptrace",
            "mount",
            "umount2",
            "pivot_root",
            "bpf",
            "init_module",
            "finit_module",
            "delete_module",
            "kexec_load",
            "kexec_file_load",
            "acct",
            "keyctl",
            "add_key",
            "request_key",
            "iopl",
            "ioperm",
            "modify_ldt",
            "perf_event_open",
            "userfaultfd",
        ] {
            assert!(
                names.contains(&expected),
                "{expected} missing from the baseline"
            );
        }
        assert_eq!(names.len(), 19);
    }

    #[test]
    fn program_shape_is_load_pairs_allow() {
        let denied = baseline_numbers();
        let program = build_program(&denied);
        // Length: load + 2 per syscall + final allow = 2 * denied + 2.
        assert_eq!(program.len(), 2 * denied.len() + 2);
        // Instruction 0 loads seccomp_data.nr.
        assert_eq!(program[0].code, BPF_LOAD_SYSCALL_NR);
        assert_eq!(program[0].k, 0);
        // Every denied syscall gets a JEQ falling through to an EPERM return.
        for (index, number) in denied.iter().enumerate() {
            let jump = &program[1 + 2 * index];
            assert_eq!(jump.code, BPF_JUMP_EQ_K);
            assert_eq!(jump.k, *number);
            assert_eq!((jump.jt, jump.jf), (0, 1));
            let ret = &program[2 + 2 * index];
            assert_eq!(ret.code, BPF_RETURN_K);
            assert_eq!(ret.k, libc::SECCOMP_RET_ERRNO | (DENIED_ERRNO & 0xffff));
        }
        // The program ends with the allow-everything return.
        let last = program.last().expect("program is non-empty");
        assert_eq!(last.code, BPF_RETURN_K);
        assert_eq!(last.k, libc::SECCOMP_RET_ALLOW);
    }

    #[test]
    fn empty_deny_set_is_still_a_valid_program() {
        let program = build_program(&[]);
        assert_eq!(program.len(), 2);
        assert_eq!(program.last().unwrap().k, libc::SECCOMP_RET_ALLOW);
    }

    #[test]
    fn resolve_syscall_matches_names_case_insensitively() {
        assert_eq!(resolve_syscall("ptrace"), Some(libc::SYS_ptrace as u32));
        assert_eq!(resolve_syscall("MOUNT"), Some(libc::SYS_mount as u32));
        assert_eq!(resolve_syscall("not-a-syscall"), None);
    }
}
