# Environment as a namespace: URIs are nouns, Unix is verbs

> Design rationale record. It serves Nils v0's FUSE/mount decisions and, together with [0001-why-not-fork-goose.md](0001-why-not-fork-goose.md), forms the architectural premise.

## In one sentence

**What is unified is addressing and verbs, not semantics; the harness composes, the agent navigates.** Plan 9's sense of unity comes from a namespace + a small set of file operations + per-process mount tables, not from "everything really behaves like an ordinary file".

---

## 1. Three layers, separated

| Layer | Question | Nils's answer |
| --- | --- | --- |
| Addressing | What makes an object uniquely and stably identified? | URI (`scheme://host/path`) + a per-session mount table |
| Actions | Which verbs does the agent use? | POSIX file verbs + Unix shell (`ls`/`cat`/redirection/`grep`) |
| Execution | Under whose authority, and where? | v0: daemon process privileges + approval; v1: an independent sandbox + capabilities |

Collapsing these three into one "environment" question yields two bad answers: exposing the host directly (not portable, no boundary), or handing over a list of endpoints (the model cannot use or compose them).

---

## 2. Four things really worth borrowing from Plan 9

1. **Per-process namespace**: the mount table belongs to the process, not the system; fork inherits it, and the agent gets its own copy.
2. **mount/bind composition**: the world is not laid out in advance; the harness composes it per session.
3. **9P + synthetic files**: every server exposes resources through the same `attach/walk/open/read/write/clunk/stat`; `ctl`/`data`/`status` are "files with a contract", not arbitrary bytes.
4. **A small verb set**: complex operations happen inside the server; the client sees only a few verbs.

But Plan 9's unity is **interface unity**: each server's semantics differ. Agent confusion often comes from misreading "interface unity" as "semantic unity".

---

## 3. Why agents get confused (six sources)

| Source | Example | Nils's mitigation |
| --- | --- | --- |
| Training prior is POSIX | `#c/`, `bind -a`, ctl magic strings | Expose only `/` + common verbs; the harness does the mounting |
| Hidden state | Reading `clone` creates a new file | No clone style; control goes through explicit tools/RPC |
| Magic writes | `echo start > ctl` | Control operations are typed tools/CLI, not string writes |
| Alias proliferation | One object, many paths | Canonical name + single projection; `/work` and friends are fixed |
| Lying metadata | `stat` reports size=0 until open | Any size given must be honest; remote unknowns must be explicit |
| The world moves | Mounts change mid-turn, union priority shifts | v0 chooses "live + generation + audit", see below |

---

## 4. Seven rules (the Nils version)

1. **The harness composes, the agent navigates**: `mount/bind` is `nilsd`'s operation; the agent only reads `ns` and cannot mount itself.
2. **One noun, one canonical name**: canonical identity is a URL; FUSE paths are projections; `/work` and friends are stable aliases.
3. **Objects describe themselves**: every tool/scheme has `help://` docs; directories have a `README` (at least the `help` directory in v0).
4. **File surface + typed tool, both**: data goes through files; control (mount/approval/cancel) goes through typed tools or ACP.
5. **Read snapshots, write atomically**: local writes are tmp+rename; remote reads snapshot at open; never pretend cross-mount operations are atomic.
6. **Observable namespace**: `ns` returns mounts + generation + mode; changes are recorded as events (`mount_add/remove`).
7. **Errors carry the next step**: `EROFS`/`EACCES`/`UnknownScheme` all need a `next:` (which help to read, what to request).

### 4.1 Why v0 chose a "live namespace" over "frozen per turn"

Plan 9 namespaces are mutable by design; freezing is a conservative product-layer choice. Nils D9 chose live because:
- mounts are a runtime capability of the harness, and freezing makes "ls right after mount" show a counter-intuitive empty directory;
- live is closer to Plan 9 semantics and easier to test;
- the cost is that the agent may see the world change mid-turn.

Three patches control that cost:
1. **generation**: +1 on every mount change, carried by `ns` and by events; a tool can record the generation it resolved against.
2. **audit**: `mount_add/remove` are written to JSONL; who, when, and why (approval id).
3. **explicit invalidation**: old fhs on a removed mount return `ESTALE`; no silent redirection.

If the agent turns out to be destabilized by "the world moving", switch back to "frozen per turn"; the interface stays the same and only `MountTable`'s visibility policy changes.

---

## 5. Two real-world cases

### 5.1 oh-my-pi: URL router + virtual filesystem

Process-level scheme routing adapts `scheme://` paths into a shell filesystem: file-backed schemes return native redirects, others are read-only virtual files, and writable schemes commit on close; the tools themselves are executables.

It proves that "URI nouns + Unix verbs" can land inside one agent; it also exposes the costs: a zoo of protocols, fake file semantics, and eager discovery.

### 5.2 mcpfs: read-only FUSE projection

Projects an MCP server's resources/skills/tools as read-only FUSE directories; resource URIs are encoded into xattrs.

Strengths: a clear boundary (read-only mounts), rigorous naming rules, composable tools. Costs: read-only, eager cataloging slows startup, no write semantics, unavailable off Linux, and any process able to run the mount script gets the backend credentials.

---

## 6. The Nils v0 mapping

```text
<runtime>/nils/sessions/<id>/      # per-session FUSE root, 0700
  work/    -> local://  (session workspace, Rw)
  mem/     -> mem://    (session KV, Rw)
  res/
    mcp/<server>/... -> resources (writes refused at the provider layer)
    web/<...>        -> HTTP(S), write-back allowed
  help/    -> generated tool/scheme docs (Ro)
```

- **FUSE is a projection**, not the source of truth; `MountTable` is the source of truth. FUSE lookup/readdir read the table every time (TTL 0).
- **Policy per mount point**: `/work`, `/mem`, and `/res` are writable, `/help` is read-only; `/res` being writable is a deliberate deviation from D7 (see [0004](0004-spec-tiers-and-device-mounts.md) §8).
- **Degrade without FUSE**: `Mode::Vfs`; tools still accept URLs, shell uses the host workspace; TUI/doctor show degraded.
- **No sandbox in v0**: an explicit trade-off. Approval is a "choice", not a "boundary"; README/doctor must say so.
- **The v1 boundary**: `nilsd` acts as supervisor and installs seccomp/landlock/netns/cgroup before exec; the agent is free inside the boundary; escalating privileges goes through the broker.

---

## 7. Anti-patterns (do not do these)

- Expose `#` device syntax, `bind`, or ctl magic writes to the model;
- use unions to create "who wins on a name collision" ambiguity;
- lie in `stat`, or block forever on remote reads;
- force "files" for transactional resources (issues/DBs/payments);
- offer the same capability as both a tool and a file with inconsistent semantics;
- 20 top-level directories, each with its own dialect;
- put FUSE/sandbox inside the agent process (wrong ownership).

---

## 8. Acceptance questions (is the design sound?)

1. Can a new agent discover capabilities with just `ls`, `cat`, `--help`, `help://`?
2. Is there any operation that requires it to guess "what string to write"?
3. Does each object have exactly one canonical path?
4. Does `ns` exactly equal the world it sees (including generation)?
5. Do errors tell the next step?
6. Are mid-turn world changes accompanied by events/generations instead of silence?
7. Do cross-mount operations fail explicitly instead of half-succeeding?

---

## 9. References

- Plan 9: `intro(3)`, `bind(2)`, `mount(2)`, the 9P protocol; namespaces are per-process.
- This repository: [0001](0001-why-not-fork-goose.md), [0003](0003-nils-bootstrap-decisions.md), [0004](0004-spec-tiers-and-device-mounts.md).
