# Nils v0 — 验收记录

> 2026-12-18 的 v0 验收快照，目标为 [0003](design/0003-nils-bootstrap-decisions.md) 的 D1–D17。

## 1. 自动化检查

`cargo fmt --check`、`cargo clippy -D warnings`、`cargo test --workspace` 全部通过。覆盖 VFS 解析/挂载/只读/穿越、FUSE round-trip（有 `/dev/fuse` 时）、web SSRF、MCP 配置解析与 live resource 读取、ACP WS initialize、ACP permission 映射、TUI `TestBackend` 渲染。

## 2. 手工链路

headless、ACP stdio、审批往返、daemon/WS、TUI、FUSE 六条链路在 `mock` provider 下均按预期走通。

## 3. 已知缺口

| 缺口 | 影响 | 状态 |
| --- | --- | --- |
| GitHub Actions workflow 无法推送 | 缺 CI | 阻塞于 OAuth token 的 `workflow` scope；候选文件 `ci/github-actions.yml`（需移动到 `.github/workflows/ci.yml`） |
| `/diff` 是文本 git diff | 没有视觉 diff | 可用但非最终形态 |
| TUI 无 resume/fork/model picker | 仅最小客户端 | 按 v0 范围 |
| 无沙箱 | `shell` 以用户权限运行 | 按 D4/D14，v1 才引入 |

## 4. 结论

v0 核心链路可用；CI 仍被外部 token scope 阻塞。
