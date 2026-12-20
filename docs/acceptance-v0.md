# Nils v0 - acceptance record

> v0 acceptance snapshot from 2026-12-18, measured against D1-D17 of [0003](design/0003-nils-bootstrap-decisions.md).

## 1. Automated checks

`cargo fmt --check`, `cargo clippy -D warnings`, and `cargo test --workspace` all pass. Coverage: VFS parsing/mounting/read-only/traversal, FUSE round-trip (when `/dev/fuse` is present), web SSRF, MCP config parsing and live resource reads, ACP WS initialize, ACP permission mapping, TUI `TestBackend` rendering.

## 2. Manual flows

The six flows - headless, ACP stdio, approval round-trip, daemon/WS, TUI, and FUSE - all behave as expected under the `mock` provider.

## 3. Known gaps

| Gap | Impact | Status |
| --- | --- | --- |
| GitHub Actions workflow cannot be pushed | No CI runs yet | Blocked on the OAuth token's `workflow` scope; the workflow is committed at `.github/workflows/ci.yml` and each run waits for approval in the `ci` environment |
| `/diff` is a textual git diff | No visual diff | Usable but not final |
| TUI has no resume/fork/model picker | Minimal client only | Within v0 scope |
| No sandbox | `shell` runs with the user's privileges | Resolved by D22 (2026-12-19): agent-spawned children are contained by landlock + seccomp, default-on; see section 4 |

## 4. Post-v0 increments (D18-D25)

Landed 2026-12-19 per [0005](design/0005-unified-namespace-and-broker.md), measured against D18-D25 of [0003](design/0003-nils-bootstrap-decisions.md). `cargo fmt --check`, `cargo clippy -D warnings`, and `cargo test --workspace` all pass: 249 tests (the v0 snapshot above was measured at 126; +115 across the increments, with FUSE and landlock integration tests running for real on the development host).

| Increment | What landed | Verification |
| --- | --- | --- |
| D18/D19 | Per-session FUSE namespace (`ns/` mountpoint, `Mode::{Fuse,Vfs}`, daemon-start stale sweep) + the `ns` tool | lifecycle/cwd/degradation tests; doctor mode lines |
| D20/D21 | Broker: `nils tool` CLI + `nils/tool/call`/`nils/tool/list`, session-scoped ephemeral calls, hybrid approval channel (TTY -> session client -> deny), recursion guard, `broker.jsonl` audit | WS integration + audit-record tests; live daemon smoke |
| D22 | Sandbox: landlock policy derived from mount specs + seccomp baseline + optional netns; default-on with `[sandbox] enabled = false` escape hatch; loud degradation | integration tests: `/etc` + `$HOME` writes denied, ptrace EPERM, loopback lo-only; live broker e2e |
| D23 | CLI discovery: config-listed `[cli.tools.*]`, `--help` subcommand parsing, sha256 pins, broker-only exposure | parser fixtures, pin/collision tests, sandboxed e2e |
| D24 | `/proc/exec` launch verb: write = launch (per-launch exec-tier approval), read = history; argv direct-exec vs `command` sugar | malformed-payload EINVAL/next-step split; allow/deny/timeout tests |

New known gaps:

| Gap | Impact | Status |
| --- | --- | --- |
| _(none open — see the sweep below)_ | | |

## 5. Leftover sweep (2026-12-19)

Every item raised by the increment review passes was resolved and re-verified:

| Item | Resolution | Verification |
| --- | --- | --- |
| MCP stdio children unsandboxed | nils builds the `Command` itself, so it applies the workspace policy in `pre_exec` like every other child (D22, 0005 section 5.5); per-server opt-out `[mcp.servers.<n>] unsandboxed = true`; nilsd warns per opt-out, doctor lists them | unit (decision matrix) + code path smoke; full e2e via existing MCP fixture test |
| `/mem` and background jobs lost on `store.load` | `NilsStore` caches (MountTable, JobRegistry) per session id; `load` re-uses them, `delete` evicts | new store tests: `/mem` survives reload; background job visible via `/proc` after reload |
| Session approval mode reset to Ask on reload | `mode` persisted in `meta.json` (`#[serde(default)]`, legacy metas parse as Ask) | round-trip + legacy-parse tests |
| Broker audit `seq` could duplicate across processes | whole read-max-then-append now under `File::lock` on `broker.jsonl.lock`; malformed lines ignored when seeding | two-broker test: seqs unique and contiguous from seeded max |
| CLI and daemon CLI-tool registries could diverge | `nils tool` fetches `nils/tool/list` from the daemon and validates against it; no client-local registry; daemon unreachable -> exit 3 with a next step | end-to-end smoke: demo tool via `[cli.tools.*]`, correct subcommand accept/reject, builtin trailing-arg reject |
| `nils sessions delete` left mounts behind while the daemon ran | new `nils/sessions/delete` ACP method unmounts via the daemon's own registry; CLI routes through it, falls back to local delete with a stderr note only when the daemon is down | smoke: daemon-path delete exits 0 |
| nilsd logged nothing | `tracing_subscriber` (env-filter, default info) installed at startup; sweep/MCP warnings reach `nilsd.log` | observed in smoke run |
| `/help` and `/help/tools.md` still described M1 tools | regenerated for the ten current tools and the /proc verbs | updated assertions green |

## 6. Conclusion

v0 core flows are usable; the CI workflow is in place but still blocked from being pushed by the external token scope. The D18-D25 increments extend the harness from "namespace in the tool layer" to "shell composing over a typed, sandboxed namespace": every increment landed with green fmt/clippy/test and an independent review pass, and the review backlog raised along the way has been closed out (section 5).
