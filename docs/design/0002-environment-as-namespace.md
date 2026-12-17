# 环境即命名空间：URI 做名词，Unix 做动词

> 设计理念记录。服务于 Nils v0 的 FUSE/mount 决策；与 `notes/0001-why-not-fork-goose.md` 一起构成架构前提。

## 一句话

**统一的是地址与动词，不是语义；组合由 harness 负责，导航由 agent 负责。** Plan 9 的统一感来自 namespace + 一小组文件操作 + 每进程挂载表，而不是“所有东西都真的像普通文件”。

---

## 1. 三层拆开

| 层 | 问题 | Nils 的答案 |
| --- | --- | --- |
| 寻址 | 对象凭什么被唯一、稳定地指认？ | URI（`scheme://host/path`）+ 每会话 mount 表 |
| 动作 | agent 用什么动词操作？ | POSIX 文件动词 + Unix shell（`ls`/`cat`/重定向/`grep`） |
| 执行 | 动作以谁的权限、在哪发生？ | v0：daemon 进程权限 + 审批；v1：独立沙箱 + capability |

把这三层混成一个“环境”问题，就会得到两种坏答案：直接暴露宿主（不可移植、无边界），或只给一串 endpoint（模型不会用、不能组合）。

---

## 2. Plan 9 真正可借的四件事

1. **每进程 namespace**：mount 表属于进程，不是全局；fork 继承，agent 拿到自己的一份。
2. **mount/bind 组合**：世界不是预先铺好的，是 harness 按 session 组合出来的。
3. **9P + 合成文件**：每个 server 用同一套 `attach/walk/open/read/write/clunk/stat` 暴露资源；`ctl`/`data`/`status` 是“有契约的文件”，不是随便糊的字节。
4. **小动词集**：复杂操作在 server 内部完成，客户端只看见少数动词。

但 Plan 9 的统一是**接口统一**：每个 server 的语义不同。Agent 困惑往往来自把“接口统一”误读成“语义统一”。

---

## 3. Agent 为什么会困惑（六个来源）

| 来源 | 例子 | Nils 的规避 |
| --- | --- | --- |
| 训练先验是 POSIX | `#c/`、`bind -a`、ctl 魔法字符串 | 只暴露 `/` + 常见动词；mount 由 harness 做 |
| 隐藏状态 | 读 `clone` 生成新文件 | 不做 clone 风格；控制走显式工具/RPC |
| 魔法写 | `echo start > ctl` | 控制操作是 typed tool/CLI，不是写字符串 |
| 别名泛滥 | 同一对象多条路径 | 规范名 + 单一投影；`/work` 等固定 |
| 撒谎的元数据 | `stat` size=0，open 后才有 | 能给的 size 必须诚实；远端未知要显式 |
| 世界在动 | 中途 mount 变化、union 优先级变 | v0 选“实时 + generation + 审计”，见下 |

---

## 4. 七条规则（Nils 版）

1. **harness 组合，agent 导航**：`mount/bind` 是 `nilsd` 的操作；agent 只读 `ns`，不能自己 mount。
2. **一个名词一个规范名**：规范身份是 URL；FUSE 路径是投影；`/work` 等是稳定别名。
3. **对象自描述**：每个工具/scheme 有 `help://` 文档；目录有 `README`（v0 至少 `help` 目录）。
4. **文件面 + typed tool 双面**：数据走文件；控制（mount/审批/取消）走 typed tool 或 ACP。
5. **读快照、写原子**：local 写 tmp+rename；远端读按 open 快照；跨 mount 不假装原子。
6. **namespace 可观察**：`ns` 返回 mounts + generation + mode；变更要记事件（`mount_add/remove`）。
7. **错误带下一步**：`EROFS`/`EACCES`/`UnknownScheme` 都要有 `next:`（读哪个 help、申请什么）。

### 4.1 为什么 v0 选“实时 namespace”而不是“每 turn 冻结”

Plan 9 的 namespace 本来就是可变的；冻结是产品层的保守选择。Nils D9 选实时，理由：
- mount 是 harness 的运行时能力，冻结会让“mount 后立刻 ls”出现反直觉的空目录；
- 实时更接近 Plan 9 的语义，也更容易测试；
- 代价是 agent 可能在 turn 中途看到世界变化。

控制代价的三个补丁：
1. **generation**：每次 mount 变更 +1，`ns` 与事件都带；工具可记录自己解析时的 generation。
2. **审计**：`mount_add/remove` 写 JSONL；谁、何时、为什么（审批 id）。
3. **显式失效**：被移除 mount 上的旧 fh 返回 `ESTALE`；不静默重定向。

如果未来发现 agent 被“世界在动”搞崩，可切回“每 turn 冻结”；接口不变，只改 `MountTable` 的可见性策略。

---

## 5. 两个现实案例

### 5.1 oh-my-pi：URL 路由器 + 虚拟文件系统

- `InternalUrlRouter`：进程级 scheme handler 注册表；handler 无状态，per-session 状态走 `ResolveContext`/`WriteContext`。
- `SchemeSpec`：声明 backing、selectors、read/write tier；工具不 `if scheme == ...`，只问 router。
- `InternalUrlFilesystem`：把 router 适配成 shell 的文件系统；`scheme://` 路径经它解析；文件型 scheme 返回 native redirect，其它是只读虚拟文件；可写 scheme 用 sink 句柄，close 时提交。
- 工具即文件：`tools/<name>` 是可执行 Bash 脚本，`--help` 出 schema；资源/技能是普通文件。

它证明了“URI 名词 + Unix 动词”可以落在一个 agent 里；也暴露了协议动物园、假文件语义、eager discovery 的代价。

### 5.2 mcpfs：只读 FUSE 投影

- MCP server 的 resources/skills/tools 投影成只读 FUSE 目录；工具是脚本；资源 URI 用百分号/`~` 编码，原 URI 放 xattr。
- 优点：边界清楚（只读挂载）、命名规则严谨、工具可组合。
- 代价：只读、eager catalog 拖启动、无写语义、非 Linux 不可用、任何能执行挂载脚本的进程都拿到 backend 凭据。

---

## 6. Nils v0 的映射

```text
<runtime>/nils/sessions/<id>/      # 每会话 FUSE 根，0700
  work/    -> local://  (session workspace, Rw)
  mem/     -> mem://    (session KV, Rw)
  res/
    mcp/<server>/... -> 只读 resources
    web/<...>        -> 只读 HTTP(S) 抓取
  help/    -> 生成的工具/scheme 文档 (Ro)
```

- **FUSE 是投影**，不是事实源；`MountTable` 是事实源。FUSE lookup/readdir 每次读表（TTL 0）。
- **FUSE 整体 rw，按子树策略**：`/work`、`/mem` 可写；`/res`、`/help` 只读；FUSE 层用 `EROFS` 拒绝。
- **无 FUSE 降级**：`Mode::Vfs`，工具仍接受 URL，shell 用宿主 workspace；TUI/doctor 显示 degraded。
- **v0 无沙箱**：这是明确取舍。审批是“选择”，不是“边界”；README/doctor 必须说清楚。
- **v1 的边界**：`nilsd` 作为 supervisor，在 exec 前装 seccomp/landlock/netns/cgroup；agent 在边界内自由；扩权走 broker。

---

## 7. 反模式（不要做）

- 把 `#` 设备语法、`bind`、ctl 魔法写暴露给模型；
- 用 union 制造“同名谁赢”的模糊；
- `stat` 撒谎、远端读永久阻塞；
- 为事务型资源硬造“文件”（issue/DB/支付）；
- 同一能力既有 tool 又有文件但语义不一致；
- 20 个顶层目录、每目录一套方言；
- 把 FUSE/沙箱做成 agent 进程内模块（所有权错位）。

---

## 8. 验收问题（设计是否合格）

1. 新 agent 只靠 `ls`、`cat`、`--help`、`help://` 能否发现能力？
2. 有没有操作需要它猜“写什么字符串”？
3. 同一对象是否只有一条规范路径？
4. `ns` 是否精确等于它看见的世界（含 generation）？
5. 错误是否告诉下一步？
6. 中途世界变化是否有事件/代际，而不是静默？
7. 跨 mount 操作是否明确失败而不是半成功？

---

## 9. 参考

- Plan 9：`intro(3)`、`bind(2)`、`mount(2)`、9P 协议；namespace 是 per-process。
- omp：`packages/coding-agent/src/internal-urls/{router,types,url-filesystem}.ts`；README 的 “Sixteen internal schemes”。
- mcpfs：README 的 FUSE/virtio-fs、naming、tool invocation ABI。
- goose：`notes/goose-agent-deep-dive.md` 中 tools/ACP/session 章节（反例证据）。

