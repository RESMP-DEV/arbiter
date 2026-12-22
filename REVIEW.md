<!-- openrabbit:review-template v1 -->
# Review rules for RESMP-DEV/arbiter

## What matters

- Arbiter stays a CLI, not a service or MCP server; every capability is a subcommand with human output and `--json`.
- Lease state stays one SQLite database in WAL mode with claims taking `BEGIN IMMEDIATE`; no second source of truth.
- Detection is read-only and never deletes a lock, kills a process, removes a worktree, or runs `git clean`.

## Blocking

- A diff that adds a background daemon, network listener, MCP server, or second lease-state store without a measured requirement and an explicit decision record.
- A diff that makes detection delete a lock, kill a process, remove a worktree, or `git clean` automatically.
- A diff that lets a `worktree:` claim cover a sibling worktree or a repository-wide claim apply without an explicit `path:` resource.
- A diff that lets `arbiter git` commit when the current branch differs from the branch recorded in the worktree lease.

## Accepted

- Claims are enforced only at `arbiter run`, `arbiter git`, and `arbiter service restart`; operations that bypass Arbiter remain advisory plus detection.
- A zero-finding scan proves no detectable collision in the scanned roots, not that no collision exists.
- The macOS launchd restart path is tested with a fake launcher, not live services.

## Severity calibration

- **critical:** Data loss, a credential or private data leaking, a guard bypassed.
- **high:** A contract the repository depends on is broken.
- **medium:** A real gap that does not break the contract: a missing test, a missing co-change.
- **low:** Clarity and maintainability with no behavioral defect.

## Verification

- `just quick` passes `cargo fmt --check` and clippy with warnings denied.
- `just check` passes fmt, clippy, `cargo test`, script tests, and writes a receipt.
- Resource or store semantics also add overlap/mode/capacity unit tests, cross-process conflict and release integration tests, and a dead-holder reaping test.
