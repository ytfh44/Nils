# Nils

English | [简体中文](README.zh.md)

A coding-agent harness built on [oi-kit](https://crates.io/crates/oi-kit-agent).

> Status: v0 is usable (daemon + ACP + FUSE namespace + minimal TUI). There is still no sandbox; do not treat it as multi-tenant isolation.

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
```

In the TUI: type a prompt and press Enter; tool activity appears as `[tool] ...`; approvals use `y` (once) / `a` (always) / `n` (deny); `/diff` shows the workspace git diff; `/new` starts a session; `/quit` exits. Read-tier tools run without asking; `write`/`edit` and `shell` ask by default; `--mode auto` skips the prompts, but an explicit `deny` still wins.

## Architecture

```text
nils (ratatui) / nils acp / editors / custom clients
                 │ ACP (WebSocket or stdio)
                 ▼
              nilsd
        ┌────────┴────────┐
     nils-core         nils-vfs
  oi-kit machine     mount table / FUSE
  tools / JSONL      /work /mem /res /help /proc
```

- **nils-vfs**: URL/path routing over a mount table (`/work` workspace, `/mem` session KV, `/res` resources, `/help` read-only docs, `/proc` session jobs), with a scheme spec per mount (`backing`, `immutable`, `scope`, `policy`) and a Linux FUSE projection.
- **nils-core**: oi-kit state machine, providers, tiered approvals, JSONL sessions, auto-compaction, and the tools (`read`, `write`, `edit`, `ls`, `grep`, `glob`, `shell`, `help`).
- **nils-acp**: stdio ACP, the loopback WS daemon, the permission round-trip, and the `nils/*` extensions.
- **nils-tui**: minimal ratatui client.

The design records under [Docs](#docs) cover specs, tiers, selectors, `/proc`, and the error mapping in depth.

## Security (read this)

v0 has **no sandbox**: `shell` runs with the current user's privileges. Approvals are a choice, not a boundary, and the read-only mount check only constrains the file tools. The default is `ask`; confirm the input is trusted before using `--mode auto` in CI/scripts. Do not drive the shell from untrusted input, and do not treat v0 as multi-tenant isolation.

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
- [v0 acceptance record](docs/acceptance-v0.md)

## License

Apache-2.0.
