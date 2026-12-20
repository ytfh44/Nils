# Nils

A coding-agent harness built on [oi-kit](https://crates.io/crates/oi-kit-agent).

> Status: v0 is usable (daemon + ACP + FUSE namespace + minimal TUI). Agent-spawned children are sandboxed by default (landlock + seccomp, plus a network namespace when configured); do not treat it as multi-tenant isolation.

## Quick start

```bash
cargo build --workspace

target/debug/nils                 # ratatui TUI (auto-starts the daemon)
target/debug/nils daemon start    # loopback WS daemon only
target/debug/nils acp             # stdio ACP for editors
target/debug/nils run --provider mock --mode auto 'read Cargo.toml'
target/debug/nils doctor
target/debug/nils sessions list
target/debug/nils config show     # inspect config, including the [approval] matrix
target/debug/nils tool read --args '{"path":"/work/Cargo.toml"}'   # call a tool through the daemon (broker)
```

In the TUI: type a prompt and press Enter; tool activity appears as `[tool] ...`; approvals use `y` (once) / `a` (always) / `n` (deny); `/diff` shows the workspace git diff; `/new` starts a session; `/quit` exits. Read-tier tools run without asking; `write`/`edit` and `shell` ask by default; `--mode auto` skips the prompts, but an explicit `deny` still wins.

## Architecture

```text
nils (ratatui) / nils acp / editors / custom clients / nils tool (broker client)
                 │ ACP (WebSocket or stdio)
                 ▼
              nilsd  (supervisor; not sandboxed)
   ┌────────────┼─────────────┐
nils-core    nils-tools    nils-sandbox
machine      --help parsing  landlock/seccomp/netns
broker       → broker tools  (policy from specs)
JSONL/approvals
   │
nils-vfs: mount table / FUSE projection
/work  /mem  /res  /help  /proc (+exec verb)
```

- **nils-vfs**: URL/path routing over a mount table (`/work` workspace, `/mem` session KV, `/res` resources, `/help` read-only docs, `/proc` session jobs + the `exec` launch verb), with a scheme spec per mount (`backing`, `immutable`, `scope`, `policy`) and a Linux FUSE projection per session.
- **nils-core**: oi-kit state machine, providers, tiered approvals, JSONL sessions, auto-compaction, the tools (`read`, `write`, `edit`, `ls`, `grep`, `glob`, `shell`, `help`, `ns`), the broker (`nils tool` over the control plane), the CLI-tool registry, and the `/proc/exec` launcher.
- **nils-tools**: `--help` parsing that turns config-listed CLIs into broker tools (subcommand granularity, sha256 pins).
- **nils-sandbox**: landlock path policy derived from the mount specs, a seccomp syscall baseline, and optional network namespaces - applied to every agent-spawned child.
- **nils-acp**: stdio ACP, the loopback WS daemon, the permission round-trip, and the `nils/*` + `nils/tool/*` extensions.
- **nils-tui**: minimal ratatui client.

The design records under [Docs](#docs) cover specs, tiers, selectors, `/proc`, and the error mapping in depth.

## Security (read this)

**Sandbox (D22).** Every agent-spawned child - the `shell` tool (foreground and background jobs) and broker-executed commands - is contained by landlock (a path policy derived from the mount specs) plus a seccomp syscall baseline, and by a network namespace when `[sandbox] network` is `loopback` or `none`. The sandbox is on by default; `[sandbox] enabled = false` is the escape hatch. `nils doctor` reports the resolved state (landlock ABI, seccomp, network mode), and landlock-unavailable machines degrade loudly - an `UNSANDBOXED` warning in doctor and in shell output - with behavior identical to v0. When the sandbox denies a path a command needs, the command fails with the kernel's denial and the tool output points at `[sandbox] writable_extra` / `read_extra`.

**Approvals remain the interactive layer**: a choice users make, enforced per call (the default is `ask`). The sandbox is the containment behind that choice, not a replacement for it; confirm the input is trusted before using `--mode auto` in CI/scripts.

**The supervisor is not sandboxed**: `nilsd` runs with the current user's privileges - it is the enforcer. The trust model stays single-user; do not treat Nils as multi-tenant isolation.

MCP stdio children are contained like every other agent-spawned child (D22): nils applies the same workspace policy in the child's pre-exec hook. Per-server opt-out via `unsandboxed = true` under `[mcp.servers.<name>]`; `nils doctor` lists any opt-outs.

Do not drive the shell from untrusted input.

## Build and checks

Requires Rust 1.95.0 (pinned in `rust-toolchain.toml`).

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

FUSE tests skip automatically when `/dev/fuse` is unavailable; the tools do not depend on FUSE, so machines without it still work.

## Docs

- [Why Nils does not fork goose](docs/design/0001-why-not-fork-goose.md)
- [Environment as a namespace](docs/design/0002-environment-as-namespace.md)
- [v0 bootstrap decisions](docs/design/0003-nils-bootstrap-decisions.md)
- [Why specs, tiers, and device mounts](docs/design/0004-spec-tiers-and-device-mounts.md)
- [Unified namespace and broker](docs/design/0005-unified-namespace-and-broker.md)
- [v0 acceptance record](docs/acceptance-v0.md)

## License

Apache-2.0.
