# Nils

A coding-agent harness built on [oi-kit](https://crates.io/crates/oi-kit-agent).

> Status: v0 is usable (daemon + ACP + FUSE namespace + minimal TUI). There is still no sandbox; do not treat it as multi-tenant isolation.

## What works today

```bash
cargo build --workspace

target/debug/nils                 # ratatui TUI (auto-starts the daemon)
target/debug/nils daemon start    # loopback WS daemon only
target/debug/nils acp             # stdio ACP for editors
target/debug/nils run --provider mock --mode auto 'read Cargo.toml'
target/debug/nils doctor
target/debug/nils sessions list
```

In the TUI: type a prompt and press Enter; tool activity appears as `[tool] ...`; approvals use `y` (once) / `a` (always) / `n` (deny); `/diff` shows the workspace git diff; `/new` starts a session; `/quit` exits.

## Architecture

```text
nils (ratatui) / nils acp / editors / custom clients
                 │ ACP (WebSocket or stdio)
                 ▼
              nilsd
        ┌────────┴────────┐
     nils-core         nils-vfs
  oi-kit machine     per-session FUSE mount
  tools / JSONL      /work /mem /res /help
```

- **nils-core**: oi-kit state machine, providers, approvals, JSONL sessions, auto-compaction.
- **nils-vfs**: URL/path + mount table; `/work` local workspace, `/mem` session KV, `/res` read-only web+MCP resources, `/help` docs; per-session FUSE on Linux, tool-level fallback without FUSE.
- **nils-acp**: stdio ACP, loopback WS daemon, token/daemon.json, permission round-trip, `nils/ns`, `nils/sessions/list`, `nils/config/get`, `nils/diff`.
- **nils-tui**: minimal ratatui client (transcript/composer/approvals/status/diff).

## Security (read this)

v0 has **no sandbox**: `shell` runs with the current user's privileges. Approvals are a choice, not a boundary. The default is `ask`; confirm the input is trusted before using `--mode auto` in CI/scripts. Do not drive the shell from untrusted input, and do not treat v0 as multi-tenant isolation.

## Build and checks

Requires Rust 1.95.0 (pinned in `rust-toolchain.toml`).

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

FUSE tests skip automatically when `/dev/fuse` is unavailable; such machines use the degraded mode. The GitHub Actions candidate lives in `ci/github-actions.yml`; after granting the `workflow` scope, move it to `.github/workflows/ci.yml`.

## Docs

- [Why Nils does not fork goose](docs/design/0001-why-not-fork-goose.md)
- [Environment as a namespace](docs/design/0002-environment-as-namespace.md)
- [v0 bootstrap decisions](docs/design/0003-nils-bootstrap-decisions.md)
- [v0 acceptance record](docs/acceptance-v0.md)

## License

Apache-2.0.
