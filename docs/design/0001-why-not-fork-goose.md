# Why Nils does not fork goose

> Decision record: why Nils is not grown on top of goose. The subject of the evaluation is `aaif-goose/goose` 1.64.0.

## Conclusion

**goose is oi-kit's reference product, not Nils's foundation. Nils depends only on oi-kit's release contract and the ACP standard, never on the `goose` crate.**

This is not a claim that goose is bad; it is a question of layers. goose kneads product decisions (session store, permissions, platform extensions, desktop/CLI) together with the runtime (state machine, providers, MCP, compaction) into one crate that cannot be stable. Nils needs the latter, and it needs a completely different environment boundary (FUSE namespace + harness sandbox).

---

## 1. Separate the two things first

| Layer | Contents | External stability |
| --- | --- | --- |
| **oi-kit** | `StateMachine`, `Operation`, provider traits/implementations, MCP client, compaction, skills, `ToolApproval` | Published to crates.io; `version_group = "oi-kit"`; semver checked (disabled for some crates) |
| **goose** | `SessionManager` (SQLite), `PermissionManager`, platform extensions, `AcpServer`, config/recipe/scheduler, CLI/desktop | Explicitly declared **not a stable API**; operations are all `pub(super)`/`mod` |

goose depends on oi-kit (`pub use oi_kit_*`); in the other direction there is exactly one wire-type edge, `oi-kit-agent -> goose-acp-types`. In other words: **goose is oi-kit's first consumer, not its upstream.**

If Nils forked goose, it would treat a consumer as a library and pay for its product assumptions from then on.

---

## 2. Six coupling points that cannot be bypassed

### 2.1 No VFS seam, only host paths

goose's file tools take host paths directly (`edit`'s `resolve_path` returns absolute paths unchanged, `shell` starts `$SHELL` directly); `sources.rs` is just CRUD for skills/projects, not a filesystem abstraction, and the whole repository has no `FileSystem`/`Vfs`/`Mount` trait.

Adding a FUSE namespace is not "adding an extension": it means changing read/write/edit/tree, directory scans, memory locations, recipe/scheduler path resolution, shell cwd, and every place that treats a `PathBuf` as real - all at once. **That is a cross-module refactor, not a feature.**

### 2.2 Lifecycle is the opposite of a daemon

goose's runtime is per-session (LRU-resident sessions; on desktop each window gets a `goose serve` lease).

A FUSE mount point must outlive a session, be shared across clients, and be cleaned up independently after an agent crash. Putting a mount inside a process that lives and dies with a window ties infrastructure to the UI lifecycle.

### 2.3 The trust boundary is inverted

goose's security model is "approval + optional hooks/adversary", not "boundary": shell has no command allowlist and no sandbox; file tools accept arbitrary absolute paths; MCP stdio servers run with the user's full privileges; prompt-injection detection is off by default.

Nils's core proposition is "the harness owns the boundary, the agent owns what happens inside it". If FUSE/sandbox lives inside the agent process, the agent is both the constrained party and the enforcer - exactly the ambient authority we want to eliminate.

### 2.4 The API is quicksand

The `pub` API of `goose` and `goose-cli` is explicitly not stable; operations are `pub(super)`, and `build_state_machine` is `pub(crate)`.

A product meant to live for many years should not build its foundation on "internal types that may change at any time". oi-kit is a release contract; goose is not.

### 2.5 Platform coupling

goose supports macOS/Linux/Windows; FUSE/virtio-fs/landlock are Linux-centric. Putting the environment layer inside goose would burden every platform with Linux-only dependencies and cfg branches, or force goose to give up some platforms.

### 2.6 Locked to a single consumer

The environment layer should serve Nils, other agents, people, and CI at the same time. As a goose-internal feature, only goose could use it; as an independent layer (FUSE daemon + ACP), every client can connect.

---

## 3. What would actually happen if we forked

1. **The starting point is goose's full history**, so every upstream refactor must be merged; and Nils's VFS/FUSE changes would keep conflicting with `developer`, `session`, and `acp`.
2. **Two incompatible session models**: goose's SQLite `SessionManager` and Nils's JSONL event log; after the fork you either double-write or replace goose's store, dragging ACP/CLI/desktop along.
3. **Two permission models**: goose's `permission.yaml` is a single global user setting; Nils needs per-session mount capabilities and a broker. Mixing them keeps "approval" and "boundary" confused.
4. **Security regressions**: to stay compatible with goose's host shell, Nils would struggle to actually confine shell in FUSE/a sandbox; the result would be a product that "looks bounded but can be bypassed".
5. **Test surface explosion**: goose's desktop/CLI/ACP tests all have to run against Nils's changes; Nils's own acceptance gets drowned out.

---

## 4. Three postures and the choice

| Posture | Reuse | Cost | Fits |
| --- | --- | --- | --- |
| **A. Embed oi-kit** (chosen) | State machine, operations, providers, MCP, compaction, skills | Implement the session store, tools, VFS, FUSE, and ACP yourself | A "new harness" like Nils |
| B. Fork goose's product layer | Sessions/permissions/platform extensions/ACP/desktop | Track goose's internal refactors; `pub` is unstable; VFS work spans modules | Small tweaks to goose only |
| C. ACP client | The entire backend | Constrained by the ACP surface; deep customization needs `_goose/*` | Swapping only the UI |

Nils chooses A, and keeps C as a future second-consumer path (`nils acp` and `nilsd` both speak ACP).

---

## 5. What to borrow, what not to borrow

**Borrow (patterns, not code)**

| Pattern | Why |
| --- | --- |
| Ordered operation pipeline | Approval, compaction, budget, and retries each have a slot; order is policy |
| Effect as the only write channel | Runtime decoupled from storage; JSONL replay can rebuild |
| Events separated from persistence | Streaming UI is not blocked by persistence; ACP updates can be incremental |
| ACP permission mapping | Non-escalating mapping of `AllowOnce/AlwaysAllow/DenyOnce/AlwaysDeny` |
| MCP lease/namespace naming | Lessons from `ext__tool`, conflict disambiguation, schema normalization |

**Do not borrow**

| Thing | Reason |
| --- | --- |
| `SessionManager` (SQLite) | Nils wants a JSONL event log and its own session model |
| `PermissionManager`/`permission.yaml` | Single global user setting; Nils needs per-session mount capabilities + a broker |
| Platform extensions/`ExtensionManager` | Product-layer policy; Nils's tool system is different |
| `AcpServer` implementation | A smaller one can be rewritten; borrow only the protocol and permission mapping |
| config/recipe/scheduler | Non-goal for v0 |

---

## 6. Hard constraints on Nils (derived from this decision)

1. Never write `use goose::...`; only `oi_kit_*` and `agent_client_protocol`.
2. Do not copy goose's SQLite schema; sessions use a JSONL event log.
3. Do not make FUSE/sandbox a module inside the agent process; `nilsd` is an independent supervisor.
4. Do not treat approval as a boundary; the fact that v0 has no sandbox must be explicit in README/doctor/TUI.
5. Pin oi-kit exactly and upgrade in a separate PR; do not drift with goose's main branch.

---

## 7. References

- [Environment as a namespace](0002-environment-as-namespace.md)
- [v0 bootstrap decisions](0003-nils-bootstrap-decisions.md)
