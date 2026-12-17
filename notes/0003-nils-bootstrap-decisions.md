# Nils v0 bootstrap decisions

> 决策快照。旧 `main` = goose 1.64.0，commit `1d70427b01325493cdbd074a3c1bb4a9e8ac3a24`。
> 这些决定已用于 `archive/goose-1.64` 之后的 orphan `main`；改决定时请同步本文件与对应模块。

## 1. 决定表

| # | 决定 | 落地位置 |
| --- | --- | --- |
| D1 | goose `main` 改名 `archive/goose-1.64`，打 tag `goose-1.64-archive`，推送；orphan `main` 承载 Nils，force-push 替换 origin/main | 分支/tag |
| D2 | oi-kit 用 crates.io `0.1.0-alpha.16`，精确 pin，不 vendoring | workspace 依赖 |
| D3 | daemon + ACP 优先；TUI 是 v0 内最小客户端 | `nils-acp`/`nilsd`/`nils-tui` |
| D4 | URL/VFS 优先；FUSE 是 v0 核心，沙箱后置 | `nils-vfs` |
| D5 | 每用户一个 `nilsd`；loopback HTTP/WS ACP + 随机端口 + bearer token；`nils acp` stdio 内嵌 core | `nilsd`/`nils-acp` |
| D6 | 每会话一个 FUSE 挂载点 | `nils-vfs::fuse` |
| D7 | FUSE 整体 rw；`/work` `/mem` rw，`/res` `/help` ro | mount 策略 |
| D8 | `/res` v0 接 MCP resources + web 抓取，只读 | `nils-vfs::res` |
| D9 | namespace 实时生效；`ns` 带 generation；变更写 JSONL | `MountTable` |
| D10 | 无 FUSE 降级为工具级 VFS；UI 标 degraded | `Mode::{Fuse,Vfs}` |
| D11 | Linux-only v0；`fuser 0.20` | `cfg(target_os = "linux")` |
| D12 | JSONL 事件日志；无数据库 | `nils-core::store` |
| D13 | 接 oi-kit 自动压缩（in-band，阈值 0.8） | `CompactionOperation` |
| D14 | 默认 `ask`：读自动，write/edit/shell/mount 询问 | `NilsToolApproval` |
| D15 | `nils`/`nils run` 自动拉起 `nilsd` | `nils-cli` |
| D16 | `clap` + `ratatui 0.30` + `crossterm 0.29` | CLI/TUI |
| D17 | 注释纯英文；README 中英双语；Apache-2.0 | 全仓 |

## 2. 分支与回退

```text
archive/goose-1.64   <- 旧 main；完整 goose + notes + tag
main                 <- orphan；Nils workspace
```

- 旧 main SHA：`1d70427b01325493cdbd074a3c1bb4a9e8ac3a24`。
- 回退：`git switch archive/goose-1.64`；不要在新 main 上 cherry-pick goose 代码。
- notes 在 Nils 侧复制到 `docs/design/`，原文仍以 archive 为准。

## 3. Workspace

```text
crates/nils-core    session, machine, provider, approval, JSONL
crates/nils-vfs     path/URL, mount, providers, FUSE
crates/nils-tools   read/write/edit/grep/glob/ls/shell/mount/ns/help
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

## 5. v0 非目标

沙箱（seccomp/landlock/bwrap）、子代理、scheduler、recipe、skills/hooks/plugins、MCP tool 调用（只读 resource 除外）、桌面、多租户、bindings、本地推理、macOS/Windows 承诺、markdown 富渲染。

## 6. 怎么改决定

- D2/D5/D11 改依赖/传输：先改 `Cargo.toml` 与 `nils-acp`；不动 core 的 `Effect` 契约。
- D6/D7/D9 改挂载：只改 `nils-vfs` 的 `MountTable` 与 `fuse` 可见性策略；工具接口不变。
- D12 换存储：替换 `NilsStore` 的 `SessionLoader/EffectHandler` 实现；事件 schema 不变。
- D14 改审批：`NilsToolApproval` + config `[approval] mode`；不触碰 FUSE。

