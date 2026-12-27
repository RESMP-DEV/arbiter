# Arbiter architecture and plan

## Philosophy

Arbiter exists because several agents already share one machine and one set of mutable resources, but each agent's context ends at its own process. The tool adds the smallest shared contract that prevents lost work: named resources, atomic leases, and a live view of what is actually held.

Priority ordering for every decision: **safety and crash correctness > accurate detection > enforceability > simplicity > feature count.** A claim that can be lost on a crash is worse than no claim. A scan that invents conflicts is worse than no scan.

The design is deliberately daemonless. A local SQLite database in WAL mode, written through `BEGIN IMMEDIATE` transactions, provides cross-process atomicity with less operational surface than a launchd daemon and socket. Every command opens the database for milliseconds; there is no process to keep alive and no state to recover after a reboot.

## Ownership

| Boundary | Owner | Contract |
|---|---|---|
| Conflict algebra | `src/resource.rs` | Canonical keys, modifiers, path overlap, port host/proto overlap, shared/exclusive semantics |
| State | `src/store.rs` | Schema, claims, waits, reaping, audit events; the only writer of lease state |
| Process lifetime | `src/supervisor.rs` | Claim-before-spawn, heartbeat, signal forwarding, release-on-exit |
| Identity | `src/identity.rs` | Environment and ancestry resolution; never requires harness cooperation |
| Git | `src/gitguard.rs` | Operation classification, branch verification, worktree-removal guards, optional shim |
| Observation | `src/scan.rs` | Read-only composition of worktrees, processes, ports, services, locks |
| Service restart | `src/service.rs` | Idle gate, kickstart, new-PID and health checks |
| Surface | `src/cli.rs` | JSON schema, exit codes, command behavior |

## Open choices

| Topic | Current position | Decision gate |
|---|---|---|
| Cross-host leases | Not implemented; leases carry a host name and never conflict across hosts | A real multi-host workflow where two machines write the same shared checkout or service |
| Kernel enforcement | Not implemented; claims are enforced at wrappers and git, otherwise advisory | A measured case where an unwrapped agent repeatedly ignores scan findings, plus a distribution-safe mechanism |
| Git shim default | Opt-in | A week of shim use on this machine with no unexpected git breakage |
| Session root attribution | Nearest harness process, with ccr-worker ancestors grouping their codex child | A harness whose process tree breaks the nearest-root assumption |
| Watch/notification mode | Not implemented; `scan --check` is one-shot | A workflow that needs sub-minute awareness rather than a preflight check |
| Launchd integration tests | Fake launcher plus local HTTP server | A disposable launchd job that can be restarted in tests without disturbing user services |

## Contracts to preserve

1. **One writer, atomic claims.** All lease mutations go through `Store` and a single SQLite transaction. No JSON sidecar state.
2. **Dead-holder reaping is mandatory.** Every transaction reaps leases whose holder PID is gone and waiters whose deadline passed.
3. **Claims never repair or displace.** Detection may recommend removing a stale lock; it must not remove one. A claim never deletes or shortens a holder's lease, whatever its class.
4. **Worktree claims are exact.** `worktree:<path>` covers only that path. Path claims still cover descendants.
5. **Sessions do not hold refs.** Refs are claimed for the duration of a ref-mutating command, avoiding shared-to-exclusive upgrades.
6. **Commit verifies branch.** A branch change after claim is a conflict, not a warning.
7. **Exit codes are stable.** 3 means conflict or guard denial; scripts depend on it.
8. **JSON is a public surface.** Field renames require a schema version bump.
9. **No network.** The tool does not listen on a socket.
10. **Class is precedence, not eviction.** `resident` and `opportunistic` order admission and protection only. No class ever authorises removing, shortening, or displacing a holder; the no-eviction invariant is checked inside `Store::try_claim`.

## Deadlock resistance

Nothing here is an up-front anti-deadlock design. Every mechanism below exists because a specific, dated failure was observed on this machine: the wrong-branch commit produced branch verification (contract 6), the restart that dropped in-flight worker requests produced the idle-gated service protocol, the commandeered worktree produced exact worktree claims (contract 4). Coordination tooling that holds up past ten to twenty concurrent agents does so by closing the ways coordination itself fails, and each way has a name:

- **No coordinator process.** Lease state is a SQLite database in WAL mode; every command opens it for one `BEGIN IMMEDIATE` transaction and exits. A crashed agent leaves rows, not a dead server that everyone else blocks on, and recovery is the next transaction's reaper rather than a human restarting a service.
- **Dead holders cannot pin resources.** Leases carry holder PID and process start time, and every transaction reaps leases whose holder is gone (contract 2); TTL bounds the rest. The classic fleet failure — a crashed agent holds the lease everyone else waits on — terminates in bounded time with no operator action.
- **No upgrade deadlocks.** Sessions never hold a long-lived shared refs lease that later needs upgrading to exclusive; ref mutation is claimed for exactly the duration of the mutating command (contract 5). The shared-to-exclusive upgrade cycle, a standard reader-writer deadlock, cannot form.
- **No barging.** Waiters are ordered by class rank (`resident` before `normal` before `opportunistic`), then FIFO within a class. A released lease goes to the highest-ranked longest waiter, so sustained contention degrades to queueing instead of livelock. A zero-wait claim may still barge an equal-rank waiter, but never a higher-ranked one.
- **Granularity matches contention.** Worktree claims are exact to the checkout, so agents on one repository contend only when they truly share a checkout; sibling worktrees never serialize behind a repo-global lock.
- **The tool cannot wedge the machine.** Detection is read-only and claims never delete locks, kill processes, or remove worktrees (contract 3). The coordinator has no action that can deadlock the resources it coordinates.
- **No circular wait across concerns.** The ccr-rust router owns model admission; Arbiter owns machine resources. Neither holds one while waiting on the other, and neither embeds the other's state.

Honest scope: these are design properties, exercised by the suite (cross-process conflict, queue acquisition after release, dead-holder reaping) and consistent with one live probe (ten concurrent ZCode sessions, 101 listening sockets). No dedicated large-N soak test exists; in practice the concurrency ceilings on this machine come from launcher policy (twelve CCR workers) and machine resources, not lease coordination. Coordination is machine-local; cross-host remains an open choice above.

## Work log

### 2026-10-23: research and v1

**Objective.** Determine whether local agent collisions are a real, recurring failure mode and build a machine-wide coordination primitive.

**Evidence gathered.**

- Scanned `~/.codex/sessions` and `~/.claude/projects` with a schema-aware extractor that skips instruction attachments. Signature counts: 146 git `index.lock` mentions across 85 files, 120 port-bind failures across 54 files, 115 SQLite-busy errors across 17 files, 180 cargo build-lock waits across 80 files, 106 stale/orphan lock mentions across 64 files, 16 file-busy errors.
- The lock counts are an upper bound: many `index.lock` matches are sandbox `Operation not permitted` failures, not peer contention. Port and SQLite matches are dominated by real repeated failures.
- Memory and receipts add specific incidents: a wrong-branch commit after a concurrent branch flip (2026-09-25), a task worktree commandeered and swept (2026-10-18), a CCR restart that dropped three in-flight worker requests (2026-10-18), launchd transient bind races, a shared Codex skills cache rewrite race, and browser profile locks.
- Live probe: 101 listening sockets, seven CCR listeners, ten ZCode sessions, multiple worktrees across `lapis` and `AlphaHENG`.

**Design selected.** Daemonless SQLite lease store; resources for path, worktree, refs, port, service, cache, device, name, and pool; FIFO waiters; PID+start identity; `arbiter run` supervisor; `arbiter git` guard; `arbiter scan`; launchd restart protocol; optional git shim.

**Implementation and verification.** See `evidence/2026-10-23-build.md`. The suite covers conflict algebra, shared/exclusive modes, pools, cross-process conflict, queue acquisition after release, dead-holder reaping, environment injection, exit-code propagation, git guard denial and branch verification, clean guards, shared-worktree detection, service dry-run, config generation, and shim lifecycle.

**Non-claims.** The suite does not prove live launchd restarts, does not prove enforcement against agents that bypass all Arbiter entry points, and does not validate cross-host behavior.

### 2026-10-24: launchd service-target repair

**Objective.** Keep the cataloged CCR restart path safe and operational while
activating a new fallback route.

**Defect.** `process::launchctl_kickstart` passed `gui/<uid>` and the label as
two arguments. macOS `launchctl` requires one service target,
`gui/<uid>/<label>`, so every real guarded restart failed with launchctl usage
exit 64. No listener was restarted by those failed attempts. The prior fake
launcher test only checked exit behavior and did not inspect the invocation.

**Repair.** The process boundary now passes one combined service target, and the
service-restart test records and asserts the exact fake `launchctl` arguments.
The resulting release binary was installed locally before four real CCR
listeners were restarted. Each restart observed zero active requests, replaced
its PID, passed `/health`, and released the service claim.

**Non-claims.** This is still a fake-launcher unit test plus live launchd
activation evidence, not a disposable launchd integration test. The fix does not
change lease semantics, idle polling, health verification, or launchd behavior
on non-macOS systems.

The durable evidence is
`evidence/2026-10-24-launchd-service-target.md`.

### 2026-10-25: public publication and fleet-scale wiring

**Objective.** Publish the repository as the public artifact for this
machine's anti-collision wiring and make the story self-contained: why the
tool exists, what it closes, and where the boundary scripts live.

**Changes.** Vendored `ccr-worker-lease` and `ccr-service-restart` into
`contrib/toolbelt/` (pinned to toolbelt `3f9e57a`); added the "Deadlock
resistance" section naming each coordination-failure class and its
originating incident; added README framing for the evidence-first loop
(observed failure, smallest customized repair, receipt). Visibility flipped
to public after a history credential scan and a confidentiality-terminology
grep came back clean.

**Verification.** `just check` passed in a dedicated worktree (receipt
`build/reports/local/receipt.json`); push fast-forwarded `main` to `5150673`
through `arbiter git`; unauthenticated repo page, raw README, and API
visibility checks returned 200/200/public-MIT; repo-level Actions confirmed
disabled. Durable evidence: `evidence/2026-10-25-publication.md`.

**Non-claims.** Design properties, not a large-N soak test; cross-host
coordination remains an open choice; vendored copies are pinned snapshots,
not a sync.

### 2026-10-25: proper-repo polish

**Objective.** Make the public repository self-serve for the
fleet-coordination use case: a reproducible wiki, an operational playbook,
the standard guides, and a first release.

**Changes.** `scripts/sync_wiki.py` (with colocated unittest coverage)
publishes the GitHub wiki as a generated view of the canonical docs;
`docs/fleet-playbook.md` was curated from a Qoder-lane DeepSeek-Flash draft
and verified claim-by-claim against the canonical sources;
`CONTRIBUTING.md` and `SECURITY.md` carry procedure and threat model;
README gained badges, uninstall guidance, and a wiki pointer. Repository
gained `has_wiki=true`, ten topics, and release `v0.1.0` with an
aarch64-apple-darwin asset and checksum.

**Verification.** `just check` passed including the new sync-wiki tests;
pushes fast-forwarded `main` through `arbiter git`; the unauthenticated repo
page renders topics, the release, and the README additions. Durable
evidence: `evidence/2026-10-25-proper-repo-polish.md`.

**Blocker.** GitHub provisions the wiki git repository only on the first
web-UI page creation; no API or push path exists. The one-click bootstrap is
documented in the evidence file, after which `scripts/sync_wiki.py` owns all
wiki content.

**Non-claims.** No wiki pages are live yet; the release asset is unsigned
and not a reproducible-build claim; the polish audit's remaining items
(sample outputs, doctor documentation, Linux service restarts, upgrade
guidance) are accepted gaps.

### 2026-11-30: lease classes and the no-eviction invariant

**Objective.** Make resident protection representable and explicit without
turning Arbiter into a preemption tool. Classes are protection and admission
precedence only; no class ever evicts a holder, and existing claims keep
today's behaviour by defaulting to `normal`.

**Changes.** `LeaseClass` (`resident` > `normal` > `opportunistic`) is stored
on every lease and waiter and carried by `claim`, `run`, `status`, `check`,
`release`, and JSON schema v2. Migration is feature-detected by column and
CHECK presence, not by `PRAGMA user_version`, because an old binary rewrites
that marker to 1; a current database opens read-only without writing. Waiter
admission is class-aware with FIFO inside a class, queued opportunistic
waiters are superseded by a resident or normal demand, and a zero-wait claim
is refused with `waiter_precedence` when it would barge a higher-ranked
waiter. An opportunistic holder's `renew` is refused with `yielded` while a
resident or normal waiter is queued for the same resource. `release --force`
and `release --mine` skip resident leases unless `--include-resident` is
passed. The reaper keeps a resident lease with a live bound holder past its
TTL; a resident lease with no bound PID still expires. `arbiter run --class
resident` fails closed when the child PID cannot be attached, and the
heartbeat retries renewal instead of stopping on the first error.

**No-eviction invariant.** For any resident lease `L` and any claim `R`,
executing `R` never transitions `L` to released and never shortens
`L.expires_at`. `Store::try_claim` snapshots every holder after the reaper,
inserts the new group, and verifies the snapshot is intact in the same
transaction. Waiter supersession deletes waiter rows only. The remaining
class-independent loss paths are liveness/expiry reaping, explicit operator
`--force --include-resident`, and an old pre-v2 binary's `release --all
--force`; the last is a deployment-ordering hazard, not a claim path.

**Verification.** `cargo test` passes 31 unit tests and 36 of 38 integration
tests; the two failures (`git_clean_refuses_a_live_agent_in_the_worktree`,
`scan_detects_two_live_sessions_in_one_worktree`) are pre-existing sandbox
failures on untouched HEAD because `/bin/ps` is setuid and process-table
enumeration is denied. `cargo fmt --check` and `cargo clippy --all-targets
-- -D warnings` pass. New tests cover no-eviction, shared coexistence,
waiter supersession and ordering, zero-wait precedence, opportunistic yield,
resident TTL protection, opportunistic expiry, release gating, class
validation, JSON v2, resident `run` PID binding, and v1 migration.

**Non-claims.** The suite does not prove behaviour against agents that bypass
Arbiter, cross-host precedence, or live launchd restarts. A resident manual
claim with `pid = NULL` still expires at its TTL; only `--pid` or `arbiter
run` binds liveness. A resident launchd service that holds no `service:`
claim can still be restarted by the service protocol, which is outside the
claim path. `just check` cannot exit 0 in this sandbox for the two
process-table tests above.

### 2026-12-07: first-class --force for service restart

`arbiter service restart` had no way past the idle gate: a listener that never
reached `ccr_active_requests == 0` (for example a long-lived agent session
holding a request) could not be restarted at all, which blocked deploying a
router fix until the session went idle. Added `--force`, which skips only the
idle poll and kickstarts immediately. It deliberately keeps everything that
makes a restart verifiable: the `service:`/port claim still serializes
concurrent restarts, the new-PID check still runs, and `/health` is still
verified before the claim is released, so a forced restart still proves the
service came back on a new process. The `RestartReport` gains a `forced` field
and the human output appends `, forced`. Coverage: a unit test on the
`idle_gate_applies` predicate, an integration test that forces past a busy
idle gate (`after_pid` replaced, `forced: true`, lease released), and a
negative control proving the same busy gate times out and never kickstarts
without `--force`. The rule from `docs/integrations.md` still holds: `--force`
is the deliberate escape hatch for a deploy window where the idle gate never
opens, not a substitute for the graceful path.

### 2026-12-26: network/port collision hardening, service-port auto-watch, and coverage expansion

Hardened port and service collision detection and expanded unit and behavioral
oracle coverage across the codebase:

- **Service-port auto-watch (`src/scan.rs`):** `arbiter scan` now unions all
  ports configured under `[services.*].port` into the watched port set alongside
  `[scan].known_ports` and repo `[resources].ports`, so services like
  `com.kearm.tetra-vllm-tunnel` (`18317`) are monitored even if omitted from
  `known_ports`. `examples/this-machine.toml` now includes `18317` and the
  `com.kearm.tetra-vllm-tunnel` service entry.
- **IPv4/IPv6/wildcard normalization (`src/resource.rs`, `src/scan.rs`, `src/process.rs`, `src/service.rs`):**
  Canonicalized unspecified IPv4/IPv6 (`0.0.0.0`, `::`, `0:0:0:0:0:0:0:0`, `[::]`)
  to wildcard `"*"`, unified loopback equivalence in scan overlap checks,
  bracketed IPv6 `Host` headers in `http_get`, and rejected Prometheus metrics
  with missing numeric values instead of treating them as idle.
- **Git global-option scoping (`src/gitguard.rs`):** Scoped global options
  (`-C`, `--git-dir`, `-c`) before subcommand classification and worktree
  remove-target detection so global option values cannot misclassify commands.
- **Network and fast-burst behavioral oracles (`tests/oracle_arbiter.rs`):**
  Added `arb_oracle_11` through `arb_oracle_15` covering wildcard vs loopback
  port exclusivity, live loopback listener scanning, health-only tunnel service
  restarts (no `idle_url`), HTTP 500 / malformed JSON / busy JSON idle gates,
  and 16-worker concurrent contention + `1s` short-TTL reclaim bursts.
- **Unit test expansion:** Added 119 unit tests across `scan.rs`, `identity.rs`,
  `util.rs`, `error.rs`, `config.rs`, `resource.rs`, `process.rs`, `service.rs`,
  `supervisor.rs`, and `gitguard.rs` (59 -> 178 unit tests; 117 -> 241 total
  Rust tests; `cargo llvm-cov` line coverage rose from 77.06% to ~89.2%).

**Non-claims.** Network oracles bind loopback `127.0.0.1:0` with fake
`ARBITER_LAUNCHCTL_BIN` / `ARBITER_PS` fixtures and do not touch live launchd
services or the remote Tetra host. Arbiter remains machine-local and daemonless;
cross-host Tetra coordination still relies on `tetra-guard` on Tetra plus local
`device:` and tunnel-service leases on the M4.

## Next gates

- Install the release binary and host config; run `arbiter scan` against the real worktrees and services for one week.
- Decide on the git shim after a week of opt-in use.
- Add a watch mode only if preflight checks miss a real collision.
