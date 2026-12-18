# Why specs, tiers, and device mounts

> Design motivation record. It serves the scheme spec in `crates/nils-vfs`, the approval tiers and tool extensions in `crates/nils-core`, and `/proc` device mounts; together with [0002-environment-as-namespace.md](0002-environment-as-namespace.md) and [0003-nils-bootstrap-decisions.md](0003-nils-bootstrap-decisions.md) it documents the current state.

## In one sentence

**Make "what a mount point is" readable data instead of string checks scattered across tools, FUSE, and approval; make the control plane (jobs, cancellation, approval) typed verbs rather than pretend files.**

## 1. Problem: one fact guessed in three places

In early v0 the facts were scattered: the read-only-ness of `/help` and `/res` was written separately as path-prefix checks in `fuse.rs`, as a mount allowlist in `tools.rs`, and as a tool-name list in the decision layer. Once the three drifted, contradictions appeared such as "FUSE allows the write but the tool refuses it" or "approval lets it through but the provider errors".

The more fundamental problem: **writability, immutability, and scope class are properties of a mount point**, yet they were re-inferred every time.

## 2. Decision: the spec is the source of truth

`Spec` collapses a mount point's facts into four fields:

| Field | Question it answers | Consumers |
| --- | --- | --- |
| `backing` | Is the content files, rendering, remote, or an in-session control plane? | FUSE attributes, tool routing |
| `immutable` | Can the content be overwritten by URL? | write refusal, FUSE permission bits |
| `scope` | Does a change land in the workspace, a sandbox, or a collaboration surface? | future plan/sandbox gates |
| `policy` | Is this mount writable? | `MountTable`'s read/write gate |

`MountTable` hands the `Spec` upward only after `resolve()`; FUSE permission bits, `write`/`mkdir`/`remove` refusals, and ACP `ns` output all read the same `Spec`. Path-prefix checks were deleted, because a prefix is a coincidence of naming while a spec is semantics.

`scope` is metadata only for now and provides no isolation - that must be said plainly, or it will be misread as an existing sandbox.

## 3. Decision: approval tiers, not a binary switch

Previously there was only `ask`/`auto`: ask everything or ask nothing. That forced a confirmation for every file read, and forced CI to allow writes too.

Tiers split "risk" into three levels, classified by mount and tool:

- `read`: `read`/`ls`/`grep`/`glob`/`help` (`ns` in the same class) - allowed by default.
- `write`: `write`/`edit` - ask by default.
- `exec`: `shell` - ask by default.

The configuration is an explicit matrix (`allow`/`ask`/`deny`); `auto` only skips asking and **does not override an explicit `deny`**; writes to read-only mounts are refused before asking, because the question is "can it", not "should it". Approval is a choice, not a boundary - that v0 red line is unchanged.

## 4. Decision: selectors in the read layer, not in filenames

Putting tails like `:raw` or `:1-50` into the path makes "this filename happens to contain a colon" undecidable, and hands write tools a handle they were never adjudicated for. So a selector is a **separate argument** of `read`: slice by selector first, then apply `offset`/`limit`. The protocol surface does not change, and the misuse surface is minimal.

## 5. Decision: self-describing mount points

If `/help` relies on hard-coded strings, adding a document means changing code; `Provider::enumerate` lets each mount point answer "which leaves do I have", `MountTable::enumerate` constrains leaves to full paths, and the `help` tool lists them with a first-line summary. Discovery thus returns to the provider instead of hiding in a list inside a tool.

## 6. Decision: errno comes from the error type

FUSE's external contract is `errno`. Mapping `VfsError` explicitly to `EROFS`/`EACCES`/`ENOENT`/`ENOTDIR`/`EINVAL`/`EIO` tells the caller more about the next step than "always `EIO`". There is one deliberate exception: `lookup`/`getattr` still fold unknown errors into `ENOENT`, because the local provider expresses "file not found" as `Io`, and following the mapping to `EIO` would break the `O_CREAT` path - the code documents the reason for this deviation.

## 7. Decision: `edit` is a tool, not URL syntax

Editing requires three things at once: a writable target, a unique old string (or an explicit `replace_all`), and a re-readable result. As a typed tool, approval, read-only mount refusal, and "read after edit" can all be verified by the same machinery; as URL syntax it would mix the control plane into the data plane.

## 8. Decision: remote write-back is an explicit deviation, not the default

`/res` was originally read-only (D7). To change remote text there are only two roads: copy the content into `/work` and edit there, or let the provider really write back. We chose the latter, but documented the deviation:

- `/res/web` uses HTTP `PUT`; non-2xx and `405/501` give the next step "copy to `/work` instead";
- `/res/mcp` has no write API, so the provider layer refuses outright with the same next step;
- The write target's host is re-validated on the **resolved** URL, closing userinfo and redirect bypasses.

This does not turn a read-only mount into a writable one; it returns the judgment of "which remote resources can be trusted with a write-back" to the provider.

## 9. Decision: `/proc` is a device, not a directory tree

A long-running command needs a handle that can be observed and cancelled. Make it `/proc/<id>/{status,stdout,stderr,kill}`:

- reading is observation; writing `kill` is the only control verb; reading `kill` explicitly reports "write-only";
- the job registry belongs to the session, so `/proc` belongs to the session;
- `shell`'s `background: true` is just sugar for "start a job"; the real interface is `/proc`.

Known limitation: managed jobs inherit the daemon environment rather than the foreground shell's filtered environment, because the registry has no entry point for injecting cwd/env.

## 10. What not to do

- Do not treat the spec's `scope` as a sandbox; it only reserves a place for future gates.
- Do not add scheme prefixes, single-slash aliases, or globs inside URLs - the bigger the addressing surface, the more misjudgments.
- Do not mount every tool as a file; the data plane goes through files, the control plane through typed tools.
- Do not introduce plan mode or automatic derivation of the policy matrix in v0.

## 11. Acceptance questions

1. Can reading a `Spec` answer "is this mount writable, what scope is it" without looking at the caller?
2. Do FUSE permission bits and tool refusals come from the same place?
3. Does an explicit `deny` still hold under `auto`?
4. Does a selector never enter a path? (i.e. a file with the same name is never hijacked by selector syntax)
5. Are `help` leaves self-reported by providers rather than a list inside a tool?
6. Do all remote write-back failures carry a "next step"?
7. Is writing `kill` the only control verb of `/proc`, and does reading `kill` have no side effects?
