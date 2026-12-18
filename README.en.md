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
target/debug/nils config show     # inspect config, including the [approval] matrix
```

In the TUI: type a prompt and press Enter; tool activity appears as `[tool] ...`; approvals use `y` (once) / `a` (always) / `n` (deny); `/diff` shows the workspace git diff; `/new` starts a session; `/quit` exits. Approvals are layered by the configured `read`/`write`/`exec` matrix: with the default matrix, read-tier tools are allowed, while `write`/`edit` and `shell` ask; running with `--mode auto` skips prompts, but an explicit `deny` still wins.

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

- **nils-vfs**: URL/path + mount table. Every mount carries a scheme spec (`backing`: `file`/`virtual`/`remote`/`device`; `immutable`; `scope`; `policy`: `ro`/`rw`); `scope` is metadata only (`workspace`/`sandbox`/`coordination`) and provides no isolation. Mounts: `/work` local workspace, `/mem` session KV, `/help` read-only docs, `/proc` a device mount exposing session jobs. `/res` is `rw`, a deliberate deviation from D7 (which made `/res` read-only): `/res/web` writes back over HTTP PUT, while `/res/mcp` refuses writes at the provider level. On Linux a FUSE projection is available (`FuseMount`; lookup/readdir read the table on every call): it maps `VfsError` to `EROFS`/`EACCES`/`ENOENT`/`ENOTDIR`/`EINVAL`/`EIO` and derives permission bits from the spec rather than path prefixes; the tools themselves use `MountTable` directly and do not depend on FUSE.
- **nils-core**: oi-kit state machine, providers, tiered approvals, JSONL sessions, auto-compaction. Tools: `read` (with `selector`), `write`, `edit`, `ls`, `grep`, `glob`, `shell` (`background: true` starts a managed job), `help`. `edit` replaces an exact `old_string` with `new_string` (optionally `replace_all`) on a writable mount and refuses `/help` and `/res/mcp`; `help` lists self-described `Provider::enumerate` documents with first-line summaries.
- **nils-acp**: stdio ACP, loopback WS daemon, token/daemon.json, permission round-trip, `nils/ns/list` (returns the full spec of every mount), `nils/sessions/list`, `nils/config/get` (returns the `read`/`write`/`exec` approval matrix), `nils/diff`.
- **nils-tui**: minimal ratatui client (transcript/composer/approvals/status/diff); approval keys `y` (once) / `a` (always) / `n` (deny).

Details:

- **Read selectors**: `read` accepts `selector` alongside `offset`/`limit`: `raw` (default, whole file), `1-50` (lines 1–50 inclusive), `10-` (line 10 to end), `-20` (first 20 lines), `42` (line 42 only), `tail:50` (last 50 lines), `none` (no content). The selector slices first; `offset`/`limit` then apply to the selected lines.
- **`/proc` jobs**: `shell` with `background: true` starts a per-session managed job and returns `job-N`; `/proc/<id>/status`, `/proc/<id>/stdout` and `/proc/<id>/stderr` are readable, and writing to `/proc/<id>/kill` cancels the job. Known limitation: managed jobs inherit the daemon environment rather than the filtered foreground shell environment.
- **Approval matrix**: `mode` is `ask`/`auto`; the read tier covers `read`/`ls`/`grep`/`glob`/`help` (`ns` is classified as read too), the write tier covers `write`/`edit`, and the exec tier covers `shell`. Defaults are `read = "allow"`, `write = "ask"`, `exec = "ask"`; `auto` skips prompts but never overrides an explicit `deny`, and write-tier calls to a read-only mount are denied before any prompt.

```toml
[approval]
mode = "ask"          # ask | auto

[approval.matrix]
read = "allow"        # allow | ask | deny
write = "ask"
exec = "ask"
```

## Security (read this)

v0 has **no sandbox**: `shell` runs with the current user's privileges. Approvals are a choice, not a boundary, and the read-only mount check only constrains the file tools. The default is `ask`; confirm the input is trusted before using `--mode auto` in CI/scripts. Do not drive the shell from untrusted input, and do not treat v0 as multi-tenant isolation.

## Build and checks

Requires Rust 1.95.0 (pinned in `rust-toolchain.toml`).

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

FUSE tests skip automatically when `/dev/fuse` is unavailable; the tools do not depend on FUSE, so machines without it still work. The GitHub Actions candidate lives in `ci/github-actions.yml`; after granting the `workflow` scope, move it to `.github/workflows/ci.yml`.

## Docs

- [Why Nils does not fork goose](docs/design/0001-why-not-fork-goose.md)
- [Environment as a namespace](docs/design/0002-environment-as-namespace.md)
- [v0 bootstrap decisions](docs/design/0003-nils-bootstrap-decisions.md)
- [Why specs, tiers, and device mounts](docs/design/0004-spec-tiers-and-device-mounts.md)
- [v0 acceptance record](docs/acceptance-v0.md)

## License

Apache-2.0.
