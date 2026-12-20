# Nils v0 bootstrap decisions

> Decision snapshot. When a decision changes, update this file and the affected module together.

## 1. Decision table

| # | Decision | Where it lands |
| --- | --- | --- |
| D1 | The old goose `main` is archived as `archive/goose-1.64`; `main` is an orphan Nils workspace | branches/tags |
| D2 | Use crates.io `0.1.0-alpha.16` for oi-kit, exact pin, no vendoring | workspace dependencies |
| D3 | Daemon + ACP first; the TUI is the minimal client within v0 | `nils-acp`/`nilsd`/`nils-tui` |
| D4 | URL/VFS first; FUSE is v0 core, sandbox later | `nils-vfs` |
| D5 | One `nilsd` per user; loopback HTTP/WS ACP + random port + bearer token; `nils acp` embeds core over stdio | `nilsd`/`nils-acp` |
| D6 | One FUSE mount per session | `nils-vfs::fuse` |
| D7 | FUSE is rw overall; `/work` `/mem` rw, `/res` `/help` ro | mount policy |
| D8 | `/res` serves MCP resources + web fetches in v0, read-only | `nils-vfs::res` |
| D9 | Namespace takes effect live; `ns` carries generation; changes are written to JSONL | `MountTable` |
| D10 | Without FUSE, fall back to tool-level VFS; UI marks degraded | `Mode::{Fuse,Vfs}` |
| D11 | Linux-only v0; `fuser 0.20` | `cfg(target_os = "linux")` |
| D12 | JSONL event log; no database | `nils-core::store` |
| D13 | Use oi-kit auto-compaction (in-band, threshold 0.8) | `CompactionOperation` |
| D14 | Default `ask`: reads automatic, write/edit/shell/mount ask | `NilsToolApproval` |
| D15 | `nils`/`nils run` start `nilsd` automatically | `nils-cli` |
| D16 | `clap` + `ratatui 0.30` + `crossterm 0.29` | CLI/TUI |
| D17 | English-only comments and documentation; Apache-2.0 | whole repository |
| D18 | Per-session FUSE namespace wired at runtime; `Mode::{Fuse,Vfs}` (implements D10) | `nils-core::namespace`, `nils-vfs::fuse` |
| D19 | `ns` model tool (read tier): mounts + generation + mode | `nils-core::tools` |
| D20 | broker = `nils tool` CLI + `nils/tool/call` WS; ephemeral, session-scoped; audit at `state_dir/audit/broker.jsonl` | `nils-core::broker`, `nils-acp`, `nils-cli` |
| D21 | Hybrid approval channel (TTY -> session client -> deny+next); recursion guard depth>=1 | `nils-core::broker`, `nils-acp` |
| D22 | Sandbox default-on for agent-spawned children: landlock (policy from Spec) + seccomp baseline + netns; nilsd installs before exec; MCP stdio children contained via the same hook (per-server `unsandboxed` opt-out) | `nils-sandbox` |
| D23 | CLI discovery: config-only `[cli.tools.*]`; broker-tool exposure only; subcommand-level tools from top-level `--help`, raw argv; sha256 pin | `nils-tools`, `nils-core::config` |
| D24 | `/proc/exec` device verb: write=launch (exec-tier approval per launch), read=history | `nils-vfs::proc` |
| D25 | JobRegistry gains cwd/env hooks (resolves the 0004 section 9 limitation) | `nils-core::jobs` |

## 2. Branches

`archive/goose-1.64` holds the old goose repository; `main` is the Nils workspace. Do not cherry-pick goose code onto the new main.

## 3. Workspace

```text
crates/nils-core    session, machine, provider, approval, tools, JSONL
crates/nils-vfs     path/URL, mount, providers, FUSE
crates/nils-tools   tool crate (empty in v0; tools live in nils-core)
crates/nils-acp     ACP Agent, HTTP/WS, stdio, nils/* schema
crates/nils-tui     ratatui client
crates/nils-cli     bins: nils, nilsd
crates/nils-test-support
```

## 4. Pin

```toml
oi-kit-agent = "=0.1.0-alpha.16"
oi-kit-provider-types = "=0.1.0-alpha.16"
oi-kit-providers = { version = "=0.1.0-alpha.16", features = ["rustls-tls"] }
oi-kit-context-management = "=0.1.0-alpha.16"
agent-client-protocol = "=2.2.0"
agent-client-protocol-http = "=2.2.0"
agent-client-protocol-schema = "=1.9.1"
fuser = "0.20"
ratatui = "0.30"
crossterm = "0.29"
clap = "4"
```

## 5. v0 non-goals

Sandbox (seccomp/landlock/bwrap), subagents, scheduler, recipes, skills/hooks/plugins, MCP tool calls (except read-only resources), desktop, multi-tenancy, bindings, local inference, macOS/Windows promises, rich markdown rendering.

## 6. How to change a decision

- D2/D5/D11 (dependencies/transport): change `Cargo.toml` and `nils-acp` first; do not touch core's `Effect` contract.
- D6/D7/D9 (mounts): change only `nils-vfs`'s `MountTable` and the `fuse` visibility policy; the tool interface stays.
- D12 (storage): replace `NilsStore`'s `SessionLoader/EffectHandler` implementations; the event schema stays.
- D14 (approval): `NilsToolApproval` + config `[approval] mode`; never touch FUSE.
- D18/D19 (namespace): mount lifecycle lives in `nils-core::namespace`; `nils-vfs` keeps `MountTable` and FUSE pure.
- D20/D21 (broker): the broker lives in `nils-core` behind the `BrokerApproval` trait; `nils-acp` implements the round-trip; never append broker calls to a conversation.
- D22 (sandbox): policy derives from the `MountTable` `Spec` in `nils-sandbox`; install only via `sandboxed_command()`; never sandbox `nilsd` itself.
- D23 (discovery): the registry lives in `nils-tools`; config-only source; never expose discovered CLIs in the model schema list.
- D24 (exec verb): `/proc/exec` launches go through the broker exec pipeline; every launch is its own exec-tier event.
