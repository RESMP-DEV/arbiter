# Arbiter behavioral oracle

This document defines the executable behavioral contract for the scoped-path
lease work on `feat/scoped-path-leases`. Each invariant has a positive
assertion and a negative control. The negative control is the part that
proves the behavior is enforced rather than merely described.

The oracle lives in `tests/oracle_arbiter.rs`. It is a black-box integration
suite: every case launches the built `arbiter` binary through
`env!("CARGO_BIN_EXE_arbiter")`, isolates state with `--state-dir` under a
temporary directory, and uses direct `rusqlite` access only for corruption and
row-level assertions. It does not import `arbiter::...`, because `arbiter` is a
binary-only crate.

## Probe recipe

```bash
cargo test --test oracle_arbiter
python3 scripts/check.py --mode oracle
just oracle
```

`just oracle` writes `build/reports/oracle/receipt.json`. The receipt covers the
oracle test target, `arbiter doctor --json`, and `arbiter scan --check --json`
against isolated report-local state and an empty scan root. The doctor and scan
probes use `cargo run --quiet --`, which executes the same binary as `arbiter`.

Exit codes used by the oracle:

| Code | Meaning |
|---|---|
| 0 | command completed |
| 2 | usage rejection, including fail-closed scoped-path and event-limit input |
| 3 | conflict or guard denial |
| 5 | fail-closed internal error, including corrupt persisted state |

## Invariants

### ARB-ORACLE-01: disjoint scoped writes are allowed, overlap is denied

**Statement.** Two wrapped sessions may write disjoint scoped paths in the same
worktree concurrently. A second session whose scoped path overlaps the first
must not spawn its child command.

**Positive assertion.** `writer-a` and `writer-b` both run
`arbiter run --auto --scoped-path a.txt` and `--scoped-path b.txt` in the same
repository. Both child commands reach their start barrier, both lease sets are
visible, and both exit 0 after release.

**Negative control.** `overlap-a` holds `--scoped-path c.txt`. `overlap-b` uses
the same scoped path. `overlap-b` exits 3 and its start marker never appears.

**Probe.** `arb_oracle_01_disjoint_scoped_writes_allowed_and_overlap_denied`.

### ARB-ORACLE-02: scoped-path modifiers fail closed

**Statement.** `--scoped-path` accepts only a plain path. It must not silently
strip or apply mode modifiers, and it must not accept kind-prefixed resources
that belong in `--claim`.

**Positive assertion.** A plain scoped path combined with an unrelated
`--claim` runs successfully and releases its leases.

**Negative control.** Each of `:ro`, `:rw`, `:shared`, `:exclusive`, and
`:exact` is rejected with exit 2 and the message `must be a plain path`.
Explicit resource prefixes including `port:` and `service:` are rejected the
same way. No rejected case spawns its child.

**Probe.** `arb_oracle_02_scoped_path_rejects_modifiers_and_prefixes`.

### ARB-ORACLE-03: `Resource::dedupe` dominance is order-independent

**Statement.** Duplicate claims for the same kind, key, host, and protocol
collapse to one lease. `Exclusive` dominates `Shared`, and broad coverage
(`exact = false`) dominates narrow coverage (`exact = true`) regardless of
input order. Distinct hosts and protocols remain distinct claims.

**Positive assertion.** `path:<p>:ro` plus `path:<p>:rw` yields one lease with
`mode = exclusive`. Reversing the input order yields the same result.
`path:<p>:exact` plus `path:<p>` yields one lease with `exact = false` in both
orders.

**Negative control.** A single claim containing two different hosts and both
TCP and UDP for another port yields four leases, not one. If host or protocol
were ignored, this assertion fails.

**Probe.** `arb_oracle_03_dedupe_dominance_and_identity`.

### ARB-ORACLE-04: SQLite `BEGIN IMMEDIATE` contention serializes cleanly

**Statement.** Concurrent claim processes contend through SQLite's
`BEGIN IMMEDIATE` transaction boundary. Disjoint claims all succeed, while a
single exclusive resource admits exactly one holder and reports conflict to
the rest.

**Positive assertion.** Six processes are released from a common start gate and
claim six distinct `name:` resources. All six exit 0 and six leases are visible.

**Negative control.** Six processes are released together against one
`name:contended` resource. Exactly one exits 0, exactly five exit 3, and one
lease remains. A database error would fail the oracle; transient busy handling
must serialize the contenders.

**Probe.** `arb_oracle_04_concurrent_claims_serialize_and_respect_exclusivity`.

### ARB-ORACLE-05: stale PID reuse is rejected through `pid_start`

**Statement.** A lease bound to a live PID is retained only while the PID's
recorded process start identity still matches. A reused PID with a stale
`pid_start` is dead for lease purposes and must be reaped.

**Positive assertion.** A claim bound to the test process through a
deterministic `ARBITER_PS` seam survives a status read and reports the bound
PID and a non-empty `pid_start`.

**Negative control.** The row's `pid_start` is changed to a value that does not
match the deterministic live start while the PID itself remains alive. The next
status read reaps the lease and records `lease.reaped_dead`.

**Probe.** `arb_oracle_05_pid_start_mismatch_is_reaped`.

### ARB-ORACLE-06: corrupt `LeaseClass` rows fail closed

**Statement.** A persisted lease class outside `resident`, `normal`, and
`opportunistic` is an error. It must never be silently parsed as the
`LeaseClass::Normal` default.

**Positive assertion.** Before corruption, status reports the lease as
`class = normal`.

**Negative control.** A direct SQLite write sets `class = 'bogus'` while the
real CHECK constraint remains in the schema. `status` exits 5 with a
`failed` error containing `corrupt lease class`; a conflicting claim also
exits 5. The raw row still contains `bogus`, proving the error path did not
rewrite it to `normal`.

**Probe.** `arb_oracle_06_corrupt_lease_class_fails_closed`.

### ARB-ORACLE-07: metadata updates never repair corrupt rows

**Statement.** `Store::update_lease_meta` must fail closed when the lease id is
missing or `meta` is not valid JSON. It must not reset corrupt metadata, and it
must not recreate a missing lease.

**Positive assertion.** A valid worktree lease records branch metadata. A
guarded `git checkout -b next` updates that lease's `branch` to `next`.

**Negative control.** The lease's `meta` is replaced with `{not json`. A second
guarded checkout completes, but the raw metadata remains byte-identical; the
ignored internal update error did not silently reset it. Deleting the lease and
running another guarded checkout leaves the old lease id absent and does not
recreate it.

**Scope note.** `update_lease_meta` has no direct CLI command. `gitguard`
deliberately ignores its `Result` for the checkout metadata refresh, so the
black-box oracle can prove non-repair and non-recreation but cannot observe the
`Err` value itself. The error-return branches are covered by the
`update_lease_meta_errors_on_missing_lease` and
`update_lease_meta_errors_on_corrupt_meta_without_resetting_it` unit tests in
`src/store.rs`; this integration target does not claim to re-run them.

**Probe.** `arb_oracle_07_metadata_update_never_repairs_corrupt_rows`.

### ARB-ORACLE-08: event limits cannot wrap into an unbounded SQLite `LIMIT`

**Statement.** `arbiter log --limit` must reject values above `i64::MAX` before
the value is cast to SQLite's signed `LIMIT` parameter. A cast wrap would
produce a negative limit, which SQLite treats as unbounded.

**Positive assertion.** Limits `0`, `1`, `2`, and `9223372036854775807`
(`i64::MAX`) are accepted. Limit `0` returns no events; the positive limits
return a bounded result.

**Negative control.** `9223372036854775808` (`i64::MAX + 1`) and
`18446744073709551615` (`u64::MAX` / `usize::MAX` on this host) exit 2 with
`exceeds the maximum` and produce no event output.

**Probe.** `arb_oracle_08_log_limit_rejects_values_above_i64_max`.

### ARB-ORACLE-09: `gitguard` guards mutating verbs and allows reads

**Statement.** A session without the worktree lease may run read-only git
commands. It may not run index or ref mutations while another agent holds the
worktree.

**Positive assertion.** With `holder` owning the worktree lease, `reader` runs
`git status --short` successfully.

**Negative control.** `writer` runs `git add mutate.txt` and exits 3 with a
denial naming `holder`; `git diff --cached --name-only` remains empty. A
subsequent `git commit` also exits 3.

**Probe.** `arb_oracle_09_gitguard_guards_mutations_but_allows_reads`.

### ARB-ORACLE-10: the service idle gate is enforced

**Statement.** A configured idle endpoint reporting in-flight requests blocks
restart until the idle timeout. Only an explicit `--force` skips the idle gate,
and a forced restart still verifies the kickstart and health path.

**Positive assertion.** Against a fake launchctl and a busy metrics endpoint,
`service restart demo` without `--force` fails, writes no kickstart invocation,
and releases the service lease.

**Negative control.** The same busy endpoint with `--force` succeeds, reports
`forced = true`, records the fake `launchctl kickstart -k gui/<uid>/demo`
invocation, and releases the lease.

**Probe.** `arb_oracle_10_service_idle_gate_blocks_busy_and_force_bypasses`.

## Isolation and non-claims

- Every test uses a `tempfile::TempDir` and `--state-dir`; no user lease
  database or production service is touched.
- The service oracle uses `ARBITER_LAUNCHCTL_BIN` to point at a fake launcher
  and a loopback HTTP server for `/metrics` and `/health`.
- The PID oracle uses `ARBITER_PS` to make process-start identity deterministic
  in sandboxes where `/bin/ps` is unavailable.
- The corrupt-class oracle bypasses SQLite's CHECK constraint only for the
  direct corruption write, leaving the shipped schema unchanged.
- The oracle proves the listed CLI and SQLite behaviors on this host. It does
  not prove enforcement against agents that bypass Arbiter, live launchd
  behavior, cross-host coordination, or the internal `Result` value described
  in the ARB-ORACLE-07 scope note.
