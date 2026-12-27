use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Serialize;

use crate::config::{Config, RepoConfig};
use crate::error::Result;
use crate::gitguard::{self};
use crate::identity;
use crate::process::{self, Listener, ProcInfo};
use crate::resource::{Kind, Mode};
use crate::store::{Lease, Store};
use crate::util;

#[derive(Clone, Debug, Default)]
pub struct ScanOptions {
    pub roots: Vec<PathBuf>,
    pub include_dirty: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warn,
    Info,
}

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentProc {
    pub pid: u32,
    pub ppid: u32,
    pub root_pid: u32,
    pub kind: String,
    pub command: String,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ClaimRef {
    pub agent: String,
    pub resource: String,
    pub kind: Kind,
    pub mode: Mode,
    pub holder_pid: Option<u32>,
    pub session_pid: Option<u32>,
}

impl ClaimRef {
    fn from_lease(lease: &Lease) -> Self {
        Self {
            agent: lease.agent.clone(),
            resource: lease.resource().to_string(),
            kind: lease.kind,
            mode: lease.mode,
            holder_pid: lease.pid,
            session_pid: lease
                .meta
                .get("agent_pid")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32),
        }
    }

    fn matches(&self, agent: &AgentProc) -> bool {
        [self.holder_pid, self.session_pid]
            .into_iter()
            .flatten()
            .any(|pid| pid == agent.pid || pid == agent.root_pid)
    }

    fn exclusive_worktree(&self) -> bool {
        self.kind == Kind::Path && self.mode == Mode::Exclusive
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct WorktreeReport {
    pub path: PathBuf,
    pub branch: String,
    pub head: Option<String>,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub dirty: Option<usize>,
    pub claims: Vec<ClaimRef>,
    pub agents: Vec<AgentProc>,
    pub prunable: Option<String>,
}

impl WorktreeReport {
    fn claimed_by(&self) -> String {
        if self.claims.is_empty() {
            "-".into()
        } else {
            self.claims
                .iter()
                .map(|claim| claim.agent.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join(",")
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PortReport {
    pub port: u16,
    pub proto: String,
    pub host: String,
    pub pid: u32,
    pub command: String,
    pub agent: Option<String>,
    pub claimed_by: Option<String>,
    pub known: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ServiceReport {
    pub label: String,
    pub launchd_label: String,
    pub pid: Option<u32>,
    pub port: Option<u16>,
    pub claimed_by: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LockReport {
    pub path: PathBuf,
    pub age_secs: f64,
    pub stale: bool,
    pub git_process: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScanReport {
    pub generated_at: f64,
    pub host: String,
    pub leases: Vec<Lease>,
    pub waiters: Vec<crate::store::Waiter>,
    pub worktrees: Vec<WorktreeReport>,
    pub ports: Vec<PortReport>,
    pub services: Vec<ServiceReport>,
    pub locks: Vec<LockReport>,
    pub agents: Vec<AgentProc>,
    pub findings: Vec<Finding>,
}

impl ScanReport {
    pub fn has_errors(&self) -> bool {
        self.findings
            .iter()
            .any(|finding| finding.severity == Severity::Error)
    }

    pub fn has_warnings(&self) -> bool {
        self.findings
            .iter()
            .any(|finding| finding.severity == Severity::Warn)
    }
}

pub fn scan(store: &Store, options: &ScanOptions) -> Result<ScanReport> {
    let config = store.config();
    let leases = store.active()?;
    let waiters = store.waiters()?;
    let agents = collect_agents();
    let table = process::ps_table();
    let mut findings = Vec::new();

    let roots = if options.roots.is_empty() {
        if config.scan.roots.is_empty() {
            vec![std::env::current_dir()?]
        } else {
            config.scan.roots.clone()
        }
    } else {
        options.roots.clone()
    };

    let git = gitguard::real_git(config).ok();
    let mut worktrees = Vec::new();
    let mut repo_ports: BTreeSet<u16> = BTreeSet::new();
    let mut repo_services: BTreeSet<String> = BTreeSet::new();
    let mut seen = BTreeSet::new();

    if let Some(git) = &git {
        for root in &roots {
            let root = util::canonicalize_lenient(root).unwrap_or_else(|_| root.clone());
            let Some(info) = gitguard::detect(&root, git) else {
                continue;
            };
            if let Ok(Some(repo_config)) = RepoConfig::load(&info.worktree) {
                repo_ports.extend(repo_config.resources.ports.iter().copied());
                repo_services.extend(repo_config.resources.services.iter().cloned());
            }
            for raw in worktree_list(git, &info.worktree) {
                if !seen.insert(raw.path.clone()) {
                    continue;
                }
                let include_dirty = options.include_dirty.unwrap_or(config.scan.include_dirty);
                let dirty = if include_dirty {
                    dirty_count(git, &raw.path)
                } else {
                    None
                };
                let wt_agents: Vec<AgentProc> = agents
                    .iter()
                    .filter(|agent| {
                        agent
                            .cwd
                            .as_ref()
                            .map(|cwd| cwd.starts_with(&raw.path))
                            .unwrap_or(false)
                    })
                    .cloned()
                    .collect();
                let claims: Vec<ClaimRef> = leases
                    .iter()
                    .filter(|lease| {
                        claim_covers_worktree(lease, &raw.path, &raw.common_dir, config)
                    })
                    .map(ClaimRef::from_lease)
                    .collect();
                worktrees.push(WorktreeReport {
                    path: raw.path.clone(),
                    branch: raw.branch.clone(),
                    head: raw.head.clone(),
                    git_dir: raw.git_dir.clone(),
                    common_dir: raw.common_dir.clone(),
                    dirty,
                    claims,
                    agents: wt_agents,
                    prunable: raw.prunable.clone(),
                });
            }
        }
    }

    add_worktree_findings(&worktrees, &mut findings);

    let known_ports = known_port_set(config, &repo_ports);

    let listeners = process::listeners();
    let ports = collect_ports(
        &listeners,
        &leases,
        &table,
        &known_ports,
        &repo_ports,
        &mut findings,
    );

    let mut services = Vec::new();
    let mut service_labels: BTreeSet<String> = config.services.keys().cloned().collect();
    service_labels.extend(repo_services);
    for label in service_labels {
        let launchd_label = config
            .services
            .get(&label)
            .map(|service| service.label(&label).to_string())
            .unwrap_or_else(|| label.clone());
        let pid = process::launchctl_pid(&launchd_label);
        let claimed_by = leases
            .iter()
            .find(|lease| lease.kind == Kind::Service && lease.key == label)
            .map(|lease| lease.agent.clone());
        if claimed_by.is_some() && pid.is_none() {
            findings.push(Finding {
                severity: Severity::Warn,
                code: "service_claimed_not_running".into(),
                message: format!(
                    "service {label} is claimed by {} but launchd reports no running PID",
                    claimed_by.as_deref().unwrap_or("?")
                ),
                detail: Some(launchd_label.clone()),
            });
        }
        services.push(ServiceReport {
            label: label.clone(),
            launchd_label,
            pid,
            port: config.services.get(&label).and_then(|s| s.port),
            claimed_by,
        });
    }

    let (locks, lock_findings) = inspect_locks(&worktrees, config.scan.stale_lock_after, &table);
    findings.extend(lock_findings);

    for lease in &leases {
        if lease.kind == Kind::Port && lease.created_at + 60.0 < util::now() {
            let port_number = lease
                .key
                .split('/')
                .next()
                .and_then(|v| v.parse::<u16>().ok());
            let live = port_number
                .map(|number| ports.iter().any(|port| port.port == number))
                .unwrap_or(false);
            if !live {
                findings.push(Finding {
                    severity: Severity::Warn,
                    code: "claimed_port_not_listening".into(),
                    message: format!(
                        "{} claims port {} but no listener is active",
                        lease.agent, lease.display
                    ),
                    detail: Some(format!("lease {}", lease.id)),
                });
            }
        }
    }

    if !waiters.is_empty() {
        findings.push(Finding {
            severity: Severity::Info,
            code: "waiters_pending".into(),
            message: format!("{} claim waiter(s) are queued", waiters.len()),
            detail: None,
        });
    }

    Ok(ScanReport {
        generated_at: util::now(),
        host: util::hostname(),
        leases,
        waiters,
        worktrees,
        ports,
        services,
        locks,
        agents,
        findings,
    })
}

#[derive(Clone, Debug)]
struct RawWorktree {
    path: PathBuf,
    branch: String,
    head: Option<String>,
    git_dir: PathBuf,
    common_dir: PathBuf,
    prunable: Option<String>,
}

fn worktree_list(git: &Path, repo: &Path) -> Vec<RawWorktree> {
    let output = Command::new(git)
        .args(["worktree", "list", "--porcelain"])
        .current_dir(repo)
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_worktree_list(&text)
        .into_iter()
        .map(|entry| {
            let path =
                util::canonicalize_lenient(&entry.path).unwrap_or_else(|_| entry.path.clone());
            let git_dir = git_dir(git, &path).unwrap_or_else(|| PathBuf::from(".git"));
            let common_dir = common_dir_from_gitdir(&git_dir);
            RawWorktree {
                path,
                branch: entry.branch,
                head: entry.head,
                git_dir,
                common_dir,
                prunable: entry.prunable,
            }
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq)]
struct WorktreeEntry {
    path: PathBuf,
    branch: String,
    head: Option<String>,
    prunable: Option<String>,
}

fn parse_worktree_list(text: &str) -> Vec<WorktreeEntry> {
    let mut out = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            finish_entry(&mut current, &mut out);
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            finish_entry(&mut current, &mut out);
            current = Some(WorktreeEntry {
                path: PathBuf::from(path),
                branch: "HEAD".into(),
                head: None,
                prunable: None,
            });
        } else if let Some(head) = line.strip_prefix("HEAD ") {
            if let Some(entry) = current.as_mut() {
                entry.head = Some(head.to_string());
            }
        } else if let Some(branch) = line.strip_prefix("branch ") {
            if let Some(entry) = current.as_mut() {
                entry.branch = branch
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch)
                    .to_string();
            }
        } else if let Some(reason) = line.strip_prefix("prunable ") {
            if let Some(entry) = current.as_mut() {
                entry.prunable = Some(reason.to_string());
            }
        }
    }
    finish_entry(&mut current, &mut out);
    out
}

fn finish_entry(current: &mut Option<WorktreeEntry>, out: &mut Vec<WorktreeEntry>) {
    if let Some(entry) = current.take() {
        out.push(entry);
    }
}

fn git_dir(git: &Path, worktree: &Path) -> Option<PathBuf> {
    let output = Command::new(git)
        .args(["rev-parse", "--path-format=absolute", "--git-dir"])
        .current_dir(worktree)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

fn common_dir_from_gitdir(gitdir: &Path) -> PathBuf {
    if let Some(parent) = gitdir.parent() {
        if parent
            .file_name()
            .map(|n| n == "worktrees")
            .unwrap_or(false)
        {
            if let Some(common) = parent.parent() {
                return common.to_path_buf();
            }
        }
    }
    gitdir.to_path_buf()
}

fn dirty_count(git: &Path, worktree: &Path) -> Option<usize> {
    let output = Command::new(git)
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .current_dir(worktree)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).lines().count())
}

fn lock_files(gitdir: &Path, common_dir: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for base in [gitdir, common_dir] {
        for name in ["index.lock", "HEAD.lock", "packed-refs.lock", "config.lock"] {
            candidates.push(base.join(name));
        }
    }
    candidates.sort();
    candidates.dedup();
    candidates
        .into_iter()
        .filter(|path| path.exists())
        .collect()
}

fn lock_age_secs(path: &Path) -> f64 {
    path.metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|m| m.elapsed().ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn lock_is_stale(age_secs: f64, stale_after: Duration) -> bool {
    age_secs >= stale_after.as_secs_f64()
}

fn inspect_locks(
    worktrees: &[WorktreeReport],
    stale_after: Duration,
    table: &BTreeMap<u32, ProcInfo>,
) -> (Vec<LockReport>, Vec<Finding>) {
    let mut locks = Vec::new();
    let mut findings = Vec::new();
    for wt in worktrees {
        for lock in lock_files(&wt.git_dir, &wt.common_dir) {
            let age_secs = lock_age_secs(&lock);
            let stale = lock_is_stale(age_secs, stale_after);
            let git_process = git_process_in(&wt.path, &wt.common_dir, table);
            if stale && !git_process {
                findings.push(Finding {
                    severity: Severity::Warn,
                    code: "stale_git_lock".into(),
                    message: format!(
                        "{} has a stale git lock; no git process is active in this worktree",
                        lock.display()
                    ),
                    detail: Some(format!("age {}", util::format_age(age_secs))),
                });
            }
            locks.push(LockReport {
                path: lock,
                age_secs,
                stale,
                git_process,
            });
        }
    }
    (locks, findings)
}

fn git_process_in(worktree: &Path, common: &Path, table: &BTreeMap<u32, ProcInfo>) -> bool {
    for (pid, info) in table {
        if process::command_basename(&info.command) != "git" {
            continue;
        }
        if let Some(cwd) = process::cwd_of(*pid) {
            if cwd.starts_with(worktree) || cwd.starts_with(common) {
                return true;
            }
        }
    }
    false
}

fn claim_covers_worktree(lease: &Lease, worktree: &Path, common: &Path, config: &Config) -> bool {
    match lease.kind {
        Kind::Path => {
            let key = worktree.to_string_lossy().to_string();
            let resource = lease.resource();
            crate::resource::paths_overlap(
                &resource.key,
                &key,
                config.paths.is_case_insensitive(),
                resource.exact,
                true,
            )
        }
        Kind::Refs => {
            let key = common.to_string_lossy().to_string();
            lease.key == key
        }
        _ => false,
    }
}

fn collect_agents() -> Vec<AgentProc> {
    let table = process::ps_table();
    let mut roots = BTreeMap::new();
    for (pid, info) in &table {
        if identity::harness_kind(&info.command).is_none() {
            continue;
        }
        // A worker launcher and the codex process it spawns are one session.
        // Otherwise each harness process is its own session root; rolling up
        // to a desktop app ancestor would merge unrelated sessions.
        let ancestry = process::ancestors(*pid, &table);
        let worker_root = ancestry
            .iter()
            .rev()
            .find(|ancestor| {
                table
                    .get(ancestor)
                    .map(|info| identity::is_worker(&info.command))
                    .unwrap_or(false)
            })
            .copied();
        let root = if identity::is_worker(
            &table
                .get(pid)
                .map(|info| info.command.clone())
                .unwrap_or_default(),
        ) {
            *pid
        } else {
            worker_root.unwrap_or(*pid)
        };
        roots.insert(*pid, root);
    }
    let mut out = Vec::new();
    for (pid, info) in &table {
        let Some(root) = roots.get(pid) else {
            continue;
        };
        let Some(cwd) = process::cwd_of(*pid) else {
            continue;
        };
        let kind = identity::harness_kind(&info.command).unwrap_or("agent");
        out.push(AgentProc {
            pid: *pid,
            ppid: info.ppid,
            root_pid: *root,
            kind: kind.to_string(),
            command: util::truncate(&util::one_line(&info.command), 160),
            cwd: Some(cwd),
        });
    }
    out.sort_by_key(|agent| agent.pid);
    out
}

fn collect_ports(
    listeners: &[Listener],
    leases: &[Lease],
    table: &BTreeMap<u32, ProcInfo>,
    known_ports: &BTreeSet<u16>,
    repo_ports: &BTreeSet<u16>,
    findings: &mut Vec<Finding>,
) -> Vec<PortReport> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for listener in listeners {
        if !seen.insert((listener.port, listener.proto.clone(), listener.pid)) {
            continue;
        }
        let port_key = format!("{}/{}", listener.port, listener.proto);
        let claim = leases.iter().find(|lease| {
            lease.kind == Kind::Port
                && lease.key == port_key
                && hosts_overlap(lease.host.as_deref().unwrap_or("*"), &listener.host)
        });
        let agent = agent_for_pid(listener.pid, table);
        let known = known_ports.contains(&listener.port);
        if claim.is_none() && known {
            // A project-declared port that nobody claimed is actionable; a
            // long-running launchd or system listener is expected and stays
            // informational.
            let severity = if repo_ports.contains(&listener.port) {
                Severity::Warn
            } else {
                Severity::Info
            };
            findings.push(Finding {
                severity,
                code: "unclaimed_listener".into(),
                message: format!(
                    "known port {} is listening ({} pid {}) but no agent holds a claim",
                    listener.port, listener.command, listener.pid
                ),
                detail: agent.as_ref().map(|(name, _)| name.clone()),
            });
        }
        if let (Some(claim), Some((agent_name, agent_pid))) = (claim, agent.as_ref()) {
            let claim_ref = ClaimRef::from_lease(claim);
            let has_numeric = claim_ref.holder_pid.is_some() || claim_ref.session_pid.is_some();
            let numeric_match = [claim_ref.holder_pid, claim_ref.session_pid]
                .into_iter()
                .flatten()
                .any(|pid| pid == *agent_pid);
            if has_numeric && !numeric_match {
                findings.push(Finding {
                    severity: Severity::Error,
                    code: "port_owner_mismatch".into(),
                    message: format!(
                        "port {} is claimed by {} but the listener belongs to {}",
                        listener.port, claim.agent, agent_name
                    ),
                    detail: Some(format!("pid {}", listener.pid)),
                });
            }
        }
        out.push(PortReport {
            port: listener.port,
            proto: listener.proto.clone(),
            host: listener.host.clone(),
            pid: listener.pid,
            command: listener.command.clone(),
            agent: agent.map(|(name, _)| name),
            claimed_by: claim.map(|lease| lease.agent.clone()),
            known: known || claim.is_some(),
        });
    }
    out.sort_by_key(|port| (port.port, port.proto.clone()));
    out
}

fn agent_for_pid(pid: u32, table: &BTreeMap<u32, ProcInfo>) -> Option<(String, u32)> {
    if let Some(info) = table.get(&pid) {
        if let Some(kind) = identity::harness_kind(&info.command) {
            return Some((format!("{kind}:pid{pid}"), pid));
        }
    }
    for ancestor in process::ancestors(pid, table) {
        if let Some(info) = table.get(&ancestor) {
            if let Some(kind) = identity::harness_kind(&info.command) {
                return Some((format!("{kind}:pid{ancestor}"), ancestor));
            }
        }
    }
    None
}

fn known_port_set(config: &Config, repo_ports: &BTreeSet<u16>) -> BTreeSet<u16> {
    config
        .scan
        .known_ports
        .iter()
        .copied()
        .chain(repo_ports.iter().copied())
        .chain(config.services.values().filter_map(|service| service.port))
        .collect()
}

fn normalize_host(raw: &str) -> String {
    let trimmed = raw.trim();
    let unbracketed = trimmed.trim_start_matches('[').trim_end_matches(']');
    match unbracketed {
        "" | "*" | "0.0.0.0" | "::" => "*".to_string(),
        other => other.to_ascii_lowercase(),
    }
}

fn is_loopback_host(host: &str) -> bool {
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(host == "localhost")
}

fn hosts_overlap(a: &str, b: &str) -> bool {
    let (a, b) = (normalize_host(a), normalize_host(b));
    a == "*" || b == "*" || a == b || (is_loopback_host(&a) && is_loopback_host(&b))
}

fn add_worktree_findings(worktrees: &[WorktreeReport], findings: &mut Vec<Finding>) {
    for wt in worktrees {
        let distinct_roots: BTreeSet<u32> = wt.agents.iter().map(|agent| agent.root_pid).collect();
        if distinct_roots.len() > 1 {
            findings.push(Finding {
                severity: Severity::Error,
                code: "shared_worktree".into(),
                message: format!(
                    "{} agent sessions share worktree {}",
                    distinct_roots.len(),
                    wt.path.display()
                ),
                detail: Some(
                    wt.agents
                        .iter()
                        .map(|agent| {
                            format!("{} pid {} ({})", agent.kind, agent.pid, agent.command)
                        })
                        .collect::<Vec<_>>()
                        .join("; "),
                ),
            });
        }
        for claim in wt.claims.iter().filter(|claim| claim.exclusive_worktree()) {
            for agent in &wt.agents {
                if !claim.matches(agent) {
                    findings.push(Finding {
                        severity: Severity::Error,
                        code: "claim_conflict_live_agent".into(),
                        message: format!(
                            "worktree {} is claimed by {} but live {} pid {} is working in it",
                            wt.path.display(),
                            claim.agent,
                            agent.kind,
                            agent.pid
                        ),
                        detail: Some(claim.resource.clone()),
                    });
                }
            }
        }
        if let Some(reason) = &wt.prunable {
            findings.push(Finding {
                severity: Severity::Warn,
                code: "prunable_worktree".into(),
                message: format!("worktree {} is prunable: {reason}", wt.path.display()),
                detail: None,
            });
        }
        if wt.dirty.unwrap_or(0) > 0 && wt.claims.is_empty() && wt.agents.is_empty() {
            findings.push(Finding {
                severity: Severity::Info,
                code: "orphan_dirty_worktree".into(),
                message: format!(
                    "worktree {} has {} uncommitted path(s), no claim, and no live agent",
                    wt.path.display(),
                    wt.dirty.unwrap_or(0)
                ),
                detail: None,
            });
        }
    }
}

pub fn print_report(report: &ScanReport, strict: bool, all_ports: bool) {
    print!("{}", render_report(report, strict, all_ports));
}

fn render_report(report: &ScanReport, strict: bool, all_ports: bool) -> String {
    let mut out = String::new();
    writeln!(
        out,
        "Arbiter scan at {} on {}",
        util::format_timestamp(report.generated_at),
        report.host
    )
    .unwrap();

    writeln!(out, "\nLEASES ({} active)", report.leases.len()).unwrap();
    if report.leases.is_empty() {
        writeln!(out, "  none").unwrap();
    }
    for lease in &report.leases {
        writeln!(
            out,
            "  {:<30} {:<9} {:<40} pid={} expires in {}  {}",
            lease.agent,
            lease.mode.as_str(),
            util::truncate(&lease.display, 40),
            lease
                .pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "-".into()),
            util::format_age(lease.remaining(util::now())),
            lease
                .meta
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
        )
        .unwrap();
    }

    writeln!(out, "\nWORKTREES ({})", report.worktrees.len()).unwrap();
    for wt in &report.worktrees {
        let agents = wt
            .agents
            .iter()
            .map(|agent| format!("{}:{}", agent.kind, agent.pid))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            out,
            "  {} [{}] dirty={} claims={} agents={}{}",
            wt.path.display(),
            wt.branch,
            wt.dirty
                .map(|d| d.to_string())
                .unwrap_or_else(|| "?".into()),
            wt.claimed_by(),
            if agents.is_empty() {
                "-".to_string()
            } else {
                agents
            },
            wt.prunable
                .as_ref()
                .map(|reason| format!(" prunable={reason}"))
                .unwrap_or_default()
        )
        .unwrap();
    }

    let shown: Vec<&PortReport> = report
        .ports
        .iter()
        .filter(|port| all_ports || port.known || port.claimed_by.is_some() || port.agent.is_some())
        .collect();
    writeln!(out, "\nPORTS ({})", shown.len()).unwrap();
    for port in &shown {
        writeln!(
            out,
            "  {:>5}/{} {:<14} pid={:<7} agent={:<22} claim={}",
            port.port,
            port.proto,
            util::truncate(&port.command, 14),
            port.pid,
            port.agent.as_deref().unwrap_or("-"),
            port.claimed_by.as_deref().unwrap_or("-")
        )
        .unwrap();
    }
    if shown.len() < report.ports.len() {
        writeln!(
            out,
            "  ... {} unclaimed system listener(s) hidden; use --all-ports",
            report.ports.len() - shown.len()
        )
        .unwrap();
    }

    writeln!(out, "\nSERVICES ({})", report.services.len()).unwrap();
    for service in &report.services {
        writeln!(
            out,
            "  {:<34} pid={:<7} port={:<6} claim={}",
            service.label,
            service
                .pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "-".into()),
            service
                .port
                .map(|port| port.to_string())
                .unwrap_or_else(|| "-".into()),
            service.claimed_by.as_deref().unwrap_or("-")
        )
        .unwrap();
    }

    if !report.locks.is_empty() {
        writeln!(out, "\nGIT LOCKS ({})", report.locks.len()).unwrap();
        for lock in &report.locks {
            writeln!(
                out,
                "  {} age={} stale={} git_process={}",
                lock.path.display(),
                util::format_age(lock.age_secs),
                lock.stale,
                lock.git_process
            )
            .unwrap();
        }
    }

    writeln!(out, "\nFINDINGS ({})", report.findings.len()).unwrap();
    if report.findings.is_empty() {
        writeln!(out, "  none").unwrap();
    }
    for finding in &report.findings {
        writeln!(
            out,
            "  [{}] {:<26} {}",
            match finding.severity {
                Severity::Error => "error",
                Severity::Warn => "warn ",
                Severity::Info => "info ",
            },
            finding.code,
            finding.message
        )
        .unwrap();
        if let Some(detail) = &finding.detail {
            writeln!(out, "        {detail}").unwrap();
        }
    }

    let errors = report
        .findings
        .iter()
        .filter(|finding| finding.severity == Severity::Error)
        .count();
    let warnings = report
        .findings
        .iter()
        .filter(|finding| finding.severity == Severity::Warn)
        .count();
    writeln!(out, "\nsummary: {errors} error(s), {warnings} warning(s)").unwrap();
    if strict && warnings > 0 {
        writeln!(out, "strict mode: warnings are treated as failures").unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServiceConfig;
    use crate::store::LeaseClass;
    use std::fs;
    use std::time::SystemTime;

    fn proc_info(ppid: u32, command: &str) -> ProcInfo {
        ProcInfo {
            ppid,
            command: command.to_string(),
        }
    }

    fn listener(pid: u32, command: &str, host: &str, port: u16, proto: &str) -> Listener {
        Listener {
            pid,
            command: command.to_string(),
            host: host.to_string(),
            port,
            proto: proto.to_string(),
        }
    }

    fn lease(kind: Kind, key: &str, mode: Mode, exact: bool) -> Lease {
        Lease {
            id: "lease-1".to_string(),
            group_id: "group-1".to_string(),
            agent: "agent-a".to_string(),
            kind,
            key: key.to_string(),
            display: format!("{kind}:{key}"),
            mode,
            class: LeaseClass::default(),
            exact,
            host: None,
            proto: None,
            meta: serde_json::Value::Null,
            pid: None,
            pid_start: None,
            host_name: "test-host".to_string(),
            created_at: 0.0,
            heartbeat_at: 0.0,
            expires_at: f64::MAX,
        }
    }

    fn agent_proc(pid: u32, root_pid: u32, kind: &str) -> AgentProc {
        AgentProc {
            pid,
            ppid: 1,
            root_pid,
            kind: kind.to_string(),
            command: format!("{kind} --test"),
            cwd: None,
        }
    }

    fn claim_ref(agent: &str, kind: Kind, mode: Mode, holder_pid: Option<u32>) -> ClaimRef {
        ClaimRef {
            agent: agent.to_string(),
            resource: "worktree:/repo".to_string(),
            kind,
            mode,
            holder_pid,
            session_pid: None,
        }
    }

    fn worktree_report(
        path: &Path,
        dirty: Option<usize>,
        claims: Vec<ClaimRef>,
        agents: Vec<AgentProc>,
    ) -> WorktreeReport {
        WorktreeReport {
            path: path.to_path_buf(),
            branch: "main".to_string(),
            head: None,
            git_dir: path.join(".git"),
            common_dir: path.join(".git"),
            dirty,
            claims,
            agents,
            prunable: None,
        }
    }

    fn port_report(port: u16, known: bool) -> PortReport {
        PortReport {
            port,
            proto: "tcp".to_string(),
            host: "127.0.0.1".to_string(),
            pid: 100,
            command: "python3".to_string(),
            agent: None,
            claimed_by: None,
            known,
        }
    }

    fn render_fixture(findings: Vec<Finding>, ports: Vec<PortReport>) -> ScanReport {
        ScanReport {
            generated_at: 0.0,
            host: "test-host".to_string(),
            leases: vec![lease(Kind::Path, "/repo", Mode::Exclusive, false)],
            waiters: Vec::new(),
            worktrees: vec![worktree_report(
                Path::new("/repo"),
                Some(2),
                Vec::new(),
                vec![agent_proc(100, 100, "codex")],
            )],
            ports,
            services: vec![ServiceReport {
                label: "com.kearm.tetra-vllm-tunnel".to_string(),
                launchd_label: "com.kearm.tetra-vllm-tunnel".to_string(),
                pid: None,
                port: Some(18317),
                claimed_by: None,
            }],
            locks: Vec::new(),
            agents: Vec::new(),
            findings,
        }
    }

    fn finding_codes(findings: &[Finding]) -> Vec<&str> {
        findings
            .iter()
            .map(|finding| finding.code.as_str())
            .collect()
    }

    #[test]
    fn parses_worktree_list_entries() {
        let text = "worktree /repo\nHEAD 123abc\nbranch refs/heads/main\n\nworktree /repo/.worktrees/feat\nHEAD 456def\nbranch refs/heads/feat/x\ndetached\nprunable gitdir file points to non-existent location\n\n";
        let entries = parse_worktree_list(text);
        assert_eq!(entries.len(), 2);

        assert_eq!(entries[0].path, PathBuf::from("/repo"));
        assert_eq!(entries[0].head.as_deref(), Some("123abc"));
        assert_eq!(entries[0].branch, "main");
        assert_eq!(entries[0].prunable, None);

        assert_eq!(entries[1].path, PathBuf::from("/repo/.worktrees/feat"));
        assert_eq!(entries[1].head.as_deref(), Some("456def"));
        assert_eq!(entries[1].branch, "feat/x");
        assert_eq!(
            entries[1].prunable.as_deref(),
            Some("gitdir file points to non-existent location")
        );
    }

    #[test]
    fn parses_worktree_list_empty_and_unterminated() {
        assert!(parse_worktree_list("").is_empty());
        assert!(parse_worktree_list("  \n\n").is_empty());

        let entries = parse_worktree_list("worktree /repo\nHEAD abc\nbranch refs/heads/x\n");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, PathBuf::from("/repo"));
        assert_eq!(entries[0].branch, "x");
    }

    #[test]
    fn common_dir_from_linked_worktree_gitdir() {
        // The common dir is the shared `.git` directory itself, matching
        // `git rev-parse --git-common-dir`, not the repository root.
        assert_eq!(
            common_dir_from_gitdir(Path::new("/repo/.git/worktrees/feat")),
            PathBuf::from("/repo/.git")
        );
    }

    #[test]
    fn common_dir_from_main_gitdir() {
        assert_eq!(
            common_dir_from_gitdir(Path::new("/repo/.git")),
            PathBuf::from("/repo/.git")
        );
    }

    #[test]
    fn lock_files_lists_and_dedupes() {
        let dir = tempfile::tempdir().unwrap();
        let gitdir = dir.path().join("git");
        let common = dir.path().join("common");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&common).unwrap();
        fs::write(gitdir.join("index.lock"), b"").unwrap();
        fs::write(gitdir.join("config.lock"), b"").unwrap();
        fs::write(common.join("packed-refs.lock"), b"").unwrap();

        let expected: BTreeSet<PathBuf> = [
            gitdir.join("index.lock"),
            gitdir.join("config.lock"),
            common.join("packed-refs.lock"),
        ]
        .into_iter()
        .collect();

        let listed: BTreeSet<PathBuf> = lock_files(&gitdir, &common).into_iter().collect();
        assert_eq!(listed, expected);

        let same: BTreeSet<PathBuf> = lock_files(&gitdir, &gitdir).into_iter().collect();
        assert_eq!(
            same,
            [gitdir.join("index.lock"), gitdir.join("config.lock")]
                .into_iter()
                .collect()
        );
    }

    #[test]
    fn lock_age_distinguishes_fresh_and_stale() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh.lock");
        fs::write(&fresh, b"").unwrap();

        let stale = dir.path().join("stale.lock");
        let file = fs::File::create(&stale).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        drop(file);

        let fresh_age = lock_age_secs(&fresh);
        let stale_age = lock_age_secs(&stale);
        assert!((0.0..60.0).contains(&fresh_age), "fresh age {fresh_age}");
        assert!(stale_age >= 3599.0, "stale age {stale_age}");
        assert!(!lock_is_stale(fresh_age, Duration::from_secs(600)));
        assert!(lock_is_stale(stale_age, Duration::from_secs(600)));
        assert!(lock_is_stale(600.0, Duration::from_secs(600)));
        assert!(!lock_is_stale(599.9, Duration::from_secs(600)));
    }

    #[test]
    fn stale_lock_without_git_process_warns() {
        let dir = tempfile::tempdir().unwrap();
        let gitdir = dir.path().join("git");
        fs::create_dir_all(&gitdir).unwrap();
        let lock = gitdir.join("index.lock");
        let file = fs::File::create(&lock).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        drop(file);

        let mut wt = worktree_report(&dir.path().join("worktree"), None, Vec::new(), Vec::new());
        wt.git_dir = gitdir.clone();
        wt.common_dir = dir.path().join("common");

        let (locks, findings) = inspect_locks(&[wt], Duration::from_secs(600), &BTreeMap::new());
        assert_eq!(locks.len(), 1);
        assert_eq!(locks[0].path, lock);
        assert!(locks[0].stale);
        assert!(!locks[0].git_process);
        assert_eq!(finding_codes(&findings), vec!["stale_git_lock"]);
        assert_eq!(findings[0].severity, Severity::Warn);
    }

    #[test]
    fn fresh_lock_is_not_reported_stale() {
        let dir = tempfile::tempdir().unwrap();
        let gitdir = dir.path().join("git");
        fs::create_dir_all(&gitdir).unwrap();
        fs::write(gitdir.join("index.lock"), b"").unwrap();

        let mut wt = worktree_report(&dir.path().join("worktree"), None, Vec::new(), Vec::new());
        wt.git_dir = gitdir.clone();
        wt.common_dir = dir.path().join("common");

        let (locks, findings) = inspect_locks(&[wt], Duration::from_secs(600), &BTreeMap::new());
        assert_eq!(locks.len(), 1);
        assert!(!locks[0].stale);
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn path_claim_covers_worktree_and_descendants() {
        let config = Config::default();
        let claim = lease(Kind::Path, "/repo", Mode::Exclusive, false);
        let common = Path::new("/repo/.git");
        assert!(claim_covers_worktree(
            &claim,
            Path::new("/repo"),
            common,
            &config
        ));
        assert!(claim_covers_worktree(
            &claim,
            Path::new("/repo/sub"),
            common,
            &config
        ));
        assert!(!claim_covers_worktree(
            &claim,
            Path::new("/other"),
            common,
            &config
        ));
    }

    #[test]
    fn exact_path_claim_covers_only_itself() {
        let config = Config::default();
        let claim = lease(Kind::Path, "/repo/sub", Mode::Exclusive, true);
        let common = Path::new("/repo/.git");
        assert!(claim_covers_worktree(
            &claim,
            Path::new("/repo/sub"),
            common,
            &config
        ));
        assert!(!claim_covers_worktree(
            &claim,
            Path::new("/repo"),
            common,
            &config
        ));
        assert!(!claim_covers_worktree(
            &claim,
            Path::new("/repo/sub/child"),
            common,
            &config
        ));
    }

    #[test]
    fn refs_claim_matches_common_dir_only() {
        let config = Config::default();
        let claim = lease(Kind::Refs, "/repo/.git", Mode::Shared, false);
        assert!(claim_covers_worktree(
            &claim,
            Path::new("/repo"),
            Path::new("/repo/.git"),
            &config
        ));
        assert!(!claim_covers_worktree(
            &claim,
            Path::new("/repo"),
            Path::new("/other/.git"),
            &config
        ));
    }

    #[test]
    fn port_and_service_claims_do_not_cover_worktrees() {
        let config = Config::default();
        let port = lease(Kind::Port, "8000/tcp", Mode::Exclusive, false);
        let service = lease(Kind::Service, "portal", Mode::Exclusive, false);
        let common = Path::new("/repo/.git");
        assert!(!claim_covers_worktree(
            &port,
            Path::new("/repo"),
            common,
            &config
        ));
        assert!(!claim_covers_worktree(
            &service,
            Path::new("/repo"),
            common,
            &config
        ));
    }

    #[test]
    fn hosts_overlap_wildcards() {
        for (a, b) in [
            ("*", "127.0.0.1"),
            ("0.0.0.0", "10.0.0.1"),
            ("::", "[::1]"),
            ("[::]", "*"),
            ("0.0.0.0", "::"),
            ("", "localhost"),
        ] {
            assert!(hosts_overlap(a, b), "{a} should overlap {b}");
            assert!(hosts_overlap(b, a), "{b} should overlap {a}");
        }
    }

    #[test]
    fn hosts_overlap_loopback_variants() {
        for (a, b) in [
            ("127.0.0.1", "[::1]"),
            ("::1", "localhost"),
            ("LOCALHOST", "127.0.0.1"),
            ("127.5.5.5", "localhost"),
            ("localhost", "[::1]"),
            ("127.0.0.1", "127.0.0.1"),
            ("[::1]", "::1"),
        ] {
            assert!(hosts_overlap(a, b), "{a} should overlap {b}");
            assert!(hosts_overlap(b, a), "{b} should overlap {a}");
        }
    }

    #[test]
    fn hosts_overlap_distinct_hosts_do_not_collide() {
        for (a, b) in [
            ("127.0.0.1", "10.0.0.1"),
            ("192.168.1.5", "10.0.0.5"),
            ("::1", "10.0.0.1"),
            ("example.com", "example.org"),
            ("[fe80::1]", "[fe80::2]"),
        ] {
            assert!(!hosts_overlap(a, b), "{a} should not overlap {b}");
            assert!(!hosts_overlap(b, a), "{b} should not overlap {a}");
        }
    }

    #[test]
    fn known_ports_include_scan_repo_and_service_ports() {
        let mut config = Config::default();
        config.scan.known_ports = vec![7000];
        config.services.insert(
            "com.kearm.tetra-vllm-tunnel".to_string(),
            ServiceConfig {
                port: Some(18317),
                ..ServiceConfig::default()
            },
        );
        config
            .services
            .insert("no-port".to_string(), ServiceConfig::default());
        let repo_ports = BTreeSet::from([8000u16]);

        let known = known_port_set(&config, &repo_ports);

        assert_eq!(known, BTreeSet::from([7000u16, 8000, 18317]));
        assert!(
            known.contains(&18317),
            "service port must be watched without being in known_ports"
        );
    }

    #[test]
    fn unclaimed_repo_port_is_a_warning() {
        let table = BTreeMap::from([(100, proc_info(1, "codex"))]);
        let listeners = vec![listener(100, "python3", "127.0.0.1", 8000, "tcp")];
        let known = BTreeSet::from([8000u16]);
        let mut findings = Vec::new();

        let ports = collect_ports(&listeners, &[], &table, &known, &known, &mut findings);

        assert_eq!(ports.len(), 1);
        assert!(ports[0].known);
        assert!(ports[0].claimed_by.is_none());
        assert_eq!(ports[0].agent.as_deref(), Some("codex:pid100"));
        assert_eq!(finding_codes(&findings), vec!["unclaimed_listener"]);
        assert_eq!(findings[0].severity, Severity::Warn);
    }

    #[test]
    fn unclaimed_scan_config_port_is_informational() {
        let table = BTreeMap::from([(100, proc_info(1, "codex"))]);
        let listeners = vec![listener(100, "python3", "127.0.0.1", 7000, "tcp")];
        let known = BTreeSet::from([7000u16]);
        let mut findings = Vec::new();

        let ports = collect_ports(
            &listeners,
            &[],
            &table,
            &known,
            &BTreeSet::new(),
            &mut findings,
        );

        assert!(ports[0].known);
        assert_eq!(finding_codes(&findings), vec!["unclaimed_listener"]);
        assert_eq!(findings[0].severity, Severity::Info);
    }

    #[test]
    fn unknown_unclaimed_port_is_not_flagged() {
        let listeners = vec![listener(4242, "launchd", "0.0.0.0", 9999, "tcp")];
        let mut findings = Vec::new();

        let ports = collect_ports(
            &listeners,
            &[],
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &mut findings,
        );

        assert_eq!(ports.len(), 1);
        assert!(!ports[0].known);
        assert!(ports[0].agent.is_none());
        assert!(ports[0].claimed_by.is_none());
        assert!(findings.is_empty());
    }

    #[test]
    fn claimed_port_with_matching_owner_is_quiet() {
        let table = BTreeMap::from([(100, proc_info(1, "codex"))]);
        let mut claim = lease(Kind::Port, "8000/tcp", Mode::Exclusive, false);
        claim.host = Some("*".to_string());
        claim.pid = Some(100);
        let listeners = vec![listener(100, "python3", "127.0.0.1", 8000, "tcp")];
        let mut findings = Vec::new();

        let ports = collect_ports(
            &listeners,
            &[claim],
            &table,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &mut findings,
        );

        assert_eq!(ports[0].claimed_by.as_deref(), Some("agent-a"));
        assert!(ports[0].known);
        assert_eq!(ports[0].agent.as_deref(), Some("codex:pid100"));
        assert!(
            findings.is_empty(),
            "matching owner must not raise findings: {findings:?}"
        );
    }

    #[test]
    fn claimed_port_with_foreign_owner_is_an_error() {
        let table = BTreeMap::from([(100, proc_info(1, "codex"))]);
        let mut claim = lease(Kind::Port, "8000/tcp", Mode::Exclusive, false);
        claim.host = Some("*".to_string());
        claim.pid = Some(999);
        let listeners = vec![listener(100, "python3", "127.0.0.1", 8000, "tcp")];
        let mut findings = Vec::new();

        collect_ports(
            &listeners,
            &[claim],
            &table,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &mut findings,
        );

        assert_eq!(finding_codes(&findings), vec!["port_owner_mismatch"]);
        assert_eq!(findings[0].severity, Severity::Error);
        assert_eq!(findings[0].detail.as_deref(), Some("pid 100"));
    }

    #[test]
    fn duplicate_listeners_are_deduplicated() {
        let listeners = vec![
            listener(100, "python3", "127.0.0.1", 8000, "tcp"),
            listener(100, "python3", "127.0.0.1", 8000, "tcp"),
            listener(100, "python3", "127.0.0.1", 8000, "udp"),
        ];
        let mut findings = Vec::new();

        let ports = collect_ports(
            &listeners,
            &[],
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &mut findings,
        );

        assert_eq!(ports.len(), 2, "tcp and udp are distinct listeners");
        assert!(findings.is_empty());
    }

    #[test]
    fn claimed_port_wildcard_and_loopback_hosts_match() {
        let table = BTreeMap::from([(100, proc_info(1, "codex"))]);
        let mut findings = Vec::new();

        let mut claim = lease(Kind::Port, "8000/tcp", Mode::Exclusive, false);
        claim.host = Some("0.0.0.0".to_string());
        let listeners = vec![listener(100, "python3", "127.0.0.1", 8000, "tcp")];
        let ports = collect_ports(
            &listeners,
            &[claim],
            &table,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &mut findings,
        );
        assert_eq!(ports[0].claimed_by.as_deref(), Some("agent-a"));

        let mut claim = lease(Kind::Port, "8000/tcp", Mode::Exclusive, false);
        claim.host = Some("localhost".to_string());
        let listeners = vec![listener(100, "python3", "::1", 8000, "tcp")];
        let ports = collect_ports(
            &listeners,
            &[claim],
            &table,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &mut findings,
        );
        assert_eq!(ports[0].claimed_by.as_deref(), Some("agent-a"));
    }

    #[test]
    fn agent_for_pid_detects_harness() {
        let table = BTreeMap::from([(100, proc_info(1, "codex"))]);
        assert_eq!(
            agent_for_pid(100, &table),
            Some(("codex:pid100".to_string(), 100))
        );
    }

    #[test]
    fn agent_for_pid_walks_ancestry_to_harness() {
        let table = BTreeMap::from([
            (100, proc_info(1, "codex")),
            (200, proc_info(100, "python3 server.py")),
            (300, proc_info(200, "sleep 100")),
        ]);
        assert_eq!(
            agent_for_pid(200, &table),
            Some(("codex:pid100".to_string(), 100))
        );
        assert_eq!(
            agent_for_pid(300, &table),
            Some(("codex:pid100".to_string(), 100))
        );
    }

    #[test]
    fn agent_for_pid_ignores_plain_process() {
        let table = BTreeMap::from([(400, proc_info(1, "bash"))]);
        assert_eq!(agent_for_pid(400, &table), None);
        assert_eq!(agent_for_pid(404, &table), None);
    }

    #[test]
    fn ancestors_walk_parent_chain_and_stop() {
        let table = BTreeMap::from([
            (100, proc_info(1, "codex")),
            (200, proc_info(100, "python3 server.py")),
            (300, proc_info(200, "sleep 100")),
        ]);
        assert_eq!(process::ancestors(300, &table), vec![200, 100, 1]);
        assert_eq!(process::ancestors(100, &table), vec![1]);
    }

    #[test]
    fn shared_worktree_sessions_collide() {
        let wt = worktree_report(
            Path::new("/repo"),
            None,
            Vec::new(),
            vec![
                agent_proc(100, 100, "codex"),
                agent_proc(200, 200, "claude"),
            ],
        );
        let mut findings = Vec::new();

        add_worktree_findings(&[wt], &mut findings);

        assert_eq!(finding_codes(&findings), vec!["shared_worktree"]);
        assert_eq!(findings[0].severity, Severity::Error);
        let detail = findings[0].detail.as_deref().unwrap();
        assert!(detail.contains("codex pid 100"));
        assert!(detail.contains("claude pid 200"));
    }

    #[test]
    fn same_root_sessions_do_not_collide() {
        let wt = worktree_report(
            Path::new("/repo"),
            None,
            Vec::new(),
            vec![agent_proc(100, 100, "codex"), agent_proc(101, 100, "codex")],
        );
        let mut findings = Vec::new();

        add_worktree_findings(&[wt], &mut findings);

        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn exclusive_claim_conflicts_with_foreign_agent() {
        let claim = claim_ref("other-agent", Kind::Path, Mode::Exclusive, Some(500));
        let wt = worktree_report(
            Path::new("/repo"),
            None,
            vec![claim],
            vec![agent_proc(100, 100, "codex")],
        );
        let mut findings = Vec::new();

        add_worktree_findings(&[wt], &mut findings);

        assert_eq!(finding_codes(&findings), vec!["claim_conflict_live_agent"]);
        assert_eq!(findings[0].severity, Severity::Error);
        assert!(findings[0].message.contains("/repo"));
        assert!(findings[0].message.contains("other-agent"));
    }

    #[test]
    fn exclusive_claim_ignores_own_holder_and_session() {
        let holder = claim_ref("agent-a", Kind::Path, Mode::Exclusive, Some(100));
        let mut session = claim_ref("agent-a", Kind::Path, Mode::Exclusive, None);
        session.session_pid = Some(100);
        let wt = worktree_report(
            Path::new("/repo"),
            None,
            vec![holder, session],
            vec![agent_proc(100, 100, "codex")],
        );
        let mut findings = Vec::new();

        add_worktree_findings(&[wt], &mut findings);

        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn prunable_worktree_warns() {
        let mut wt = worktree_report(Path::new("/repo"), None, Vec::new(), Vec::new());
        wt.prunable = Some("gitdir file points to non-existent location".to_string());
        let mut findings = Vec::new();

        add_worktree_findings(&[wt], &mut findings);

        assert_eq!(finding_codes(&findings), vec!["prunable_worktree"]);
        assert_eq!(findings[0].severity, Severity::Warn);
        assert!(findings[0].message.contains("prunable"));
    }

    #[test]
    fn orphan_dirty_worktree_is_informational() {
        let wt = worktree_report(Path::new("/repo"), Some(3), Vec::new(), Vec::new());
        let mut findings = Vec::new();

        add_worktree_findings(&[wt], &mut findings);

        assert_eq!(finding_codes(&findings), vec!["orphan_dirty_worktree"]);
        assert_eq!(findings[0].severity, Severity::Info);
        assert!(findings[0].message.contains("3 uncommitted path(s)"));
    }

    #[test]
    fn claimed_dirty_worktree_is_quiet() {
        let claim = claim_ref("agent-a", Kind::Path, Mode::Exclusive, Some(100));
        let wt = worktree_report(Path::new("/repo"), Some(3), vec![claim], Vec::new());
        let mut findings = Vec::new();

        add_worktree_findings(&[wt], &mut findings);

        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn render_report_lists_sections_and_hides_unclaimed_system_listeners() {
        let mut report = render_fixture(
            Vec::new(),
            vec![port_report(8000, true), port_report(9999, false)],
        );
        report.findings.push(Finding {
            severity: Severity::Warn,
            code: "unclaimed_listener".to_string(),
            message: "known port 8000 is listening".to_string(),
            detail: Some("codex:pid100".to_string()),
        });

        let text = render_report(&report, false, false);

        assert!(text.starts_with("Arbiter scan at "));
        assert!(text.contains("on test-host"));
        assert!(text.contains("LEASES (1 active)"));
        assert!(text.contains("agent-a"));
        assert!(text.contains("WORKTREES (1)"));
        assert!(text.contains("agents=codex:100"));
        assert!(text.contains("PORTS (1)"));
        assert!(text.contains("8000"));
        assert!(
            !text.contains("9999"),
            "unknown unclaimed listener must be hidden by default"
        );
        assert!(text.contains("1 unclaimed system listener(s) hidden"));
        assert!(text.contains("SERVICES (1)"));
        assert!(text.contains("com.kearm.tetra-vllm-tunnel"));
        assert!(text.contains("port=18317"));
        assert!(text.contains("FINDINGS (1)"));
        assert!(text.contains("[warn ] unclaimed_listener"));
        assert!(text.contains("codex:pid100"));

        let all = render_report(&report, false, true);
        assert!(all.contains("PORTS (2)"));
        assert!(all.contains("9999"));
        assert!(!all.contains("hidden"));
    }

    #[test]
    fn render_report_summary_and_strict_note() {
        let findings = vec![
            Finding {
                severity: Severity::Error,
                code: "shared_worktree".to_string(),
                message: "two sessions".to_string(),
                detail: None,
            },
            Finding {
                severity: Severity::Warn,
                code: "stale_git_lock".to_string(),
                message: "stale lock".to_string(),
                detail: Some("age 1h".to_string()),
            },
        ];
        let report = render_fixture(findings, Vec::new());

        let text = render_report(&report, true, false);

        assert!(text.contains("[error] shared_worktree"));
        assert!(text.contains("[warn ] stale_git_lock"));
        assert!(text.contains("        age 1h"));
        assert!(text.contains("summary: 1 error(s), 1 warning(s)"));
        assert!(text.contains("strict mode: warnings are treated as failures"));

        let lenient = render_report(&report, false, false);
        assert!(!lenient.contains("strict mode"));
    }

    #[test]
    fn render_report_empty_report() {
        let report = ScanReport {
            generated_at: 0.0,
            host: "test-host".to_string(),
            leases: Vec::new(),
            waiters: Vec::new(),
            worktrees: Vec::new(),
            ports: Vec::new(),
            services: Vec::new(),
            locks: Vec::new(),
            agents: Vec::new(),
            findings: Vec::new(),
        };

        let text = render_report(&report, true, false);

        assert!(text.contains("LEASES (0 active)"));
        assert!(text.contains("WORKTREES (0)"));
        assert!(text.contains("PORTS (0)"));
        assert!(text.contains("SERVICES (0)"));
        assert!(text.contains("FINDINGS (0)"));
        assert!(text.contains("summary: 0 error(s), 0 warning(s)"));
        assert!(!text.contains("strict mode"));
    }
}
