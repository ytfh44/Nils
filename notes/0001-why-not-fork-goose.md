# 为什么 Nils 不 fork goose

> 决策记录。对象：`aaif-goose/goose` workspace 1.64.0，commit `1d70427b0`；oi-kit `0.1.0-alpha.17`（发布面 alpha.16）。
> 相关：`notes/goose-agent-deep-dive.md` 提供逐文件证据；本文回答的是“为什么不在它上面长 Nils”。

## 结论

**goose 是 oi-kit 的参考产品，不是 Nils 的底座。Nils 只依赖 oi-kit 的发布契约与 ACP 标准，不依赖 `goose` crate。**

这不是“goose 不好”，而是分层问题：goose 把产品决策（会话库、权限、平台扩展、桌面/CLI）与运行时（状态机、provider、MCP、压缩）揉在一个不可稳定的 crate 里；Nils 需要的是后者，并且需要一个完全不同的环境边界（FUSE namespace + harness 沙箱）。

---

## 1. 先把两个东西分清

| 层 | 内容 | 对外稳定性 |
| --- | --- | --- |
| **oi-kit** | `StateMachine`、`Operation`、provider trait/实现、MCP client、compaction、skills、`ToolApproval` | 发布到 crates.io；`release-plz.toml` 里 `version_group = "oi-kit"`；semver 检查（部分 crate 关闭） |
| **goose** | `SessionManager`（SQLite）、`PermissionManager`、platform extensions、`AcpServer`、config/recipe/scheduler、CLI/桌面 | 明确声明**不是稳定 API**（`AGENTS.md:83`）；operation 全是 `pub(super)`/`mod` |

`crates/goose/src/lib.rs` 大量 `pub use oi_kit_*`，依赖方向是 `goose -> oi-kit`；反过来只有 `oi-kit-agent -> goose-acp-types` 一条 wire 类型的回边。换句话说：**goose 是 oi-kit 的第一个消费者，而不是它的上游。**

Nils 如果 fork goose，就会把“消费者”当成“库”，从此为它的产品假设付费。

---

## 2. 六个不可绕过的耦合点

### 2.1 没有 VFS 缝，只有宿主路径

goose 的文件工具直接吃宿主路径：`developer/edit.rs` 的 `resolve_path` 对绝对路径原样返回（`crates/goose/src/agents/platform_extensions/developer/edit.rs:178-189`）；`shell` 直接起 `$SHELL`（`developer/shell.rs:99-166`）。

`crates/goose/src/sources.rs` 不是文件系统抽象，而是 skill/project 的 CRUD；`SourceRoot` 只有 `{path, writable}` 两个字段。整个仓库没有 `FileSystem`/`Vfs`/`Mount` trait（`rg` 可证）。

要加 FUSE namespace，不是“加一个 extension”，而是同时改：`developer` 的 read/write/edit/tree、`analyze` 的目录扫描、`hints` 的目录读取、`memory` 的文件落点、`recipe`/`scheduler` 的路径解析、`shell` 的 cwd、以及所有把 `PathBuf` 当真的地方。**这是跨模块重构，不是功能。**

### 2.2 生命周期与 daemon 相反

goose 的运行时是 per-session 的：`SessionRuntime` 用 LRU 保持常驻会话（默认 100，`agents/services.rs:333`），桌面端每个窗口一个 `goose serve` lease（`ui/desktop/src/gooseServeLeaseRegistry.ts`）。

FUSE 挂载点必须比一个会话长、能跨客户端共享、能在 agent 崩溃后独立清理。把 mount 塞进一个随窗口生灭的进程，等于把基础设施绑在 UI 生命周期上。

### 2.3 信任边界反了

goose 的安全模型是“审批 + 可选 hooks/adversary”，不是“边界”：
- `developer/shell.rs` 没有命令白名单、没有沙箱；
- 文件工具接受任意绝对路径；
- MCP stdio server 以用户全权限运行；
- prompt-injection 检测默认关闭（`security/mod.rs:46-55`）。

Nils 的核心命题是“harness 管边界、agent 管边界内”。如果 FUSE/沙箱长在 agent 进程里，agent 就同时是被约束者和约束执行者——这正是要消除的 ambient authority。

### 2.4 API 是流沙

`goose` 与 `goose-cli` 的 `pub` 明确不是稳定 API；goose 的具体 operation 是 `pub(super)`，`build_state_machine` 是 `pub(crate)`（`agents/state_machine_builder.rs:104`，`agents/state_machine/mod.rs:1-6`）。

一个要活很多年的产品，不该把基础层建在“随时可能改的内部类型”上。oi-kit 是发布契约；goose 不是。

### 2.5 平台耦合

goose 要同时支持 macOS/Linux/Windows；FUSE/virtio-fs/landlock 是 Linux 中心。把环境层塞进 goose，会让所有平台背上 Linux-only 依赖与 cfg 分支，或者逼 goose 放弃一部分平台。

### 2.6 多消费者被锁死

环境层应该同时服务 Nils、别的 agent、人和 CI。做成 goose 内部功能，就只有 goose 能用；做成独立层（FUSE daemon + ACP），所有客户端都能接。

---

## 3. 如果 fork，实际会发生什么

1. **起点是 49,494 个 commit 的 goose 历史**，每次上游重构都要 merge；而 Nils 的 VFS/FUSE 改动会与 `developer`、`session`、`acp` 持续冲突。
2. **两条不兼容的会话模型**：goose 的 SQLite `SessionManager` 与 Nils 的 JSONL 事件日志；fork 后要么双写，要么改掉 goose 的 store，牵动 ACP/CLI/desktop。
3. **两条权限模型**：goose 的 `permission.yaml` 是单用户全局；Nils 需要 per-session mount 能力与 broker。混在一起会让“审批”和“边界”继续混淆。
4. **安全回归**：为了兼容 goose 的 host shell，Nils 很难把 shell 真正关进 FUSE/沙箱；最后会得到“看起来有边界、实际能绕”的产品。
5. **测试面爆炸**：goose 的 4,000+ 测试与 desktop/CLI/ACP 全部要跟着 Nils 的改动跑；Nils 自己的验收被淹没。

---

## 4. 三种姿势与选择

| 姿势 | 复用 | 代价 | 适用 |
| --- | --- | --- | --- |
| **A. 嵌入 oi-kit**（选择） | 状态机、operation、provider、MCP、压缩、技能 | 自己实现 session store、工具、VFS、FUSE、ACP | Nils 这种“新 harness” |
| B. Fork goose 产品层 | 会话/权限/平台扩展/ACP/桌面 | 跟 1.64 内部重构；`pub` 不稳定；VFS 改造跨模块 | 只做 goose 的小改 |
| C. ACP 客户端 | 后端全部 | 受 ACP 面约束；深度定制要加 `_goose/*` | 只换 UI |

Nils 选 A，并且把 C 作为未来的第二消费者路径（`nils acp` 与 `nilsd` 都讲 ACP）。

---

## 5. 借什么，不借什么

**借（模式，不借代码）**

| 模式 | 为什么 |
| --- | --- |
| operation 的有序流水线 | 审批、压缩、预算、重试各有位置；顺序即策略 |
| effect 作为唯一写通道 | 运行时与存储解耦；JSONL replay 可重建 |
| 事件与持久化分离 | 流式 UI 不被落库阻塞；ACP update 可增量 |
| ACP 权限映射 | `AllowOnce/AlwaysAllow/DenyOnce/AlwaysDeny` 的不升级映射 |
| MCP lease/namespace 命名 | `ext__tool`、冲突消歧、schema 归一化的经验 |

**不借**

| 东西 | 原因 |
| --- | --- |
| `SessionManager`（SQLite schema v18） | Nils 要 JSONL 事件日志与自己的 session 模型 |
| `PermissionManager`/`permission.yaml` | 单用户全局；Nils 要 per-session mount 能力 + broker |
| platform extensions/`ExtensionManager` | 产品层策略；Nils 的工具体系不同 |
| `AcpServer` 实现 | 可以重写一个更小的；只借协议与权限映射 |
| config/recipe/scheduler | v0 非目标 |

---

## 6. 对 Nils 的硬约束（由本决策导出）

1. 不写 `use goose::...`；只写 `oi_kit_*` 与 `agent_client_protocol`。
2. 不复制 goose 的 SQLite schema；会话用 JSONL 事件日志。
3. 不把 FUSE/沙箱做成 agent 进程内模块；`nilsd` 是独立 supervisor。
4. 不把审批当边界；v0 没沙箱这件事必须在 README/doctor/TUI 里说清楚。
5. oi-kit 用精确 pin（alpha.16），升级单独开 PR；不跟 goose 主分支漂移。

---

## 7. 参考

- `notes/goose-agent-deep-dive.md`：逐文件证据（reply、operation 顺序、session、tools、ACP）。
- `notes/0002-environment-as-namespace.md`：环境层为什么是 FUSE/mount，而不是 goose 内部功能。
- `notes/0003-nils-bootstrap-decisions.md`：D1–D17 与本版范围。

