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
target/debug/nils config show     # 查看配置（含 [approval] 矩阵）
```

TUI 里：输入 prompt 回车发送；工具活动显示为 `[tool] ...`；需要审批时按 `y`（一次）/ `a`（始终）/ `n`（拒绝）；`/diff` 显示工作区 git diff；`/new` 新会话；`/quit` 退出。审批按配置中的 `read`/`write`/`exec` 矩阵分层：默认矩阵下读类工具自动放行，`write`/`edit` 与 `shell` 默认询问；以 `--mode auto` 运行时跳过询问，但显式 `deny` 的层仍然拒绝。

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

- **nils-vfs**：URL/path + mount 表。每个挂载点带 scheme spec（`backing`：`file`/`virtual`/`remote`/`device`；`immutable`；`scope`；`policy`：`ro`/`rw`）；`scope` 目前只是元数据（`workspace`/`sandbox`/`coordination`），不提供隔离。挂载点：`/work` 本地工作区、`/mem` 会话 KV、`/help` 只读文档、`/proc` 暴露会话作业的设备挂载。`/res` 为 `rw`，这是对 D7（`/res` 只读）的有意偏离：`/res/web` 通过 HTTP PUT 写回，`/res/mcp` 在 provider 层拒绝写入。Linux 下提供 FUSE 投影实现（`FuseMount`，lookup/readdir 每次读表），它把 `VfsError` 映射为 `EROFS`/`EACCES`/`ENOENT`/`ENOTDIR`/`EINVAL`/`EIO`，文件权限位由 spec（而非路径前缀）决定；工具本身直接使用 `MountTable`，不依赖 FUSE。
- **nils-core**：oi-kit 状态机、provider、审批分级、JSONL 会话、自动压缩。工具：`read`（支持 `selector`）、`write`、`edit`、`ls`、`grep`、`glob`、`shell`（`background: true` 启动管理作业）、`help`。`edit` 在可写挂载上按 `old_string`/`new_string`/`replace_all` 做精确替换，拒绝 `/help` 与 `/res/mcp`；`help` 列出 `Provider::enumerate` 自描述的文档及首行摘要。
- **nils-acp**：stdio ACP、loopback WS daemon、token/daemon.json、permission 往返、`nils/ns/list`（返回每个挂载点的完整 spec）、`nils/sessions/list`、`nils/config/get`（返回 `read`/`write`/`exec` 审批矩阵）、`nils/diff`。
- **nils-tui**：最小 ratatui 客户端（transcript/composer/审批/状态/diff）；审批键 `y`（一次）/ `a`（始终）/ `n`（拒绝）。

补充说明：

- **读选择器**：`read` 在 `offset`/`limit` 之外接受 `selector`：`raw`（默认，整文件）、`1-50`（第 1–50 行，含端点）、`10-`（第 10 行至结尾）、`-20`（前 20 行）、`42`（仅第 42 行）、`tail:50`（最后 50 行）、`none`（不返回内容）。先按选择器截取，再应用 `offset`/`limit`。
- **`/proc` 作业**：`shell` 传 `background: true` 会启动一个每会话管理的作业并返回 `job-N`；`/proc/<id>/status`、`/proc/<id>/stdout`、`/proc/<id>/stderr` 可读，向 `/proc/<id>/kill` 写入即取消。已知限制：后台作业继承 daemon 环境，而不是前台 shell 过滤后的环境。
- **审批矩阵**：`mode` 为 `ask`/`auto`；read 层包含 `read`/`ls`/`grep`/`glob`/`help`（`ns` 也按 read 层分类），write 层包含 `write`/`edit`，exec 层包含 `shell`。默认 `read = "allow"`、`write = "ask"`、`exec = "ask"`；`auto` 跳过询问但不会覆盖显式 `deny`，write 层对只读挂载的调用在询问前直接拒绝。

```toml
[approval]
mode = "ask"          # ask | auto

[approval.matrix]
read = "allow"        # allow | ask | deny
write = "ask"
exec = "ask"
```

## 安全（必读）

v0 **没有沙箱**：`shell` 以当前用户权限运行；审批是选择，不是边界，只读挂载检查也只约束文件工具。默认 `ask`；CI/脚本用 `--mode auto` 前请确认输入可信。不要用不可信输入驱动 shell，也不要把 v0 当多租户隔离。

## 构建与检查

需要 Rust 1.95.0（`rust-toolchain.toml` 已固定）。

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

FUSE 测试在 `/dev/fuse` 不可用时自动跳过；工具不依赖 FUSE，未挂载 FUSE 的机器上仍可用。GitHub Actions workflow 候选在 `ci/github-actions.yml`，授权 `workflow` scope 后移动到 `.github/workflows/ci.yml`。

## 文档

- [为什么 Nils 不 fork goose](docs/design/0001-why-not-fork-goose.md)
- [环境即命名空间](docs/design/0002-environment-as-namespace.md)
- [v0 bootstrap 决策](docs/design/0003-nils-bootstrap-decisions.md)
- [为什么是 spec、分级、设备挂载](docs/design/0004-spec-tiers-and-device-mounts.md)
- [v0 验收记录](docs/acceptance-v0.md)

## License

Apache-2.0。
