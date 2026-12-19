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

Landed 2026-12-19 per [0005](design/0005-unified-namespace-and-broker.md), measured against D18-D25 of [0003](design/0003-nils-bootstrap-decisions.md). `cargo fmt --check`, `cargo clippy -D warnings`, and `cargo test --workspace` all pass: 241 tests (the v0 snapshot above was measured at 126; +115 across the increments, with FUSE and landlock integration tests running for real on the development host).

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
| MCP stdio children are unsandboxed | oi-kit `spawn_stdio` exposes no Command hook | Recorded (D22); doctor surfaces it; needs an oi-kit hook |
| `/mem` and background jobs do not persist across `store.load` | A fresh `MountTable` is built per load | Pre-existing v0 property; documented in 0005 |
| Broker audit `seq` can duplicate across processes | Two writers on one audit file | Accepted under one-daemon-per-user (D5) |
| CLI and daemon CLI-tool registries can diverge | Configs differ between processes | Inherent to first-init-wins; worst case is a raw-argv pass-through error |

## 5. Conclusion

v0 core flows are usable; the CI workflow is in place but still blocked from being pushed by the external token scope. The D18-D25 increments extend the harness from "namespace in the tool layer" to "shell composing over a typed, sandboxed namespace": every increment landed with green fmt/clippy/test and an independent review pass.
