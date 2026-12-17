# Nils

一个基于 [oi-kit](https://crates.io/crates/oi-kit-agent) 的 coding agent harness。

> 状态：v0 可用（daemon + ACP + FUSE namespace + 最小 TUI）。仍无沙箱；不要把它当作多租户隔离。

## 现在能做什么

```bash
cargo build --workspace

target/debug/nils                 # ratatui TUI（自动拉起 daemon）
target/debug/nils daemon start    # 只启动 loopback WS daemon
target/debug/nils acp             # stdio ACP（编辑器）
target/debug/nils run --provider mock --mode auto 'read Cargo.toml'
target/debug/nils doctor
target/debug/nils sessions list
```

TUI 里：输入 prompt 回车发送；工具活动显示为 `[tool] ...`；需要审批时按 `y`（一次）/ `a`（始终）/ `n`（拒绝）；`/diff` 显示工作区 git diff；`/new` 新会话；`/quit` 退出。

## 架构

```text
nils (ratatui) / nils acp / editors / custom clients
                 │ ACP (WebSocket 或 stdio)
                 ▼
              nilsd
        ┌────────┴────────┐
     nils-core         nils-vfs
  oi-kit machine     per-session FUSE mount
  tools / JSONL      /work /mem /res /help
```

- **nils-core**：oi-kit 状态机、provider、审批、JSONL 会话、自动压缩。
- **nils-vfs**：URL/path + mount 表；`/work` 本地工作区、`/mem` 会话 KV、`/res` web+MCP 只读资源、`/help` 文档；Linux 下每会话 FUSE 挂载，无 FUSE 时降级为工具级 VFS。
- **nils-acp**：stdio ACP、loopback WS daemon、token/daemon.json、permission 往返、`nils/ns`、`nils/sessions/list`、`nils/config/get`、`nils/diff`。
- **nils-tui**：最小 ratatui 客户端（transcript/composer/审批/状态/diff）。

## 安全（必读）

v0 **没有沙箱**：`shell` 以当前用户权限运行；审批是选择，不是边界。默认 `ask`；CI/脚本用 `--mode auto` 前请确认输入可信。不要用不可信输入驱动 shell，也不要把 v0 当多租户隔离。

## 构建与检查

需要 Rust 1.95.0（`rust-toolchain.toml` 已固定）。

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

FUSE 测试在 `/dev/fuse` 不可用时自动跳过；没有 FUSE 的机器会走 degraded 模式。GitHub Actions workflow 候选在 `ci/github-actions.yml`，授权 `workflow` scope 后移动到 `.github/workflows/ci.yml`。

## 文档

- [为什么 Nils 不 fork goose](docs/design/0001-why-not-fork-goose.md)
- [环境即命名空间](docs/design/0002-environment-as-namespace.md)
- [v0 bootstrap 决策](docs/design/0003-nils-bootstrap-decisions.md)
- [v0 验收记录](docs/acceptance-v0.md)

## License

Apache-2.0。
