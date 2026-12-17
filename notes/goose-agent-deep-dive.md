# goose Agent 深度导览：从一个请求到一个可扩展的智能体运行时

> 对象：本仓库 `aaif-goose/goose` workspace **1.64.0**（commit `1d70427b0`），oi-kit crate **0.1.0-alpha.17**。
> 方法：所有结论以当前 checkout 的源码为准，引用格式为 `路径:行号`；文档（`documentation/`）只作旁证，与代码冲突时以代码为准。
> 读者：想真正看懂 goose 内部，并准备在这份源码之上继续构建的人。

**阅读地图**：0 速览 → 1–3 定位/仓库/概念 → 4–5 运行时（最核心）→ 6 provider → 7 工具与权限 → 8 记忆与上下文 → 9 接口 → 10 配置运维 → 11 二次开发 → 12 工程质量 → 13 索引与术语。

---

## 0. 一页速览

### 0.1 三句话定义

1. **goose 是一个通用智能体产品**：有桌面端（Electron）、CLI、ACP 服务端三种形态，用 MCP 接工具，用 60 多个 provider 模块接模型（`README.md:45-47`）。
2. **oi-kit 是从 goose 中抽出的可复用 Rust 运行时**：状态机、operation、provider 抽象、MCP 客户端、压缩与技能等能力都在这里，供别的应用直接组合成自己的 agent（`README.md:23-41`）。
3. **两者是「参考实现」与「库」的关系，而不是两个独立产品**：goose 的 `crates/goose` 依赖并再导出 oi-kit；goose 的独有部分主要是会话存储、权限、平台扩展、ACP 服务端、配置与调度这些产品化能力。

一句话概括架构：**goose 的一次回复，是在「已持久化的会话状态」之上反复运行一条有序、可重入的 operation 流水线；模型调用只是其中一个 step。**

### 0.2 关键数字（均已在本仓库核对）

| 指标 | 数值 | 证据 |
| --- | --- | --- |
| workspace 成员 crate | 15 | `Cargo.toml:2-4`，`crates/` 目录 |
| 全部 Rust 代码行数 | 325,327 | `find crates -name '*.rs'` 统计 |
| 最大 crate（goose 核心） | 193,189 行 / 390 文件 | `crates/goose/src` |
| 测试标注（`#[test]` / `#[tokio::test]`） | 约 4,438 处 | 全仓 `rg` 统计 |
| 独立集成测试文件 | 98 个 | `crates/**/tests/*.rs` |
| providers 目录条目 | 62 个（含 formats/inventory 子目录） | `crates/goose/src/providers/` |
| 文档中列出的 provider 条目 | 52 个 | `documentation/docs/getting-started/providers.md` |
| README 宣称可接入的 provider | 85+ | `README.md:47`（含聚合服务与 ACP agent） |
| 默认自动压缩阈值 | 0.8（占上下文窗口） | `crates/oi-kit-context-management/src/lib.rs:34` |
| 自动压缩 token 上限 | 225,000 | `crates/goose/src/context_mgmt/mod.rs:29` |
| 会话库 schema 版本 | 18 | `crates/goose/src/session/session_manager.rs:38` |
| 默认常驻会话上限 | 100 | `crates/goose/src/agents/services.rs:333` |
| 默认子代理并发 | 5 | `crates/goose/src/agents/state_machine_builder.rs:206-211` |
| ACP HTTP 默认端口 | 3284 | `crates/goose-cli/src/cli.rs`（`Serve` 子命令） |
| 最低 Rust 版本 | 1.95.0（toolchain 1.99.0） | `Cargo.toml:10`，`rust-toolchain.toml` |

> 关于 provider 数量的差异值得单独说明：文档表格当前是 52 个具名条目，README 的 85+ 把 OpenRouter、LiteLLM、AI/ML API 这类「一个入口背后几百个模型/服务」的聚合型 provider 也计入可达范围，再加上以 ACP agent 形式接入的 Claude Code、Codex、Gemini CLI 等（`crates/goose/src/providers/inventory/registrations.rs:234-263`）。这不是虚假宣传，但「85 个 Rust provider 实现」的说法是不准确的。

### 0.3 一次用户请求的骨架（细节见第 4、5 章）

```text
用户输入
  └─ StateMachineServices::reply()                 services.rs:1009
       ├─ 校验 elicitation 响应、抢占 turn guard     services.rs:1035-1103
       ├─ 先把 user message 落库                     services.rs:1112-1114
       ├─ 后台生成会话名（可选）                      services.rs:1117-1136
       └─ turn() 循环                                services.rs:1217
            ├─ run_machine()                          services.rs:1267
            │    ├─ 解析 provider / model / context limit
            │    ├─ 构建 StateMachine（有序 Step 列表） state_machine_builder.rs:104
            │    └─ run_goose()                       state_machine/session.rs:257
            │         loop:
            │           step()  取第一个能执行的 operation  machine.rs:169
            │           apply() 把 effects 写进存储          machine.rs:229
            │           重新 load session，再从头 step
            └─ 若停在工具确认，等待回答后继续            services.rs:1248-1260
```

### 0.4 最容易误解的五件事

1. **状态机不是「程序计数器」。** 每个 pass 都从 step 列表头部重新开始，靠「当前会话状态」决定这一次谁适用；上一个 step 的索引不会被记住（`documentation/docs/oi-kit/concepts/state-machine.md`，`machine.rs:169-227`）。
2. **yield ≠ 结束。** yield 表示「把控制权交还调用方」，可能因为任务完成、等待人工批准、等待外部事件或触发预算上限；应用可以稍后再次驱动同一个状态机（`machine.rs:257-272`）。
3. **event ≠ 持久化。** `Emitter` 把消息发给界面用于实时显示，但只有 `EffectHandler::apply_effects` 落库的内容才会在下一轮被读到（`operation.rs:303-330`，`state_machine/session.rs:59-181`）。
4. **operation 的顺序就是策略本身。** 把「审批」放在「执行工具」之后，审批就形同虚设；把「压缩」放在「工具执行」之后，本轮的工具结果就可能先撑爆上下文。顺序在 `state_machine_builder.rs:141-229` 里是硬编码的。
5. **goose 的 `pub` API 不是稳定 API。** 只有 `release-plz.toml` 里 `version_group = "oi-kit"` 的 crate 算公开发布面；`goose`、`goose-cli` 的公开项随时可能变（`AGENTS.md:83`）。在这份代码上做二次开发，应该优先依赖 oi-kit 的契约，而不是 `goose` 的内部类型。

---

## 1. 定位、历史与产品结构

### 1.1 从 Block 到 AAIF

goose 最初由 Block 发起，现在是 Linux Foundation 旗下 **Agentic AI Foundation（AAIF）** 的项目（`GOVERNANCE.md:193`，`README.md:25`）。这一历史在代码里留下了痕迹：默认配置目录仍使用 `Block/goose` 作为应用标识，注释明确说明这是为了不孤儿化既有安装（`crates/goose/src/config/paths.rs:19-27`）。

治理模型是「Contributors → Maintainers → Core Maintainers」的三层结构，日常决策走 PR/讨论共识，重大架构变更要求先有 issue 或 discussion（`GOVERNANCE.md:14-60`）。三条价值观直接写进了产品取舍（`GOVERNANCE.md:10-12`）：

- **Open**：不仅代码开放，路线图、recipe、extension、prompt 都要求可编辑、可分享，目标是「最可 hack 的 agent」。
- **Flexible**：不绑定模型类型，远端前沿模型与本地私有模型同等支持。
- **Choice**：不绑定单一模型、协议或技术栈，MCP 与 ACP 都是开放标准。

副产物是：goose 在架构上**刻意把「产品决策」和「运行时能力」分开**。这正是 oi-kit 出现的原因，也是这份源码最值得学习的地方。

### 1.2 goose 与 oi-kit 的双层结构

`README.md:23-25` 把关系说得很清楚：

- **oi-kit**：可复用的 Rust 组件，负责「怎么运行一个 agent」——状态机、operation、provider、工具、上下文管理；应用自己拥有界面、策略与存储。
- **goose**：用 oi-kit 搭出来的完整 agent，负责「一个开箱即用的产品」——桌面端、CLI、ACP 后端、会话库、权限、调度、配方、平台扩展。

这种分层的直接证据是依赖方向：`crates/goose/src/lib.rs:6-59` 大量 `pub use oi_kit_*`，例如 `conversation` 直接再导出 `oi_kit_providers::conversation`，`agents` 再导出 `oi_kit_agent::events::AgentEvent`（`crates/goose/src/agents/mod.rs:40-52`）。换句话说，**goose 是 oi-kit 的第一个、也是最重的消费者**。

### 1.3 四种使用形态

| 形态 | 入口 | 适用场景 |
| --- | --- | --- |
| 桌面应用 | `ui/desktop`（Electron） | 日常交互、可视化工具审批、文件/图片、语音 |
| CLI | `crates/goose-cli/src/main.rs` | 终端交互、脚本化 `goose run`、CI/自动化 |
| ACP 服务端 | `goose acp`（stdio）/ `goose serve`（HTTP+WS） | 编辑器（Zed/JetBrains）或自研前端嵌入 |
| Rust 库（oi-kit） | `oi-kit-agent` + `oi-kit-providers` | 把 agent 运行时嵌进自己的应用 |

桌面端并不直接调用 Rust 库，而是由 Electron 主进程启动一个 `goose serve` 子进程，通过 ACP over HTTP/WebSocket 通信（`ui/desktop/src/gooseServe.ts:31-53`）。这带来一个很重要的工程特性：**前端与 agent 运行时可以跨进程、跨语言、甚至跨机器**，也是 `CUSTOM_DISTROS.md:52` 建议自研 UI 的集成方式。

### 1.4 版本与发布：两条火车

仓库里同时跑两条版本线：

- goose 产品线：workspace `1.64.0`（`Cargo.toml:9`），桌面端同版本（`ui/desktop/package.json:5`）。
- oi-kit 库线：`0.1.0-alpha.17`（`crates/oi-kit-agent/Cargo.toml:3`），且仍标注 alpha（`README.md:36`）。

发布面由 `release-plz.toml` 定义：`version_group = "oi-kit"` 且 `release = true` 的包才发布到 crates.io，目前是 `oi-kit-provider-types`、`oi-kit-agent`、`oi-kit-providers`、`oi-kit-context-management`、`oi-kit-local-inference`、`oi-kit-bindings`、`oi-kit-download-manager`、`goose-acp-types`（`release-plz.toml:1-60`）。`goose` 与 `goose-cli` 不在其中。

这一点对二次开发极其关键：**oi-kit 是契约，goose 是实现细节**。如果你的项目（比如即将出现的 Nils）要长期演进，优先依赖 oi-kit 的 trait 与类型；直接依赖 `goose::agents::*` 的内部类型，升级时会付出代价。

---

## 2. 仓库地图与依赖分层

### 2.1 十五个 crate

| crate | 行数（约） | 角色 | 是否随 oi-kit 发布 |
| --- | ---: | --- | --- |
| `goose` | 193,189 | agent 产品层：会话、权限、平台扩展、ACP 服务端、配置、调度、provider 适配 | 否（内部 API） |
| `goose-cli` | 27,571 | CLI：交互式会话、命令树、输出渲染 | 否 |
| `oi-kit-provider-types` | 35,817 | 共享类型：Message/Conversation/Provider trait/ModelConfig/GooseMode | 是 |
| `oi-kit-agent` | 20,054 | 状态机、operation、MCP 客户端、压缩、技能、steering | 是 |
| `oi-kit-providers` | 19,538 | provider 实现、声明式定义、认证、格式转换 | 是 |
| `oi-kit-local-inference` | 10,421 | 进程内 llama.cpp 推理 | 是 |
| `goose-mcp` | 6,406 | 随包分发的 MCP server（memory、computercontroller、peekaboo 等） | 否 |
| `goose-acp-types` | 3,476 | ACP 的自定义请求/通知类型 | 是 |
| `oi-kit-bindings` | 2,936 | UniFFI 的 Python/Kotlin 绑定 | 是 |
| `goose-roaming` | 2,724 | 基于 iroh 的 P2P 远程访问 | 否 |
| `oi-kit-context-management` | 1,325 | 压缩算法、token 估算、模板 | 是 |
| `oi-kit-download-manager` | 690 | 模型/资源下载 | 是 |
| `goose-test-support` | 603 | 测试辅助 | 否 |
| `goose-acp-macros` | 319 | ACP 宏 | 否 |
| `goose-test` | 258 | 测试工具 | 否 |

非 Rust 部分：`ui/desktop`（Electron + React，87 个组件目录/文件）、`ui/goose-acp*`（TypeScript ACP 客户端）、`ui/text`（已废弃的 ACP TUI）、`documentation/`（Docusaurus 文档站）、`services/ask-ai-bot`、`evals/harbor`、`buzz/`（GitHub 自动化脚本）、`workflow_recipes/`。

### 2.2 依赖分层

```mermaid
graph TD
  subgraph 运行时库
    PT[oi-kit-provider-types<br/>类型与 trait]
    PA[oi-kit-agent<br/>状态机/operation/MCP]
    PP[oi-kit-providers<br/>provider 实现]
    CM[oi-kit-context-management]
    LI[oi-kit-local-inference]
  end
  PT --> PA
  PT --> PP
  CM --> PA
  PP --> PA
  subgraph 产品层
    G[goose<br/>会话/权限/ACP/配置]
    CLI[goose-cli]
    MCP[goose-mcp]
  end
  PA --> G
  PP --> G
  G --> CLI
  MCP --> G
  subgraph 界面层
    D[Electron desktop]
    E[编辑器/自研客户端]
  end
  CLI -->|goose serve / acp| D
  G -->|ACP| E
```

三条经验规则：

1. **想要「换界面」**：走 ACP，别改 Rust。
2. **想要「换运行时策略」**（审批、预算、压缩、工具可见性）：写 oi-kit operation，别改 `StateMachine` 本身。
3. **想要「换存储/身份/多租户」**：实现 `SessionLoader` + `EffectHandler`，这是 oi-kit 设计时刻意留出的缝（`crates/oi-kit-agent/src/machine.rs:21-53`）。

### 2.3 构建与工具链

```bash
source bin/activate-hermit   # 固定工具链（Hermit）
cargo build                  # debug
cargo build --release
just release-binary          # 产出 goose CLI 二进制
cd ui/desktop && pnpm install && pnpm run start
```

测试需要避免系统钥匙串弹窗：`export GOOSE_DISABLE_KEYRING=1`（`AGENTS.md` 的 Test 段）。前端与后端是两套构建：Rust workspace 与 `ui/desktop` 的 pnpm workspace 各自独立，桌面打包时把 `goose` 二进制放进 `resources/bin`（`ui/desktop/src/gooseServe.ts:79-95`）。

---

## 3. 概念模型：先建立正确的对象图谱

### 3.1 领域对象

| 概念 | 定义 | 代码位置 |
| --- | --- | --- |
| **Session** | 一次持久化的对话及其实验配置：工作目录、provider、模型、模式、用量、recipe、schedule、父子关系 | `crates/goose/src/session/session_manager.rs:83-125` |
| **Conversation** | 有序消息序列，是状态机读取和推断的唯一输入 | `crates/oi-kit-provider-types/src/conversation/` |
| **Message** | 带 role、内容块、metadata（可见性、usage、工具元数据、operation notes）的单元 | 同上 |
| **Provider** | 把统一消息/工具 schema 翻译成某个模型后端协议，并流式返回 | `crates/oi-kit-provider-types/src/base.rs`（trait） |
| **Extension / Tool** | 通过 MCP 或进程内平台扩展暴露的工具集合 | `crates/oi-kit-agent/src/extension.rs:176`，`crates/goose/src/agents/extension_config.rs:55` |
| **Operation** | 一段「看当前状态，决定是否行动，产出 effect」的智能体行为 | `crates/oi-kit-agent/src/operation.rs:93` |
| **Effect** | 对会话/运行状态的变更请求：追加消息、替换历史、压缩、记录用量、设置 recipe/扩展状态 | `crates/goose/src/agents/state_machine/effects.rs:9-20` |
| **Turn** | 从一条用户消息到 agent 停止（自然结束、yield、取消）的一次运行 | `crates/goose/src/agents/services.rs:1217` |
| **Recipe** | 可复用的任务模板：instructions/prompt/extensions/settings/参数 | `crates/goose/src/recipe/mod.rs:44-70` |
| **Schedule** | 按 cron 触发 recipe 的任务 | `crates/goose/src/scheduler/common.rs:167-190` |
| **Subagent** | 由主 agent 派生、拥有独立 session 的子任务执行器 | `crates/goose/src/agents/state_machine_builder.rs:206-212` |
| **Skill** | 可从磁盘发现、注入提示词的「能力包」 | `crates/oi-kit-agent/src/skills/` |
| **Hook** | 在工具/会话生命周期上执行的外部命令 | `crates/goose/src/hooks/` |

### 3.2 对象关系

```text
Provider ──stream──▶ Message
   ▲                    │
   │                    ▼
Session ──owns──▶ Conversation ──read by──▶ StateMachine
   │                                          │
   ├─ extensions (MCP / platform) ◀── tools ──┤
   ├─ recipe / schedule                       │
   └─ usage / cost                    effects │
                                              ▼
                                     SessionManager (SQLite)
```

### 3.3 两个可见性维度（很容易被忽略）

goose 的 Message metadata 里有两个独立布尔值：`user_visible` 与 `agent_visible`（`crates/oi-kit-provider-types/src/conversation/message.rs`）。它们支撑了几类关键行为：

- **压缩后的摘要**对 agent 可见、对用户隐藏；
- **子代理的内部 transcript** 对 agent 可见、对用户隐藏；
- **并发写入的用户消息**可以在替换历史时保留（`state_machine/session.rs:220-243` 的 `replaced_history` 专门处理这件事）；
- **MOIM / turn-context 注入**是 agent-only 的（`crates/goose/src/agents/moim.rs:97-101`）。

这套设计让「同一份会话」可以同时服务两个读者：人看到的聊天记录，和模型看到的上下文。压缩、子代理、注入都靠它避免互相污染。

### 3.4 消息内容块

一条 Message 不是纯文本，而是内容块数组：文本、图片、工具请求、工具响应、`ActionRequired`（审批/elicitation）等（`crates/oi-kit-provider-types/src/conversation/message.rs`）。这带来两个后果：

- provider 适配层的核心工作，就是把内容块翻译成各家的 wire format；
- 状态机的很多判断（`ends_turn` 是否还有未完成工具调用、`pending_tool_requests`、`trailing_error`）都是对内容块的模式匹配（`operation.rs:45-89`，`machine.rs:83-95`）。

---

## 4. 一次请求的完整生命周期

### 4.1 谁在调用 `reply()`

`StateMachineServices::reply` 是 agent 的唯一入口（`AGENTS.md:131`）。仓库内调用者有四类：

| 调用者 | 位置 | 特点 |
| --- | --- | --- |
| CLI 交互会话 | `crates/goose-cli/src/session/mod.rs:1385-1392` | 用户消息 + Ctrl-C 取消 token |
| ACP 服务端 | `crates/goose/src/acp/server.rs:2329` | 编辑器/桌面/自研客户端 |
| 调度器 | `crates/goose/src/scheduler/full.rs:987` | 无交互、`Auto` 模式 |
| 网关 | `crates/goose/src/gateway/handler.rs:516` | Telegram 等聊天前端 |

签名很短，语义很重：

```rust
pub async fn reply(
    self: &Arc<Self>,
    user_message: Message,
    session_config: SessionConfig,
    cancel_token: Option<CancellationToken>,
) -> Result<BoxStream<'_, Result<AgentEvent>>>   // services.rs:1009
```

返回的是一条**事件流**，不是一个最终答案。调用方一边消费事件做实时渲染，一边等待流结束；流里既有模型增量，也有工具审批请求和用量信息。

### 4.2 `start_reply`：在模型介入之前完成的八件事

`start_reply`（`services.rs:1035-1139`）按顺序做了这些事，每一件都有存在理由：

1. **补消息 id**：`with_generated_id_if_missing()`（1041）。后面所有按 id 的 patch/可见性操作都依赖它。
2. **elicitation 短路**：如果这条消息其实是某个 MCP 表单询问的应答，直接把它交给 `complete_elicitation_with_message`，返回空流（1055-1088）。用户答复不走模型，避免多一次无意义的推理。
3. **抢占 turn 锁**：`confirmations.session(&id).try_start_turn()`，同一会话同一时刻只能有一个 turn；同时 LRU touch 并可能驱逐旧会话（1092-1102）。
4. **重置 turn 状态**：`turn_guard.state().start_new_turn()` 清空确认请求与工具快照（1103）。
5. **先落库用户消息**：`session_manager.add_message`（1112-1114）。这是整个设计的关键——状态机下一轮是从数据库重新加载的，消息必须先存在。
6. **触发 prompt hooks**：`emit_hooks_for_saved_prompt`（1115）。
7. **后台生成会话名**：`maybe_update_name` 在独立 task 里跑，失败只 warn（1117-1136）。
8. **进入 `turn` 循环**（1138）。

### 4.3 双层循环：`turn` 与 `run_goose`

很多人第一次读会以为只有一层循环，实际是两层：

```rust
// 外层：处理「工具审批停顿」
loop {
    run_machine().await?;                 // 跑到 yield / 结束 / 取消
    if no_confirmations { break; }        // 没有待审批 → 真结束
    wait_for_all_confirmation_answers();  // 阻塞等待用户回答
    // 回答已落库，重新跑机器
}                                          // services.rs:1234-1260
```

内层在 `run_goose`（`state_machine/session.rs:293-311`）：

```rust
loop {
    let session = runtime.load(id).await?;             // 1. 重新加载持久化状态
    let mut result = machine.step(&session, emit)?;    // 2. 找第一个适用的 operation
    fire_pre_tool_hooks(...);                          // 3. 工具前钩子（可注入拒绝）
    machine.apply(&runtime, &session, &mut effects)?;  // 4. 落库 + 转发事件
    if result.status != Continuing { break; }          // 5. yield/cancel 退出
}
```

> `run_goose` 没有直接用 `StateMachine::run`，而是自己写循环，唯一原因是要在 step 与 apply 之间插入 pre-tool hooks（`session.rs:296-297`）。这是「产品层需要一点运行时没有的能力」的典型例子。

### 4.4 `run_machine`：每次 turn 重新构建机器

`run_machine`（`services.rs:1267-1358`）在每一轮（包括审批后恢复）都会：

1. 取 provider 与**有效** model config（1274-1275）；
2. 从会话历史里找最近的 provider session id 并 `provider.resume()`（1277-1293）。对 Claude Code / Codex 这类自带会话的 provider，这等于「接上上次的远程会话」；失败只 warn，退回 handoff。
3. `apply_model_selection`（1294-1300）；
4. 解析上下文窗口 `get_context_limit`（1302-1304）；
5. 取 steering 队列（1305）；
6. `create_state_machine` → `build_state_machine`（1306-1315）；
7. 建 `unbounded_channel<AgentEvent>`，把 `run_goose` 和事件转发放在同一个 `tokio::select!` 里（1326-1347）；
8. run 结束后 `drop(emit)` 并 drain 剩余事件（1350-1354）。

注意第 8 步的注释：「Without this the drain below never ends: `run` only borrows the emitter.」这是一个真实的工程细节——事件通道的所有权必须显式结束，否则调用方永远等不到流结束。

### 4.5 turn 如何结束

`ends_turn` 的定义很精确（`operation.rs:78-89`）：最后一条消息是 assistant、没有 error、且不包含 ToolRequest / ActionRequired。满足后，后续 operation 依次有机会做事：

- `StopHookOperation` 允许 stop hook 阻止结束（上限 `GOOSE_STOP_HOOK_BLOCK_CAP`，默认 8）；
- `ExitOnErrorOperation` 遇到尾部错误直接 yield；
- `MaxTurnsOperation` 预算耗尽则发一条 `ResourceExhausted` 并 yield；
- 最后 `InferenceRunner::applies` 返回 false（`should_infer`，`inference.rs:360-369`），推理不再发生。

当所有 step 都 `NotApplicable`，`step` 返回 `Yielded`，`run_goose` 退出循环，`finalize` 跑取消清理，`turn` 发现没有新的确认请求，结束事件流。

### 4.6 事件流：显示与持久化是两条通道

`Emitter` 只做一件事：把 `AgentEvent` 塞进 mpsc（`operation.rs:303-330`）。真正写库发生在 `apply_effects`（`state_machine/session.rs:59-181`）：

```text
模型流式输出 ──▶ AgentEvent::Message ──▶ 前端立即渲染
                     │
                     └─(step 结束)─▶ Vec<Effect> ──▶ SessionManager 写 SQLite ──▶ 下一轮可读
```

事件类型只有五种（`crates/oi-kit-agent/src/events.rs:8-18`）：

| 事件 | 含义 | 典型消费方 |
| --- | --- | --- |
| `Message(Message)` | 一条消息（可能是增量块） | CLI 渲染、ACP `session/update` |
| `Usage(ProviderUsage)` | 一次 provider 调用的用量 | 状态栏、成本统计 |
| `MessageUsage` | 绑定到某条可见消息的用量 | UI 消息级 token 显示 |
| `McpNotification` | MCP server 的通知（进度、日志） | 工具调用进度条 |
| `HistoryReplaced(Conversation)` | 历史被压缩/替换 | 客户端整体刷新 transcript |

一个容易踩的坑：**`AgentEvent::Message` 并不等于「用户能看到的内容」**。`user_event` 会把消息投影成 `user_visible_content()`（`services.rs:353-365`），但 thinking、tool request、action-required 仍会出现在流里，由客户端自行决定是否显示（`message.rs:481-488,1046-1077`）。

### 4.7 端到端时序

```mermaid
sequenceDiagram
    participant U as 用户/客户端
    participant S as StateMachineServices
    participant SM as StateMachine
    participant OP as Operations
    participant P as Provider
    participant DB as SessionManager

    U->>S: reply(user_message)
    S->>DB: add_message(user)
    S->>SM: build_state_machine()
    loop 每个 pass
        SM->>DB: load(session)
        SM->>OP: step() 依次尝试
        alt 某个 operation 适用
            OP-->>SM: effects
            SM->>DB: apply_effects(effects)
            SM-->>U: 转发 AgentEvent
        else Inference 适用
            SM->>P: stream(model, system, messages, tools)
            P-->>SM: 增量 Message/Usage
            SM-->>U: AgentEvent::Message（实时）
            SM->>DB: 结束时落库 assistant 消息
        end
    end
    SM-->>S: Yielded / Cancelled
    S-->>U: 流结束
```

### 4.8 关键不变量

| 不变量 | 实现 | 违反的后果 |
| --- | --- | --- |
| 一个会话同时只有一个 turn | `try_start_turn` + `ActiveRunRegistry` | 两条消息交错写同一会话 |
| 落库先于发布（审批请求） | `apply_effects` 先持久化再 emit（`session.rs:145-151`） | 用户回答时请求还没写进库 |
| 取消后补齐工具响应 | `finalize` 合成 `Tool call was interrupted`（`machine.rs:83-95`） | 会话里留下永远未回答的 tool call，下一次推理报错 |
| 每个 effect 有消息 id | `ensure_message_ids`（`operation.rs:229-271`） | patch/可见性找不到目标 |
| 工具调用必须全部有响应 | `UnhandledToolCallsOperation` 兜底 | provider 拒绝半应答的对话 |
| 事件通道必须显式关闭 | `drop(emit)` + drain | 调用方永久挂起 |

---

## 5. 状态机与 Operation：goose 真正的「大脑」

### 5.1 为什么不是 `while (true) { call_model(); run_tools(); }`

一个朴素 agent 循环能跑通 demo，但一旦加入审批、重试、压缩、预算、steering、子代理，这些关注点就没有「位置」——只能塞进 prompt 或散落在 `if` 里。goose/oi-kit 的做法是：

> **把「下一步做什么」表达成一个有序的 operation 列表；每个 pass 从持久化状态重新判断，谁先适用谁执行。**（`documentation/docs/oi-kit/concepts/state-machine.md`，`machine.rs:169-227`）

这带来三个直接好处：

1. **策略可组合**：加一个 operation 就加一条策略，不用改循环。
2. **可恢复**：进程重启后，只要会话还在，新机器能接着跑（因为判断只依赖持久化状态）。
3. **可测试**：operation 的接口是「输入 session/conversation，输出 effects」，容易单测。

代价也很清楚：**顺序变成隐式契约**，operation 之间不能有未写下来的依赖；一个 operation 如果反复适用却不改变条件，就会死循环。

### 5.2 三个核心 trait

```rust
trait Operation<S, E> {
    fn name(&self) -> &'static str;
    async fn run(&self, session: &S, conversation: &Conversation, emit: &Emitter)
        -> Result<OperationResult<E>>;
    // 以下都有默认实现：
    async fn inference_tools(&self, &S) -> Result<Vec<Tool>>;
    async fn prompt_parts(&self, &S, &Conversation) -> Result<Vec<(String, String)>>;
    async fn moim_parts(&self, &S, &Conversation) -> Result<Vec<String>>;
    async fn amend_tool_results(&self, &S, &Conversation, &mut Message) -> Result<()>;
    async fn finalize_cancellation(&self, &S, &Conversation, &Emitter) -> Vec<E>;
    async fn commands(&self, &S) -> Result<Vec<Command>>;
}   // crates/oi-kit-agent/src/operation.rs:93-154

trait Inference<S, E>: Operation<S, E> {
    fn applies(&self, conversation: &Conversation) -> bool;
    async fn prepare_session(&self, &S) -> Result<Option<S>>;
    async fn infer(&self, &S, &Conversation, InferenceInput, &Emitter) -> Result<OperationResult<E>>;
}   // operation.rs:165-181

trait MachineSession { fn id(&self) -> &str; fn conversation(&self) -> Option<&Conversation>; }
        // machine.rs:21-32
```

八个钩子各自解决一类问题：

| 钩子 | 作用 | 例子 |
| --- | --- | --- |
| `run` | 决定是否行动、返回 effects | 审批、压缩、执行工具 |
| `inference_tools` | 向本次请求声明工具 | MCP 扩展、平台工具、deferral |
| `prompt_parts` | 向 system prompt 注入片段 | recipe 指令、项目上下文、extension instructions |
| `moim_parts` | 注入靠近当前轮的上下文 | 预算提醒、扩展运行态 |
| `amend_tool_results` | 在落库前修正工具结果 | 大响应改写、结果美化 |
| `finalize_cancellation` | 取消时抢救未保存的输出 | 保留已收到的模型增量 |
| `commands` | 注册 slash command | `/compact`、`/skills`、recipe 命令 |
| `set_message_meta` / `message_meta` | 把「做过什么」写进消息元数据 | 审批 seen、retry attempts |

### 5.3 四种返回值决定机器走向

| 返回 | 含义 | 下一 pass |
| --- | --- | --- |
| `not_applicable()` | 我没事做 | 继续试下一个 step |
| `applied(effects)` | 我做了事，继续 | 落库后**从头部重新开始** |
| `yielded()` | 交还控制权，无副作用 | turn 结束 |
| `yielded_with(effects)` | 落库后交还控制权 | turn 结束 |

`applied` 的「从头部重新开始」是最反直觉、也最关键的一点：**step 不是程序计数器**。模型请求工具 → 下一 pass 工具 operation 适用 → 执行完 → 再下一 pass 回到审批/压缩等检查，最后才再次到 inference。

### 5.4 算法

```rust
// step：返回第一个 Applied；全都不适用则 Yielded
for (i, step) in steps {
    if cancelled { return Cancelled }
    let r = select! { biased; r = step.run(session) => r, _ = cancel => None };
    match r {
        NotApplicable => continue,
        Applied(result) => return result,   // 注意：不回传 i
    }
}
return Yielded

// apply：先 amend_tool_results，再交给 EffectHandler 落库
for effect in effects {
    for op in steps { op.amend_tool_results(&effect)?; }
    effect.ensure_message_ids();
}
runtime.apply_effects(session, effects, emit)

// finalize：取消时给每个 op 抢救未保存输出的机会
for step in steps { step.finalize_cancellation(...) }
```

源码：`machine.rs:169-227`（step）、`229-255`（apply）、`257-272`（run）、`274-309`（finalize）。

### 5.5 操作顺序表（goose 的完整策略栈）

`build_state_machine` 的列表就是 goose 的行为规范（`state_machine_builder.rs:141-229`）。按代码顺序：

| # | Operation | 何时适用 | 为什么在这个位置 |
| ---: | --- | --- | --- |
| 0 | `SlashCommandOperation`（可选，最前） | 消息是 slash command | 命令不进入模型循环，必须先拦截 |
| 1 | `BangCommandOperation` | kickoff 以 `!` 开头 | `!cmd` 直接变工具调用，永不进模型（`bang_command.rs:1-30`） |
| 2 | `ContextRelevanceOperation`（实验，可选） | 超过压缩阈值且开关开启 | 只记录「旧工具结果是否还需要」，不改会话 |
| 3 | `CompactionOperation` | 超过阈值 / 上下文错误 / `/compact` | 注释明说：要在任何「对 assistant 回复做出反应」的 op 之前，先收割 in-band 摘要 |
| 4 | `FinalOutputOperation` | recipe 有 `response.json_schema` | 结构化输出要优先于普通工具执行 |
| 5 | `ToolApprovalOperation` | 有未批准的工具调用 | 审批必须在执行之前；未决时 yield |
| 6 | `SkillOperation` | 有可用 skill / `load_skill` | 技能注入与按需加载 |
| 7 | `RecipeOperation` | 会话绑定 recipe | 应用 recipe 的 instructions/extensions/settings |
| 8 | `PlatformExtensionOperation` | 有平台工具待执行 | 平台工具在进程内，先于通用 MCP |
| 9 | `SubdirectoryHintOperation` | 工具触碰了新目录 | 把该目录的 hints 注入上下文 |
| 10 | `McpPromptOperation` | MCP prompts 被当命令调用 | prompts 以 slash command 形式暴露 |
| 11 | `ExpiredToolsOperation` | 待执行调用的工具租约已失效 | 用错误响应代替「拿新工具集执行旧调用」 |
| 12 | `ExtensionOperation`（MCP） | 有 MCP 工具待执行 | 真正的 MCP 工具执行器 |
| 13 | `ToolDeferralOperation` | 开了工具延迟（Code Mode） | 处理 `enable_tools` / 工具发现 |
| 14 | `UnhandledToolCallsOperation` | 还有没人接的调用 | 兜底错误响应，保证对话完整 |
| 15 | `SubagentOperation` | 有前台子代理执行 | 并发上限默认 5 |
| 16 | `SteerOperation` | 队列里有用户插话，且处于轮次边界 | 只在 model/tool 之间插入，避免打断生成 |
| 17 | `ToolPairCompactionOperation` | 工具对过多 | 二级压缩，本轮活干完后才做 |
| 18 | `DoctorOperation` | 会话诊断 | 修复上下文 |
| 19 | `ProjectOperation` | 有选中 project | 注入项目指令 |
| 20 | `RetryOperation` | turn 已结束且有 goal/recipe 重试策略 | 只在 `ends_turn` 后判断 |
| 21 | `EmptyResponseOperation` | provider 返回空 | 最多重试 3 次 |
| 22 | `ThinkingRecoveryOperation` | 只有 thinking 没有正文 | 触发恢复 |
| 23 | `StopHookOperation` | turn 已结束 | stop hook 可阻止结束（默认上限 8） |
| 24 | `ExitOnErrorOperation` | 尾部有错误 | 错误边界：直接 yield |
| 25 | `MaxTurnsOperation` | 预算耗尽 | 发 `ResourceExhausted` 并 yield |
| 26 | `StatusOperation` | `/status` | 输出会话状态 |
| 27 | 额外 operation（如 `AutoEffortOperation`） | 配置开启 | 从 `TurnSettings.extra_operations` 注入 |
| 28 | `InferenceRunner`（`Step::Inference`，永远最后） | 需要模型 | 一切能自己决定的事都先决定，最后才花钱调模型 |

这张表的读法不是「执行顺序」，而是「**优先级**」：每个 pass 从 0 开始，谁先适用谁执行。所以「审批在第 5 位、MCP 执行在第 12 位」意味着**任何未批准的工具调用都会先被审批 op 拦住**；「压缩在第 3 位」意味着**它总能在工具结果进入下一轮推理前生效**。

### 5.6 「从持久化状态重建决策」是什么意思

因为每轮都重新 `load`（`session.rs:294`），operation 的输入只有 `session` 与 `conversation`，没有内存里的状态机变量。所以一个操作如果要「记住自己做过什么」，必须写进消息元数据：

```rust
fn set_message_meta(&self, message: &mut Message, key: &str, value: Value) {
    message.metadata.set_operation_note(self.name(), key, value);
}   // operation.rs:100-102
```

实际例子：

| Operation | 持久化的 note | 作用 |
| --- | --- | --- |
| ToolApproval | `seen` 集合 | 已批准过的调用不重复弹窗（`tool_approval.rs:184-191`） |
| Retry | `attempts` 计数 | 重试次数跨进程保持（`ops_retry.rs:69-78`） |
| ThinkingRecovery | `retried` | 避免无限恢复（`ops_thinking_recovery.rs:84-96`） |
| StopHook | `denied` 计数 | 阻止结束的次数上限 |
| ToolPairCompaction | `SetMessageVisibility` | 隐藏已摘要的旧工具对 |

这就是 oi-kit 文档那句「a fresh machine can continue a saved conversation without remembering which branch of a loop it was in」的代码含义。

### 5.7 Effect：唯一的变更通道

`GooseEffect`（`state_machine/effects.rs:9-20`）只有五类：

| Effect | 存储动作 |
| --- | --- |
| `Conversation(AppendMessage)` | 追加一行 message |
| `Conversation(ReplaceConversation)` | 替换整个会话（保留并发写入） |
| `CompactConversation` | 归档旧消息 + 插入摘要 |
| `SetRecipe` | 更新会话绑定 recipe |
| `SetExtensionState` | 写扩展状态（todo 等） |
| `RecordUsage` | 记用量账本 |

`ConversationEffect` 另有 `PatchToolRequestMeta`、`SetMessageOperationNote`、`SetMessageVisibility` 三个细粒度操作（`operation.rs:237-255`）。

值得强调的是 `apply_effects` 的**两遍结构**（`session.rs:72-179`）：第一遍全部落库，第二遍才发事件。注释解释得很清楚：审批响应可能立刻到达，所以必须先持久化再发布。

### 5.8 取消、steering、预算与重试

**取消**：`CancellationToken` 从调用方一路传到 `step` 的 `tokio::select!`（`machine.rs:196-208`），未来被 drop。随后 `finalize` 做三件事：

1. 对中断的 step 调 `finalize_cancellation`（保留已收到的模型增量）；
2. 为所有 pending tool request 合成 `Tool call was interrupted before completing` 的错误响应（`machine.rs:83-95`）；
3. 对其它 step 也调一遍 `finalize_cancellation`。

文档明确警告：取消「不能撤销外部副作用，也不能保证异步任务之外启动的工作已停止」（`state-machine.md`）。

**Steering**：运行中追加的消息被放进 per-session `SteerQueue`（`session_runtime.rs:155-173`）；`SteerOperation` 只在轮次边界（`ends_turn` 或最后角色是 Tool）排空队列（`steer.rs:70-75`），并保留 `drained` 副本以便取消后重新放回（`steer.rs:33-41`）。

**预算**：`MaxTurnsOperation` 按 `assistant_turn_count` 计数（不是消息条数），默认 `GOOSE_MAX_TURNS = 1000`（`config/base.rs:1414-1416`）；预算过半后才通过 `moim_parts` 给模型「剩余预算」提示（`max_turns.rs:22-30`）。

**重试**：分两层。provider 层在**首个流片段之前**做瞬时错误重试（`reply_parts.rs:344-403`）；recipe 层由 `RetryOperation` 在 turn 结束后按 `checks`、`on_failure`、`max_retries` 决定「继续/重置/放弃」（`ops_retry.rs`，`types.rs:11-25`）。

### 5.9 设计评价：优雅之处与危险之处

**优雅**：

- 策略与循环解耦，新增能力不需要改 `StateMachine`；
- 持久化状态是唯一事实源，天然支持 resume、fork、跨进程；
- operation 的钩子让「工具声明、提示注入、命令注册」都能由同一批对象负责，避免四处散落。

**危险**：

- **顺序即策略，且没有编译期约束**。把审批移到执行之后就留下安全漏洞；把兜底 op 移到前面就会吞掉本该等待的调用。
- **operation 必须保证进展**。如果 `run` 返回 `applied` 但条件没变，机器会无限循环；文档用一句话警告，但代码没有强制。
- **事件与持久化的时间差**。流式输出先到客户端，落库在 step 结束；进程在这一瞬间崩溃，用户看到的内容会丢一截。`finalize_cancellation` 只能补救「operation 自己保留了输出」的情况。
- **双重投影**。`InferenceRunner` 与 `stream_response_from_provider` 各做一次 conversation 修复/合并（`inference.rs:558-563`，`reply_parts.rs:283-296`），测试专门覆盖「re-fixed after agent projection」，说明这是已知的维护难点。

---

## 6. 模型 Provider 层：把「所有模型」压成一个 trait

### 6.1 抽象不在 goose 里

这是读这份源码最容易产生的误解：`crates/goose/src/providers/anthropic.rs` 并不存在。Provider trait 与消息/格式层都在 oi-kit：

- `Provider` trait：`crates/oi-kit-provider-types/src/base.rs:567`；
- 各家的 wire format：`crates/oi-kit-provider-types/src/formats/`（openai 约 6.5k 行、anthropic 约 3.6k、openai_responses 约 3.9k、google 约 2.1k…）；
- `crates/goose/src/providers/base.rs` 是 69 行的门面，只额外定义 goose 专有的 `ProviderDef` / `ProviderType`；
- `crates/goose/src/providers/mod.rs:3-5,43-45,63-76` 里大量 `pub use oi_kit_providers::*`。

所以正确的心智模型是：**oi-kit 负责「怎么跟模型说话」，goose 负责「怎么选模型、怎么认证、怎么把 provider 注册进产品」**。

### 6.2 trait 契约：只有两个必选方法

```rust
pub trait Provider {
    fn get_name(&self) -> &str;                                  // 569
    async fn stream(&self, model_config: &ModelConfig, system: &str,
                    messages: &[Message], tools: &[Tool])
        -> Result<MessageStream, ProviderError>;                 // 585-591

    async fn complete(...) -> Result<(Message, ProviderUsage)> {
        collect_stream(self.stream(...)).await                    // 593-602 默认实现
    }
    // 其余全部有默认值：get_context_limit, retry_config, fetch_supported_models,
    // configure_oauth, thinking_effort_support, permission_routing, ...
}
```

流的元素类型是 `Result<(Option<Message>, Option<ProviderUsage>), ProviderError>`（`base.rs:383-389`）。约定很关键：**文本可以是半截，工具调用一定是完整的**。原因是 tool call 的 JSON 参数必须拼装完才能执行，而文本可以边生成边显示。

`collect_stream`（`base.rs:467-557`）把增量合并成完整消息，规则相当细：

- 相邻 Text 块在 audience 注解一致时合并；
- Thinking 增量只在「单块增量 + 签名一致」时合并，否则保留为独立块（防止伪造签名）；
- usage 后到者覆盖；
- 空流无消息 → `ExecutionError`；
- 只有 usage 的流 → 合成空 assistant 消息。

这些规则都有回归测试（`base.rs:1004-1145`）。

### 6.3 能力标志：provider 不只是「换个 URL」

`Provider` 有三个会改变 agent 行为的能力位（`base.rs:742-752`）：

| 能力 | 默认 | 含义 |
| --- | --- | --- |
| `manages_own_context()` | false | provider 自己管理上下文（Claude Code、Codex、Gemini CLI、ACP agent）。为 true 时 goose **完全跳过**压缩、上下文相关性、tool-pair 压缩等 op |
| `uses_local_session_naming()` | 跟随上一项 | 自己管理会话的 provider 不需要 goose 起名 |
| `supports_builtin_tools()` | `!manages_own_context()` | 自己跑工具循环的 provider 不接受 goose 的工具集 |

注册期还有两个编译期常量：`SESSION_BOUND`（实例绑定远程会话，不能跨会话共享）与 `RUNS_OWN_TOOL_LOOP`（provider 收到 MCP server 列表并自己执行工具，goose 不再启动它们）（`crates/goose/src/providers/base.rs:34-40`）。

### 6.4 四类 provider 与真实数量

| 类型 | 来源 | 数量（本仓库实测） | 是否可外部扩展 |
| --- | --- | ---: | --- |
| `Builtin` | `init.rs` 里 `register::<T>()` | 36 条注册（3 条被 feature 门控，裸 goose 33 个；CLI 默认特性全开 36 个） | 需改 crate |
| `Declarative` | 打包进二进制的 JSON 定义 | 57 个（`include_dir!` + zstd JSONL） | 可加 JSON |
| `Catalog` | models.dev 目录按需合成 | 不设上限（`catalog_<id>`，懒注册） | 运行时选择 |
| `Custom` | 用户 `<config>/custom_providers/*.json` | 用户自定义 | 无需改代码 |

声明式 provider 只有三种引擎：`openai` / `ollama` / `anthropic`（含 `*_compatible` 别名），但能表达 endpoint、header、`${VAR}` 模板、模型列表、OAuth/命令认证、thinking 保留策略等（`oi-kit-providers/src/declarative.rs:157-265`）。这就是为什么 57 个 JSON 能覆盖大量「OpenAI 兼容」服务。

新增一个 Rust provider 的完整成本：`impl Provider` + `impl ProviderDef` + 在 `init.rs` 加一行注册。**没有动态插件机制**，必须重新编译。

### 6.5 认证谱系（goose 最杂乱、也最实用的一块）

| 方式 | 代表 | 机制 |
| --- | --- | --- |
| API key | OpenAI、Anthropic、Groq… | env → keyring → `secrets.yaml`（`config/base.rs:88-92`） |
| OAuth 浏览器授权（PKCE） | xAI、ChatGPT Codex、Gemini OAuth、Copilot | 4 套实现并存：`providers/oauth.rs`、`providers/oauth_device_flow.rs`、`oauth/`（基于 rmcp）、declarative 的 `auth.command` |
| 命令行订阅 | Claude Code、Codex、Gemini CLI、Cursor | spawn 本地 CLI，用子进程流式 JSON 交互；代码里已标记 deprecated，推荐走 ACP 变体 |
| ACP agent | `claude-acp`、`codex-acp`、`copilot-acp`、`amp-acp`、`pi-acp` | spawn 适配器（如 `claude-agent-acp`），provider 自己跑工具循环 |
| 云凭证链 | Azure、GCP Vertex、Bedrock | Azure：Entra token → API key → DefaultCredential；GCP：ADC 文件 → metadata server；AWS：`aws-config` 链 |
| 命令取 token | 声明式 provider 的 `auth.command` | 直接执行命令（不走 shell），默认缓存 3600s，鉴权失败后重取 |

值得单独点出的工程细节：

- `get_secrets(primary, others)` 是**全有或全无**：只要主 key 在 env 里，其余 key 也全从 env 取，避免半 env 半 keyring 的错配（`base.rs:1030-1045`）。
- keyring 不可用时会**运行时自动切换**到 `GOOSE_DISABLE_KEYRING=1`，而不是让每个请求失败（`base.rs:1299-1336`）。
- token 刷新有全局互斥，防止并发刷新风暴（`providers/oauth.rs:26-40`）。
- ACP 设备码通过 task-local hook 转发给桌面 UI（`oauth_device_flow.rs:17-30`），这是「CLI 没有浏览器」的现实妥协。

### 6.6 格式归一化与「怪癖即数据」

`formats/` 下每个模块提供同一组函数：`format_messages`、`format_tools`、`create_request`、`response_to_message`、`get_usage`。模型特有的差异尽量表达成**数据**而不是 `if provider == ...`：

- `ReasoningFormat::{Effort, OpenAi}`：OpenAI 推理模型强制 `developer` role、`max_completion_tokens`、禁用 temperature（`base.rs:255-266`）；
- `ThinkingPreservationFormat::{ContentPrepend, ContentXml, ReasoningContent}`：因为 Cerebras 拒绝回放 `reasoning_content`（`base.rs:268-281`）；
- `cache_semantics.rs:9-53` 按 (provider, model) 声明缓存语义：显式断点（Anthropic，最多 4 个）、隐式容忍/严格（OpenAI Responses）、不支持（Snowflake/SageMaker）；
- OpenAI Responses 与 Chat Completions 的切换靠模型名正则，而不是能力标志（`formats/openai.rs:1973-1979`）。

仍然留在 goose 的格式只有两个需要云 SDK 类型的：`formats/bedrock.rs`（1861 行）与 `formats/gcpvertexai.rs`（391 行）。

### 6.7 本地推理：进程内跑 GGUF/MLX

`local` provider 由 `oi-kit-local-inference` 实现（`crates/oi-kit-local-inference/src/lib.rs:244`），不依赖 Ollama 或独立推理服务：

- 双后端：llama.cpp（GGUF）与 MLX（Apple Silicon，feature 门控）；
- 每个 `(backend, model, chat_template)` 一个加载槽，冷加载锁串行化；
- 模型从 HuggingFace 下载，量化变体推荐基于可用内存，支持断点续传；
- 工具有两种模式：模板原生 tool parser，或用 tiny-model 提示词模拟 tool calling。

### 6.8 成本、上下文与「路由」的真相

- **上下文窗口**解析顺序（`oi-kit-provider-types/src/context_limit.rs:22-86`）：`GOOSE_CONTEXT_LIMIT` 覆盖 > 配置里模型 limit > provider 运行时探测 > canonical 目录 > 默认 128,000。
- **成本**：provider 自报优先；否则按「用户自定义价格 > canonical 目录 > 打包的声明式定义」估算，并继承 cache 价格（`canonical_cost.rs:1-21`）。
- **路由几乎没有**：按会话选 provider/model；唯一的 fallback 是「会话记录的 provider 名已不存在」时退回全局配置（`agents/services.rs:1533-1569`）。没有模型级 failover、没有负载均衡、没有自动降级。
- **模型目录**：`models.dev` 远程目录（`model_catalog.rs`，仅 43 行）+ 打包的 6.76MB canonical registry（上下文、推理能力、价格、模态）。

### 6.9 评价

**强项**：把 36+57+N 个 provider 收敛到两个必选方法，能力差异用数据表达，认证类型覆盖 API key/OAuth/设备码/云链/本地 CLI/ACP，测试也相对充分。

**弱项**：

- 认证实现四套并存，维护成本高；
- 文档与代码漂移：`claude-code`、`codex`、`gemini-cli` 在代码里已 deprecated，文档仍当主推（`catalog_util.rs:221-236`）；
- 没有模型级 fallback；
- `ModelConfig.context_limit` 是 `#[serde(skip)]`，序列化会话不携带上下文上限，跨机器恢复时依赖重新探测。

---

## 7. 工具、MCP 与权限：能力从哪来，边界在哪

### 7.1 只有四种扩展类型

持久化的 `ExtensionConfig` 只有四种（`crates/goose/src/agents/extension_config.rs:55-88`，`validate_extensions.rs:42-51`）：

| 类型 | 运行位置 | 生命周期 |
| --- | --- | --- |
| `builtin` | 进程内，goose-mcp 的 MCP server 通过 64 KiB duplex pipe 通信（`extension_manager/builtin.rs:38-43`） | 随会话启用；容器里则用 `goose mcp <key>` 起子进程 |
| `platform` | 进程内，直接持有 agent 上下文（`platform_extensions/client.rs`） | 随会话缓存/释放 |
| `stdio` | 子进程，JSON-RPC over stdio | 由 MCP lease 管理 |
| `streamable_http` | 远程 HTTP（可选 UDS、OAuth、header 模板） | 由 MCP lease 管理 |

> 任务说明里常见的「frontend extension」在代码中**不存在**。UI 的参与只有两处：`display_name`（给 UI 看的元数据）与 ACP 客户端能力协商。

### 7.2 生命周期：先启动，再持久化

`ExtensionManager::enable` 的顺序是刻意的（`extension_manager/mod.rs:307-321`）：**先 start，成功后才把选择写进会话**。这样启动失败会直接返回给调用方，而不是留下一个「已启用但起不来」的配置。

几个关键机制：

- 每个扩展一个 `ExtensionSlot`，`OnceCell` 缓存运行时；失败缓存成 `Runtime::Failed` 并记录原因（`oi-kit-agent/src/mcp/mod.rs:202-253`）；
- 复用条件是「配置字节相等 + 工作目录一致 + 容器一致 + 客户端协商一致」，否则新建（`mcp/mod.rs:157-173`）；
- 同一 key 的并发 `enable` 会等待同一次启动（`enabling` map，`mcp/mod.rs:395-401`）；
- 禁用只是从会话选择里移除；进程在所有 lease 释放后退出（`mcp/mod.rs:826-836`）；
- 健康检查就是启动结果 `ExtensionLoadResult{name, success, error}`，没有独立的 health RPC。

### 7.3 随包能力：4 个内置 + 11 个平台扩展

`goose-mcp` 1.64 只 ships 四个 server（`crates/goose-mcp/src/lib.rs:20-47,89-101`）：

| 内置 | 工具 |
| --- | --- |
| `autovisualiser` | 8 个渲染工具：sankey/radar/donut/treemap/chord/map/mermaid/show_chart |
| `computercontroller` | `xlsx_tool`、`docx_tool`、`pdf_tool`、`computer_control`（macOS UI 自动化经 peekaboo） |
| `memory` | `remember_memory`、`retrieve_memories`、`remove_memory_category`、`remove_specific_memory` |
| `tutorial` | `load_tutorial` |

平台扩展注册表有 11 项（`crates/goose/src/agents/platform_extensions/mod.rs:37-206`）：

| 名称 | 默认 | 工具/作用 |
| --- | --- | --- |
| `developer` | 开 | 文件写/编辑、tree、shell、read_image（**最重要的工具集**） |
| `analyze` | 开 | tree-sitter 代码结构、调用图 |
| `extensionmanager` | 开 | 发现/启用/禁用扩展（`manage_extensions`） |
| `summon` | 开 | `load`（技能/recipe）与 `delegate`（子代理） |
| `scheduler` | 开（隐藏） | `manage_schedule` |
| `apps` | 开 | 创建/迭代/删除 HTML 应用 |
| `todo` | 关 | `todo_write` |
| `chatrecall` | 关 | 搜索历史会话 |
| `summarize` | 关 | 文件/目录摘要 |
| `code_execution` | 关 | Code Mode：`execute_javascript` |
| `tom` | 开 | 无工具，注入 `GOOSE_MOIM_MESSAGE_TEXT/_FILE` 到每轮上下文 |

### 7.4 工具命名、schema 与可见性

模型看到的工具名是 `<extension_key>__<tool>`（`oi-kit-agent/src/mcp/mod.rs:314`），并在 meta 里写 `goose_extension=<key>`。围绕这个名字有一整套工程处理：

| 问题 | 处理 |
| --- | --- |
| 名字冲突 | 第一个扩展赢，记录 warning（`lease.rs:122-147`） |
| 名字过长/非法（provider 限制 64 字符） | 取前 55 个安全字符 + blake3 前 8 hex（`lease.rs:157-173`） |
| 模型把 `__` 写成 `.` 或加 `functions.` 前缀 | `recover_mangled_tool_name` 反查（`mcp/mod.rs:423-466`） |
| schemars 生成 schema 被 Moonshot 拒绝 | 折叠 string const 的 `oneOf` 为 `enum`、内联 `$defs`（`tool_schema_normalize.rs:12-32`） |
| 工具描述里藏 Unicode tag 注入 | 剥离；若注入落在参数名等「调用契约」位置，**直接拒绝该工具**（`tool_unicode_tags.rs:1-44`） |
| 大响应 | 超过 `GOOSE_MAX_TOOL_RESPONSE_SIZE`（默认 200k 字符）写临时文件并替换为指针（`large_response_handler.rs`） |

**工具可见性**支持 MCP Apps 规范：`_meta.ui.visibility` 可取 `model` / `app`，缺省为两者都可见（`tool_visibility.rs:1-43`）。模型侧过滤发生在推理前（`reply_parts.rs:227-229`）。

**Code Mode / 工具延迟**是另一套可见性：开启后，模型工具表里只剩无 owner 的 `final_output`、`load_skill`、平台 unprefixed 工具与 app 资源工具，其余全部只能通过 `execute_javascript` 里的 `tools.call(...)` 调用（`reply_parts.rs:206-233`，`code_execution.rs:26-28`）。

### 7.5 执行路径：并发、超时、取消

```text
ToolSnapshot（每 turn 一个）
  ├─ 先查平台扩展目录
  └─ 再交给 MCP lease 的本地工具目录
        └─ 命中 → 该扩展的 client.call_tool
所有待执行调用 → ToolCallBatch（futures::select_all）
  ├─ 每个结果一完成就记录（取消也能保住已完成项）
  └─ 进度/日志通知、action-required 实时转发
```

源码：`tool_snapshot.rs:222-260,517-543`、`mcp/batch.rs:39-119`。

超时有一个容易误解的点：MCP 客户端只有**一个在连接时固定的超时**（来自扩展配置，默认 300s），**没有 per-call timeout**（`mcp/client.rs:534,656`）。超时与取消都会发 MCP `notifications/cancelled`（`client.rs:660-692`）。

### 7.6 权限模型：三种模式 + 一条检查流水线

模式只有三个（`oi-kit-provider-types/src/goose_mode.rs:22-35`）：

| 模式 | 行为 |
| --- | --- |
| `auto`（默认） | 全部放行 |
| `approve`（旧名 `chat`） | 每次工具调用都问 |
| `smart_approve` | 只对「非只读」调用问 |

检查流水线按优先级依次执行，前一个 inspector 的结果优先（`tool_inspection.rs:57-119`）：

```text
security → egress → adversary → permission → repetition
```
（在 `services.rs:757-786` 组装）。合并语义很严格：`Deny` 会从 approved/needs_approval 移除并进 denied；`RequireApproval` 会把已批准降级；`Allow` **永远不能覆盖 deny**（`tool_inspection.rs:168-261`）。

`PermissionInspector` 在 approve/smart_approve 下的判断顺序（`permission_inspector.rs:159-194`）：

1. 用户显式权限（`AlwaysAllow` / `AskBefore` / `NeverAllow`）；
2. 工具注解 `read_only_hint=true` → 放行；
3. `manage_extensions` 强制要求审批（防止模型自我扩权）；
4. smart_approve 下调用 LLM 只读判断器；
5. 其余 → 问用户。

权限持久化在**一个文件** `<config>/permission.yaml`，分 `user` 与 `smart_approve` 两段，每段有 `always_allow` / `ask_before` / `never_allow`，key 是**最终工具名**（如 `developer__shell`），没有扩展级权限（`config/permission.rs:13-33,134-157`）。「Allow always」是全局生效的（`tool_approval.rs:103-121`）。

### 7.7 安全组件：默认姿态比名字保守

这一节值得单独强调，因为文档措辞容易让人高估默认防护：

| 组件 | 实际行为 | 默认 |
| --- | --- | --- |
| Prompt injection 检测 | `SECURITY_PROMPT_ENABLED` 默认 false（`security/mod.rs:46-55`）；开启后 regex + 可选 ML 分类器 | **关闭** |
| `SecurityInspector` | 发现恶意内容**从不硬拒**，只转为 `RequireApproval("🔒 Security Alert ...")`（`security_inspector.rs:22-47`） | 关闭 |
| Egress inspector | 只提取目的地并写 `security.action = "LOG"`，永远返回 `Allow`、confidence 0.0（`egress_inspector.rs:317-388`） | 仅日志 |
| AdversaryInspector | 唯一能硬拒的 inspector，但要求用户创建 `~/.config/goose/adversary.md`；失败 fail-open | **opt-in** |
| Malware check | 只查 `npx` / `uvx` 的第一个包名是否命中 OSV `MAL-*`；未知命令与 HTTP 错误都放行 | fail-open |
| `GOOSE_ALLOWLIST` | 只约束**安装**路径，不约束已存在配置的**启动** | 可选 |
| Hooks | 12 个生命周期事件，只支持 command；exit 2 或 `{"decision":"block"}` 可拒绝；默认 30s 超时；hook 失败默认 fail-open | opt-in |
| Skills | `SKILL.md` + frontmatter；根目录 `~/.agents/skills`、项目 `.agents/skills`、插件 skills；内置仅 2 个 | 可用 |
| Plugins | `gemini` 与 `open-plugins` 两种格式；`.mcp.json` 转成普通 stdio 扩展，**没有额外信任级** | 可选 |

### 7.8 安全姿态的硬事实

- **没有 shell 沙箱、allowlist 或 blocklist**。Developer 的 `shell` 直接以用户权限执行模型给的字符串（`developer/shell.rs:99-166`），只受 inspector 与 hooks 约束。
- **文件工具不限制工作区**：`resolve_path` 只把相对路径拼到工作目录，绝对路径原样返回（`developer/edit.rs:178-189`）。
- **stdio MCP server 以用户全权限运行**，无 capability drop。容器只是一个 docker id，环境变量通过 `docker exec -e K=V` 出现在宿主 argv 里（`stdio.rs:97-110`）。
- 有一层实在的防护：扩展环境变量会拒绝 31 个危险名字（`PATH`、`LD_*`、`DYLD_*`、`PYTHONPATH`、`NODE_OPTIONS`、`ComSpec` 等），阻止通过配置注入劫持解释器/链接器（`oi-kit-agent/src/extension.rs:108-172`）。
- 大响应落盘到 `goose_mcp_response_*.txt` 且 `keep()`，文件不会被自动回收（`large_response_handler.rs:56-70`）——模型可见的敏感内容可能留在临时目录。

> 一句话总结：goose 的安全模型是「**审批 + 可选 hooks + 可选 adversary 策略**」，不是「沙箱 + 强制策略」。在 `auto` 模式下，模型能做的事约等于当前用户能做的事。

---

## 8. 会话、存储与上下文：agent 的记忆是怎么组织的

### 8.1 存储布局

```text
<data_dir>/sessions/sessions.db      # SQLite，WAL，30s busy_timeout，目录 0700
<data_dir>/schedule.json             # 定时任务
<data_dir>/scheduled_recipes/        # 调度器复制的 recipe 快照
<config_dir>/config.yaml             # 配置
<config_dir>/secrets.yaml            # keyring 关闭时的密钥回退
<config_dir>/permission.yaml         # 工具权限
<config_dir>/custom_providers/*.json
```

`data_dir` 由 etcetera 解析，应用标识仍是 `Block/goose`（兼容旧安装，`config/paths.rs:19-27`）；`GOOSE_PATH_ROOT` 可整体重映射（`paths.rs:40-46`）。

schema 版本 **18**（`session_manager.rs:38`），核心表：

| 表 | 作用 | 关键点 |
| --- | --- | --- |
| `sessions` | 会话元数据 + 扁平用量列 | provider/model/recipe/mode/archived/parent/container 都在列里（`session_manager.rs:1178-1211`） |
| `messages` | 消息 | `(message_id, session_id, role, content_json, created_timestamp, metadata_json)`；`created_timestamp` 单调递增，避免「晚准备、早排序」 |
| `usage_ledger` | 每次模型调用一行 | 用 `ON DELETE CASCADE`；会话累计用量与 ledger 取 max 对账 |
| `session_tags` | 任意 key/value | 用于列表过滤（v18 新增） |

迁移 1..18 在单个 `BEGIN IMMEDIATE` 事务里顺序执行，失败整体回滚（`session_manager.rs:1414-1437`）；每个版本有 `schema_version` 记录。

### 8.2 Session 对象

`Session`（`session_manager.rs:83-125`）字段很多，但可以按职责分组：

| 组 | 字段 |
| --- | --- |
| 身份 | `id`（`YYYYMMDD_N`，由 SQL 在 `BEGIN IMMEDIATE` 中分配，不是 UUID）、`name`/`user_set_name`、`session_type`、`parent_session_id`、`project_id` |
| 运行环境 | `working_dir`、`container` |
| 模型 | `provider_name`、`model_config`、`goose_mode` |
| 上下文 | `system_prompt_override`、`system_prompt_extras`、`conversation` |
| 绑定 | `recipe`、`user_recipe_values`、`schedule_id` |
| 计量 | `usage`、`accumulated_usage`、`accumulated_cost`、`message_count` |
| 其它 | `extension_data`、`archived_at`、`last_message_snippet` |

`SessionType` 有 7 种：`user` / `scheduled` / `sub_agent` / `hidden` / `terminal` / `gateway` / `acp`（`session_manager.rs:54-77`）。这是理解「同一套运行时如何服务不同入口」的关键：子代理、调度、终端、网关都只是不同 session type。

### 8.3 消息模型

一条消息由 `(role, blocks[], metadata)` 组成，role 只有 User/Assistant（工具结果放在 User role 的 `ToolResponse` 块里）。内容块共 11 种（`message.rs:318-333`）：Text、Image、Document、ToolRequest、ToolResponse、ToolConfirmationRequest、ActionRequired、Thinking、RedactedThinking、SystemNotification、Error。

`MessageMetadata` 里的标志位值得背下来（`message.rs:850-894`）：

| 字段 | 作用 |
| --- | --- |
| `user_visible` / `agent_visible` | 双读者可见性 |
| `inference` | 该消息由哪个 provider/model 产生、provider session id |
| `usage` | 消息级 token/成本/TTFT |
| `turn_context` | 该消息是 MOIM 注入的 |
| `compaction_summary` | 该消息是压缩摘要 |
| `hide_response` | 隐藏本轮响应（压缩请求用） |
| `steer` | 该消息是中途插话 |
| `operations` | 各 operation 的持久化 notes |

工具请求/响应**按 id 配对**，不依赖相邻关系；因此会话重排、压缩、隐藏都不会破坏配对。`Conversation::new` 会跑一条修复流水线（`conversation.rs:276-297`）：合并文本、去空、修空工具结果、修工具调用配对、合并连续消息、去重签名 thinking、去首尾 assistant、必要时补 "Hello"。

### 8.4 上下文窗口与 token 估算

- 上限解析顺序：`GOOSE_CONTEXT_LIMIT` > 配置模型 limit > provider 探测 > canonical 目录 > 默认 128k（`context_limit.rs`，`oi-kit-provider-types/src/context_limit.rs:22-86`）。
- token 估算用**同一个** OpenAI `o200k_base` tokenizer 估所有模型（`token_counter.rs:213-221`），并对每条消息加 4 token 开销、工具 schema 有固定常数。
- 计数只覆盖文本、工具请求的 `id:name:args`、工具响应文本；**图片、文档、thinking、通知、错误都不计**（`token_counter.rs:132-154`）。这解释了为什么带图/长 thinking 的会话可能低估到危险的程度。

### 8.5 压缩：归档而不是删除

触发条件：`min(GOOSE_AUTO_COMPACT_THRESHOLD (0.8), GOOSE_AUTO_COMPACT_TOKEN_LIMIT (225k) / context_limit)`（`context_mgmt/mod.rs:27-57`）。225k 的注释写明是为了避开 OpenAI 长上下文的价格档（272k 以上）。

两种模式：

| 模式 | 机制 | 何时 |
| --- | --- | --- |
| **In-band**（默认） | 把一条隐藏的、agent-only 的「总结请求」插进实时前缀，让正常推理顺带回答，再收割回复 | 默认 |
| **Standalone**（`GOOSE_STANDALONE_COMPACTION`） | 单独一次模型调用做摘要 | opt-in；也是 in-band 回复不可用（工具调用/空/超 output limit）或上下文错误时的 fallback |

摘要不是自由文本，而是一个固定 JSON schema：`user_intent, technical_concepts, files[], errors_and_fixes, problem_solving, user_messages, pending_tasks, current_work, next_step`（`oi-kit-context-management/src/prompts/compaction.md:12-39`）。解析失败会退回原始模型输出，不会让压缩失败。

**最关键的实现细节**：压缩结果不是删消息。`save_compacted_conversation` 只是把旧消息的 `agent_visible` 翻成 false，然后插入摘要行（`session_manager.rs:2317-2370`）。所以：

- 数据库里永远保留完整历史（可审计、可回滚）；
- 用户界面仍能看到完整对话（摘要只对 agent 可见）；
- ACP/CLI 收到 `HistoryReplaced` 事件后刷新 transcript。

此外还有硬上限：因上下文错误触发的 standalone 压缩最多 2 次（`MAX_CONTEXT_ERROR_COMPACTIONS`，`compaction/mod.rs:45,553-575`），之后该 op 不再适用。

### 8.6 二级压缩与溢出处理

| 机制 | 默认 | 行为 |
| --- | --- | --- |
| Tool-pair summarization | **关闭**（`GOOSE_TOOL_PAIR_SUMMARIZATION`） | 每轮把最老的 10 个工具对摘要成一条 agent-only 消息，原始请求/响应设为 agent-invisible（`ops_tool_pair_compaction.rs:75-181`） |
| 大工具响应 | 200k 字符 | 写 `goose_mcp_response_*.txt`，用指针消息替换（`large_response_handler.rs`） |
| Context relevance shadow | 关闭 | 只记录「旧工具输出是否还需要」的预测，不改 prompt（`ops_context_relevance.rs:394-512`） |

工具对摘要有一个细节：一条 assistant 消息可能批量发出多个并行调用，所以它按「整组 pair 消息」隐藏，并跳过 sibling id，避免重复摘要/只隐藏一半（`ops_tool_pair_compaction.rs:106-132`）。

### 8.7 Hints：项目级指令的注入路径

- 来源：`.goosehints` 与 `AGENTS.md`，先全局（config dir / `~/.agents`）再项目（git root → cwd）；
- `@file` 导入有边界：深度 3、最多 64 个引用、总计 1 MiB、不越出 git root（`hints/import_files.rs:14-17`）；
- 注入方式不是改 `system.md`，而是作为 `# Additional Instructions` 的 prompt extras 追加（`prompt_manager.rs:149-190`）；
- 子目录 hints 在工具访问到该目录后，以 `<subdirectory-hints>` 注入到工具结果里（`ops_subdirectory_hints.rs:27-95`）。

这解释了为什么 goose 的行为会「越跑越像这个仓库」：AGENTS.md 不是一次性读入，而是按目录逐步进入上下文。

### 8.8 分支、编辑、导出

| 能力 | 实现 |
| --- | --- |
| CLI 恢复/复制 | `--resume`、`--fork`（`copy_session`）、`--edit`（用 `$EDITOR` 编辑会话 YAML） |
| 截断/回退 | `truncate_conversation(timestamp)` 删除该时间点之后的消息；或按 message id 边界删除 |
| 桌面消息编辑 | 原地编辑或 `session/fork` + `conversationBefore` 分叉 |
| 导出 | JSON（完整 Session）、Markdown（仅 user-visible）、自包含 HTML（内嵌 base64 会话 JSON） |
| 导入 | 原生 JSON，以及 Claude Code / Codex / Pi 的 `.jsonl` 嗅探转换 |

没有消息级 DAG 分支：fork 是整会话复制 + 时间点截断；`parent_session_id` 用于子代理/会话树与用量汇总，不是消息分支。

### 8.9 风险与限制

- token 估算不等于 provider 真实计费，尤其多模态与 thinking；
- 压缩是「摘要替换可见性」，摘要质量差时不可逆地丢细节（虽然 DB 还在，但 agent 看不到）；
- 大响应文件不回收，敏感内容可能长期留在 `/tmp`；
- 列表检索是 JSON 扫描 `instr(...)`，不是 FTS，长会话量下会慢；
- 文档 `smart-context-management.md` 仍在描述 `GOOSE_CONTEXT_STRATEGY` 等已不存在的策略（代码中无匹配）。

---

## 9. 接口层：CLI、桌面、ACP、调度与子代理

### 9.1 CLI：一个披着 REPL 外衣的 ACP 客户端

`goose` 无子命令时默认进入交互会话，有 20+ 顶层子命令（`crates/goose-cli/src/cli.rs:833-1154`）：

| 子命令 | 用途 |
| --- | --- |
| `session`（别名 `s`） | 新建/恢复/分叉/编辑交互会话；`list/remove/export/import/rename/diagnostics` |
| `run` | 无头执行：`-i` 指令、`-t` 文本、`--recipe`、`--params`；`--output-format text/json/stream-json` |
| `configure` / `info` / `doctor` | 配置向导、信息、自检 |
| `acp` | stdio ACP agent（编辑器集成） |
| `serve` | HTTP/WS ACP 服务（默认 `127.0.0.1:3284`） |
| `recipe` | `validate` / `deeplink` / `open` / `list` |
| `schedule`（`sched`） | `add/list/remove/sessions/run-now/cron-help`，以及已废弃的 services-* |
| `skills` / `plugin` | 技能列表；MCP registry/plugin 安装 |
| `gateway`（`gw`） | Telegram 网关 |
| `roam` | iroh P2P（feature 门控，默认构建里没有） |
| `mcp` / `term` / `local-models` / `update` / `completion` | 内置 server、shell 集成、本地模型、更新 |

交互体验的几个要点：

- 输入是 `rustyline` REPL，Ctrl+C 第一次清行、第二次退出（`session/input.rs:44-88`）；
- **本地 slash**：`/exit /help /t /extension /builtin /prompts /prompt /mode /model /clear /new /compact /skills /edit /status`（`input.rs:220-356`）；
- **agent 级 slash**：`/status /doctor /goal /grind` 由 `execute_commands.rs:16-54` 注册，`/goal`/`/grind` 带描述时会直接开一个 turn；
- **`!` 命令**不是 CLI 解析的，而是状态机最前面的 `BangCommandOperation` 把 `!cmd` 直接翻译成一次 `shell` 工具调用，**永不进模型**（`oi-kit-agent/src/bang_command.rs:1-30`）；
- 工具确认用 `cliclack::select`（Allow / Always Allow / Deny / Cancel），回答通过 `services.submit_tool_confirmation` 落库并唤醒 turn；
- 非交互模式下若模式是 `approve`/`smart_approve`，CLI **直接报错退出**，而不是偷偷自动放行（`session/mod.rs:1429-1439`）。这是对 CI 很友好的安全设计，也意味着 CI 必须显式用 `GOOSE_MODE=auto`。

输出格式：`json` 输出单个 `{messages, metadata}`；`stream-json` 输出 NDJSON 事件（Message/Notification/Error/Complete）；`-q` 只留最终回复；`--stats` 打到 stderr。

### 9.2 桌面端：Electron 只是外壳，agent 在另一个进程

这是桌面架构最值得注意的一点：**renderer 从不通过 stdio 直接连 Rust**。拓扑是：

```text
Electron main（Node）
  └─ spawn: goose serve --platform desktop --enable-scheduler
       --host 127.0.0.1 --port <临时端口> --tls
            │  (stdout 打印 GOOSED_CERT_FINGERPRINT=...)
            ▼
  renderer（React）──WebSocket(wss)──▶ ws://127.0.0.1:<port>/acp?token=<secret>
```

细节：

- 端口先 bind `127.0.0.1:0` 探测再关闭，存在 TOCTOU 竞争，靠 readiness 轮询掩盖（`gooseServe.ts:104-116`）；
- **始终启用 TLS**，并要求拿到证书指纹做 pinning，拿不到就硬失败（`main.ts:1156-1180`）；
- secret 来自 `GOOSE_SERVER__SECRET_KEY` 或 settings 的 `externalGoosed.secret`，注入子进程环境；
- 每个聊天窗口一个 backend lease（`GooseServeLeaseRegistry`），多个窗口可共享或释放；backend 崩溃会给用户一句「This window's Goose backend stopped」；
- preload 是**薄**桥：只暴露文件选择、设置、窗口、更新等白名单能力，agent 流量完全绕开 IPC；
- CSP 根据 lease 到的 backend origin 动态构建。

这个架构的收益是进程隔离（agent 崩溃不拖垮 UI）与可替换后端（`externalGoosed` 可以连远端）；代价是端口/证书/lease 的生命周期复杂度。

### 9.3 ACP：goose 作为「被嵌入的 agent」的标准接口

两种传输：

- `goose acp`：stdio，面向 Zed/JetBrains 这类编辑器；
- `goose serve`：HTTP + WebSocket，面向桌面与自研前端；需要 `GOOSE_SERVER__SECRET_KEY`（或显式 `--dangerously-unauthenticated`）、CORS/Origin 策略、可选 TLS。

`initialize` 回应 ACP 协议 V1（`acp/server.rs:1826-1827`），`agent_info` 是 `goose` + crate 版本；能力声明包括 `load_session`、会话 `list/delete/close`、prompt 支持 image / embedded_context / MCP-over-HTTP，**audio 明确为 false**。

标准方法（`acp/server/dispatch.rs`）：

| 类别 | 方法 |
| --- | --- |
| 生命周期 | `initialize`、`authenticate` |
| 会话 | `session/new`、`session/load`、`session/fork`、`session/list`、`session/delete`、`session/close` |
| 交互 | `session/prompt`、`session/cancel`、`session/set_mode`、`session/set_config_option` |
| 服务端→客户端 | `session/update`、`session/request_permission`、elicitation |

在此之上，goose 定义了 `_goose/unstable/*` 自定义面：**111 个方法**，覆盖 recipes、schedules、providers、config、dictation、本地推理、live voice、sessions 导出/导入、tools 列表/调用等（`acp/server/custom_dispatch.rs:33-921`）。这些方法由 `goose-acp-macros` 从 `#[request(method=...)]` 生成分发器与 schema。

权限映射的细节很关键：只允许**不升级**的映射（`AllowAlways→AllowOnce`、`RejectOnce→RejectAlways`），任何不匹配都变成 `Cancelled`（`acp/common.rs:61-100`）。也就是说，客户端不能通过伪造选项把「问一次」升级成「永远允许」。

嵌入一个第三方应用的最小流程：

1. 起 `goose acp`（stdio）或连 `goose serve`（WS，带 token）；
2. `initialize`，声明 `_meta.goose.customNotifications` 等能力；
3. `session/new` 或 `session/load`；
4. `session/prompt` 发 `ContentBlock[]`；
5. 处理 `session/update` 增量、`session/request_permission`、elicitation；
6. 需要取消时发 `session/cancel`。

### 9.4 调度器：没有守护进程

`ScheduledJob` 存在 `<data_dir>/schedule.json`，recipe 复制到 `scheduled_recipes/`（复制时限制 1MB、拒绝符号链接、0600 写入）（`scheduler/common.rs:111-124,167-190`）。

执行：

- `Scheduler::new` 加载 jobs 并起 `tokio_cron_scheduler`（`scheduler/full.rs:112-140`）；
- cron 是 **6 字段、秒在第一位**；历史 5 字段会被自动补 `0` 前缀并 warn（`full.rs:149-167`）；
- 时区在注册时固定为 `Local::now()`，跨时区/DST 不会重注册；
- 只有一个进程内调度器：**只有 `goose serve`/桌面进程带 `--enable-scheduler` 且还活着时才会触发**；`schedule services-status/stop` 是废弃残留（`cli.rs:679-684`）；
- 两个窗口/两个 serve 进程会各自加载同一份 `schedule.json`，没有文件锁，存在重复触发风险（推断，未实测）。

### 9.5 子代理：`delegate` 是一个平台工具

`summon` 平台扩展默认启用且 unprefixed，暴露 `delegate`（`platform_extensions/summon.rs:476-543`）。

- 子代理是一个 `SessionType::SubAgent` 会话，带 `parent_session_id`；
- 有**自己的** provider/model/extension 选择与 system prompt（`subagent_system.md`），但**共享父会话的工作目录**；
- 文件隔离靠提示词建议（父 agent 被告知要划分写范围），没有强制；
- 预算解析顺序：`max_turns` 参数 > recipe `settings.max_turns` > `GOOSE_SUBAGENT_MAX_TURNS` > 默认；
- 结果必须通过 `final_output` 工具返回，否则以 `Failed("stopped without final output")` 结束；
- 子代理里触发的审批/elicit 会**转发给父会话**，id 经过重写（`subagent_handler.rs:225-243`）；
- 并发上限默认 5（`state_machine_builder.rs:206-212`）。

### 9.6 Roaming 与 Gateway

| 能力 | 机制 | 成熟度 |
| --- | --- | --- |
| Roaming | iroh P2P，ALPN `goose-acp/1`；`ConnectionCard`（可分享的节点信息，本身不授权）+ `TrustBook`（双向公钥白名单/撤销）；无 bearer token | feature 门控，默认构建不含 |
| Gateway | 仅 Telegram：配对码有过期时间，按平台用户映射到会话 | 有 `#[allow(dead_code)]` 痕迹，单平台 |

### 9.7 平台差异与坑

- Windows：CLI 需先启用 VT 处理；`gooseServe` 处理 `Path` 大小写与 `USERPROFILE/APPDATA`；
- macOS/Linux：tray/dock、`autoHideMenuBar`、调度 recipe 的 `O_NOFOLLOW` 仅在 unix；
- ACP 能力协商是**静默**的：客户端不声明 `_meta.goose` 就收不到 session-setup 通知与 recipe 参数请求，且不会报错；
- `--dangerously-unauthenticated` 与 `--allowed-origin`（后者是**替换**默认 loopback 源，不是追加）组合使用很容易把服务暴露出去；
- `term --dangerous-include-history` 会把近期 shell 命令送给模型，flag 名字已经承认了凭据泄漏风险。

---

## 10. 配置、密钥与运维

### 10.1 配置优先级：多文件合并

```text
/etc/goose/config.yaml                 # 系统级（Windows: %PROGRAMDATA%\goose\config.yaml）
GOOSE_ADDITIONAL_CONFIG_FILES          # 逗号/路径分隔的额外文件
<config_dir>/config.yaml               # 用户级，也是写入目标
```

后加载的文件覆盖先加载的，**最后一个文件是写入目标**（`config/base.rs:121-128,225-227`）。取值时环境变量优先：`get_param(key)` 会把 key 大写后先查 env，再查合并后的 YAML（`base.rs:814-836`）。

`GOOSE_PATH_ROOT`（必须是绝对路径）会把 config/data/state/plugins/agents 全部重映射到 `<root>/...`（`paths.rs:8-46`）。这是做隔离测试、便携发行版、多租户部署最省事的开关。

首次启动可放一个 `init-config.yaml`，在还没有 config 时作为模板（`base.rs:1534-1541`，`CUSTOM_DISTROS.md:114-120`）。

### 10.2 密钥：env → keyring → 文件

```text
get_secret(key):
  1. 环境变量（精确 key）
  2. 系统 keyring（service = goose，可用 GOOSE_DISABLE_KEYRING=1 关闭）
  3. <config_dir>/secrets.yaml（仅在 keyring 关闭时）
```

源码 `config/base.rs:88-92,986-1012`。keyring 出错时会**自动降级**并设置 `GOOSE_DISABLE_KEYRING=1`（`base.rs:1299-1336`），而不是让每个请求失败；这对 CI/无桌面环境很实用。

### 10.3 环境变量面

仓库里以 `GOOSE_` 开头的 key 约 80 个。按用途分类（只列代表）：

| 类别 | 代表 |
| --- | --- |
| 运行模式 | `GOOSE_MODE`、`GOOSE_MAX_TURNS`、`GOOSE_DISABLE_SESSION_NAMING` |
| 模型 | `GOOSE_PROVIDER`、`GOOSE_MODEL`、`GOOSE_TEMPERATURE`、`GOOSE_MAX_TOKENS`、`GOOSE_CONTEXT_LIMIT`、`GOOSE_CACHE_TTL`、`GOOSE_THINKING_EFFORT` |
| 上下文 | `GOOSE_AUTO_COMPACT_THRESHOLD`、`GOOSE_AUTO_COMPACT_TOKEN_LIMIT`、`GOOSE_STANDALONE_COMPACTION`、`GOOSE_TOOL_PAIR_SUMMARIZATION`、`GOOSE_TOOL_CALL_CUTOFF`、`GOOSE_MAX_TOOL_RESPONSE_SIZE` |
| 工具 | `GOOSE_TOOL_DEFERRAL`、`GOOSE_TOOL_DEFERRAL_ALWAYS_LOAD`、`GOOSE_MAX_CONCURRENT_SUBAGENTS`、`GOOSE_DEFAULT_EXTENSION_TIMEOUT` |
| 安全 | `GOOSE_DISABLE_KEYRING`、`GOOSE_ALLOWLIST`、`SECURITY_PROMPT_ENABLED`（非 GOOSE 前缀） |
| 服务 | `GOOSE_SERVER__SECRET_KEY`、`GOOSE_OAUTH_CALLBACK_PORT`、`GOOSE_BINARY`（仅开发） |
| 路径 | `GOOSE_PATH_ROOT`、`GOOSE_ADDITIONAL_CONFIG_FILES` |
| 遥测 | `GOOSE_DISABLE_TELEMETRY`、OTel 相关 |

### 10.4 可观测性

- 日志：`tracing`；CLI 启动即初始化文件日志；`goose info --verbose`、`goose doctor`、`goose session diagnostics` 是三条排障入口；
- OTel：feature `otel`，通过 OTLP 导出 trace/metrics，并带 `gen_ai.*` 语义约定（模型、token、工具）；
- PostHog：feature `telemetry`，默认随 CLI 构建；`GOOSE_DISABLE_TELEMETRY` 关闭；
- 会话导出：JSON/Markdown/HTML，HTML 是自包含模板，便于报障。

### 10.5 更新与分发

- `goose update` 下载 GitHub release，并用 **sigstore provenance** 校验 workflow 路径，校验失败 fail closed（`commands/update.rs:17-19,248-266,1034-1035`）；
- 桌面用 `electron-updater`，feed 指向 `aaif-goose/goose` 的 `goose-updater` 通道，失败时回退到 GitHub API 检查；
- 自定义发行版（白标）的层次：`init-config.yaml`/env 预置 → 打包扩展与模型 → 改 UI/品牌 → 基于 `goose serve` 做全新前端（`CUSTOM_DISTROS.md:47-52`）。

---

## 11. 在 goose 之上继续构建：oi-kit 的用法与边界

### 11.1 发布面：8 个 crate

`release-plz.toml` 里 `version_group = "oi-kit"` 的 8 个包才是对外契约（按发布顺序）：

```text
oi-kit-provider-types → goose-acp-types → oi-kit-download-manager →
oi-kit-local-inference → oi-kit-providers → oi-kit-context-management →
oi-kit-agent → oi-kit-bindings
```

版本统一为 `0.1.0-alpha.17`，与 goose 1.64.0 完全解耦。`oi-kit-local-inference` 与 `oi-kit-providers` 关闭了 semver_check（因为 `--all-features` 需要 CUDA/Vulkan 工具链），所以 alpha 期内兼容性保证并不均匀。

### 11.2 最小组合：四步状态机

官方 hello-world（`documentation/docs/oi-kit/hello-world.md:65-89`）的核心就是一个函数：

```rust
fn agent(provider, model, cancel, extensions) -> StateMachine<'static, Session, Effect> {
    StateMachine::new(
        vec![
            Step::Operation(Arc::new(
                ToolOperation::<Session>::new().with_async_tool::<Shell>(),
            )),
            Step::Operation(Arc::new(ExtensionOperation::new(extensions))),
            Step::Operation(Arc::new(UnhandledToolCallsOperation::new())),
            Step::Inference(Arc::new(
                InferenceRunner::<Session, Effect>::new(provider, model)
                    .with_request_preparer(Arc::new(Prompt)),
            )),
        ],
        cancel,
    )
}
```

应用需要自己提供四样东西：

| 组件 | trait / 类型 | 说明 |
| --- | --- | --- |
| 会话 | `MachineSession` | 至少 `id()` 与 `conversation()` |
| 存储 | `SessionLoader` + `EffectHandler` | 机器从不直接写，只交 effects |
| 工具 | `ToolOperation` + `AsyncTool`/`SyncTool`，或 MCP 扩展 | schema 由工具类型推导 |
| 模型 | `Arc<dyn Provider>` + `ModelConfig` | 可直接用 `OpenAiProvider` 等 |

运行：`machine.run(&runtime, session_id, &emitter)`。它会 load → step → apply 直到 `Yielded`/`Cancelled`。**没有第二层隐藏的 model/tool 循环**。

### 11.3 扩展点清单

| 想加什么 | 在哪加 | 具体钩子 |
| --- | --- | --- |
| 新的 agent 行为 | Rust | `impl Operation<S,E>`，注册为 `Step::Operation`；在 goose 里可走 `extra_operations` |
| 新工具 | Rust | `ToolOperation::with_async_tool::<T>()`；或写 MCP server |
| 新 provider（无代码） | JSON | `<config>/custom_providers/*.json`，三引擎之一 |
| 新 provider（有代码） | Rust | `impl Provider` + `impl ProviderDef` + 一行 `register::<T>()` |
| 新存储/身份 | Rust | 实现 `MachineSession` / `SessionLoader` / `EffectHandler` |
| 新提示/上下文 | Rust | `InferenceRequestPreparer` + operation 的 `prompt_parts` / `moim_parts` |
| 新审批策略 | Rust | `ToolApproval<S>` + `ToolApprovalOperation` |
| 新界面 | 任意语言 | ACP：`goose acp` / `goose serve` |

### 11.4 稳定性分层

| 层 | 稳定性 | 证据 |
| --- | --- | --- |
| `oi-kit-provider-types` 的消息/Provider/ModelConfig 类型 | 最高（有 semver check） | `release-plz.toml` |
| `MachineSession` / `Operation` / `EffectHandler` 协议 | 高（小而稳定） | 文档与代码一致 |
| `oi-kit-agent` 的 operation 集合 | 中（alpha，模块仍在增删） | `0.1.0-alpha.N` |
| `oi-kit-providers` 内部与 57 个定义 | 中低（semver check 关闭） | `release-plz.toml:22-31` |
| `goose` / `goose-cli` 的 `pub` | **低**，明确声明不是稳定 API | `AGENTS.md:83` |
| goose 的具体 operation | **内部**，全部 `pub(super)` 或 `mod` | `state_machine/mod.rs:1-6` |

### 11.5 跨语言绑定：只到 provider 层

`oi-kit-bindings` 用 UniFFI 生成 Python（PyPI `oi-kit`，import `oi_kit`）与 Kotlin（Maven `org.oi-kit:oi-kit`）。

能做的：构造 provider、流式/一次性补全、工具 schema 传递、压缩、decision provider、observability hooks、declarative provider。

**不能做的**：状态机、Operation、工具执行、MCP、审批。`bindings.rs` 里没有这些符号，文档也明确说「The full agent state machine is not exposed through these bindings」。

所以跨语言的完整 agent 只有两条路：

1. 用 goose 二进制 + ACP（桌面就是这么做的）；
2. 用 Rust 写运行时，把 Python/Kotlin 当客户端。

### 11.6 面向「不止于 goose」的三种落地策略

如果下一步是在这份源码上长出新的产品（比如 Nils），架构上只有三种合理姿势：

| 策略 | 做什么 | 复用 | 代价 |
| --- | --- | --- | --- |
| **A. 嵌入 oi-kit** | 新建自己的 crate，组合 `StateMachine` + 自有存储/工具/提示 | 运行时、provider、MCP、压缩 | 要自己实现 4 个 trait；用不到 goose 的会话/权限/平台扩展 |
| **B. Fork goose 产品层** | 直接在 `crates/goose` 里加 operation/扩展/ACP handler | 全部产品能力 | 跟着 1.64 的内部重构跑；`pub` 不稳定 |
| **C. ACP 客户端** | 用任意语言写 UI，后端仍是 `goose serve` | 后端全部 | 受 ACP 面约束；深度定制要加 `_goose/*` handler |

具体建议：

- **先明确你要改的是「策略」还是「产品」**。改策略（审批、预算、压缩、工具可见性）→ A 或 B 的 operation；改产品（多租户、品牌、商业模式）→ C 或 B 的外围。
- **不要把 `goose::agents::state_machine::*` 当 API 用**。它们全是内部项；要么在 crate 内改，要么通过 oi-kit 的 trait 组合。
- **存储是最大的分叉点**。`SessionManager` 是 SQLite + 单用户假设；多租户/云存储应当实现自己的 `SessionLoader`/`EffectHandler`，而不是改 SQLite schema。
- **安全边界要重新设计**。goose 默认是「本机单用户 + 审批」模型；多用户场景不能复用 `permission.yaml` 的全局「always allow」。
- **想保留生态**：MCP 扩展、skills、recipes、hooks 的格式都可以原样复用，它们是文件协议，不依赖 goose 内部类型。

### 11.7 最值得直接借走的五个设计

1. **有序 operation 流水线**替代硬编码循环；
2. **effect 作为唯一写通道**，让运行时与存储解耦；
3. **双可见性（user/agent）**，让压缩、子代理、注入共享一份会话；
4. **in-band 压缩**：把摘要请求混进正常推理，省一次模型调用；
5. **工具名 `ext__tool` + meta 归属**：解决多 MCP server 的命名冲突与所有权。

---

## 12. 工程质量：测试、CI、发布与已知债务

### 12.1 测试

| 指标 | 数值 |
| --- | --- |
| `#[test]` / `#[tokio::test]` 标注 | 约 4,438 处 |
| `crates/**/tests/*.rs` 集成测试文件 | 98 个 |
| 快照测试 | `agents/snapshots/` 下 4 个 prompt manager 快照 |

测试策略的特征：

- **行为级集成测试优先**：MCP 集成、工具循环、取消、审批、压缩都有端到端用例；
- **确定性控制**：`wiremock` 模拟 HTTP provider，`serial_test` 串行化读全局配置的用例，`goose-test-support` 提供隔离路径 root；
- **配置隔离**：`Config::global()` 用线程本地 `IsolatedPathRoot` 解决「第一个测试固定全局路径」的经典问题（`config/base.rs:153-176` 的注释就是一课）；
- **快照防漂移**：prompt 组装（含全部平台扩展）有快照，改 prompt 会显式 diff。

### 12.2 CI

`.github/workflows/ci.yml` 的关键 job（按职责）：

| Job | 检查什么 |
| --- | --- |
| `rust-format` | `cargo fmt --check` |
| `rust-build-and-test` | `cargo test --locked`，`RUST_MIN_STACK=8MB`，`GOOSE_DISABLE_KEYRING=1` |
| `rust-build-lean` | 二进制体积预算 |
| `rust-check-wasm` | oi-kit agent crate 的 wasm32 构建 + agent loop 运行 |
| `rust-build-and-test-tls` | rustls / native-tls 矩阵 |
| `rust-msrv` | 从 `Cargo.toml` 读 MSRV 并用 1.95 构建 |
| `rust-lint` | `clippy --workspace --all-targets -D warnings` |
| `oi-kit-bindings-uniffi` / Kotlin smoke | 绑定可构建、可调用 |
| `mcp-conformance` | MCP 协议一致性 |
| `model-toolcall-conformance` / `new-model-check` | 新模型工具调用兼容性 |
| `cargo-deny` / `cargo-machete` | 许可证/漏洞/未使用依赖 |
| `schema-check` | ACP/配置 schema 不漂移 |

### 12.3 发布：两条火车

```text
goose 产品线：版本 1.64.0，打 tag → 构建 CLI/桌面/安装包 → 签名 → GitHub Release
oi-kit 库线：版本 0.1.0-alpha.N，打 oi-kit-v* tag → 校验版本 →
  三个发布 job：crates.io（OIDC）/ Maven Central / PyPI wheels
```

细节：release PR 会在分支内追加一次提交，重写 `pyproject.toml` 与 API JSON；`oi-kit-release.py` 会校验发布顺序是拓扑序、且 workflow 里的路径块不过期（`crates/oi-kit-bindings/scripts/oi-kit-release.py:64-100`）。

### 12.4 评测

`evals/harbor` 是 PEP 723 的 uv 脚本，做 terminal-bench 风格评测：把本地 `goose` 二进制上传到每个 Docker 任务，生成 `config.yaml`，跑 recipe，流式输出 JSON（`evals/harbor/README.md:1-15,47-80`）。它回答的是「这个 agent 在真实任务分布上有没有变强」，而不是单元测试覆盖率。

### 12.5 已知债务与文档漂移

读这份源码时最容易踩的坑，是文档比代码慢半拍。已确认的漂移：

| 文档说法 | 代码事实 |
| --- | --- |
| `oi-kit` operations 参考里的 `ToolExecutionOperation` | 不存在；实际是 `ExtensionOperation` + `PlatformExtensionOperation` + `ToolDeferralOperation` |
| `providers.md` 把 Claude Code / Codex / Gemini CLI 当主推 | 代码已 deprecated，指向 ACP 或 OAuth 变体 |
| `smart-context-management.md` 的 `GOOSE_CONTEXT_STRATEGY` 等策略 | 代码中无匹配；实际是自动压缩 + `/compact` |
| `CUSTOM_DISTROS.md` 指向 `crates/goose/src/providers/declarative/` | 定义在 `oi-kit-providers/src/declarative/definitions/` |
| hello-world 固定 `oi-kit alpha.15` | 当前 crate 是 alpha.17 |
| `goose schedule` 仍像服务化调度 | 已是进程内调度器，services-* 废弃 |

结构性债务：

- `goose` 与 `goose-cli` 没有稳定 API 承诺，却承载了大量可复用逻辑；对外复用应走 oi-kit；
- 绑定只到 provider 层，跨语言做完整 agent 必须走 ACP；
- 安全默认值偏保守（检测默认关闭），与文档措辞有落差；
- 桌面端口探测存在 TOCTOU、调度器多进程无锁，都是「本机单用户」假设的遗留。

### 12.6 建议的阅读顺序

如果只有两小时，按这个顺序读最省力：

1. `crates/oi-kit-agent/src/operation.rs`（契约）→ `machine.rs`（算法）→ `events.rs`（输出）；
2. `crates/goose/src/agents/state_machine_builder.rs`（策略栈）→ `state_machine/session.rs`（落库循环）→ `services.rs` 的 `reply/start_reply/turn`；
3. `crates/goose/src/agents/state_machine/ops_toolcalling.rs` + `oi-kit-agent/src/mcp/{operation,batch,lease}.rs`（工具路径）；

4. `crates/goose/src/session/session_manager.rs`（存储）→ `oi-kit-agent/src/compaction/` + `oi-kit-context-management`（压缩）；
5. `crates/goose-cli/src/session/mod.rs`（消费事件）→ `ui/desktop/src/gooseServe.ts` + `acp/acpConnection.ts`（界面拓扑）；
6. `crates/oi-kit-agent/src/inference.rs` + `crates/goose/src/agents/state_machine/inference_preparation.rs`（请求组装）。

---

## 13. 附录：索引、术语与核对方法

### 13.1 关键文件索引

| 文件 | 为什么重要 |
| --- | --- |
| `crates/oi-kit-agent/src/machine.rs` | 状态机算法（step/apply/run/finalize） |
| `crates/oi-kit-agent/src/operation.rs` | Operation/Inference/Effect 契约与结果代数 |
| `crates/oi-kit-agent/src/events.rs` | 对外事件只有 5 种 |
| `crates/oi-kit-agent/src/inference.rs` | 请求组装、流消费、usage/错误处理 |
| `crates/oi-kit-agent/src/mcp/` | MCP 客户端、lease、batch、schema、malware check |
| `crates/oi-kit-agent/src/compaction/` | in-band/standalone 压缩 |
| `crates/goose/src/agents/services.rs` | 产品入口 reply()、turn 循环、服务装配 |
| `crates/goose/src/agents/state_machine_builder.rs` | **goose 的策略栈定义** |
| `crates/goose/src/agents/state_machine/session.rs` | 状态机与 SQLite 的接线、effect 落地 |
| `crates/goose/src/agents/state_machine/ops_*.rs` | 每个策略的具体实现 |
| `crates/goose/src/agents/tool_snapshot.rs` | 工具解析（平台优先、MCP 兜底） |
| `crates/goose/src/session/session_manager.rs` | schema v18、迁移、CRUD、用量账本 |
| `crates/goose/src/permission/` | 权限 inspector/judge/store |
| `crates/goose/src/security/` | 注入检测、egress、adversary |
| `crates/goose/src/acp/server.rs` | ACP 服务端（goose 作为后端） |
| `crates/goose/src/acp/server/custom_dispatch.rs` | 111 个 `_goose/*` 方法入口 |
| `crates/goose-cli/src/session/mod.rs` | CLI 如何消费事件、处理确认 |
| `ui/desktop/src/gooseServe.ts` | 桌面如何拉起后端（端口/证书/lease） |
| `ui/desktop/src/acp/acpConnection.ts` | 前端 ACP 连接与能力协商 |
| `crates/goose/src/config/base.rs` | 配置与密钥优先级 |
| `crates/oi-kit-providers/src/declarative.rs` | 57 个声明式 provider 的引擎 |
| `crates/goose/src/scheduler/full.rs` | 进程内 cron 调度 |
| `crates/goose/src/agents/platform_extensions/developer/` | 最有存在感的工具集 |

### 13.2 术语表

| 术语 | 含义 | 容易混淆的点 |
| --- | --- | --- |
| **Turn** | 一条用户消息触发的一次运行 | 不等于一次模型调用；一个 turn 可以有多次推理与工具执行 |
| **Step / Operation** | 状态机列表里的一项 | Step 不是程序计数器，每 pass 从头开始 |
| **Effect** | 对会话/状态的变更请求 | 不是事件；事件只用于显示 |
| **Yield** | 交还控制权 | 不等于结束进程或任务完成 |
| **Extension** | MCP server 或进程内平台扩展 | 不是「浏览器插件」；也没有 frontend 类型 |
| **Builtin** | 打包的 goose-mcp server（4 个） | 与 Platform extension 不同：前者走 MCP 协议，后者直接进程内调用 |
| **Platform extension** | 进程内、可直接访问 agent 的扩展（11 个） | 工具可能 unprefixed |
| **MOIM** | 每轮注入的 turn-context（时间/目录/预算/扩展上下文） | agent-only，用户不可见；上下文 <32k 时跳过 |
| **Recipe** | 可复用任务模板 | 不是 prompt 的别名：它还约束 provider/model/extensions/参数/重试 |
| **Skill** | `SKILL.md` 能力包 | 通过 `load_skill` 或 slash command 显式加载，不是自动注入 |
| **Hook** | 生命周期命令钩子 | 只支持 command；失败默认放行 |
| **Session type** | user/scheduled/sub_agent/hidden/terminal/gateway/acp | 同一运行时服务不同入口的标记 |

### 13.3 三张心智地图

**运行时（谁决定下一步）**

```text
reply() → turn() → run_goose() → StateMachine::step()
                                      │
                      第一个 applicable Operation
                                      │
                          effects → apply → reload
```

**接口（谁在说话）**

```text
编辑器 / 桌面 / 自研 UI
        │ ACP (stdio 或 WS)
        ▼
   goose serve / goose acp
        │
   StateMachineServices.reply()
```

**信任边界（谁能做什么）**

```text
模型 ──工具请求──▶ 审批流水线 ──▶ 执行（用户权限）
                     │                │
                 hooks/adversary    无沙箱
```

### 13.4 结语：goose 真正特别的地方

把 goose 与「一个会调工具的聊天循环」区分开的，不是 provider 数量，也不是 MCP，而是三件事：

1. **它把 agent 的执行顺序当成一等公民**。审批、压缩、预算、重试、steering 都有自己的位置，而不是散在 prompt 里。
2. **它把「显示」与「记忆」拆成两条通道**。这让流式 UI、压缩归档、子代理、审计可以共享同一份会话而不互相破坏。
3. **它把运行时抽成了库**（oi-kit），并用 goose 作为参考实现。这意味着后续产品不必从零写 agent loop，但必须接受「operation 顺序即策略」的约束。

如果下一步是在这份源码上继续长（无论叫 Nils 还是别的名字），最稳的起点不是改 `goose` 的内部类型，而是：**先决定你的策略栈，再用 oi-kit 的 trait 组合它；产品层能复用就复用，不能复用就用 ACP 解耦。**

### 13.5 核对方法与局限

本文的数字与行号来自当前 checkout（`1d70427b0`）的静态阅读与命令核对，主要命令：

```bash
find crates -name '*.rs' -print0 | xargs -0 cat | wc -l        # 325,327
rg -c '#\[test\]|#\[tokio::test\]' crates -g '*.rs'          # 约 4,438
ls crates/oi-kit-providers/src/declarative/definitions/*.json | wc -l  # 57
rg -c 'register::<' crates/goose/src/providers/init.rs          # 10
rg -c 'register_with_inventory::<' crates/goose/src/providers/init.rs  # 26
```

局限：

- **没有运行 `cargo build` / `cargo test`**，所有结论是静态证据，不是运行时验证；
- 行号会随代码演进漂移，引用时请以符号名为锚；
- 部分子系统（`CompactionOperation` 内部、`StatusOperation`、`AutoEffortOperation`、Bedrock 的 99KB 格式细节）只读到接口层；
- 文档与代码的漂移已尽量标注，但未逐页核对全部 `documentation/`。

---

*本文是基于 `aaif-goose/goose` 1.64.0 源码的独立技术导览，不是官方文档；如需官方口径，以 `documentation/` 与 `README.md` 为准。*

