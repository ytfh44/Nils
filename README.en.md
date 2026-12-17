# Nils

A coding-agent harness built on [oi-kit](https://crates.io/crates/oi-kit-agent).

> Status: v0 bootstrap in progress; not usable yet. The repository is being rebuilt from the archived goose branch. The first runnable scope is defined in `docs/design/0003-nils-bootstrap-decisions.md`.

## Goals

Nils is not another chat shell. It treats the environment as a first-class object:

- **Daemon + ACP first**: `nilsd` owns sessions, tools, and the namespace; the TUI, editors, and custom clients connect over ACP.
- **Per-session FUSE namespace**: the agent works inside `/work` `/mem` `/res` `/help` with ordinary Unix verbs instead of a pile of bespoke APIs.
- **JSONL sessions**: readable, replayable, resumable event logs; no database.
- **Boundary and freedom separated**: v0 uses approvals; the sandbox is a v1 layer, never an in-process agent module.

## Target architecture

```text
nils (ratatui) / nils acp / editors / custom clients
                 │ ACP (HTTP/WS or stdio)
                 ▼
              nilsd
        ┌────────┴────────┐
     nils-core         nils-vfs
  oi-kit machine     per-session FUSE mount
  tools / JSONL      /work /mem /res /help
```

## Build

Requires Rust 1.95.0 (pinned in `rust-toolchain.toml`).

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

Equivalent `just` recipes: `just build` / `just test` / `just check`.

## Security (read this)

v0 has **no sandbox**: `shell` runs with the current user's privileges. Approvals are a choice, not a boundary.

- The default mode is `ask`: reads are automatic; `write`/`edit`/`shell`/`mount` prompt.
- Do not drive the shell from untrusted input in v0, and do not treat it as multi-tenant isolation.
- v1 adds seccomp/landlock/netns/cgroup plus a capability broker.

## Layout

```text
crates/nils-core         sessions, machine, providers, approvals, JSONL
crates/nils-vfs          URL/path, mount table, providers, FUSE
crates/nils-tools        read/write/edit/grep/glob/ls/shell/mount/ns/help
crates/nils-acp          ACP Agent, HTTP/WS, stdio, nils/* schema
crates/nils-tui          ratatui client
crates/nils-cli          bins: nils, nilsd
crates/nils-test-support test fixtures
docs/design              design records (archive copies)
```

## Docs

- [Why Nils does not fork goose](docs/design/0001-why-not-fork-goose.md)
- [Environment as a namespace](docs/design/0002-environment-as-namespace.md)
- [v0 bootstrap decisions](docs/design/0003-nils-bootstrap-decisions.md)

## License

Apache-2.0.
