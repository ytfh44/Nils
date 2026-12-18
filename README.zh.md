# Nils

[English](README.md) | 简体中文

一个基于 [oi-kit](https://crates.io/crates/oi-kit-agent) 的 coding agent harness。

> 状态：v0 可用（daemon + ACP + FUSE namespace + 最小 TUI）。仍无沙箱；不要把它当作多租户隔离。

## 快速开始

```bash
cargo build --workspace

target/debug/nils                 # ratatui TUI（自动拉起 daemon）
target/debug/nils daemon start    # 只启动 loopback WS daemon
target/debug/nils acp             # stdio ACP（编辑器）
target/debug/nils run --provider mock --mode auto 'read Cargo.toml'
target/debug/nils doctor
target/debug/nils sessions list
target/debug/nils config show     # 查看配置（含 [approval] 矩阵）
```

TUI 里：输入 prompt 回车发送；工具活动显示为 `[tool] ...`；需要审批时按 `y`（一次）/ `a`（始终）/ `n`（拒绝）；`/diff` 显示工作区 git diff；`/new` 新会话；`/quit` 退出。读类工具默认直接放行，`write`/`edit` 与 `shell` 默认询问；`--mode auto` 跳过询问，但显式 `deny` 仍然拒绝。

## 架构

```text
nils (ratatui) / nils acp / editors / custom clients
                 │ ACP (WebSocket 或 stdio)
                 ▼
              nilsd
        ┌────────┴────────┐
     nils-core         nils-vfs
  oi-kit machine     mount 表 / FUSE
  tools / JSONL      /work /mem /res /help /proc
```

- **nils-vfs**：URL/path 路由与 mount 表（`/work` 工作区、`/mem` 会话 KV、`/res` 资源、`/help` 只读文档、`/proc` 会话作业），每个挂载点带 scheme spec（`backing`、`immutable`、`scope`、`policy`），Linux 下另有 FUSE 投影。
- **nils-core**：oi-kit 状态机、provider、审批分级、JSONL 会话、自动压缩，以及工具（`read`、`write`、`edit`、`ls`、`grep`、`glob`、`shell`、`help`）。
- **nils-acp**：stdio ACP、loopback WS daemon、permission 往返，以及 `nils/*` 扩展。
- **nils-tui**：最小 ratatui 客户端。

spec、分级、选择器、`/proc` 与错误映射的细节见 [文档](#文档) 中的设计记录。

## 安全（必读）

v0 **没有沙箱**：`shell` 以当前用户权限运行。审批是选择，不是边界，只读挂载检查也只约束文件工具。默认 `ask`；CI/脚本用 `--mode auto` 前请确认输入可信。不要用不可信输入驱动 shell，也不要把 v0 当多租户隔离。

## 构建与检查

需要 Rust 1.95.0（`rust-toolchain.toml` 已固定）。

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

FUSE 测试在 `/dev/fuse` 不可用时自动跳过；工具不依赖 FUSE，未挂载 FUSE 的机器上仍可用。

## 文档

- [为什么 Nils 不 fork goose](docs/design/0001-why-not-fork-goose.md)
- [环境即命名空间](docs/design/0002-environment-as-namespace.md)
- [v0 bootstrap 决策](docs/design/0003-nils-bootstrap-decisions.md)
- [为什么是 spec、分级、设备挂载](docs/design/0004-spec-tiers-and-device-mounts.md)
- [v0 验收记录](docs/acceptance-v0.md)

## License

Apache-2.0。
