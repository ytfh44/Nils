# Nils v0 - acceptance record

> v0 acceptance snapshot from 2026-12-18, measured against D1-D17 of [0003](design/0003-nils-bootstrap-decisions.md).

## 1. Automated checks

`cargo fmt --check`, `cargo clippy -D warnings`, and `cargo test --workspace` all pass. Coverage: VFS parsing/mounting/read-only/traversal, FUSE round-trip (when `/dev/fuse` is present), web SSRF, MCP config parsing and live resource reads, ACP WS initialize, ACP permission mapping, TUI `TestBackend` rendering.

## 2. Manual flows

The six flows - headless, ACP stdio, approval round-trip, daemon/WS, TUI, and FUSE - all behave as expected under the `mock` provider.

## 3. Known gaps

| Gap | Impact | Status |
| --- | --- | --- |
| GitHub Actions workflow cannot be pushed | No CI runs yet | Blocked on the OAuth token's `workflow` scope; the workflow is committed at `.github/workflows/ci.yml` and each run waits for approval in the `ci` environment |
| `/diff` is a textual git diff | No visual diff | Usable but not final |
| TUI has no resume/fork/model picker | Minimal client only | Within v0 scope |
| No sandbox | `shell` runs with the user's privileges | Per D4/D14; arrives in v1 |

## 4. Conclusion

v0 core flows are usable; the CI workflow is in place but still blocked from being pushed by the external token scope.
