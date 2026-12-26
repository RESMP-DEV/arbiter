use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::process;
use crate::resource::{Kind, Mode, Resource};
use crate::util;

/// Lease schema version written by this binary.
pub const SCHEMA_VERSION: u32 = 2;

/// Protection and admission precedence for a claim group.
///
/// A class never authorises displacing a holder. `resident` leases are
/// protected from class-based loss paths and wait ahead of other classes;
/// `opportunistic` leases are best-effort and yield their renewal to a
/// higher-precedence waiter. Rank order is `resident < normal <
/// opportunistic` (lower value waits first).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaseClass {
    Resident,
    #[default]
    Normal,
    Opportunistic,
}

impl LeaseClass {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "resident" => Some(Self::Resident),
            "normal" => Some(Self::Normal),
            "opportunistic" => Some(Self::Opportunistic),
            _ => None,
        }
    }

    /// Strict parse for persisted rows. A corrupt or unknown class is an
    /// error instead of silently downgrading resident protection to normal.
    pub fn parse_strict(raw: &str) -> Result<Self> {
        Self::parse(raw).ok_or_else(|| {
            Error::Failed(format!(
                "corrupt lease class {raw:?}; expected resident, normal, or opportunistic"
            ))
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resident => "resident",
            Self::Normal => "normal",
            Self::Opportunistic => "opportunistic",
        }
    }

    /// Lower rank waits first and wins admission over higher ranks.
    pub fn rank(self) -> u8 {
        match self {
            Self::Resident => 0,
            Self::Normal => 1,
            Self::Opportunistic => 2,
        }
    }

    /// Code-level default TTL. Config keys for class defaults are a later
    /// decision because `Config` rejects unknown fields.
    pub fn default_ttl(self) -> Duration {
        match self {
            Self::Resident => Duration::from_secs(24 * 60 * 60),
            Self::Normal => Duration::from_secs(30 * 60),
            Self::Opportunistic => Duration::from_secs(5 * 60),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    pub group_id: String,
    pub agent: String,
    pub kind: Kind,
    pub key: String,
    pub display: String,
    pub mode: Mode,
    #[serde(default)]
    pub class: LeaseClass,
    pub exact: bool,
    pub host: Option<String>,
    pub proto: Option<String>,
    pub meta: serde_json::Value,
    pub pid: Option<u32>,
    pub pid_start: Option<String>,
    pub host_name: String,
    pub created_at: f64,
    pub heartbeat_at: f64,
    pub expires_at: f64,
}

impl Lease {
    pub fn resource(&self) -> Resource {
        Resource {
            kind: self.kind,
            key: self.key.clone(),
            display: self.display.clone(),
            mode: self.mode,
            exact: self.exact,
            host: self.host.clone(),
            proto: self.proto.clone(),
            meta: self.meta.clone(),
        }
    }

    pub fn remaining(&self, now: f64) -> f64 {
        (self.expires_at - now).max(0.0)
    }

    pub fn holder(&self) -> String {
        match (self.pid, self.pid_start.as_deref()) {
            (Some(pid), Some(_)) => format!("{} (pid {pid})", self.agent),
            _ => self.agent.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Waiter {
    pub id: String,
    pub agent: String,
    pub resources: Vec<Resource>,
    #[serde(default)]
    pub class: LeaseClass,
    pub requested_at: f64,
    pub expires_at: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Conflict {
    pub requested: Resource,
    pub holder: Option<Lease>,
    pub reason: String,
}

impl Conflict {
    pub fn describe(&self) -> String {
        match &self.holder {
            Some(lease) => format!(
                "{} is held by {} for {} (expires in {}, reason: {})",
                self.requested,
                lease.holder(),
                util::format_duration(Duration::from_secs(
                    (now() - lease.created_at).max(0.0).round() as u64
                )),
                util::format_duration(Duration::from_secs(
                    (lease.expires_at - now()).max(0.0).round() as u64
                )),
                lease_reason(lease),
            ),
            None => format!("{}: {}", self.requested, self.reason),
        }
    }
}

fn lease_reason(lease: &Lease) -> String {
    lease
        .meta
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("-")
        .to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub ts: f64,
    pub kind: String,
    pub agent: Option<String>,
    pub lease_id: Option<String>,
    pub resources: Option<String>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ClaimRequest {
    pub agent: String,
    pub resources: Vec<Resource>,
    pub class: LeaseClass,
    pub ttl: Duration,
    pub wait: Duration,
    pub reason: String,
    pub pid: Option<(u32, String)>,
    pub agent_pid: Option<(u32, String)>,
    pub command: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ClaimResult {
    pub group_id: String,
    pub leases: Vec<Lease>,
    pub waited: Duration,
}

pub struct Store {
    conn: Connection,
    config: Config,
    host: String,
    path: PathBuf,
}

impl Store {
    pub fn open(config: Config) -> Result<Self> {
        let dir = util::state_dir()?;
        fs::create_dir_all(&dir)?;
        set_private_dir(&dir);
        let path = dir.join("state.sqlite3");
        let mut last_error = None;
        for attempt in 0..10 {
            match Connection::open(&path) {
                Ok(conn) => {
                    let setup = (|| -> Result<()> {
                        conn.busy_timeout(Duration::from_secs(5))?;
                        conn.query_row("PRAGMA journal_mode=WAL", [], |row| {
                            row.get::<_, String>(0)
                        })?;
                        conn.pragma_update(None, "synchronous", "NORMAL")?;
                        conn.pragma_update(None, "foreign_keys", "ON")?;
                        Ok(())
                    })();
                    match setup {
                        Ok(()) => {
                            let store = Self {
                                conn,
                                config,
                                host: util::hostname(),
                                path,
                            };
                            store.migrate()?;
                            set_private_file(&store.path);
                            return Ok(store);
                        }
                        Err(err) => last_error = Some(err),
                    }
                }
                Err(err) => last_error = Some(Error::Db(err)),
            }
            // Two processes initializing a fresh WAL database can race the
            // journal-mode switch; retry briefly instead of failing the claim.
            if attempt < 9 {
                thread::sleep(Duration::from_millis(50 + attempt * 25));
            }
        }
        Err(last_error.unwrap_or_else(|| Error::Failed("could not open lease database".into())))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn migrate(&self) -> Result<()> {
        migrate_conn(&self.conn)
    }

    pub fn claim(&self, request: ClaimRequest) -> Result<ClaimResult> {
        if request.resources.is_empty() {
            return Err(Error::Usage("no resources to claim".into()));
        }
        let started = Instant::now();
        let deadline = started + request.wait;
        let waiter_id = if request.wait > Duration::ZERO {
            Some(retry_busy(deadline, &self.conn, || {
                self.insert_waiter(&request)
            })?)
        } else {
            None
        };

        loop {
            let outcome = retry_busy(deadline, &self.conn, || {
                self.try_claim(&request, waiter_id.as_deref())
            })?;
            match outcome {
                TryClaim::Acquired(mut result) => {
                    // A late acquisition is a timeout, not a success: the
                    // waiter's budget is exhausted even though SQLite finally
                    // admitted the transaction. Undo the lease so the caller
                    // does not keep a claim it did not wait long enough for.
                    if waiter_id.is_some() && Instant::now() >= deadline {
                        let _ = self.release(&result.group_id, &request.agent, true, true);
                        let _ = self.delete_waiter(waiter_id.as_deref().unwrap_or_default());
                        return Err(Error::Timeout(format!(
                            "timed out after {} waiting for {}: acquisition completed after the deadline",
                            util::format_duration(request.wait),
                            request
                                .resources
                                .iter()
                                .map(|r| r.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )));
                    }
                    if waiter_id.is_some() {
                        result.waited = started.elapsed();
                    }
                    return Ok(result);
                }
                TryClaim::Blocked {
                    conflicts,
                    earlier_waiter,
                    precedence,
                    superseded,
                } => {
                    if superseded {
                        if let Some(id) = &waiter_id {
                            if let Some(class) = self.superseded_by(id) {
                                return Err(Error::Superseded(format!(
                                    "waiter {id} was superseded by a higher-precedence {class} waiter"
                                )));
                            }
                        }
                        // The row vanished without a supersession event; fall
                        // through so the deadline check reports a timeout.
                    }
                    if request.wait == Duration::ZERO {
                        if let Some(id) = &waiter_id {
                            let _ = self.delete_waiter(id);
                        }
                        if precedence {
                            return Err(Error::WaiterPrecedence(format!(
                                "{} would barge a higher-precedence waiter",
                                request
                                    .resources
                                    .iter()
                                    .map(|r| r.to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )));
                        }
                        return Err(Error::Conflict(format_conflicts(&conflicts)));
                    }
                    if earlier_waiter {
                        // Another waiter is ahead of us; do not barge.
                    }
                    if Instant::now() >= deadline {
                        if let Some(id) = &waiter_id {
                            let _ = self.delete_waiter(id);
                        }
                        return Err(Error::Timeout(format!(
                            "timed out after {} waiting for {}: {}",
                            util::format_duration(request.wait),
                            request
                                .resources
                                .iter()
                                .map(|r| r.to_string())
                                .collect::<Vec<_>>()
                                .join(", "),
                            format_conflicts(&conflicts)
                        )));
                    }
                    let jitter = (now() * 1000.0) as u64 % 40;
                    thread::sleep(Duration::from_millis(210 + jitter));
                }
            }
        }
    }

    fn insert_waiter(&self, request: &ClaimRequest) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.reap(&tx)?;
        let requested_at = now();
        let expires_at = requested_at + request.wait.as_secs_f64() + 5.0;
        let resources = serde_json::to_string(&request.resources)?;
        let (pid, pid_start) = match &request.pid {
            Some((pid, start)) => (Some(*pid), Some(start.clone())),
            None => (None, None),
        };
        tx.execute(
            "INSERT INTO waiters (id, agent, resources, host_name, pid, pid_start, requested_at, expires_at, class)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![id, request.agent, resources, self.host, pid, pid_start, requested_at, expires_at, request.class.as_str()],
        )?;
        self.log_event_tx(
            &tx,
            "claim.queued",
            Some(&request.agent),
            None,
            Some(&request.resources),
            Some(&serde_json::json!({
                "waiter": id,
                "wait": request.wait.as_secs_f64(),
                "class": request.class.as_str(),
            })),
        )?;
        tx.commit()?;
        Ok(id)
    }

    fn delete_waiter(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM waiters WHERE id = ?1", params![id])?;
        Ok(())
    }

    fn try_claim(&self, request: &ClaimRequest, waiter_id: Option<&str>) -> Result<TryClaim> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.reap(&tx)?;
        let leases = self.active_tx(&tx)?;
        let now = now();

        // A superseded waiter's row is gone; never let it acquire by racing a
        // free resource. This is waiter-only: no lease row is ever deleted.
        let superseded = match waiter_id {
            Some(id) => !self.waiter_exists_tx(&tx, id)?,
            None => false,
        };
        if superseded {
            tx.commit()?;
            return Ok(TryClaim::Blocked {
                conflicts: Vec::new(),
                earlier_waiter: true,
                precedence: false,
                superseded: true,
            });
        }

        // A higher-precedence demand removes queued opportunistic waiters.
        // This deletes waiter rows only; the no-eviction invariant for lease
        // holders is unaffected.
        self.supersede_lower_waiters(&tx, &request.resources, request.class, &request.agent)?;

        let precedence =
            self.waiter_precedence(&tx, waiter_id, &request.resources, request.class, now)?;
        let earlier_waiter = waiter_id.is_some() && !matches!(precedence, WaiterPrecedence::None);
        let precedence = matches!(precedence, WaiterPrecedence::HigherRank);

        let mut conflicts = Vec::new();
        if !earlier_waiter {
            for resource in &request.resources {
                if resource.kind != Kind::Pool {
                    for lease in &leases {
                        if resource.conflicts_with(&lease.resource(), self.case_insensitive()) {
                            conflicts.push(Conflict {
                                requested: resource.clone(),
                                holder: Some(lease.clone()),
                                reason: "conflict".into(),
                            });
                        }
                    }
                }
                if resource.kind == Kind::Pool {
                    let held = leases
                        .iter()
                        .filter(|l| l.kind == Kind::Pool && l.key == resource.key)
                        .count();
                    let capacity = self.config.pool_capacity(&resource.key);
                    if held >= capacity {
                        conflicts.push(Conflict {
                            requested: resource.clone(),
                            holder: None,
                            reason: format!(
                                "pool is full: {held}/{capacity} slots held; active holders: {}",
                                leases
                                    .iter()
                                    .filter(|l| l.kind == Kind::Pool && l.key == resource.key)
                                    .map(|l| l.holder())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        });
                    }
                }
            }
        }

        if !conflicts.is_empty() || earlier_waiter || precedence {
            // Persist the reaper's work and any waiter supersession before
            // reporting the block; otherwise the transaction rolls back.
            tx.commit()?;
            return Ok(TryClaim::Blocked {
                conflicts,
                earlier_waiter,
                precedence,
                superseded: false,
            });
        }

        // No-eviction invariant (N): a claim never deletes or shortens a
        // holder. Snapshot every holder after the reaper ran, insert, then
        // prove the snapshot is intact inside the same transaction.
        let holders_before: Vec<(String, LeaseClass, f64)> = leases
            .iter()
            .map(|lease| (lease.id.clone(), lease.class, lease.expires_at))
            .collect();

        let group_id = Uuid::new_v4().to_string();
        let mut inserted = Vec::new();
        for resource in &request.resources {
            let id = Uuid::new_v4().to_string();
            let mut meta = resource.meta.clone();
            if let Some(object) = meta.as_object_mut() {
                object.insert(
                    "reason".into(),
                    serde_json::Value::String(request.reason.clone()),
                );
                if let Some((agent_pid, agent_start)) = &request.agent_pid {
                    object.insert("agent_pid".into(), serde_json::json!(agent_pid));
                    object.insert(
                        "agent_start".into(),
                        serde_json::Value::String(agent_start.clone()),
                    );
                }
                if let Some(command) = &request.command {
                    object.insert("command".into(), serde_json::Value::String(command.clone()));
                }
            }
            let (pid, pid_start) = match &request.pid {
                Some((pid, start)) => (Some(*pid), Some(start.clone())),
                None => (None, None),
            };
            tx.execute(
                "INSERT INTO leases (id, group_id, agent, kind, key, display, mode, exact, host, proto, meta, pid, pid_start, host_name, created_at, heartbeat_at, expires_at, class)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15, ?16, ?17)",
                params![
                    id,
                    group_id,
                    request.agent,
                    resource.kind.as_str(),
                    resource.key,
                    resource.display,
                    resource.mode.as_str(),
                    resource.exact as i64,
                    resource.host,
                    resource.proto,
                    serde_json::to_string(&meta)?,
                    pid,
                    pid_start,
                    self.host,
                    now,
                    now + request.ttl.as_secs_f64(),
                    request.class.as_str(),
                ],
            )?;
            inserted.push(Lease {
                id,
                group_id: group_id.clone(),
                agent: request.agent.clone(),
                kind: resource.kind,
                key: resource.key.clone(),
                display: resource.display.clone(),
                mode: resource.mode,
                class: request.class,
                exact: resource.exact,
                host: resource.host.clone(),
                proto: resource.proto.clone(),
                meta,
                pid,
                pid_start,
                host_name: self.host.clone(),
                created_at: now,
                heartbeat_at: now,
                expires_at: now + request.ttl.as_secs_f64(),
            });
        }
        let holders_after = self.active_tx(&tx)?;
        for (id, class, expires_at) in &holders_before {
            let intact = holders_after.iter().any(|lease| {
                lease.id == *id && lease.class == *class && lease.expires_at == *expires_at
            });
            if !intact {
                return Err(Error::Failed(format!(
                    "no-eviction invariant violated: holder {id} changed while claiming"
                )));
            }
        }
        if let Some(id) = waiter_id {
            tx.execute("DELETE FROM waiters WHERE id = ?1", params![id])?;
        }
        self.log_event_tx(
            &tx,
            "claim.acquired",
            Some(&request.agent),
            Some(&group_id),
            Some(&request.resources),
            Some(&serde_json::json!({
                "reason": request.reason,
                "ttl": request.ttl.as_secs_f64(),
                "pid": request.pid.as_ref().map(|(pid, _)| *pid),
                "class": request.class.as_str(),
            })),
        )?;
        tx.commit()?;
        Ok(TryClaim::Acquired(ClaimResult {
            group_id,
            leases: inserted,
            waited: Duration::ZERO,
        }))
    }

    /// Class-aware admission precedence. A queued waiter blocks this request
    /// when it has a better class rank, or the same rank and an earlier
    /// request time. A zero-wait claim (`waiter_id == None`) ignores
    /// same-rank waiters, preserving today's barging behaviour, but is still
    /// blocked by a strictly higher-precedence waiter (P-6).
    fn waiter_precedence(
        &self,
        tx: &Transaction,
        waiter_id: Option<&str>,
        resources: &[Resource],
        class: LeaseClass,
        now: f64,
    ) -> Result<WaiterPrecedence> {
        let (my_requested_at, my_id) = match waiter_id {
            Some(id) => {
                let row: Option<(f64, String)> = tx
                    .query_row(
                        "SELECT requested_at, id FROM waiters WHERE id = ?1",
                        params![id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let Some(pair) = row else {
                    return Ok(WaiterPrecedence::None);
                };
                pair
            }
            None => (f64::INFINITY, String::new()),
        };

        let mut stmt = tx.prepare(
            "SELECT id, resources, requested_at, pid, pid_start, class
             FROM waiters
             WHERE host_name = ?1 AND expires_at > ?2",
        )?;
        let rows = stmt.query_map(params![self.host, now], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, Option<u32>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        let mut result = WaiterPrecedence::None;
        for row in rows {
            let (id, resources_raw, requested_at, pid, pid_start, class_raw) = row?;
            if Some(id.as_str()) == waiter_id {
                continue;
            }
            let alive = match pid {
                Some(pid) => process::is_alive(pid, pid_start.as_deref()),
                None => true,
            };
            if !alive {
                continue;
            }
            // Compare resources before parsing the class: a corrupt waiter
            // that does not overlap this request must not abort the claim.
            let Ok(other) = serde_json::from_str::<Vec<Resource>>(&resources_raw) else {
                continue;
            };
            if !resources.iter().any(|a| {
                other
                    .iter()
                    .any(|b| a.conflicts_with(b, self.case_insensitive()))
            }) {
                continue;
            }
            let other_class = LeaseClass::parse_strict(&class_raw)
                .map_err(|err| Error::Failed(format!("waiter {id}: {err}")))?;
            let higher = other_class.rank() < class.rank();
            let same_rank_earlier = waiter_id.is_some()
                && other_class.rank() == class.rank()
                && (requested_at, id.clone()) < (my_requested_at, my_id.clone());
            if !higher && !same_rank_earlier {
                continue;
            }
            result = if higher {
                WaiterPrecedence::HigherRank
            } else if result == WaiterPrecedence::None {
                WaiterPrecedence::SameRankEarlier
            } else {
                result
            };
            if result == WaiterPrecedence::HigherRank {
                break;
            }
        }
        Ok(result)
    }

    /// P-2 supersession: a higher-precedence demand deletes queued
    /// opportunistic waiters for the same resources. Only waiter rows are
    /// removed; lease holders are never touched.
    fn supersede_lower_waiters(
        &self,
        tx: &Transaction,
        resources: &[Resource],
        class: LeaseClass,
        agent: &str,
    ) -> Result<()> {
        if class == LeaseClass::Opportunistic {
            return Ok(());
        }
        let mut stmt =
            tx.prepare("SELECT id, agent, resources, class FROM waiters WHERE host_name = ?1")?;
        let rows = stmt.query_map(params![self.host], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut doomed = Vec::new();
        for row in rows {
            let (id, other_agent, resources_raw, class_raw) = row?;
            // Only waiters that actually conflict with this demand are
            // candidates, so compare resources before strict class parsing.
            let Ok(other) = serde_json::from_str::<Vec<Resource>>(&resources_raw) else {
                continue;
            };
            if !resources.iter().any(|a| {
                other
                    .iter()
                    .any(|b| a.conflicts_with(b, self.case_insensitive()))
            }) {
                continue;
            }
            let other_class = LeaseClass::parse_strict(&class_raw)
                .map_err(|err| Error::Failed(format!("waiter {id}: {err}")))?;
            // Only opportunistic waiters yield. Normal and resident waiters
            // are never superseded, whatever the demanding class is.
            if other_class != LeaseClass::Opportunistic {
                continue;
            }
            doomed.push((id, other_agent));
        }
        drop(stmt);
        for (id, other_agent) in doomed {
            tx.execute("DELETE FROM waiters WHERE id = ?1", params![id])?;
            self.log_event_tx(
                tx,
                "waiter.superseded",
                Some(&other_agent),
                None,
                Some(resources),
                Some(&serde_json::json!({
                    "waiter": id,
                    "superseded_by": class.as_str(),
                    "by": agent,
                })),
            )?;
        }
        Ok(())
    }

    fn waiter_exists_tx(&self, tx: &Transaction, id: &str) -> Result<bool> {
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM waiters WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    fn superseded_by(&self, id: &str) -> Option<String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT detail FROM events WHERE kind = 'waiter.superseded'
                 ORDER BY id DESC LIMIT 50",
            )
            .ok()?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).ok()?;
        for row in rows.flatten() {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&row) else {
                continue;
            };
            if value.get("waiter").and_then(|v| v.as_str()) == Some(id) {
                return value
                    .get("superseded_by")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
            }
        }
        None
    }

    fn case_insensitive(&self) -> bool {
        self.config.paths.is_case_insensitive()
    }

    fn reap(&self, tx: &Transaction) -> Result<()> {
        let now = now();
        let mut stmt = tx.prepare(
            "SELECT id, group_id, agent, display, pid, pid_start, expires_at, class FROM leases",
        )?;
        let mut rows = stmt.query([])?;
        let mut candidates = Vec::new();
        while let Some(row) = rows.next()? {
            candidates.push((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<u32>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, f64>(6)?,
                row.get::<_, String>(7)?,
            ));
        }
        drop(rows);
        drop(stmt);
        let mut expired = Vec::new();
        for (id, group_id, agent, display, pid, pid_start, expires_at, class_raw) in candidates {
            let holder_alive = match pid {
                Some(pid) => process::is_alive(pid, pid_start.as_deref()),
                None => false,
            };
            let dead = pid.is_some() && !holder_alive;
            if dead {
                // Holder death permits removal for every class, including a
                // corrupt one. Reap before class parsing so a bad row cannot
                // block progress forever; the raw value stays in the audit
                // event.
                expired.push((id, group_id, agent, display, true, class_raw));
                continue;
            }
            // Fail closed for live holders: a corrupt class must not
            // downgrade resident protection through the TTL decision.
            let class = LeaseClass::parse_strict(&class_raw)
                .map_err(|err| Error::Failed(format!("lease {id}: {err}")))?;
            // A resident lease with a live bound holder is not reaped on TTL
            // expiry: the holder's liveness bounds it, so a lost heartbeat or
            // a long-running child cannot silently drop protection. A dead
            // holder, or a resident with no bound pid, still expires.
            let expired_by_ttl =
                expires_at <= now && !(class == LeaseClass::Resident && holder_alive);
            if expired_by_ttl {
                expired.push((
                    id,
                    group_id,
                    agent,
                    display,
                    false,
                    class.as_str().to_string(),
                ));
            }
        }
        for (id, group_id, agent, display, dead, class) in expired {
            tx.execute("DELETE FROM leases WHERE id = ?1", params![id])?;
            self.log_event_tx(
                tx,
                if dead {
                    "lease.reaped_dead"
                } else {
                    "lease.expired"
                },
                Some(&agent),
                Some(&group_id),
                None,
                Some(&serde_json::json!({
                    "lease": id,
                    "resource": display,
                    "class": class,
                })),
            )?;
        }

        type WaiterState = (String, String, Option<u32>, Option<String>, f64);
        let waiters: Vec<WaiterState> = {
            let mut stmt = tx.prepare(
                "SELECT id, agent, pid, pid_start, expires_at FROM waiters WHERE host_name = ?1",
            )?;
            let mut rows = stmt.query(params![self.host])?;
            let mut waiters = Vec::new();
            while let Some(row) = rows.next()? {
                waiters.push((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<u32>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, f64>(4)?,
                ));
            }
            waiters
        };
        for (id, agent, pid, pid_start, expires_at) in waiters {
            let dead = match pid {
                Some(pid) => !process::is_alive(pid, pid_start.as_deref()),
                None => false,
            };
            if dead || expires_at <= now {
                tx.execute("DELETE FROM waiters WHERE id = ?1", params![id])?;
                self.log_event_tx(
                    tx,
                    "waiter.expired",
                    Some(&agent),
                    None,
                    None,
                    Some(&serde_json::json!({ "waiter": id, "dead": dead })),
                )?;
            }
        }
        Ok(())
    }

    fn active_tx(&self, tx: &Transaction) -> Result<Vec<Lease>> {
        let mut stmt = tx.prepare(
            "SELECT id, group_id, agent, kind, key, display, mode, exact, host, proto, meta, pid, pid_start, host_name, created_at, heartbeat_at, expires_at, class
             FROM leases WHERE host_name = ?1 ORDER BY created_at ASC",
        )?;
        let mut rows = stmt.query(params![self.host])?;
        let mut leases = Vec::new();
        while let Some(row) = rows.next()? {
            leases.push(row_to_lease(row)?);
        }
        Ok(leases)
    }

    pub fn active(&self) -> Result<Vec<Lease>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.reap(&tx)?;
        let leases = self.active_tx(&tx)?;
        tx.commit()?;
        Ok(leases)
    }

    pub fn check(&self, resources: &[Resource]) -> Result<Vec<Conflict>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.reap(&tx)?;
        let leases = self.active_tx(&tx)?;
        tx.commit()?;
        let mut conflicts = Vec::new();
        for resource in resources {
            for lease in &leases {
                if resource.conflicts_with(&lease.resource(), self.case_insensitive()) {
                    conflicts.push(Conflict {
                        requested: resource.clone(),
                        holder: Some(lease.clone()),
                        reason: "conflict".into(),
                    });
                }
            }
        }
        Ok(conflicts)
    }

    pub fn release(
        &self,
        group_or_id: &str,
        agent: &str,
        force: bool,
        include_resident: bool,
    ) -> Result<Vec<Lease>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.reap(&tx)?;
        let mut stmt = tx.prepare(
            "SELECT id, group_id, agent, kind, key, display, mode, exact, host, proto, meta, pid, pid_start, host_name, created_at, heartbeat_at, expires_at, class
             FROM leases WHERE group_id = ?1 OR id = ?1",
        )?;
        let mut rows = stmt.query(params![group_or_id])?;
        let mut leases = Vec::new();
        while let Some(row) = rows.next()? {
            leases.push(row_to_lease(row)?);
        }
        drop(rows);
        drop(stmt);
        if leases.is_empty() {
            return Err(Error::Failed(format!(
                "no lease or group matches {group_or_id}"
            )));
        }
        if !force {
            let foreign: Vec<&Lease> = leases.iter().filter(|l| l.agent != agent).collect();
            if !foreign.is_empty() {
                return Err(Error::NotOwner(format!(
                    "{} is held by {}; use --force only as the operator",
                    group_or_id,
                    foreign
                        .iter()
                        .map(|l| l.agent.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        }
        if force && !include_resident {
            let residents: Vec<&Lease> = leases
                .iter()
                .filter(|l| l.class == LeaseClass::Resident)
                .collect();
            if !residents.is_empty() {
                return Err(Error::NotOwner(format!(
                    "{} includes resident lease(s) held by {}; pass --include-resident to release them",
                    group_or_id,
                    residents
                        .iter()
                        .map(|l| l.holder())
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        }
        for lease in &leases {
            tx.execute("DELETE FROM leases WHERE id = ?1", params![lease.id])?;
        }
        self.log_event_tx(
            &tx,
            "lease.released",
            Some(agent),
            Some(&leases[0].group_id),
            Some(&leases.iter().map(|l| l.resource()).collect::<Vec<_>>()),
            Some(&serde_json::json!({
                "count": leases.len(),
                "force": force,
                "class": leases[0].class.as_str(),
            })),
        )?;
        tx.commit()?;
        Ok(leases)
    }

    pub fn release_one(&self, lease_id: &str, agent: &str) -> Result<Option<Lease>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut stmt = tx.prepare(
            "SELECT id, group_id, agent, kind, key, display, mode, exact, host, proto, meta, pid, pid_start, host_name, created_at, heartbeat_at, expires_at, class
             FROM leases WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![lease_id])?;
        let lease = match rows.next()? {
            Some(row) => Some(row_to_lease(row)?),
            None => None,
        };
        drop(rows);
        drop(stmt);
        let Some(lease) = lease else {
            return Ok(None);
        };
        if lease.agent != agent {
            return Err(Error::NotOwner(format!(
                "lease {lease_id} is held by {}",
                lease.agent
            )));
        }
        tx.execute("DELETE FROM leases WHERE id = ?1", params![lease_id])?;
        let _ = self.log_event_tx(
            &tx,
            "lease.released",
            Some(agent),
            Some(&lease.group_id),
            Some(&[lease.resource()]),
            Some(&serde_json::json!({
                "count": 1,
                "partial": true,
                "class": lease.class.as_str(),
            })),
        );
        tx.commit()?;
        Ok(Some(lease))
    }

    pub fn release_mine(&self, agent: &str, include_resident: bool) -> Result<Vec<Lease>> {
        let active = self.active()?;
        // N8: `release --mine` is identity-scoped, so a sibling process sharing
        // ARBITER_AGENT could otherwise drop a resident lease. Resident leases
        // are skipped unless the operator passes --include-resident.
        let mine: Vec<Lease> = active
            .into_iter()
            .filter(|l| l.agent == agent && (include_resident || l.class != LeaseClass::Resident))
            .collect();
        if mine.is_empty() {
            return Ok(Vec::new());
        }
        let groups: BTreeSet<String> = mine.into_iter().map(|l| l.group_id).collect();
        self.release_groups(groups, agent, false, true)
    }

    /// Operator-wide forced release. Mirrors `release --all --force`: resident
    /// groups stay unless `include_resident` is set. Per-group errors are
    /// surfaced instead of silently producing a successful partial release.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn release_all_force(&self, agent: &str, include_resident: bool) -> Result<Vec<Lease>> {
        let groups: BTreeSet<String> = self
            .active()?
            .into_iter()
            .filter(|l| include_resident || l.class != LeaseClass::Resident)
            .map(|l| l.group_id)
            .collect();
        self.release_groups(groups, agent, true, true)
    }

    fn release_groups(
        &self,
        groups: BTreeSet<String>,
        agent: &str,
        force: bool,
        include_resident: bool,
    ) -> Result<Vec<Lease>> {
        let mut released = Vec::new();
        let mut absent = Vec::new();
        let mut errors = Vec::new();
        for group in groups {
            match self.release(&group, agent, force, include_resident) {
                Ok(mut leases) => released.append(&mut leases),
                Err(Error::Failed(msg)) if msg.starts_with("no lease or group matches") => {
                    // A concurrent sweep already released this group. Treating
                    // it as an error would make every rerun fail forever, so a
                    // vanished group counts as already released.
                    absent.push(group);
                }
                Err(err) => errors.push(format!("{group}: {err}")),
            }
        }

        if !absent.is_empty() || !errors.is_empty() {
            // Partial sweeps keep the released leases and record the remainder
            // as a durable warning instead of reporting a total failure.
            let _ = self.log_event(
                "release.partial",
                Some(agent),
                None,
                None,
                Some(serde_json::json!({
                    "absent_groups": absent,
                    "errors": errors,
                })),
            );
        }
        if released.is_empty() && !errors.is_empty() {
            Err(Error::Failed(format!(
                "release failed for {} group(s): {}",
                errors.len(),
                errors.join("; ")
            )))
        } else {
            Ok(released)
        }
    }

    pub fn renew(&self, group_or_id: &str, agent: &str, ttl: Duration) -> Result<usize> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let now = now();
        let mut stmt = tx.prepare(
            "SELECT id, group_id, agent, kind, key, display, mode, exact, host, proto, meta, pid, pid_start, host_name, created_at, heartbeat_at, expires_at, class
             FROM leases WHERE (group_id = ?1 OR id = ?1) AND agent = ?2",
        )?;
        let mut rows = stmt.query(params![group_or_id, agent])?;
        let mut leases = Vec::new();
        while let Some(row) = rows.next()? {
            leases.push(row_to_lease(row)?);
        }
        drop(rows);
        drop(stmt);
        if leases.is_empty() {
            return Err(Error::NotOwner(format!(
                "no lease or group {group_or_id} is held by {agent}"
            )));
        }

        // P-3 opportunistic yield: a resident or normal waiter queued for a
        // conflicting resource refuses the opportunistic holder's renewal.
        // The lease then ends at its current TTL; it is never deleted here.
        let opportunistic: Vec<&Lease> = leases
            .iter()
            .filter(|l| l.class == LeaseClass::Opportunistic)
            .collect();
        if !opportunistic.is_empty() {
            let resources: Vec<Resource> =
                opportunistic.iter().map(|lease| lease.resource()).collect();
            if self.higher_ranked_waiter_conflicts(&tx, &resources, now)? {
                let target = opportunistic[0];
                self.log_event_tx(
                    &tx,
                    "lease.renew_refused",
                    Some(agent),
                    Some(&target.group_id),
                    Some(&resources),
                    Some(&serde_json::json!({
                        "lease": target.id,
                        "class": target.class.as_str(),
                        "reason": "higher-precedence waiter queued",
                    })),
                )?;
                tx.commit()?;
                return Err(Error::Yielded(format!(
                    "lease {} is opportunistic and a higher-precedence waiter is queued; it will end at its current TTL",
                    target.id
                )));
            }
        }

        let changed = tx.execute(
            "UPDATE leases SET expires_at = ?1, heartbeat_at = ?2 WHERE (group_id = ?3 OR id = ?3) AND agent = ?4",
            params![now + ttl.as_secs_f64(), now, group_or_id, agent],
        )?;
        if changed == 0 {
            return Err(Error::NotOwner(format!(
                "no lease or group {group_or_id} is held by {agent}"
            )));
        }
        tx.commit()?;
        Ok(changed)
    }

    /// True when a resident or normal waiter is queued for a conflicting
    /// resource. Used only to make an opportunistic holder yield at its TTL.
    fn higher_ranked_waiter_conflicts(
        &self,
        tx: &Transaction,
        resources: &[Resource],
        now: f64,
    ) -> Result<bool> {
        let mut stmt = tx.prepare(
            "SELECT resources, pid, pid_start, class
             FROM waiters WHERE host_name = ?1 AND expires_at > ?2",
        )?;
        let rows = stmt.query_map(params![self.host, now], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<u32>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (resources_raw, pid, pid_start, class_raw) = row?;
            let alive = match pid {
                Some(pid) => process::is_alive(pid, pid_start.as_deref()),
                None => true,
            };
            if !alive {
                continue;
            }
            let Ok(other) = serde_json::from_str::<Vec<Resource>>(&resources_raw) else {
                continue;
            };
            let overlaps = resources.iter().any(|a| {
                other
                    .iter()
                    .any(|b| a.conflicts_with(b, self.case_insensitive()))
            });
            if !overlaps {
                continue;
            }
            // Only a relevant (alive, conflicting) waiter needs strict class
            // validation; unrelated corrupt rows must not block renewal.
            let class = LeaseClass::parse_strict(&class_raw)?;
            if class != LeaseClass::Opportunistic {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn update_lease_meta(&self, lease_id: &str, patch: serde_json::Value) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT meta FROM leases WHERE id = ?1",
                params![lease_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Err(Error::Failed(format!(
                "no lease {lease_id} exists; cannot update metadata"
            )));
        };
        let mut meta: serde_json::Value = serde_json::from_str(&raw).map_err(|err| {
            Error::Failed(format!(
                "lease {lease_id} has corrupt metadata JSON ({err}); refusing to overwrite it"
            ))
        })?;
        if let (Some(object), Some(patch)) = (meta.as_object_mut(), patch.as_object()) {
            for (key, value) in patch {
                object.insert(key.clone(), value.clone());
            }
        }
        let changed = tx.execute(
            "UPDATE leases SET meta = ?1 WHERE id = ?2",
            params![meta.to_string(), lease_id],
        )?;
        if changed == 0 {
            return Err(Error::Failed(format!(
                "no rows updated; lease {lease_id} vanished before the metadata write"
            )));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn attach_pid(&self, group_id: &str, pid: u32, pid_start: &str) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE leases SET pid = ?1, pid_start = ?2 WHERE group_id = ?3",
            params![pid, pid_start, group_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn log_event(
        &self,
        kind: &str,
        agent: Option<&str>,
        lease_id: Option<&str>,
        resources: Option<&[Resource]>,
        detail: Option<serde_json::Value>,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.log_event_tx(&tx, kind, agent, lease_id, resources, detail.as_ref())?;
        tx.commit()?;
        Ok(())
    }

    fn log_event_tx(
        &self,
        tx: &Transaction,
        kind: &str,
        agent: Option<&str>,
        lease_id: Option<&str>,
        resources: Option<&[Resource]>,
        detail: Option<&serde_json::Value>,
    ) -> Result<()> {
        let resources = match resources {
            Some(resources) => Some(serde_json::to_string(
                &resources.iter().map(|r| r.to_string()).collect::<Vec<_>>(),
            )?),
            None => None,
        };
        tx.execute(
            "INSERT INTO events (ts, kind, agent, lease_id, resources, detail) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                now(),
                kind,
                agent,
                lease_id,
                resources,
                detail.map(|v| v.to_string())
            ],
        )?;
        Ok(())
    }

    pub fn events(&self, since: Option<f64>, limit: usize) -> Result<Vec<Event>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, ts, kind, agent, lease_id, resources, detail FROM events
             WHERE (?1 IS NULL OR ts >= ?1) ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since, limit as i64], |row| {
            Ok(Event {
                id: row.get(0)?,
                ts: row.get(1)?,
                kind: row.get(2)?,
                agent: row.get(3)?,
                lease_id: row.get(4)?,
                resources: row.get(5)?,
                detail: row.get(6)?,
            })
        })?;
        Ok(rows.filter_map(std::result::Result::ok).collect())
    }

    pub fn waiters(&self) -> Result<Vec<Waiter>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, agent, resources, requested_at, expires_at, class
             FROM waiters WHERE host_name = ?1 ORDER BY requested_at ASC",
        )?;
        let mut rows = stmt.query(params![self.host])?;
        let mut waiters = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let resources_raw: String = row.get(2)?;
            let class_raw: String = row.get(5)?;
            waiters.push(Waiter {
                id: id.clone(),
                agent: row.get(1)?,
                resources: serde_json::from_str(&resources_raw).unwrap_or_default(),
                requested_at: row.get(3)?,
                expires_at: row.get(4)?,
                class: LeaseClass::parse_strict(&class_raw)
                    .map_err(|err| Error::Failed(format!("waiter {id}: {err}")))?,
            });
        }
        Ok(waiters)
    }

    pub fn quick_check(&self) -> Result<String> {
        let value: String = self
            .conn
            .query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        Ok(value)
    }

    /// Effective schema version, detected by column presence rather than the
    /// `user_version` marker (an old binary rewrites that marker to 1).
    pub fn schema_version(&self) -> Result<u32> {
        Ok(if schema_current(&self.conn)? {
            SCHEMA_VERSION
        } else {
            1
        })
    }
}

const SCHEMA_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS leases (
    id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL,
    agent TEXT NOT NULL,
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    display TEXT NOT NULL,
    mode TEXT NOT NULL,
    exact INTEGER NOT NULL DEFAULT 0,
    host TEXT,
    proto TEXT,
    meta TEXT NOT NULL,
    pid INTEGER,
    pid_start TEXT,
    host_name TEXT NOT NULL,
    created_at REAL NOT NULL,
    heartbeat_at REAL NOT NULL,
    expires_at REAL NOT NULL,
    class TEXT NOT NULL DEFAULT 'normal',
    CONSTRAINT leases_class_chk CHECK (class IN ('resident','normal','opportunistic'))
);
CREATE INDEX IF NOT EXISTS leases_group ON leases(group_id);
CREATE INDEX IF NOT EXISTS leases_kind_key ON leases(kind, key);
CREATE INDEX IF NOT EXISTS leases_host ON leases(host_name);

CREATE TABLE IF NOT EXISTS waiters (
    id TEXT PRIMARY KEY,
    agent TEXT NOT NULL,
    resources TEXT NOT NULL,
    host_name TEXT NOT NULL,
    pid INTEGER,
    pid_start TEXT,
    requested_at REAL NOT NULL,
    expires_at REAL NOT NULL,
    class TEXT NOT NULL DEFAULT 'normal',
    CONSTRAINT waiters_class_chk CHECK (class IN ('resident','normal','opportunistic'))
);
CREATE INDEX IF NOT EXISTS waiters_host ON waiters(host_name, requested_at);

CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts REAL NOT NULL,
    kind TEXT NOT NULL,
    agent TEXT,
    lease_id TEXT,
    resources TEXT,
    detail TEXT
);
CREATE INDEX IF NOT EXISTS events_ts ON events(ts);
"#;

/// Feature-detected migration: the presence of the `class` columns and their
/// CHECK constraints, not `PRAGMA user_version`, is the source of truth.
/// Writes only when the schema is stale, so a current database can be opened
/// read-only.
fn migrate_conn(conn: &Connection) -> Result<()> {
    let version: u32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(Error::Env(format!(
            "lease database schema version {version} is newer than this binary supports ({SCHEMA_VERSION})"
        )));
    }
    if schema_current(conn)? {
        return Ok(());
    }

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute_batch(SCHEMA_DDL)?;
    if !column_exists(&tx, "leases", "class")? {
        tx.execute_batch("ALTER TABLE leases ADD COLUMN class TEXT NOT NULL DEFAULT 'normal'")?;
    }
    if !column_exists(&tx, "waiters", "class")? {
        tx.execute_batch("ALTER TABLE waiters ADD COLUMN class TEXT NOT NULL DEFAULT 'normal'")?;
    }
    if !constraint_exists(&tx, "leases", "leases_class_chk")? {
        tx.execute_batch(
            "ALTER TABLE leases ADD CONSTRAINT leases_class_chk
             CHECK (class IN ('resident','normal','opportunistic'))",
        )?;
    }
    if !constraint_exists(&tx, "waiters", "waiters_class_chk")? {
        tx.execute_batch(
            "ALTER TABLE waiters ADD CONSTRAINT waiters_class_chk
             CHECK (class IN ('resident','normal','opportunistic'))",
        )?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

fn schema_current(conn: &Connection) -> Result<bool> {
    Ok(column_exists(conn, "leases", "class")?
        && column_exists(conn, "waiters", "class")?
        && constraint_exists(conn, "leases", "leases_class_chk")?
        && constraint_exists(conn, "waiters", "waiters_class_chk")?)
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn constraint_exists(conn: &Connection, table: &str, constraint: &str) -> Result<bool> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |row| row.get(0),
        )
        .optional()?;
    Ok(sql.map(|sql| sql.contains(constraint)).unwrap_or(false))
}

enum TryClaim {
    Acquired(ClaimResult),
    Blocked {
        conflicts: Vec<Conflict>,
        earlier_waiter: bool,
        precedence: bool,
        superseded: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaiterPrecedence {
    None,
    SameRankEarlier,
    HigherRank,
}

fn row_to_lease(row: &rusqlite::Row<'_>) -> Result<Lease> {
    let kind_raw: String = row.get(3)?;
    let mode_raw: String = row.get(6)?;
    let meta_raw: String = row.get(10)?;
    let class_raw: String = row.get(17)?;
    let id: String = row.get(0)?;
    Ok(Lease {
        id: id.clone(),
        group_id: row.get(1)?,
        agent: row.get(2)?,
        kind: Kind::parse(&kind_raw).unwrap_or(Kind::Name),
        key: row.get(4)?,
        display: row.get(5)?,
        mode: Mode::parse(&mode_raw).unwrap_or(Mode::Exclusive),
        class: LeaseClass::parse_strict(&class_raw)
            .map_err(|err| Error::Failed(format!("lease {id}: {err}")))?,
        exact: row.get::<_, i64>(7)? != 0,
        host: row.get(8)?,
        proto: row.get(9)?,
        meta: serde_json::from_str(&meta_raw).unwrap_or(serde_json::Value::Null),
        pid: row.get(11)?,
        pid_start: row.get(12)?,
        host_name: row.get(13)?,
        created_at: row.get(14)?,
        heartbeat_at: row.get(15)?,
        expires_at: row.get(16)?,
    })
}

fn format_conflicts(conflicts: &[Conflict]) -> String {
    if conflicts.is_empty() {
        return "resources are held by an earlier waiter".into();
    }
    conflicts
        .iter()
        .map(Conflict::describe)
        .collect::<Vec<_>>()
        .join("; ")
}

/// True only for transient SQLite contention. Non-BUSY/LOCKED errors must
/// surface unchanged and are never retried.
fn is_busy_or_locked(err: &Error) -> bool {
    let Error::Db(rusqlite::Error::SqliteFailure(ffi_error, _)) = err else {
        return false;
    };
    matches!(
        ffi_error.code,
        rusqlite::ffi::ErrorCode::DatabaseBusy | rusqlite::ffi::ErrorCode::DatabaseLocked
    )
}

const BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(25);
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Run a claim-path database operation until it succeeds or the caller's
/// wait budget expires. Only SQLite BUSY/LOCKED errors are retried. Each
/// attempt's SQLite busy timeout is clamped to the remaining budget, so a
/// retry cannot block past the deadline and then report a late success.
fn retry_busy<T>(
    deadline: Instant,
    conn: &Connection,
    mut op: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut first_attempt = true;
    let result = loop {
        // The first attempt always runs: a zero-wait caller must still try
        // once. Later attempts must have budget left before they start.
        if !first_attempt {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break Err(Error::Timeout(
                    "wait budget exhausted before the retry could start".into(),
                ));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            // SQLite's busy timeout is an i32 millisecond count; clamp both
            // the remaining budget and the scalar conversion.
            let bounded = remaining.min(Duration::from_millis(i32::MAX as u64));
            if let Err(err) = conn.busy_timeout(bounded) {
                break Err(Error::Db(err));
            }
        }
        first_attempt = false;
        match op() {
            Ok(value) => break Ok(value),
            Err(err) if is_busy_or_locked(&err) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break Err(err);
                }
                thread::sleep(BUSY_RETRY_INTERVAL.min(remaining));
            }
            Err(err) => break Err(err),
        }
    };
    // Restore the connection default so later non-claim operations keep
    // their own busy budget instead of inheriting the waiter's remainder.
    let _ = conn.busy_timeout(BUSY_TIMEOUT);
    result
}

fn now() -> f64 {
    util::now()
}

#[cfg(unix)]
fn set_private_dir(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(unix)]
fn set_private_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_private_dir(_path: &Path) {}
#[cfg(not(unix))]
fn set_private_file(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OpenFlags;

    const V1_SCHEMA: &str = r#"
    CREATE TABLE leases (
        id TEXT PRIMARY KEY,
        group_id TEXT NOT NULL,
        agent TEXT NOT NULL,
        kind TEXT NOT NULL,
        key TEXT NOT NULL,
        display TEXT NOT NULL,
        mode TEXT NOT NULL,
        exact INTEGER NOT NULL DEFAULT 0,
        host TEXT,
        proto TEXT,
        meta TEXT NOT NULL,
        pid INTEGER,
        pid_start TEXT,
        host_name TEXT NOT NULL,
        created_at REAL NOT NULL,
        heartbeat_at REAL NOT NULL,
        expires_at REAL NOT NULL
    );
    CREATE TABLE waiters (
        id TEXT PRIMARY KEY,
        agent TEXT NOT NULL,
        resources TEXT NOT NULL,
        host_name TEXT NOT NULL,
        pid INTEGER,
        pid_start TEXT,
        requested_at REAL NOT NULL,
        expires_at REAL NOT NULL
    );
    CREATE TABLE events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        ts REAL NOT NULL,
        kind TEXT NOT NULL,
        agent TEXT,
        lease_id TEXT,
        resources TEXT,
        detail TEXT
    );
    PRAGMA user_version = 1;
    "#;

    fn v1_connection() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(V1_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO leases (id, group_id, agent, kind, key, display, mode, exact, host, proto, meta, pid, pid_start, host_name, created_at, heartbeat_at, expires_at)
             VALUES ('lease-1', 'group-1', 'agent:a', 'name', 'k', 'name:k', 'exclusive', 0, NULL, NULL, '{}', NULL, NULL, 'host', 1.0, 1.0, 9999999999.0)",
            [],
        )
        .unwrap();
        conn
    }

    fn test_store() -> Store {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_DDL).unwrap();
        Store {
            conn,
            config: Config::default(),
            host: "test-host".into(),
            path: PathBuf::from("state.sqlite3"),
        }
    }

    /// Schema matching the current shape but without the class CHECK
    /// constraints, so a test can represent a corrupt historical row.
    fn corrupt_class_store() -> Store {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE leases (
                id TEXT PRIMARY KEY,
                group_id TEXT NOT NULL,
                agent TEXT NOT NULL,
                kind TEXT NOT NULL,
                key TEXT NOT NULL,
                display TEXT NOT NULL,
                mode TEXT NOT NULL,
                exact INTEGER NOT NULL DEFAULT 0,
                host TEXT,
                proto TEXT,
                meta TEXT NOT NULL,
                pid INTEGER,
                pid_start TEXT,
                host_name TEXT NOT NULL,
                created_at REAL NOT NULL,
                heartbeat_at REAL NOT NULL,
                expires_at REAL NOT NULL,
                class TEXT NOT NULL DEFAULT 'normal'
            );
            CREATE TABLE waiters (
                id TEXT PRIMARY KEY,
                agent TEXT NOT NULL,
                resources TEXT NOT NULL,
                host_name TEXT NOT NULL,
                pid INTEGER,
                pid_start TEXT,
                requested_at REAL NOT NULL,
                expires_at REAL NOT NULL,
                class TEXT NOT NULL DEFAULT 'normal'
            );
            CREATE TABLE events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts REAL NOT NULL,
                kind TEXT NOT NULL,
                agent TEXT,
                lease_id TEXT,
                resources TEXT,
                detail TEXT
            );
            "#,
        )
        .unwrap();
        Store {
            conn,
            config: Config::default(),
            host: "test-host".into(),
            path: PathBuf::from("state.sqlite3"),
        }
    }

    fn insert_lease(store: &Store, id: &str, group: &str, agent: &str, class: &str, meta: &str) {
        store
            .conn
            .execute(
                "INSERT INTO leases (id, group_id, agent, kind, key, display, mode, exact, host, proto, meta, pid, pid_start, host_name, created_at, heartbeat_at, expires_at, class)
                 VALUES (?1, ?2, ?3, 'name', ?4, ?5, 'exclusive', 0, NULL, NULL, ?6, NULL, NULL, ?7, 1.0, 1.0, 9999999999.0, ?8)",
                params![id, group, agent, id, format!("name:{id}"), meta, &store.host, class],
            )
            .unwrap();
    }

    fn lease_count(store: &Store) -> i64 {
        store
            .conn
            .query_row("SELECT COUNT(*) FROM leases", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn class_rank_and_roundtrip() {
        for raw in ["resident", "normal", "opportunistic"] {
            let class = LeaseClass::parse(raw).unwrap();
            assert_eq!(class.as_str(), raw);
        }
        assert_eq!(LeaseClass::parse("RESIDENT"), Some(LeaseClass::Resident));
        assert_eq!(LeaseClass::parse("bogus"), None);
        assert!(LeaseClass::parse_strict("bogus").is_err());
        assert_eq!(
            LeaseClass::parse_strict("RESIDENT").unwrap(),
            LeaseClass::Resident
        );
        assert!(LeaseClass::Resident.rank() < LeaseClass::Normal.rank());
        assert!(LeaseClass::Normal.rank() < LeaseClass::Opportunistic.rank());
        assert_eq!(LeaseClass::default(), LeaseClass::Normal);
    }

    #[test]
    fn corrupt_lease_class_fails_closed_instead_of_defaulting_to_normal() {
        let store = corrupt_class_store();
        insert_lease(&store, "lease-bad", "group-bad", "agent:a", "bogus", "{}");

        let err = store.active().unwrap_err();
        assert!(
            err.to_string().contains("corrupt lease class"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn corrupt_waiter_class_fails_closed_in_status_and_claim() {
        let store = corrupt_class_store();
        store
            .conn
            .execute(
                "INSERT INTO waiters (id, agent, resources, host_name, pid, pid_start, requested_at, expires_at, class)
                 VALUES ('waiter-bad', 'agent:a', '[]', ?1, NULL, NULL, 1.0, 9999999999.0, 'bogus')",
                params![&store.host],
            )
            .unwrap();

        let err = store.waiters().unwrap_err();
        assert!(
            err.to_string().contains("corrupt lease class"),
            "unexpected error: {err}"
        );

        // Listing still fails closed, but a claim whose resources do not
        // overlap the corrupt waiter must not be bricked by that row.
        let request = ClaimRequest {
            agent: "agent:claimer".into(),
            resources: vec![Resource {
                kind: Kind::Name,
                key: "k".into(),
                display: "name:k".into(),
                mode: Mode::Exclusive,
                exact: false,
                host: None,
                proto: None,
                meta: serde_json::json!({}),
            }],
            class: LeaseClass::Normal,
            ttl: Duration::from_secs(60),
            wait: Duration::ZERO,
            reason: "test".into(),
            pid: None,
            agent_pid: None,
            command: None,
        };
        assert!(
            store.claim(request).is_ok(),
            "a non-conflicting corrupt waiter must not block the claim"
        );
    }

    #[test]
    fn corrupt_conflicting_waiter_still_fails_the_claim() {
        let store = corrupt_class_store();
        store
            .conn
            .execute(
                "INSERT INTO waiters (id, agent, resources, host_name, pid, pid_start, requested_at, expires_at, class)
                 VALUES ('waiter-bad', 'agent:a', ?2, ?1, NULL, NULL, 1.0, 9999999999.0, 'bogus')",
                params![
                    &store.host,
                    r#"[{"kind":"name","key":"k","display":"name:k","mode":"exclusive","exact":false,"host":null,"proto":null,"meta":null}]"#
                ],
            )
            .unwrap();

        let request = ClaimRequest {
            agent: "agent:claimer".into(),
            resources: vec![Resource {
                kind: Kind::Name,
                key: "k".into(),
                display: "name:k".into(),
                mode: Mode::Exclusive,
                exact: false,
                host: None,
                proto: None,
                meta: serde_json::json!({}),
            }],
            class: LeaseClass::Normal,
            ttl: Duration::from_secs(60),
            wait: Duration::ZERO,
            reason: "test".into(),
            pid: None,
            agent_pid: None,
            command: None,
        };
        let err = store.claim(request).unwrap_err();
        assert!(
            err.to_string().contains("corrupt lease class"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn reap_removes_a_dead_holder_even_with_a_corrupt_class() {
        let store = corrupt_class_store();
        store
            .conn
            .execute(
                "INSERT INTO leases (id, group_id, agent, kind, key, display, mode, exact, host, proto, meta, pid, pid_start, host_name, created_at, heartbeat_at, expires_at, class)
                 VALUES ('lease-dead', 'group-dead', 'agent:a', 'name', 'dead', 'name:dead', 'exclusive', 0, NULL, NULL, '{}', ?2, 'not-the-live-start', ?1, 1.0, 1.0, 9999999999.0, 'bogus')",
                params![&store.host, std::process::id()],
            )
            .unwrap();

        let leases = store.active().unwrap();
        assert!(
            leases.is_empty(),
            "a dead holder with a corrupt class was not reaped: {leases:?}"
        );
        let kind: String = store
            .conn
            .query_row(
                // reap logs the group id in the lease_id column.
                "SELECT kind FROM events WHERE lease_id = 'group-dead' LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kind, "lease.reaped_dead");
    }

    #[test]
    fn update_lease_meta_merges_into_existing_object() {
        let store = test_store();
        insert_lease(
            &store,
            "lease-meta",
            "group-meta",
            "agent:a",
            "normal",
            r#"{"reason":"first"}"#,
        );

        store
            .update_lease_meta("lease-meta", serde_json::json!({"note": "second"}))
            .unwrap();

        let raw: String = store
            .conn
            .query_row(
                "SELECT meta FROM leases WHERE id = 'lease-meta'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let meta: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(meta["reason"], "first");
        assert_eq!(meta["note"], "second");
    }

    #[test]
    fn update_lease_meta_errors_on_missing_lease() {
        let store = test_store();
        let err = store
            .update_lease_meta("missing", serde_json::json!({"a": 1}))
            .unwrap_err();
        assert!(
            err.to_string().contains("no lease missing"),
            "unexpected error: {err}"
        );
        assert!(matches!(err, Error::Failed(_)));
    }

    #[test]
    fn update_lease_meta_errors_on_corrupt_meta_without_resetting_it() {
        let store = test_store();
        insert_lease(
            &store,
            "lease-corrupt",
            "group-corrupt",
            "agent:a",
            "normal",
            "{not json",
        );

        let err = store
            .update_lease_meta("lease-corrupt", serde_json::json!({"a": 1}))
            .unwrap_err();
        assert!(
            err.to_string().contains("corrupt metadata"),
            "unexpected error: {err}"
        );

        let raw: String = store
            .conn
            .query_row(
                "SELECT meta FROM leases WHERE id = 'lease-corrupt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw, "{not json");
    }

    #[test]
    fn release_mine_releases_owned_groups_and_skips_resident() {
        let store = test_store();
        insert_lease(&store, "lease-1", "group-1", "agent:a", "normal", "{}");
        insert_lease(&store, "lease-2", "group-2", "agent:a", "resident", "{}");
        insert_lease(&store, "lease-3", "group-3", "agent:b", "normal", "{}");

        let released = store.release_mine("agent:a", false).unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].id, "lease-1");
        assert_eq!(lease_count(&store), 2);

        let released = store.release_mine("agent:a", true).unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].id, "lease-2");
        assert_eq!(lease_count(&store), 1);
        assert_eq!(store.active().unwrap()[0].id, "lease-3");
    }

    #[test]
    fn release_mine_reports_partial_release_without_losing_progress() {
        let store = test_store();
        insert_lease(&store, "lease-1", "group-1", "agent:a", "normal", "{}");
        insert_lease(&store, "lease-2", "group-2", "agent:a", "normal", "{}");
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER block_delete BEFORE DELETE ON leases
                 WHEN OLD.id = 'lease-1'
                 BEGIN SELECT RAISE(ABORT, 'delete blocked'); END;",
            )
            .unwrap();

        let released = store.release_mine("agent:a", false).unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].id, "lease-2");
        assert!(
            store
                .conn
                .query_row(
                    "SELECT 1 FROM events WHERE kind = 'release.partial' AND detail LIKE '%group-1%' LIMIT 1",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .is_ok(),
            "a partial sweep left no warning event"
        );
        // The sibling group still releases; only the failing group remains.
        assert_eq!(lease_count(&store), 1);
        assert_eq!(store.active().unwrap()[0].id, "lease-1");
    }

    #[test]
    fn release_groups_treats_an_absent_group_as_already_released() {
        let store = test_store();
        insert_lease(&store, "lease-1", "group-1", "agent:a", "normal", "{}");

        let mut groups = std::collections::BTreeSet::new();
        groups.insert("group-1".to_string());
        groups.insert("group-gone".to_string());
        let released = store
            .release_groups(groups, "operator", true, true)
            .unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].id, "lease-1");
        assert_eq!(lease_count(&store), 0);
    }

    #[test]
    fn release_all_force_skips_resident_and_ignores_owner() {
        let store = test_store();
        insert_lease(&store, "lease-1", "group-1", "agent:a", "normal", "{}");
        insert_lease(&store, "lease-2", "group-2", "agent:b", "normal", "{}");
        insert_lease(&store, "lease-3", "group-3", "agent:b", "resident", "{}");

        let released = store.release_all_force("operator", false).unwrap();
        assert_eq!(released.len(), 2);
        assert_eq!(lease_count(&store), 1);

        let released = store.release_all_force("operator", true).unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].class, LeaseClass::Resident);
        assert_eq!(lease_count(&store), 0);
    }

    #[test]
    fn release_all_force_reports_partial_release_without_losing_progress() {
        let store = test_store();
        insert_lease(&store, "lease-1", "group-1", "agent:a", "normal", "{}");
        insert_lease(&store, "lease-2", "group-2", "agent:b", "normal", "{}");
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER block_delete BEFORE DELETE ON leases
                 WHEN OLD.id = 'lease-2'
                 BEGIN SELECT RAISE(ABORT, 'delete blocked'); END;",
            )
            .unwrap();

        let released = store.release_all_force("operator", false).unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].id, "lease-1");
        assert!(
            store
                .conn
                .query_row(
                    "SELECT 1 FROM events WHERE kind = 'release.partial' AND detail LIKE '%group-2%' LIMIT 1",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .is_ok(),
            "a partial sweep left no warning event"
        );
        // The other group still releases; only the failing group remains.
        assert_eq!(lease_count(&store), 1);
        assert_eq!(store.active().unwrap()[0].id, "lease-2");
    }

    fn busy_error() -> Error {
        Error::Db(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".into()),
        ))
    }

    fn locked_error() -> Error {
        Error::Db(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_LOCKED),
            Some("database table is locked".into()),
        ))
    }

    #[test]
    fn busy_retry_retries_only_busy_within_budget() {
        assert!(is_busy_or_locked(&busy_error()));
        assert!(is_busy_or_locked(&locked_error()));
        assert!(!is_busy_or_locked(&Error::Usage("not transient".into())));

        let conn = Connection::open_in_memory().unwrap();
        let deadline = Instant::now() + Duration::from_millis(200);
        let mut attempts = 0;
        let value = retry_busy(deadline, &conn, || {
            attempts += 1;
            if attempts < 3 {
                Err(busy_error())
            } else {
                Ok(7)
            }
        })
        .unwrap();
        assert_eq!(value, 7);
        assert_eq!(attempts, 3);

        let mut attempts = 0;
        let err = retry_busy(deadline, &conn, || -> Result<()> {
            attempts += 1;
            Err(Error::Usage("not transient".into()))
        })
        .unwrap_err();
        assert!(matches!(err, Error::Usage(_)));
        assert_eq!(attempts, 1, "non-BUSY errors must not be retried");

        // Past the deadline, a BUSY error returns immediately without hanging.
        let started = Instant::now();
        let mut attempts = 0;
        let err = retry_busy(started, &conn, || -> Result<()> {
            attempts += 1;
            Err(busy_error())
        })
        .unwrap_err();
        assert!(is_busy_or_locked(&err));
        assert_eq!(attempts, 1);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn migration_from_v1_adds_class_and_defaults_normal() {
        let conn = v1_connection();
        migrate_conn(&conn).unwrap();

        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(schema_current(&conn).unwrap());

        let class: String = conn
            .query_row("SELECT class FROM leases WHERE id = 'lease-1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(class, "normal");

        // Old-binary INSERT shape (omits class) still works and defaults.
        conn.execute(
            "INSERT INTO leases (id, group_id, agent, kind, key, display, mode, exact, meta, host_name, created_at, heartbeat_at, expires_at)
             VALUES ('lease-2', 'group-2', 'agent:b', 'name', 'j', 'name:j', 'exclusive', 0, '{}', 'host', 1.0, 1.0, 9999999999.0)",
            [],
        )
        .unwrap();
        let class: String = conn
            .query_row("SELECT class FROM leases WHERE id = 'lease-2'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(class, "normal");

        // CHECK constraint rejects an unknown class.
        let bogus = conn.execute(
            "INSERT INTO leases (id, group_id, agent, kind, key, display, mode, exact, meta, host_name, created_at, heartbeat_at, expires_at, class)
             VALUES ('lease-3', 'group-3', 'agent:c', 'name', 'h', 'name:h', 'exclusive', 0, '{}', 'host', 1.0, 1.0, 9999999999.0, 'bogus')",
            [],
        );
        assert!(
            bogus.is_err(),
            "CHECK constraint did not reject a bogus class"
        );
    }

    #[test]
    fn migration_is_idempotent_and_ignores_reset_version_marker() {
        let conn = v1_connection();
        migrate_conn(&conn).unwrap();
        // An old binary rewrites the marker to 1; column presence must win.
        conn.pragma_update(None, "user_version", 1).unwrap();
        migrate_conn(&conn).unwrap();
        migrate_conn(&conn).unwrap();
        assert!(schema_current(&conn).unwrap());
    }

    #[test]
    fn migration_refuses_newer_schema() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert!(migrate_conn(&conn).is_err());
    }

    #[test]
    fn current_schema_opens_read_only_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite3");
        {
            let conn = Connection::open(&path).unwrap();
            migrate_conn(&conn).unwrap();
        }
        let read_only = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        migrate_conn(&read_only).unwrap();
        assert!(schema_current(&read_only).unwrap());
    }
}
