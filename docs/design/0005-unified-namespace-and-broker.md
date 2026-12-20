# Unified namespace and broker: shell as the composition layer

> Design record. It serves the per-session FUSE wiring, the broker, the sandbox, CLI discovery, and the `/proc/exec` launch verb; together with [0001](0001-why-not-fork-goose.md), [0002](0002-environment-as-namespace.md), [0003](0003-nils-bootstrap-decisions.md), and [0004](0004-spec-tiers-and-device-mounts.md) it documents the post-v0 architecture. It implements D10's `Mode::{Fuse,Vfs}` and extends [0003](0003-nils-bootstrap-decisions.md) with D18-D25.

## In one sentence

**Shell is the composition syntax, types are the policy vocabulary, the broker is the hinge, and the sandbox is the containment: when all four are present, "all tools are available in the shell" and "the P9 unified data model" are two readings of the same sentence.**

---

## 1. What v0 left open

v0 (D1-D17) built the noun half of the design - `Spec`, `Provider`, `MountTable`, the five mounts - and proved it in the tool layer. Four things remained open, and one verb was missing:

| Open item | v0 state |
| --- | --- |
| The namespace is not live for the shell | FUSE is a tested library (`FuseMount`), never mounted at runtime; the shell's cwd is the host workspace; D10's `Mode::{Fuse,Vfs}` exists only on paper |
| Tools are unreachable from the shell | No endpoint lets a script call a typed tool; the shell composes the host, not the namespace |
| Nothing contains an approved call | No sandbox: one exec approval releases the shell into user privileges (the v0 red line, kept honest in README/doctor) |
| The tool set is fixed at eight | Every capability is a code change; the CLI ecosystem (git, cargo, jq) sits outside the policy surface entirely |
| exec is not a namespace verb | `/proc` exposes jobs and `kill`, but launching is reachable only through the `shell` tool |

## 2. Decisions

Full entries land in [0003](0003-nils-bootstrap-decisions.md) as D18-D25.

| # | Decision | Where it lands |
| --- | --- | --- |
| D18 | Per-session FUSE namespace wired at runtime; `Mode::{Fuse,Vfs}` | `nils-core::namespace`, `nils-vfs::fuse` |
| D19 | `ns` model tool (read tier): mounts + generation + mode | `nils-core::tools` |
| D20 | broker = `nils tool` CLI + `nils/tool/call` WS; ephemeral, session-scoped; audit at `state_dir/audit/broker.jsonl` | `nils-core::broker`, `nils-acp`, `nils-cli` |
| D21 | Hybrid approval channel (TTY -> session client -> deny+next); recursion guard depth>=1 | `nils-core::broker`, `nils-acp` |
| D22 | Sandbox default-on for agent-spawned children: landlock (policy from Spec) + seccomp baseline + netns; nilsd installs before exec; MCP stdio children contained via the same hook (per-server `unsandboxed` opt-out) | `nils-sandbox` |
| D23 | CLI discovery: config-only `[cli.tools.*]`; broker-tool exposure only; subcommand-level tools from top-level `--help`, raw argv; sha256 pin | `nils-tools`, `nils-core::config` |
| D24 | `/proc/exec` device verb: write=launch (exec-tier approval per launch), read=history | `nils-vfs::proc` |
| D25 | JobRegistry gains cwd/env hooks (resolves the 0004 section 9 limitation) | `nils-core::jobs` |

---

## 3. Namespace completion (D18, D19, D25)

### 3.1 Layout

```text
<state_dir>/sessions/<id>/          # existing session dir (meta.json, events JSONL)
  ns/                               # per-session FUSE mountpoint, 0700 (D18)
    work/    -> local://  (Rw, the shell's cwd)
    mem/     -> mem://    (Rw)
    res/     -> mcp:// + web:// (Rw; mcp writes refused at the provider)
    help/    -> generated docs (Ro)
    proc/    -> jobs + exec device (Rw)
```

The mountpoint is a subdirectory of the session dir so the JSONL store is never shadowed by the projection. FUSE remains a projection; `MountTable` stays the source of truth (0002 section 6).

### 3.2 Mode::{Fuse,Vfs}

D10 becomes real: with `/dev/fuse` present and the mount succeeding, the session runs `Mode::Fuse`; otherwise `Mode::Vfs` and the shell keeps today's host-workspace behavior verbatim. Degradation is reported by doctor, never silent.

### 3.3 The shell's place in the namespace

In `Mode::Fuse` the shell's cwd is `ns/work`: existing relative-path commands keep working word for word, and the namespace is reachable upward (`../mem`, `../proc`). A root-level cwd was rejected: it would break every existing relative path for the sake of presentation. The shell process receives `NILS_SESSION_ID` and `NILS_BROKER_DEPTH=1` so broker calls from the shell attach to the session's world and are guarded against recursion (section 4).

### 3.4 Lifecycle

Lazy mount on session create/load; unmount on session delete; a daemon-start sweep removes stale mounts whose owner process is dead (`umount -l` fallback, logged). A session deleted while its shell still runs marks the mount stale for the sweep; jobs die with the session. Within one daemon lifetime, a session load re-uses the session's mount table and job registry from the store's per-session cache (keyed by session id, evicted on delete), so `/mem` and `/proc` stay consistent across loads; after a daemon restart they reset, which is the v0 behavior.

### 3.5 The ns tool (D19)

Read tier (`classify` already lists `ns`): no arguments; output is mode + generation + every mount's point/scheme/backing/immutable/scope/policy, using the same serialization as the ACP `nils/ns/list` extension. The help tool lists it.

### 3.6 Job hooks (D25)

`JobRegistry` gains `SpawnSpec { command, cwd, env }` and `spawn_with`; `spawn_shell` stays for compatibility. This resolves the 0004 section 9 known limitation (managed jobs inheriting the daemon environment) and is what lets background jobs run inside the namespace and under the sandbox.

---

## 4. The broker (D20, D21)

### 4.1 Surface

- CLI: `nils tool <name> [subcommand...] [--args '<json>'] [--session <id>] [--workspace <path>] [--json]`; exit codes 0 ok / 1 tool error / 2 denied / 3 daemon or config error.
- WS: `nils/tool/call` (params `{tool, args, session?, depth}`) and `nils/tool/list` (builtin + discovered tools with tier and source).
- Term: **broker** - the name 0002 section 6 already reserved for the escalation path.

### 4.2 Semantics: ephemeral, session-scoped

A broker call never appends to a conversation: the oi-kit conversation is a flat message list, and nested tool_request/response pairs would break `pending_tool_requests`. With `NILS_SESSION_ID` (injected by the shell tool) or `--session`, the call resolves against that session's `MountTable`, jobs, and workspace, so the world matches the caller's shell exactly. Without a session, a throwaway context is built from `--workspace` (default cwd): `/mem` is empty and `/proc` is jobless - documented, not a bug.

### 4.3 Approval: hybrid channel, in order

The existing `classify` + `NilsToolApproval::check` machinery is reused unchanged. An `Ask` decision routes to, in order:

1. the caller's TTY (when stdin is a terminal) - the CLI prompts y/a/n over the WS approval round-trip;
2. the attached session's connected interactive client - reusing the `session/request_permission` oneshot mechanism;
3. otherwise: deny with a `next:` step (0002 rule 7).

`auto` mode skips prompting; an explicit `deny` still wins.

### 4.4 Recursion guard

`NILS_BROKER_DEPTH` increments through every shell hop. At depth >= 1 the broker denies the `shell` tool ("nested shell is denied" with a next-step); the other seven tools are allowed at any depth. A model-driven shell therefore cannot bootstrap an unbounded broker-shell chain.

### 4.5 Audit

`state_dir/audit/broker.jsonl` (0600), one record per call: `{v, ts, seq, pid, ppid, cwd, session, tool, args (truncated to 4KB), mode, tier, decision, status, duration_ms}`. Replayable independently of any session; the nilsd log keeps its error-only role. `seq` is allocated under an exclusive lock on `broker.jsonl.lock` (std `File::lock`) covering the max-seq read and the append, so concurrent processes (nilsd, nils run, tests) can never mint duplicate seqs; malformed lines are ignored when seeding.

### 4.6 Layering

The broker lives in `nils-core` and must not depend on `nils-acp`. The approval round-trip crosses that seam through a `BrokerApproval` trait implemented by the ACP side (session routing + caller notification) and injected at daemon start.

---

## 5. The sandbox (D22)

### 5.1 Mechanism

landlock (path policy) + a seccomp baseline (BPF deny list, errno EPERM) + netns (config-selected: `host` / `loopback` / `none`). **No UNOTIF argv supervision**: it carries races (an fd is usable before the supervisor responds; argv is read from process memory) and the argv-level control plane is already the broker.

### 5.2 Policy derivation: the Spec grows teeth

| Access | Paths (default) |
| --- | --- |
| write | the session `ns/work` (Fuse) or workspace (Vfs); `/tmp`; `[sandbox] writable_extra` |
| read+exec | `/usr` `/etc` `/lib` `/lib64` `/bin` `/sbin` `/opt`; `$HOME/.cargo`, `$HOME/.rustup` (when present); the `ns` root per mount by Spec (`mem`/`res`/`proc` writable, `help` read-only); `[sandbox] read_extra` |
| everything else | no rule = denied |
| network | `host` (default, no netns) / `loopback` / `none` |
| seccomp deny | ptrace, mount, umount2, pivot_root, bpf, init_module, delete_module, kexec_load, kexec_file_load, acct, keyctl, add_key, request_key, iopl, ioperm, modify_ldt, perf_event_open, userfaultfd (+ `seccomp_deny_extra`) |

### 5.3 Scope and ownership

Every agent-spawned child is contained: shell foreground, background jobs, broker-executed commands, and `/proc/exec` launches. `nilsd` installs the filters before exec (`NO_NEW_PRIVS` -> landlock -> seccomp -> netns, in `pre_exec`). The supervisor itself is not sandboxed - it is the enforcer (0001: the harness owns the boundary).

### 5.4 Default-on with an escape hatch

`[sandbox] enabled = true` by default; `false` disables entirely; doctor reports the state. Landlock unavailable -> loud degradation: an UNSANDBOXED warning in doctor, shell output, and the audit record. Never silent, never a hard failure.

### 5.5 MCP stdio children (closed)

MCP stdio children are contained like every other agent-spawned child. nils hands oi-kit a fully built `tokio::process::Command`; the host (nils-core) attaches the same pre_exec containment (`NO_NEW_PRIVS` -> landlock with the workspace ruleset, -> seccomp, plus the configured netns) before `spawn_stdio` starts the process - no oi-kit hook is required. (The earlier "no Command hook" assessment in this section was wrong: the Command has always been constructed by nils, not oi-kit.) The policy is the workspace variant of 5.2: the session workspace writable, `/tmp` writable, system paths read, config extras honored, network per `[sandbox]`. Opt out per server with `[mcp.servers.<name>] unsandboxed = true` - never globally; nilsd warns per opted-out server at startup and `nils doctor` lists them.

---

## 6. Discovery (D23)

- **Source**: config-only (`[cli.tools.<name>]`). PATH scanning is rejected: unauditable, unpinnable, and contrary to "every command is an independent file under policy".
- **Exposure**: broker tools only - `nils tool git ...`, discoverable via help and `nils/tool/list`, **not** in the model's schema list. The CLI (`nils tool`) resolves the tool table from the daemon at call time - there is exactly one registry (the daemon's), and no client-local copy that could disagree; if the daemon cannot be reached the call fails (exit 3), there is no silent fallback. Rationale: schema overload is the scaling argument against hundreds of tools (Anthropic, "Code execution with MCP", 2025-11); discovery plus composition through the namespace beats exhaustive schemas.
- **Granularity**: top-level `--help` -> one tool per subcommand; arguments are raw argv. Per-flag typing was rejected: help text is unreliable and flag schemas are a maintenance burden. Manifest entries override tier/description/pin. Parse failure -> the command registers as a single raw-argv tool.
- **Pinning**: the sha256 of the resolved binary is recorded at registration and re-verified per call; mismatch -> deny with "re-register".
- **Collisions**: a discovered name colliding with the eight builtin tools is rejected at registration with a next-step.
- **Not built**: FUSE executable mounts (`/res/cli/<name>`) are recorded as future sugar.

---

## 7. exec as a file verb (D24)

`/proc/exec` joins the device paradigm of 0004 section 9:

- **write = launch**: JSON `{argv: [String], cwd?, timeout_secs?}` or `{command: String}`. argv is the P9-pure form (direct exec, no shell); `command` is `sh -c` sugar, documented as exec-tier shell semantics. Malformed JSON errors with a next-step (0002 rule 7).
- **read = history**: recent launches, newest first, one line each (`id ts status argv...`). History records every launch in the session registry - shell background jobs included - capped at the most recent 100. FUSE writes return a byte count, so the job id is read back from history - documented ergonomics. When both `argv` and `command` are present, `argv` wins (by design).
- **Every launch is an independent exec-tier event**: approval consults the matrix per launch, even when the writer is the `write` tool (whose own write-tier approval already passed) or a nested caller. This closes the `echo ... > /proc/exec` bypass.
- Launches run through the broker exec pipeline: policy + sandbox + JobRegistry registration; artifacts are read at `/proc/<id>/{status,stdout,stderr}` as today.

---

## 8. Anti-patterns (do not do these)

- No UNOTIF argv supervision (races; the broker already covers argv).
- No PATH-scanning discovery.
- No broker call appended to a conversation (flat-model violation).
- No silent degradation: FUSE, landlock, and the MCP `unsandboxed` opt-out all report loudly.
- No FUSE executable mounts this cycle (sugar, not substance).
- No schema-list exposure for discovered CLIs.
- Do not sandbox `nilsd` itself.
- Do not let a `/proc/exec` write inherit the writer's approval.

---

## 9. Acceptance questions (is the design sound?)

1. Can a new agent discover every capability with `ls`, `cat`, `--help`, `help://`, and `ns`?
2. Does every tool call - builtin, discovered, or `/proc/exec` - pass the same classify/tier/matrix machinery?
3. Is there any path by which a process is spawned without a sandbox (when enabled and available)? No - MCP stdio children are contained like every other child; the only way out is the per-server, loudly-reported `unsandboxed` opt-out.
4. Does a denied path always name the path and the config knob that would allow it?
5. Can a broker call be replayed from the audit record alone, without a session?
6. Does the shell's world (cwd, `../mem`, `../proc`) match the session's `MountTable` exactly?
7. Does every launch via `/proc/exec` carry its own exec-tier approval?
8. On a machine without `/dev/fuse` or landlock, is the degraded mode identical to v0 and reported as such?

---

## 10. References

- [0001](0001-why-not-fork-goose.md): the harness owns the boundary; `nilsd` is an independent supervisor.
- [0002](0002-environment-as-namespace.md): namespace rules; the v1 boundary sentence this record fulfills.
- [0003](0003-nils-bootstrap-decisions.md): D1-D17, extended here with D18-D25.
- [0004](0004-spec-tiers-and-device-mounts.md): Spec/tiers/device paradigm; section 9's job limitation resolved by D25.
- Anthropic Engineering, "Code execution with MCP: Building more efficient agents" (2025-11): the schema-overload argument behind discovery-only exposure.
