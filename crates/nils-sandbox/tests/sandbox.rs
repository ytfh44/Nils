//! Integration tests: real landlock + seccomp + netns enforcement (D22).
//!
//! Every test skips when the landlock probe fails or the host is not Linux
//! (the same skip pattern the FUSE tests use): on those hosts the sandbox
//! degrades to the v0 behavior, and there is nothing to enforce.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nils_sandbox::{
    SandboxConfig, SandboxNetwork, SandboxPolicy, SandboxRuntime, apply_sandbox, landlock_probe,
};

/// Skips the test when the sandbox cannot be enforced on this host, and
/// reports why (loud degradation, 0005 section 5.4).
macro_rules! require_landlock {
    () => {{
        if !cfg!(target_os = "linux") {
            eprintln!("skip: not Linux");
            return;
        }
        match landlock_probe() {
            (Some(abi), None) => {
                eprintln!("landlock ABI {abi} on this host");
                abi
            }
            (None, Some(reason)) => {
                eprintln!("skip: landlock unavailable ({reason})");
                return;
            }
            (None, None) => {
                eprintln!("skip: landlock unavailable (no reason recorded)");
                return;
            }
            (Some(_), Some(reason)) => {
                eprintln!("skip: inconsistent probe state ({reason})");
                return;
            }
        }
    }};
}

/// A unique directory under the system temp dir (the pattern the other
/// crates' tests use; this crate has no tempfile dev-dependency).
fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "nils-sandbox-itest-{}-{}-{}",
        std::process::id(),
        tag,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("create test dir");
    path
}

/// A runtime for the given network mode, probed without touching the
/// process-wide slot (tests stay independent of each other).
fn runtime_with(network: SandboxNetwork) -> SandboxRuntime {
    let config = SandboxConfig {
        network,
        ..SandboxConfig::default()
    };
    SandboxRuntime::new(&config)
}

/// Runs `command` through `sh -c` in `cwd` under the sandbox and returns
/// (stdout, stderr, exit code). A sandbox setup failure aborts the spawn:
/// that is a test failure, not a skip (the probe passed).
async fn run_sandboxed(
    command: &str,
    cwd: &Path,
    policy: &SandboxPolicy,
    runtime: &SandboxRuntime,
) -> (String, String, Option<i32>) {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        // Deterministic, locale-independent denial messages: the test hosts
        // may run in any locale.
        .env("LC_ALL", "C")
        .kill_on_drop(true);
    apply_sandbox(&mut cmd, policy, runtime).expect("sandbox setup succeeded");
    let output = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .expect("sandboxed command finished within 60s")
        .expect("sandboxed command spawned");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code(),
    )
}

/// A Vfs policy for `workspace` (the degraded-mode session shape).
fn vfs_policy(workspace: &Path, runtime: &SandboxRuntime) -> SandboxPolicy {
    let table = nils_vfs::MountTable::new(workspace).expect("mount table builds");
    SandboxPolicy::build(&table, None, workspace, runtime)
}

#[tokio::test(flavor = "multi_thread")]
async fn sandboxed_sh_writes_under_the_workspace_and_tmp() {
    require_landlock!();
    let runtime = runtime_with(SandboxNetwork::Host);
    let workspace = unique_dir("write");
    let policy = vfs_policy(&workspace, &runtime);
    let marker = format!("nils-sandbox-itest-{}-write", std::process::id());
    let ws = workspace.to_string_lossy().to_string();
    let (stdout, stderr, code) = run_sandboxed(
        &format!(
            "echo ok > {ws}/{marker}.txt; cat {ws}/{marker}.txt; echo ok > /tmp/{marker}.tmp; cat /tmp/{marker}.tmp"
        ),
        &workspace,
        &policy,
        &runtime,
    )
    .await;
    assert_eq!(code, Some(0), "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.contains("ok"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(workspace.join(format!("{marker}.txt")))
            .ok()
            .as_deref(),
        Some("ok\n"),
        "the workspace write landed"
    );
    assert!(
        Path::new(&format!("/tmp/{marker}.tmp")).exists(),
        "the /tmp write landed"
    );
    let _ = std::fs::remove_file(format!("/tmp/{marker}.tmp"));
    let _ = std::fs::remove_dir_all(&workspace);
}

#[tokio::test(flavor = "multi_thread")]
async fn sandboxed_sh_cannot_write_etc() {
    require_landlock!();
    let runtime = runtime_with(SandboxNetwork::Host);
    let workspace = unique_dir("etc-deny");
    let policy = vfs_policy(&workspace, &runtime);
    let target = format!("/etc/nils-sandbox-itest-{}-etc", std::process::id());
    let (stdout, stderr, code) = run_sandboxed(
        // `&&`: the exit code must reflect the denied write itself, not a
        // follow-up command.
        &format!("echo denied > {target} && echo SHOULD-NOT-RUN"),
        &workspace,
        &policy,
        &runtime,
    )
    .await;
    assert_ne!(
        code,
        Some(0),
        "the denied write must fail: stdout: {stdout}"
    );
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("Permission denied") || combined.contains("Operation not permitted"),
        "the denial surfaces: {combined}"
    );
    assert!(!Path::new(&target).exists(), "no file was created");
    let _ = std::fs::remove_dir_all(&workspace);
}

#[tokio::test(flavor = "multi_thread")]
async fn sandboxed_sh_cannot_write_home() {
    require_landlock!();
    let Ok(home) = std::env::var("HOME") else {
        eprintln!("skip: HOME is not set");
        return;
    };
    let runtime = runtime_with(SandboxNetwork::Host);
    let workspace = unique_dir("home-deny");
    let policy = vfs_policy(&workspace, &runtime);
    let target = format!("{home}/nils-sandbox-itest-secret-file");
    // The target must not pre-exist: a denied write never creates it, and
    // if the sandbox unexpectedly allowed it, the test cleans up below.
    let _ = std::fs::remove_file(&target);
    let (_stdout, stderr, code) = run_sandboxed(
        &format!("echo secret > {target}"),
        &workspace,
        &policy,
        &runtime,
    )
    .await;
    assert_ne!(code, Some(0), "the home write must fail: {stderr}");
    assert!(
        !Path::new(&target).exists(),
        "$HOME/secret-file was not created"
    );
    let _ = std::fs::remove_file(&target); // in case the kernel allowed it
    let _ = std::fs::remove_dir_all(&workspace);
}

#[tokio::test(flavor = "multi_thread")]
async fn sandboxed_sh_reads_usr_and_passwd() {
    require_landlock!();
    let runtime = runtime_with(SandboxNetwork::Host);
    let workspace = unique_dir("read");
    let policy = vfs_policy(&workspace, &runtime);
    let (stdout, stderr, code) = run_sandboxed(
        "head -1 /etc/passwd; ls /usr/bin >/dev/null && echo USR-OK; head -c 4 /dev/urandom | wc -c",
        &workspace,
        &policy,
        &runtime,
    )
    .await;
    assert_eq!(code, Some(0), "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.contains("root:"), "passwd is readable: {stdout}");
    assert!(stdout.contains("USR-OK"), "/usr is listable: {stdout}");
    assert!(
        stdout.trim().ends_with('4'),
        "/dev/urandom is readable: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&workspace);
}

#[tokio::test(flavor = "multi_thread")]
async fn sandboxed_sh_is_denied_ptrace() {
    require_landlock!();
    // The ptrace probe needs an interpreter: python3 when present, and the
    // test skips without it (the BPF program shape is unit-tested anyway).
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skip: python3 is not available");
        return;
    }
    let runtime = runtime_with(SandboxNetwork::Host);
    let workspace = unique_dir("ptrace");
    let policy = vfs_policy(&workspace, &runtime);
    // PTRACE_TRACEME on x86_64 (101) / aarch64 (117): the seccomp baseline
    // must answer EPERM (1) before the kernel ever sees it. The script
    // avoids single quotes so it survives the sh -c wrapping.
    let script = "import ctypes, os, sys\n\
libc = ctypes.CDLL(None, use_errno=True)\n\
libc.syscall.restype = ctypes.c_long\n\
nr = {\"x86_64\": 101, \"aarch64\": 117}.get(os.uname().machine)\n\
if nr is None:\n    sys.exit(2)\n\
r = libc.syscall(nr, 0, 0, 0, 0)\n\
errno = ctypes.get_errno()\n\
if r == -1 and errno == 1:\n    print(\"DENIED-EPERM\")\n\
else:\n    print(\"UNEXPECTED:%s:%s\" % (r, errno))\n";
    let command = format!("python3 -c '{script}'");
    let (stdout, stderr, code) = run_sandboxed(&command, &workspace, &policy, &runtime).await;
    assert_eq!(
        code,
        Some(0),
        "python failed: stdout: {stdout} stderr: {stderr}"
    );
    assert!(
        stdout.contains("DENIED-EPERM"),
        "ptrace must be denied with EPERM: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&workspace);
}

#[tokio::test(flavor = "multi_thread")]
async fn loopback_netns_has_only_lo() {
    require_landlock!();
    let runtime = runtime_with(SandboxNetwork::Loopback);
    let workspace = unique_dir("netns");
    let table = nils_vfs::MountTable::new(&workspace).expect("mount table builds");
    let policy = SandboxPolicy::build(&table, None, &workspace, &runtime);
    assert_eq!(policy.network, SandboxNetwork::Loopback);
    let (stdout, stderr, code) =
        run_sandboxed("cat /proc/net/dev", &workspace, &policy, &runtime).await;
    // A host that cannot create the namespace at all (no user namespaces):
    // the spawn aborts loudly; report and skip instead of failing.
    if code.is_none() {
        eprintln!("skip: the network namespace could not be created: {stderr}");
        return;
    }
    assert_eq!(code, Some(0), "stdout: {stdout} stderr: {stderr}");
    // /proc/net/dev: two header lines, then one line per interface.
    let interfaces: Vec<String> = stdout
        .lines()
        .filter(|line| line.contains(':') && !line.contains('|'))
        .filter_map(|line| line.split(':').next().map(str::trim))
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(
        interfaces,
        vec!["lo".to_string()],
        "the loopback namespace has only lo: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&workspace);
}

/// The Fuse-mode rule set, exercised without a live FUSE mount (the
/// derivation is path-based): work/mem follow their read-write specs, help
/// stays read-only even inside a writable namespace.
///
/// The fixture lives under `$HOME`, not `/tmp`: landlock rules are
/// recursive, and the policy grants `/tmp` writable in full (0005 section
/// 5.2), so everything below /tmp inherits that writability. Production
/// sessions keep their state dir under `$HOME`, outside the /tmp grant.
#[tokio::test(flavor = "multi_thread")]
async fn fuse_style_policy_keeps_help_read_only() {
    require_landlock!();
    let Ok(home) = std::env::var("HOME") else {
        eprintln!("skip: HOME is not set");
        return;
    };
    let runtime = runtime_with(SandboxNetwork::Host);
    let root = PathBuf::from(&home).join(format!(".nils-sandbox-itest-{}-ns", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for point in ["work", "mem", "help"] {
        std::fs::create_dir_all(root.join(point)).unwrap();
    }
    let workspace = unique_dir("ns-workspace");
    let table = nils_vfs::MountTable::new(&workspace).expect("mount table builds");
    let policy = SandboxPolicy::build(&table, Some(&root), &workspace, &runtime);
    let (stdout, stderr, code) = run_sandboxed(
        "echo w > work/f; echo m > mem/f; cat work/f mem/f",
        &root,
        &policy,
        &runtime,
    )
    .await;
    assert_eq!(code, Some(0), "stdout: {stdout} stderr: {stderr}");
    assert!(root.join("work/f").exists(), "ns/work is writable");
    assert!(root.join("mem/f").exists(), "ns/mem is writable");
    let (_stdout, stderr, code) = run_sandboxed("echo h > help/f", &root, &policy, &runtime).await;
    assert_ne!(code, Some(0), "ns/help must stay read-only: {stderr}");
    assert!(!root.join("help/f").exists(), "ns/help was not written");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&workspace);
}

/// The full wiring (D22): the `shell` tool sandboxes its children through
/// the process-wide runtime. This test binary owns the runtime slot, so it
/// initializes it once here (the nils-core test binary never does - its 158
/// baseline tests stay byte-identical).
#[tokio::test(flavor = "multi_thread")]
async fn shell_tool_sandboxes_children_end_to_end() {
    require_landlock!();
    use nils_core::NilsSession;
    use nils_core::config::ApprovalMode;
    use nils_core::namespace::NamespaceState;
    use nils_core::tools::NilsToolProvider;
    use oi_kit_agent::events::AgentEvent;
    use oi_kit_agent::operation::Emitter;
    use oi_kit_agent::tool::ToolProvider;
    use rmcp::model::CallToolRequestParams;
    use serde_json::json;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    let _ = SandboxRuntime::try_init(&SandboxConfig::default());
    let runtime = SandboxRuntime::get().expect("initialized above");
    assert!(runtime.active(), "the sandbox must be active on this host");

    let workspace = unique_dir("shell-e2e");
    let mounts = Arc::new(nils_vfs::MountTable::new(&workspace).expect("mount table"));
    let session = NilsSession::new(
        "sandbox-e2e",
        workspace.clone(),
        mounts,
        "test-provider",
        "test-model",
        ApprovalMode::Ask,
        NamespaceState::vfs(None),
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    let emit = Emitter::new(tx, CancellationToken::new());

    // A successful command runs sandboxed and its output keeps the v0 shape
    // (no UNSANDBOXED warning while landlock is available).
    let params = CallToolRequestParams::new("shell").with_arguments(
        json!({ "command": "echo e2e > sandbox-e2e.txt; cat sandbox-e2e.txt" })
            .as_object()
            .expect("object")
            .clone(),
    );
    let result = NilsToolProvider
        .call(&session, "req-1", params, &emit)
        .await
        .expect("the shell call succeeds");
    let text: String = result
        .content
        .iter()
        .filter_map(|block| block.as_text())
        .map(|text| text.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.starts_with("exit: 0"), "v0 output shape: {text}");
    assert!(text.contains("e2e"), "{text}");
    assert!(
        workspace.join("sandbox-e2e.txt").exists(),
        "the sandboxed child wrote the workspace"
    );

    // A denied path surfaces as a child failure with the next step (0002
    // rule 7): the kernel denies, the tool output points at the config knob.
    let params = CallToolRequestParams::new("shell").with_arguments(
        json!({ "command": "echo denied > /etc/nils-sandbox-itest-shell-e2e" })
            .as_object()
            .expect("object")
            .clone(),
    );
    let result = NilsToolProvider
        .call(&session, "req-2", params, &emit)
        .await
        .expect("the shell call returns an outcome");
    let text: String = result
        .content
        .iter()
        .filter_map(|block| block.as_text())
        .map(|text| text.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !text.starts_with("exit: 0"),
        "the denied write must not succeed: {text}"
    );
    assert!(
        !text.contains("exit: 0"),
        "the denial must not succeed: {text}"
    );
    assert!(
        text.contains("writable_extra"),
        "the error carries the next step: {text}"
    );
    assert!(
        !Path::new("/etc/nils-sandbox-itest-shell-e2e").exists(),
        "no file was created"
    );
    let _ = std::fs::remove_dir_all(&workspace);
}
