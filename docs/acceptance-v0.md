# Nils v0 — 验收记录

> 日期：2026-12-18。基线：`origin/main`（本次记录前的提交见文末）。
> 目标：`docs/design/0003-nils-bootstrap-decisions.md` 的 D1–D17。

## 1. 自动化检查

```text
cargo fmt --all --check                      PASS
cargo clippy --workspace --all-targets -- -D warnings  PASS
cargo test --workspace                      PASS
```

测试覆盖：VFS 解析/挂载/只读/穿越、FUSE round-trip（有 `/dev/fuse` 时）、web SSRF、MCP 配置解析、live MCP resource 读取（Python fixture）、ACP WS initialize、ACP permission 映射、TUI TestBackend 渲染。

## 2. 手工链路

### 2.1 headless

```bash
NILS_STATE_DIR=/tmp/nils-state target/debug/nils run --provider mock --mode auto 'read Cargo.toml'
```

预期：`mock: tool completed`，并生成 `sessions/<id>/meta.json` + `events.jsonl`。

### 2.2 ACP stdio

Python JSON-RPC 客户端依次发送 `initialize`、`session/new`、`session/prompt`；观察到：
- `initialize` 返回 `protocolVersion: 1`、`agentInfo.name = nils`；
- `session/new` 返回 `sessionId`；
- `session/prompt` 先收到 `session/update`（`agent_message_chunk`），再收到 `stopReason: end_turn`。

### 2.3 审批往返

`NILS_MODE=ask`、prompt `write /work/approval.txt`；服务端发送 `session/request_permission`，客户端回复 `allow_once`；随后收到工具完成 update 与 `end_turn`，工作区文件已写入。

### 2.4 daemon / WS

```bash
NILS_PROVIDER=mock NILS_STATE_DIR=/tmp/nils-daemon target/debug/nils daemon start
curl http://127.0.0.1:<port>/health   # ok
```

`daemon.json`（0600）包含 `pid/port/token/started_at`；`nils daemon status/stop` 可用；`websocket_initialize` 集成测试通过。

### 2.5 TUI

在 pty 下运行 `target/debug/nils`，输入 `hello tui`，观察到状态栏、transcript、prompt、mock 回复；`/quit` 正常退出。`TestBackend` 渲染测试通过。

### 2.6 FUSE

`fuse_round_trip` 测试在 `/dev/fuse` 存在时执行：写入 `/work/new.txt`、读取、`/help/README.md`、`mkdir`、`rename`、`unlink` 全部成功。

## 3. 已知缺口

| 缺口 | 影响 | 状态 |
| --- | --- | --- |
| GitHub Actions workflow 无法推送 | 缺 CI | 阻塞于 OAuth token 的 `workflow` scope；候选文件 `ci/github-actions.yml`（需移动到 `.github/workflows/ci.yml`） |
| MCP live 覆盖 | 已补 Python fixture 集成测试 | `reads_a_resource_from_a_live_mcp_server` 通过 |
| `/diff` 是文本 git diff | 没有视觉 diff | 可用但非最终形态 |
| TUI 无 resume/fork/model picker | 仅最小客户端 | 按 v0 范围 |
| 无沙箱 | `shell` 以用户权限运行 | 按 D4/D14，v1 才引入 |

## 4. 结论

m2/m3/m4 的核心链路可用；m5 的 doctor/docs/验收完成，CI 仍被外部 token scope 阻塞。

基线提交：`eba70a956`（TUI）及其后的 README/acceptance 提交。
