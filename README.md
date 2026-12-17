# Nils

一个基于 [oi-kit](https://crates.io/crates/oi-kit-agent) 的 coding agent harness。

> 状态：v0 bootstrap 中，尚不可用。当前仓库正在从 goose 归档分支重建；可运行的第一个版本以 `docs/design/0003-nils-bootstrap-decisions.md` 为准。

## 目标

Nils 不是另一个聊天壳，而是一个把「环境」当作一等对象的 agent harness：

- **daemon + ACP 优先**：`nilsd` 持有会话、工具与命名空间；TUI、编辑器与自研客户端通过 ACP 连接。
- **每会话 FUSE namespace**：agent 在 `/work` `/mem` `/res` `/help` 里用普通 Unix 动词工作，而不是面对一堆专用 API。
- **JSONL 会话**：事件日志可读、可重放、可 resume，不引入数据库。
- **边界与自由分离**：v0 用审批；沙箱是 v1 的独立层，不塞进 agent 进程。

## 架构（目标形态）

```text
nils (ratatui) / nils acp / editors / custom clients
                 │ ACP (HTTP/WS 或 stdio)
                 ▼
              nilsd
        ┌────────┴────────┐
     nils-core         nils-vfs
  oi-kit machine     per-session FUSE mount
  tools / JSONL      /work /mem /res /help
```

## 构建

需要 Rust 1.95.0（`rust-toolchain.toml` 已固定）。

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

`just` 里有同样的入口：`just build` / `just test` / `just check`。

## 安全（必读）

v0 **没有沙箱**：`shell` 以当前用户权限运行，审批是「选择」不是「边界」。

- 默认审批模式是 `ask`：读自动，`write`/`edit`/`shell`/`mount` 询问。
- 不要在 v0 里让不可信输入驱动 shell；不要把它当作多租户隔离。
- v1 才引入 seccomp/landlock/netns/cgroup 与 broker 扩权。

## 布局

```text
crates/nils-core         会话、机器装配、provider、审批、JSONL
crates/nils-vfs          URL/path、mount 表、providers、FUSE
crates/nils-tools        read/write/edit/grep/glob/ls/shell/mount/ns/help
crates/nils-acp          ACP Agent、HTTP/WS、stdio、nils/* schema
crates/nils-tui          ratatui 客户端
crates/nils-cli          bins: nils, nilsd
crates/nils-test-support 测试夹具
docs/design              设计记录（归档副本）
```

## 文档

- [为什么 Nils 不 fork goose](docs/design/0001-why-not-fork-goose.md)
- [环境即命名空间](docs/design/0002-environment-as-namespace.md)
- [v0 bootstrap 决策](docs/design/0003-nils-bootstrap-decisions.md)

## License

Apache-2.0。
