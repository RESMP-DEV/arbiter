# Lease classes and the no-eviction invariant — 2026-11-30

## Objective

Implement the resident/normal/opportunistic lease-class model as protection
and admission precedence only, with an explicit no-eviction invariant, while
keeping every existing claim's behaviour unchanged through a `normal`
default.

## Source and scope

- Base revision: `47f1e75ba57ed8000f819fe5126cc9e6a8cd5ff4` (clean `main`
  before this work).
- Design input: `a2-arbiter-design/report.md` (classes, precedence,
  migration, no-eviction proof) and `a1-arbiter-audit/report.md`
  (deletion-site audit and sandbox caveats).
- Changed files: `src/store.rs`, `src/cli.rs`, `src/error.rs`,
  `src/supervisor.rs`, `src/gitguard.rs`, `src/service.rs`,
  `src/process.rs`, `tests/cli.rs`, `README.md`,
  `docs/architecture.md`, this receipt.
- `src/process.rs` gained only an `ARBITER_PS` binary override, used so the
  suite can bind holder PIDs in a sandbox that cannot exec the setuid
  `/bin/ps`. The default remains `/bin/ps`.

## What changed

- `LeaseClass` (`resident` > `normal` > `opportunistic`) on leases, waiters,
  and claim requests, defaulting to `normal`.
- Feature-detected schema v2 migration: `class TEXT NOT NULL DEFAULT
  'normal'` plus named CHECK constraints on `leases` and `waiters`, driven by
  column/constraint presence rather than `PRAGMA user_version`. A current
  database opens read-only without a write.
- `--class` and `--pid` on `claim`, `--class` on `run`, and
  `--include-resident` on `release`.
- JSON schema v2 on `status`, `claim`, `check`, and `release`; `class` on
  every lease and waiter; `doctor --json` gained `db_schema_version` and
  `resident_leases`.
- Class-aware waiter admission: rank first, FIFO within a rank. Queued
  opportunistic waiters are superseded by a resident or normal demand
  (`waiter.superseded`); a zero-wait claim that would barge a higher-ranked
  waiter is refused with `waiter_precedence` (exit 3).
- Opportunistic yield: a resident or normal waiter for the same resource
  makes an opportunistic holder's `renew` fail with `yielded` (exit 5) and
  emit `lease.renew_refused`; the lease ends at its existing TTL.
- Release gating: `release --force` and `release --mine` skip resident leases
  unless `--include-resident` is passed.
- Resident liveness: the reaper keeps a resident lease with a live bound
  holder past its TTL; a resident lease with no bound PID still expires.
  `arbiter run --class resident` fails closed when the child PID cannot be
  attached, and the heartbeat retries renewal with `lease.lost` on failure.
- `Store::try_claim` snapshots every holder after the reaper, inserts, and
  verifies the snapshot (id, class, `expires_at`) is intact in the same
  transaction. Waiter supersession deletes waiter rows only.

## Validation

| Command | Exit | Result |
| --- | ---: | --- |
| `cargo fmt --check` | 0 | formatted |
| `cargo clippy --all-targets -- -D warnings` | 0 | clean |
| `ARBITER_PS=/tmp/ps-copy cargo test` | 101 | 31 unit tests pass; integration 36 pass, 2 fail (sandbox process-table tests) |
| `ARBITER_PS=/tmp/ps-copy cargo test -- --skip git_clean_refuses_a_live_agent_in_the_worktree --skip scan_detects_two_live_sessions_in_one_worktree` | 0 | 31 unit + 36 integration pass |
| `python3 -m unittest discover -s scripts/tests` | 0 | 11 pass |
| `UV_CACHE_DIR=/tmp/uv-cache ARBITER_PS=/tmp/ps-copy just quick` | 0 | fmt + clippy pass |
| `UV_CACHE_DIR=/tmp/uv-cache ARBITER_PS=/tmp/ps-copy just check` | 1 | fmt and clippy pass; test step fails only on the two sandbox tests above |

The two failing tests are pre-existing in this sandbox: an untouched copy of
`47f1e75` fails `git_clean_refuses_a_live_agent_in_the_worktree` and
`scan_detects_two_live_sessions_in_one_worktree` identically. `/bin/ps` is
setuid and the sandbox denies exec; a non-setuid copy can answer `ps -p` but
`ps -ax` fails with `Failure calling sysctl: Operation not permitted`, so the
process table needed by those two tests cannot be built here.

## Non-claims

- No binary was installed, deployed, or used against live services.
- No claim about cross-host precedence, agents that bypass Arbiter, or live
  launchd restarts.
- A resident manual claim with `pid = NULL` still expires at its TTL.
- An old pre-v2 binary ignores class and can remove resident rows through
  `release --all --force`; deploy the v2 binary before creating resident
  leases.
- `just check` does not exit 0 in this sandbox for the two process-table
  tests named above; on a host where `/bin/ps -ax` can enumerate processes
  those tests exercise unchanged code.
