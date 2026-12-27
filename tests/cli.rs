use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.toml"), "").unwrap();
        Self { dir }
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }

    fn arb(&self, agent: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_arbiter"));
        command
            .arg("--state-dir")
            .arg(self.state())
            .arg("--config")
            .arg(self.config())
            .arg("--agent")
            .arg(agent)
            .env("ARBITER_CONFIG", self.config());
        command
    }

    fn run(&self, agent: &str, args: &[&str]) -> Output {
        self.arb(agent).args(args).output().unwrap()
    }

    fn json(&self, agent: &str, args: &[&str]) -> Value {
        let output = self.arb(agent).arg("--json").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "command failed: {:?}\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn status(&self) -> Value {
        self.json("test:observer", &["status"])
    }

    fn lease_count(&self) -> usize {
        self.status()["leases"].as_array().unwrap().len()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

const BARRIER_SCRIPT: &str = r#"touch "$1"; i=0; while [ ! -e "$2" ] && [ "$i" -lt 200 ]; do sleep 0.05; i=$((i + 1)); done"#;

fn spawn_barrier_run(
    fixture: &Fixture,
    agent: &str,
    cwd: &Path,
    run_args: &[&str],
    started: &Path,
    release: &Path,
) -> Child {
    fixture
        .arb(agent)
        .current_dir(cwd)
        .arg("run")
        .args(run_args)
        .arg("--")
        .args(["sh", "-c", BARRIER_SCRIPT, "sh"])
        .arg(started)
        .arg(release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn wait_for_file(path: &Path) {
    wait_until(|| path.exists().then_some(()));
}

fn active_agents(fixture: &Fixture) -> Vec<String> {
    fixture.status()["leases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|lease| lease["agent"].as_str().unwrap().to_string())
        .collect()
}

fn wait_for_active_agents(fixture: &Fixture, agents: &[&str]) {
    wait_until(|| {
        let active = active_agents(fixture);
        agents
            .iter()
            .all(|agent| active.iter().any(|found| found == agent))
            .then_some(())
    });
}

fn finish(mut child: Child) -> Output {
    wait_until(|| child.try_wait().unwrap().is_some().then_some(()));
    child.wait_with_output().unwrap()
}

fn group_of(fixture: &Fixture, agent: &str) -> String {
    let status = fixture.json(agent, &["status"]);
    status["leases"][0]["group_id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn init_repo(root: &Path) {
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "arbiter@example.invalid"]);
    git(&["config", "user.name", "Arbiter Test"]);
    fs::write(root.join("file.txt"), "one\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
}

#[test]
fn claim_conflict_and_release() {
    let fixture = Fixture::new();
    let output = fixture.run("codex:A", &["claim", "name:shared", "--reason", "first"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let output = fixture.run("claude:B", &["claim", "name:shared"]);
    assert_eq!(output.status.code(), Some(3));
    assert!(
        stderr(&output).contains("held by codex:A"),
        "{}",
        stderr(&output)
    );
    assert_eq!(fixture.lease_count(), 1);

    let group = group_of(&fixture, "codex:A");
    let output = fixture.run("codex:A", &["release", &group]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn shared_claims_coexist_with_exclusive_conflict() {
    let fixture = Fixture::new();
    let path = fixture.dir.path().join("work");
    fs::create_dir(&path).unwrap();
    let spec_ro = format!("path:{}:ro", path.display());
    let spec_rw = format!("path:{}", path.display());

    assert!(fixture.run("a", &["claim", &spec_ro]).status.success());
    assert!(fixture.run("b", &["claim", &spec_ro]).status.success());
    let output = fixture.run("c", &["claim", &spec_rw]);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(fixture.lease_count(), 2);
}

#[test]
fn run_propagates_exit_and_releases() {
    let fixture = Fixture::new();
    let output = fixture.run(
        "codex:A",
        &["run", "--claim", "name:x", "--", "sh", "-c", "exit 7"],
    );
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn run_injects_lease_environment() {
    let fixture = Fixture::new();
    let output = fixture.run(
        "codex:A",
        &[
            "run",
            "--claim",
            "name:env",
            "--",
            "sh",
            "-c",
            "test -n \"$ARBITER_AGENT\" && test -n \"$ARBITER_LEASE_GROUP\"",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn scoped_paths_allow_concurrent_disjoint_writes() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);

    let started_a = fixture.dir.path().join("started-a");
    let started_b = fixture.dir.path().join("started-b");
    let release_a = fixture.dir.path().join("release-a");
    let release_b = fixture.dir.path().join("release-b");

    let first = spawn_barrier_run(
        &fixture,
        "writer-a",
        &repo,
        &["--auto", "--scoped-path", "a.txt"],
        &started_a,
        &release_a,
    );
    wait_for_file(&started_a);

    let second = spawn_barrier_run(
        &fixture,
        "writer-b",
        &repo,
        &["--auto", "--scoped-path", "b.txt"],
        &started_b,
        &release_b,
    );
    wait_for_file(&started_b);
    wait_for_active_agents(&fixture, &["writer-a", "writer-b"]);

    fs::write(&release_a, "go").unwrap();
    fs::write(&release_b, "go").unwrap();
    let first_output = finish(first);
    let second_output = finish(second);

    assert!(
        first_output.status.success(),
        "first failed: {}",
        stderr(&first_output)
    );
    assert!(
        second_output.status.success(),
        "second failed: {}",
        stderr(&second_output)
    );
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn read_only_auto_run_overlaps_scoped_path_run() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);

    let started_scoped = fixture.dir.path().join("started-scoped");
    let release_scoped = fixture.dir.path().join("release-scoped");
    let scoped = spawn_barrier_run(
        &fixture,
        "scoped",
        &repo,
        &["--auto", "--scoped-path", "a.txt"],
        &started_scoped,
        &release_scoped,
    );
    wait_for_file(&started_scoped);

    let started_reader = fixture.dir.path().join("started-reader");
    let release_reader = fixture.dir.path().join("release-reader");
    let reader = spawn_barrier_run(
        &fixture,
        "reader",
        &repo,
        &["--auto", "--read-only"],
        &started_reader,
        &release_reader,
    );
    wait_for_file(&started_reader);
    wait_for_active_agents(&fixture, &["scoped", "reader"]);

    fs::write(&release_scoped, "go").unwrap();
    fs::write(&release_reader, "go").unwrap();
    let scoped_output = finish(scoped);
    let reader_output = finish(reader);

    assert!(
        scoped_output.status.success(),
        "scoped failed: {}",
        stderr(&scoped_output)
    );
    assert!(
        reader_output.status.success(),
        "reader failed: {}",
        stderr(&reader_output)
    );
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn same_scoped_path_conflicts_and_skips_child() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);

    let started = fixture.dir.path().join("started");
    let release = fixture.dir.path().join("release");
    let first = spawn_barrier_run(
        &fixture,
        "first",
        &repo,
        &["--auto", "--scoped-path", "a.txt"],
        &started,
        &release,
    );
    wait_for_file(&started);

    let marker = fixture.dir.path().join("second-ran");
    let output = fixture
        .arb("second")
        .current_dir(&repo)
        .args(["run", "--auto", "--scoped-path", "a.txt", "--", "touch"])
        .arg(&marker)
        .output()
        .unwrap();

    fs::write(&release, "go").unwrap();
    let first_output = finish(first);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(!marker.exists(), "conflicting child executed");
    assert!(
        first_output.status.success(),
        "first failed: {}",
        stderr(&first_output)
    );
}

#[test]
fn overlapping_scoped_paths_conflict_and_skip_child() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    fs::create_dir(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();

    let started = fixture.dir.path().join("started");
    let release = fixture.dir.path().join("release");
    let first = spawn_barrier_run(
        &fixture,
        "first",
        &repo,
        &["--auto", "--scoped-path", "src"],
        &started,
        &release,
    );
    wait_for_file(&started);

    let marker = fixture.dir.path().join("second-ran");
    let output = fixture
        .arb("second")
        .current_dir(&repo)
        .args([
            "run",
            "--auto",
            "--scoped-path",
            "src/lib.rs",
            "--",
            "touch",
        ])
        .arg(&marker)
        .output()
        .unwrap();

    fs::write(&release, "go").unwrap();
    let first_output = finish(first);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(!marker.exists(), "overlapping child executed");
    assert!(
        first_output.status.success(),
        "first failed: {}",
        stderr(&first_output)
    );
}

#[test]
fn unscoped_auto_run_conflicts_with_scoped_path_run() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);

    let started = fixture.dir.path().join("started");
    let release = fixture.dir.path().join("release");
    let first = spawn_barrier_run(
        &fixture,
        "first",
        &repo,
        &["--auto", "--scoped-path", "a.txt"],
        &started,
        &release,
    );
    wait_for_file(&started);

    let marker = fixture.dir.path().join("second-ran");
    let output = fixture
        .arb("second")
        .current_dir(&repo)
        .args(["run", "--auto", "--", "touch"])
        .arg(&marker)
        .output()
        .unwrap();

    fs::write(&release, "go").unwrap();
    let first_output = finish(first);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(!marker.exists(), "unscoped child executed");
    assert!(
        first_output.status.success(),
        "first failed: {}",
        stderr(&first_output)
    );
}

#[test]
fn scoped_path_dot_upgrades_to_worktree_exclusive() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);

    let started = fixture.dir.path().join("started");
    let release = fixture.dir.path().join("release");
    let first = spawn_barrier_run(
        &fixture,
        "first",
        &repo,
        &["--auto", "--scoped-path", "."],
        &started,
        &release,
    );
    wait_for_file(&started);

    let scoped_marker = fixture.dir.path().join("scoped-ran");
    let scoped_output = fixture
        .arb("scoped")
        .current_dir(&repo)
        .args(["run", "--auto", "--scoped-path", "a.txt", "--", "touch"])
        .arg(&scoped_marker)
        .output()
        .unwrap();

    let auto_marker = fixture.dir.path().join("auto-ran");
    let auto_output = fixture
        .arb("auto")
        .current_dir(&repo)
        .args(["run", "--auto", "--", "touch"])
        .arg(&auto_marker)
        .output()
        .unwrap();

    fs::write(&release, "go").unwrap();
    let first_output = finish(first);

    assert_eq!(
        scoped_output.status.code(),
        Some(3),
        "{}",
        stderr(&scoped_output)
    );
    assert!(
        !scoped_marker.exists(),
        "scoped child executed against whole-worktree holder"
    );
    assert_eq!(
        auto_output.status.code(),
        Some(3),
        "{}",
        stderr(&auto_output)
    );
    assert!(
        !auto_marker.exists(),
        "unscoped child executed against whole-worktree holder"
    );
    assert!(
        first_output.status.success(),
        "first failed: {}",
        stderr(&first_output)
    );
}

#[test]
fn scoped_path_with_read_only_is_usage_error() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);

    let output = fixture
        .arb("invalid")
        .current_dir(&repo)
        .args([
            "run",
            "--auto",
            "--scoped-path",
            "a.txt",
            "--read-only",
            "--",
            "true",
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("--scoped-path cannot be combined with --read-only"),
        "unexpected error: {}",
        stderr(&output)
    );
}

#[test]
fn scoped_path_without_auto_claims_path_exclusively() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);

    let started = fixture.dir.path().join("started");
    let release = fixture.dir.path().join("release");
    let first = spawn_barrier_run(
        &fixture,
        "first",
        &repo,
        &["--scoped-path", "a.txt"],
        &started,
        &release,
    );
    wait_for_file(&started);

    let status = fixture.status();
    let leases = status["leases"].as_array().unwrap();
    assert_eq!(
        leases.len(),
        1,
        "scoped path without --auto claimed extra leases"
    );
    assert_eq!(leases[0]["kind"].as_str().unwrap(), "path");
    assert_eq!(leases[0]["mode"].as_str().unwrap(), "exclusive");

    let marker = fixture.dir.path().join("second-ran");
    let output = fixture
        .arb("second")
        .current_dir(&repo)
        .args(["run", "--scoped-path", "a.txt", "--", "touch"])
        .arg(&marker)
        .output()
        .unwrap();

    fs::write(&release, "go").unwrap();
    let first_output = finish(first);

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(!marker.exists(), "overlapping child executed");
    assert!(
        first_output.status.success(),
        "first failed: {}",
        stderr(&first_output)
    );
}

#[test]
fn conflict_prevents_child_execution() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .run("codex:A", &["claim", "name:x"])
            .status
            .success()
    );
    let marker = fixture.dir.path().join("marker");
    let output = fixture.run(
        "claude:B",
        &[
            "run",
            "--claim",
            "name:x",
            "--",
            "sh",
            "-c",
            &format!("touch {}", marker.display()),
        ],
    );
    assert_eq!(output.status.code(), Some(3));
    assert!(!marker.exists());
}

#[test]
fn waiter_acquires_after_release() {
    let fixture = Fixture::new();
    assert!(fixture.run("a", &["claim", "name:queued"]).status.success());
    let mut waiter = fixture
        .arb("b")
        .args(["claim", "name:queued", "--wait", "5s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(400));
    let group = group_of(&fixture, "a");
    assert!(fixture.run("a", &["release", &group]).status.success());
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if waiter.try_wait().unwrap().is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "waiter did not acquire");
        thread::sleep(Duration::from_millis(100));
    }
    let output = waiter.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.lease_count(), 1);
}

#[test]
fn dead_holder_is_reaped() {
    let fixture = Fixture::new();
    let mut holder = fixture
        .arb("a")
        .args(["run", "--claim", "name:dead", "--", "sleep", "30"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let lease = loop {
        let status = fixture.status();
        if let Some(lease) = status["leases"].as_array().and_then(|l| l.first()) {
            if lease["pid"].as_u64().is_some() {
                break lease.clone();
            }
        }
        assert!(Instant::now() < deadline, "lease never acquired");
        thread::sleep(Duration::from_millis(50));
    };
    let child_pid = lease["pid"].as_u64().unwrap() as i32;
    unsafe {
        libc::kill(child_pid, libc::SIGKILL);
    }
    let _ = holder.kill();
    let _ = holder.wait();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if fixture.lease_count() == 0 {
            return;
        }
        assert!(Instant::now() < deadline, "dead lease was not reaped");
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn pool_capacity_is_enforced() {
    let fixture = Fixture::new();
    fs::write(fixture.config(), "[pools]\nbuild = 2\n").unwrap();
    assert!(fixture.run("a", &["claim", "pool:build"]).status.success());
    assert!(fixture.run("b", &["claim", "pool:build"]).status.success());
    let output = fixture.run("c", &["claim", "pool:build"]);
    assert_eq!(output.status.code(), Some(3));
    assert!(
        stderr(&output).contains("pool is full"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn git_guard_denies_cross_agent_checkout() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    let spec = format!("worktree:{}", repo.display());
    assert!(fixture.run("codex:A", &["claim", &spec]).status.success());

    let output = fixture.run(
        "claude:B",
        &[
            "git",
            "-C",
            repo.to_str().unwrap(),
            "checkout",
            "-b",
            "stolen",
        ],
    );
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("held by codex:A"),
        "{}",
        stderr(&output)
    );

    let output = fixture.run(
        "claude:B",
        &["git", "-C", repo.to_str().unwrap(), "status", "--short"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn git_guard_verifies_branch_before_commit() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    let spec = format!("worktree:{}", repo.display());
    assert!(fixture.run("codex:A", &["claim", &spec]).status.success());

    let output = fixture.run(
        "codex:A",
        &[
            "git",
            "-C",
            repo.to_str().unwrap(),
            "commit",
            "--allow-empty",
            "-m",
            "ok",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));

    let status = Command::new("git")
        .args(["checkout", "-q", "-b", "flipped"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(status.success());

    let output = fixture.run(
        "codex:A",
        &[
            "git",
            "-C",
            repo.to_str().unwrap(),
            "commit",
            "--allow-empty",
            "-m",
            "nope",
        ],
    );
    assert_eq!(output.status.code(), Some(3));
    assert!(
        stderr(&output).contains("HEAD is on"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn git_clean_requires_a_claim() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    fs::write(repo.join("untracked.txt"), "x").unwrap();

    let output = fixture.run("a", &["git", "-C", repo.to_str().unwrap(), "clean", "-n"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let output = fixture.run("a", &["git", "-C", repo.to_str().unwrap(), "clean", "-fd"]);
    assert_eq!(output.status.code(), Some(3));
    assert!(repo.join("untracked.txt").exists());
}

#[test]
fn scan_detects_two_live_sessions_in_one_worktree() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    let bin = fixture.dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink("/bin/sleep", bin.join("codex")).unwrap();
    std::os::unix::fs::symlink("/bin/sleep", bin.join("claude")).unwrap();

    let mut first = Command::new(bin.join("codex"))
        .arg("120")
        .current_dir(&repo)
        .spawn()
        .unwrap();
    let mut second = Command::new(bin.join("claude"))
        .arg("120")
        .current_dir(&repo)
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(400));

    let output = fixture.run(
        "observer",
        &[
            "--json",
            "scan",
            "--root",
            repo.to_str().unwrap(),
            "--no-dirty",
            "--check",
        ],
    );
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let codes: Vec<&str> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| finding["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"shared_worktree"), "findings: {codes:?}");

    let _ = first.kill();
    let _ = second.kill();
    let _ = first.wait();
    let _ = second.wait();
}

#[test]
fn scan_is_clean_for_a_single_claim() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    let spec = format!("worktree:{}", repo.display());
    assert!(fixture.run("a", &["claim", &spec]).status.success());
    let output = fixture.run(
        "observer",
        &[
            "--json",
            "scan",
            "--root",
            repo.to_str().unwrap(),
            "--no-dirty",
            "--check",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn service_dry_run_does_not_claim_or_restart() {
    let fixture = Fixture::new();
    fs::write(
        fixture.config(),
        r#"
[services."demo"]
port = 18123
health_url = "http://127.0.0.1:18123/health"
"#,
    )
    .unwrap();
    let output = fixture.run("a", &["service", "restart", "demo", "--dry-run"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn init_writes_repo_config() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("project");
    fs::create_dir(&repo).unwrap();
    let output = fixture.run("a", &["init", "--dir", repo.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let config = fs::read_to_string(repo.join(".arbiter.toml")).unwrap();
    assert!(config.contains("[project]"));
    let output = fixture.run("a", &["init", "--dir", repo.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(5));
}

#[test]
fn shim_install_links_arbiter() {
    let fixture = Fixture::new();
    let bin = fixture.dir.path().join("shim");
    let output = fixture.run("a", &["shim", "install", "--dir", bin.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let link = bin.join("git");
    assert!(link.is_symlink());
    let target = fs::canonicalize(&link).unwrap();
    assert_eq!(
        target,
        fs::canonicalize(env!("CARGO_BIN_EXE_arbiter")).unwrap()
    );
    let output = fixture.run(
        "a",
        &["shim", "uninstall", "--path", link.to_str().unwrap()],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!link.exists());
}

#[test]
fn status_here_filters_unrelated_paths() {
    let fixture = Fixture::new();
    let here = fixture.dir.path().join("here");
    let elsewhere = fixture.dir.path().join("elsewhere");
    fs::create_dir(&here).unwrap();
    fs::create_dir(&elsewhere).unwrap();
    assert!(
        fixture
            .run("a", &["claim", &format!("path:{}", here.display())])
            .status
            .success()
    );
    assert!(
        fixture
            .run("b", &["claim", &format!("path:{}", elsewhere.display())])
            .status
            .success()
    );
    let output = fixture
        .arb("observer")
        .args(["--json", "status", "--here"])
        .current_dir(&here)
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["leases"].as_array().unwrap().len(), 1);
}

#[test]
fn worktree_claims_do_not_cover_sibling_worktrees() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    let linked = repo.join(".worktrees/other");
    let status = Command::new("git")
        .args([
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            linked.to_str().unwrap(),
        ])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(status.success());

    assert!(
        fixture
            .run("a", &["claim", &format!("worktree:{}", repo.display())])
            .status
            .success()
    );
    let output = fixture.run("b", &["claim", &format!("worktree:{}", linked.display())]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.lease_count(), 2);
}

#[test]
fn git_checkout_updates_the_session_branch() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    assert!(
        fixture
            .run(
                "codex:A",
                &["claim", &format!("worktree:{}", repo.display())]
            )
            .status
            .success()
    );
    let output = fixture.run(
        "codex:A",
        &[
            "git",
            "-C",
            repo.to_str().unwrap(),
            "checkout",
            "-q",
            "-b",
            "next",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let output = fixture.run(
        "codex:A",
        &[
            "git",
            "-C",
            repo.to_str().unwrap(),
            "commit",
            "--allow-empty",
            "-m",
            "on next",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn git_clean_refuses_a_live_agent_in_the_worktree() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    fs::write(repo.join("untracked.txt"), "x").unwrap();
    let bin = fixture.dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink("/bin/sleep", bin.join("codex")).unwrap();
    let mut live = Command::new(bin.join("codex"))
        .arg("120")
        .current_dir(&repo)
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(300));

    assert!(
        fixture
            .run("a", &["claim", &format!("worktree:{}", repo.display())])
            .status
            .success()
    );
    let output = fixture.run("a", &["git", "-C", repo.to_str().unwrap(), "clean", "-fd"]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(repo.join("untracked.txt").exists());

    let _ = live.kill();
    let _ = live.wait();
}

#[test]
fn service_restart_parses_prometheus_idle_metrics() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let server = thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buffer = [0u8; 1024];
                    let _ = stream.read(&mut buffer);
                    let request = String::from_utf8_lossy(&buffer);
                    let (status, body) = if request.starts_with("GET /metrics") {
                        ("200 OK", "ccr_active_requests 0\n")
                    } else if request.starts_with("GET /health") {
                        ("200 OK", "ok")
                    } else {
                        ("404 Not Found", "no")
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let pid_file = fixture.dir.path().join("launchd.pid");
    let script = fixture.dir.path().join("launchctl");
    let invocation_file = fixture.dir.path().join("launchctl-invocation");
    fs::write(
        &script,
        format!(
            r#"#!/bin/bash
state="{}"
invocations="{}"
if [ "$1" = "list" ]; then
  if [ -f "$state" ]; then echo "\"PID\" = $(cat "$state");"; else echo "\"PID\" = 0;"; fi
  exit 0
fi
if [ "$1" = "kickstart" ]; then
  echo 4242 > "$state"
  printf '%s\n' "$@" > "$invocations"
  exit 0
fi
exit 1
"#,
            pid_file.display(),
            invocation_file.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        fixture.config(),
        format!(
            r#"[services."demo"]
port = {port}
idle_url = "http://127.0.0.1:{port}/metrics"
idle_key = "ccr_active_requests"
health_url = "http://127.0.0.1:{port}/health"
idle_timeout = "2s"
health_timeout = "2s"
"#
        ),
    )
    .unwrap();

    let output = fixture
        .arb("a")
        .env("ARBITER_LAUNCHCTL_BIN", &script)
        .args(["--json", "service", "restart", "demo"])
        .output()
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    assert!(output.status.success(), "{}", stderr(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["after_pid"], 4242);
    assert_eq!(report["dry_run"], false);
    let invocation_lines: Vec<_> = fs::read_to_string(&invocation_file)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(invocation_lines[0], "kickstart");
    assert_eq!(invocation_lines[1], "-k");
    assert!(invocation_lines[2].starts_with("gui/"));
    assert!(invocation_lines[2].ends_with("/demo"));
    assert_eq!(fixture.lease_count(), 0);
}

fn wait_until<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "condition was not met before the deadline"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn waiter_count(fixture: &Fixture) -> usize {
    fixture.status()["waiters"]
        .as_array()
        .map(|waiters| waiters.len())
        .unwrap_or(0)
}

fn wait_for_waiters(fixture: &Fixture, count: usize) {
    wait_until(|| (waiter_count(fixture) >= count).then_some(()));
}

fn error_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stderr)
        .unwrap_or_else(|_| panic!("stderr is not JSON: {}", stderr(output)))
}

fn event_kinds(fixture: &Fixture, kind: &str) -> Vec<Value> {
    let events = fixture.json("observer", &["log", "--limit", "100"]);
    events
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"].as_str() == Some(kind))
        .cloned()
        .collect()
}

fn first_lease_with_class(fixture: &Fixture, class: &str) -> Option<Value> {
    fixture.status()["leases"].as_array().and_then(|leases| {
        leases
            .iter()
            .find(|lease| lease["class"].as_str() == Some(class))
            .cloned()
    })
}

#[test]
fn resident_conflicting_claim_never_evicts() {
    let fixture = Fixture::new();
    let output = fixture.run(
        "a",
        &[
            "claim",
            "name:r",
            "--class",
            "resident",
            "--ttl",
            "1h",
            "--reason",
            "training run",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let before = fixture.status();
    let group = before["leases"][0]["group_id"]
        .as_str()
        .unwrap()
        .to_string();
    let expires = before["leases"][0]["expires_at"].as_f64().unwrap();

    let blocked = fixture.run("b", &["claim", "name:r"]);
    assert_eq!(blocked.status.code(), Some(3), "{}", stderr(&blocked));
    assert!(
        stderr(&blocked).contains("held by a"),
        "{}",
        stderr(&blocked)
    );

    let after = fixture.status();
    let leases = after["leases"].as_array().unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0]["group_id"].as_str().unwrap(), group);
    assert_eq!(leases[0]["class"].as_str().unwrap(), "resident");
    assert_eq!(leases[0]["expires_at"].as_f64().unwrap(), expires);
    assert!(event_kinds(&fixture, "lease.released").is_empty());
}

#[test]
fn resident_shared_reader_coexists_with_normal_shared_claim() {
    let fixture = Fixture::new();
    let path = fixture.dir.path().join("shared");
    fs::create_dir(&path).unwrap();
    let spec = format!("path:{}:ro", path.display());
    assert!(
        fixture
            .run("a", &["claim", &spec, "--class", "resident", "--ttl", "1h"])
            .status
            .success()
    );
    assert!(fixture.run("b", &["claim", &spec]).status.success());

    let status = fixture.status();
    let leases = status["leases"].as_array().unwrap().clone();
    assert_eq!(leases.len(), 2);
    let classes: Vec<&str> = leases
        .iter()
        .filter_map(|lease| lease["class"].as_str())
        .collect();
    assert!(classes.contains(&"resident"));
    assert!(classes.contains(&"normal"));
}

#[test]
fn resident_wait_times_out_without_displacement() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .run(
                "a",
                &["claim", "name:wait", "--class", "resident", "--ttl", "1h"]
            )
            .status
            .success()
    );
    let output = fixture.run("b", &["claim", "name:wait", "--wait", "1s"]);
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let status = fixture.status();
    let leases = status["leases"].as_array().unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0]["class"].as_str().unwrap(), "resident");
}

#[test]
fn opportunistic_waiter_is_superseded_by_normal_waiter() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .run("holder", &["claim", "name:sup"])
            .status
            .success()
    );

    let mut op = fixture
        .arb("op")
        .arg("--json")
        .args([
            "claim",
            "name:sup",
            "--class",
            "opportunistic",
            "--wait",
            "10s",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_waiters(&fixture, 1);

    let normal = fixture
        .arb("norm")
        .arg("--json")
        .args(["claim", "name:sup", "--class", "normal", "--wait", "10s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until(|| op.try_wait().unwrap().is_some().then_some(()));
    let op_output = op.wait_with_output().unwrap();
    assert_eq!(op_output.status.code(), Some(3), "{}", stderr(&op_output));
    let error = error_json(&op_output);
    assert_eq!(error["error"]["kind"].as_str().unwrap(), "superseded");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("normal"),
        "{}",
        stderr(&op_output)
    );
    assert_eq!(event_kinds(&fixture, "waiter.superseded").len(), 1);

    let group = group_of(&fixture, "holder");
    assert!(fixture.run("holder", &["release", &group]).status.success());
    let normal_output = normal.wait_with_output().unwrap();
    assert!(normal_output.status.success(), "{}", stderr(&normal_output));
    let lease = first_lease_with_class(&fixture, "normal").unwrap();
    assert_eq!(lease["agent"].as_str().unwrap(), "norm");
}

#[test]
fn resident_waiter_admitted_before_earlier_normal_waiter() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .run("holder", &["claim", "name:order"])
            .status
            .success()
    );

    let mut normal = fixture
        .arb("normal")
        .arg("--json")
        .args(["claim", "name:order", "--class", "normal", "--wait", "15s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_waiters(&fixture, 1);

    let mut resident = fixture
        .arb("resident")
        .arg("--json")
        .args([
            "claim",
            "name:order",
            "--class",
            "resident",
            "--ttl",
            "1h",
            "--wait",
            "15s",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_waiters(&fixture, 2);

    let group = group_of(&fixture, "holder");
    assert!(fixture.run("holder", &["release", &group]).status.success());

    let resident_lease = wait_until(|| first_lease_with_class(&fixture, "resident"));
    assert_eq!(resident_lease["agent"].as_str().unwrap(), "resident");
    assert!(
        normal.try_wait().unwrap().is_none(),
        "normal waiter barged past the resident"
    );

    let resident_group = resident_lease["group_id"].as_str().unwrap().to_string();
    assert!(
        fixture
            .run("resident", &["release", &resident_group])
            .status
            .success()
    );
    let normal_output = normal.wait_with_output().unwrap();
    assert!(normal_output.status.success(), "{}", stderr(&normal_output));
    let _ = resident.wait();
    assert!(first_lease_with_class(&fixture, "normal").is_some());
}

#[test]
fn zero_wait_claim_respects_higher_precedence_waiter() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .run("holder", &["claim", "name:precedence"])
            .status
            .success()
    );
    let waiter = fixture
        .arb("resident")
        .args([
            "claim",
            "name:precedence",
            "--class",
            "resident",
            "--ttl",
            "1h",
            "--wait",
            "15s",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_waiters(&fixture, 1);

    let output = fixture
        .arb("newcomer")
        .arg("--json")
        .args(["claim", "name:precedence"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let error = error_json(&output);
    assert_eq!(
        error["error"]["kind"].as_str().unwrap(),
        "waiter_precedence"
    );
    assert_eq!(waiter_count(&fixture), 1);

    let group = group_of(&fixture, "holder");
    assert!(fixture.run("holder", &["release", &group]).status.success());
    let waiter_output = waiter.wait_with_output().unwrap();
    assert!(waiter_output.status.success(), "{}", stderr(&waiter_output));
}

#[test]
fn opportunistic_holder_yields_renewal_to_resident_waiter() {
    let fixture = Fixture::new();
    let claimed = fixture.run(
        "op",
        &[
            "claim",
            "name:yield",
            "--class",
            "opportunistic",
            "--ttl",
            "30m",
        ],
    );
    assert!(claimed.status.success(), "{}", stderr(&claimed));
    let group = group_of(&fixture, "op");
    let mut waiter = fixture
        .arb("resident")
        .args([
            "claim",
            "name:yield",
            "--class",
            "resident",
            "--ttl",
            "1h",
            "--wait",
            "15s",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_waiters(&fixture, 1);

    let output = fixture
        .arb("op")
        .arg("--json")
        .args(["renew", &group, "--ttl", "30m"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
    let error = error_json(&output);
    assert_eq!(error["error"]["kind"].as_str().unwrap(), "yielded");
    assert_eq!(fixture.lease_count(), 1);
    assert_eq!(event_kinds(&fixture, "lease.renew_refused").len(), 1);

    let _ = waiter.kill();
    let _ = waiter.wait();
    assert!(fixture.run("op", &["release", &group]).status.success());
}

#[test]
fn resident_lease_with_live_pid_survives_ttl_expiry() {
    let fixture = Fixture::new();
    let pid = std::process::id().to_string();
    let output = fixture.run(
        "a",
        &[
            "claim",
            "name:live",
            "--class",
            "resident",
            "--pid",
            &pid,
            "--ttl",
            "1s",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    thread::sleep(Duration::from_millis(1600));

    let status = fixture.status();
    let leases = status["leases"].as_array().unwrap();
    assert_eq!(
        leases.len(),
        1,
        "resident lease was reaped while its holder was alive"
    );
    assert_eq!(leases[0]["class"].as_str().unwrap(), "resident");
    let group = leases[0]["group_id"].as_str().unwrap().to_string();
    assert!(fixture.run("a", &["release", &group]).status.success());
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn opportunistic_lease_expires_at_ttl() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .run(
                "a",
                &[
                    "claim",
                    "name:exp",
                    "--class",
                    "opportunistic",
                    "--ttl",
                    "1s"
                ]
            )
            .status
            .success()
    );
    thread::sleep(Duration::from_millis(1600));
    assert_eq!(fixture.lease_count(), 0);
    assert!(event_kinds(&fixture, "lease.expired").iter().any(|event| {
        event["detail"]
            .as_str()
            .unwrap_or("")
            .contains("opportunistic")
    }));
}

#[test]
fn release_all_force_skips_resident_unless_included() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .run(
                "a",
                &["claim", "name:ra1", "--class", "resident", "--ttl", "1h"]
            )
            .status
            .success()
    );
    assert!(fixture.run("b", &["claim", "name:ra2"]).status.success());

    let output = fixture.run("operator", &["release", "--all", "--force"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let status = fixture.status();
    let leases = status["leases"].as_array().unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0]["class"].as_str().unwrap(), "resident");

    let output = fixture.run(
        "operator",
        &["release", "--all", "--force", "--include-resident"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn release_force_on_resident_requires_include_resident() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .run(
                "a",
                &["claim", "name:rf", "--class", "resident", "--ttl", "1h"]
            )
            .status
            .success()
    );
    let group = group_of(&fixture, "a");

    let refused = fixture.run("operator", &["release", &group, "--force"]);
    assert_eq!(refused.status.code(), Some(5), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("resident"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(fixture.lease_count(), 1);

    let released = fixture.run(
        "operator",
        &["release", &group, "--force", "--include-resident"],
    );
    assert!(released.status.success(), "{}", stderr(&released));
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn release_mine_skips_resident_unless_included() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .run(
                "a",
                &["claim", "name:rm", "--class", "resident", "--ttl", "1h"]
            )
            .status
            .success()
    );
    let output = fixture.run("a", &["release", "--mine"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.lease_count(), 1);

    let output = fixture.run("a", &["release", "--mine", "--include-resident"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn class_validation_and_resident_ttl_requirement() {
    let fixture = Fixture::new();
    let bogus = fixture.run("a", &["claim", "name:bogus", "--class", "bogus"]);
    assert_eq!(bogus.status.code(), Some(2));
    assert!(
        stderr(&bogus).contains("resident, normal, or opportunistic"),
        "{}",
        stderr(&bogus)
    );

    let no_ttl = fixture.run("a", &["claim", "name:notttl", "--class", "resident"]);
    assert_eq!(no_ttl.status.code(), Some(2));
    assert!(
        stderr(&no_ttl).contains("--pid or an explicit --ttl"),
        "{}",
        stderr(&no_ttl)
    );

    let bad_pid = fixture.run(
        "a",
        &[
            "claim",
            "name:badpid",
            "--class",
            "resident",
            "--pid",
            "999999",
        ],
    );
    assert_eq!(bad_pid.status.code(), Some(2));
    assert!(
        stderr(&bad_pid).contains("not running"),
        "{}",
        stderr(&bad_pid)
    );
}

#[test]
fn json_schema_v2_carries_class() {
    let fixture = Fixture::new();
    let claimed = fixture.json(
        "a",
        &["claim", "name:j", "--class", "resident", "--ttl", "1h"],
    );
    assert_eq!(claimed["schema_version"].as_u64().unwrap(), 2);
    assert_eq!(claimed["class"].as_str().unwrap(), "resident");
    assert_eq!(claimed["leases"][0]["class"].as_str().unwrap(), "resident");

    let status = fixture.status();
    assert_eq!(status["schema_version"].as_u64().unwrap(), 2);
    assert_eq!(status["leases"][0]["class"].as_str().unwrap(), "resident");

    let doctor = fixture.json("observer", &["doctor"]);
    assert_eq!(doctor["db_schema_version"].as_u64().unwrap(), 2);
    assert_eq!(doctor["resident_leases"].as_u64().unwrap(), 1);

    let check = fixture
        .arb("observer")
        .arg("--json")
        .arg("check")
        .arg("name:j")
        .output()
        .unwrap();
    assert_eq!(check.status.code(), Some(3));
    let check: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(check["schema_version"].as_u64().unwrap(), 2);
    assert_eq!(
        check["conflicts"][0]["holder"]["class"].as_str().unwrap(),
        "resident"
    );

    let released = fixture.json("a", &["release", "--mine", "--include-resident"]);
    assert_eq!(released["schema_version"].as_u64().unwrap(), 2);
    assert_eq!(
        released["released"][0]["class"].as_str().unwrap(),
        "resident"
    );
}

#[test]
fn default_class_is_normal_for_legacy_calls() {
    let fixture = Fixture::new();
    let output = fixture.run("a", &["claim", "name:legacy"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let status = fixture.status();
    assert_eq!(status["leases"][0]["class"].as_str().unwrap(), "normal");

    let blocked = fixture.run("b", &["claim", "name:legacy"]);
    assert_eq!(blocked.status.code(), Some(3), "{}", stderr(&blocked));
    assert_eq!(fixture.lease_count(), 1);
}

#[test]
fn run_resident_binds_child_pid_and_reaps_when_child_dies() {
    let fixture = Fixture::new();
    let mut runner = fixture
        .arb("a")
        .args([
            "run", "--claim", "name:rr", "--class", "resident", "--", "sleep", "30",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let lease = wait_until(|| {
        fixture.status()["leases"]
            .as_array()
            .and_then(|leases| {
                leases.iter().find(|lease| {
                    lease["class"].as_str() == Some("resident") && lease["pid"].as_u64().is_some()
                })
            })
            .cloned()
    });
    let child_pid = lease["pid"].as_u64().unwrap() as i32;
    unsafe {
        libc::kill(child_pid, libc::SIGKILL);
    }
    let _ = runner.wait();
    wait_until(|| (fixture.lease_count() == 0).then_some(()));
    let reaped = event_kinds(&fixture, "lease.reaped_dead")
        .iter()
        .any(|event| event["detail"].as_str().unwrap_or("").contains("resident"));
    let released = event_kinds(&fixture, "lease.released")
        .iter()
        .any(|event| event["detail"].as_str().unwrap_or("").contains("resident"));
    assert!(reaped || released, "resident lease left no audit trail");
}

#[test]
fn git_claims_are_class_normal() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    let output = fixture.run(
        "a",
        &[
            "git",
            "-C",
            repo.to_str().unwrap(),
            "commit",
            "--allow-empty",
            "-m",
            "ok",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let acquired = event_kinds(&fixture, "claim.acquired");
    assert!(!acquired.is_empty());
    assert!(
        acquired.iter().all(|event| event["detail"]
            .as_str()
            .unwrap_or("")
            .contains("\"class\":\"normal\"")),
        "git claim was not class normal: {acquired:?}"
    );
}

/// Fake launchd plus an HTTP server whose `/metrics` answers `metrics_body`
/// and `/health` answers 200 ok. Returns the fixture, the fake launchctl path,
/// the kickstart-invocation record path, a stop flag, and the server thread.
fn restart_fixture(
    metrics_body: &'static str,
) -> (
    Fixture,
    PathBuf,
    PathBuf,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread::JoinHandle<()>,
) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let server = thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buffer = [0u8; 1024];
                    let _ = stream.read(&mut buffer);
                    let request = String::from_utf8_lossy(&buffer);
                    let (status, body) = if request.starts_with("GET /metrics") {
                        ("200 OK", metrics_body)
                    } else if request.starts_with("GET /health") {
                        ("200 OK", "ok")
                    } else {
                        ("404 Not Found", "no")
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let script = fixture.dir.path().join("launchctl");
    let invocation_file = fixture.dir.path().join("launchctl-invocation");
    let pid_file = fixture.dir.path().join("launchd.pid");
    fs::write(
        &script,
        format!(
            r#"#!/bin/bash
state="{state}"
invocations="{invocations}"
if [ "$1" = "list" ]; then
  if [ -f "$state" ]; then echo "\"PID\" = $(cat "$state");"; else echo "\"PID\" = 0;"; fi
  exit 0
fi
if [ "$1" = "kickstart" ]; then
  echo 4242 > "$state"
  printf '%s\n' "$@" > "$invocations"
  exit 0
fi
exit 1
"#,
            state = pid_file.display(),
            invocations = invocation_file.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        fixture.config(),
        format!(
            r#"[services."demo"]
port = {port}
idle_url = "http://127.0.0.1:{port}/metrics"
idle_key = "ccr_active_requests"
health_url = "http://127.0.0.1:{port}/health"
idle_timeout = "1s"
health_timeout = "2s"
"#
        ),
    )
    .unwrap();
    (fixture, script, invocation_file, stop, server)
}

#[test]
fn service_restart_force_skips_a_busy_idle_gate() {
    use std::sync::atomic::Ordering;

    let (fixture, script, invocation_file, stop, server) =
        restart_fixture("ccr_active_requests 5\n");
    let output = fixture
        .arb("a")
        .env("ARBITER_LAUNCHCTL_BIN", &script)
        .args(["--json", "service", "restart", "demo", "--force"])
        .output()
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    assert!(output.status.success(), "{}", stderr(&output));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["after_pid"], 4242);
    assert_eq!(report["forced"], true);
    assert!(
        report["idle_waited_secs"].as_f64().unwrap() < 1.0,
        "force must not wait out the idle timeout"
    );
    assert!(
        invocation_file.exists(),
        "force must still kickstart the service"
    );
    assert_eq!(fixture.lease_count(), 0, "lease must be released");
}

#[test]
fn service_restart_without_force_times_out_on_a_busy_idle_gate() {
    use std::sync::atomic::Ordering;

    let (fixture, script, invocation_file, stop, server) =
        restart_fixture("ccr_active_requests 5\n");
    let started = Instant::now();
    let output = fixture
        .arb("a")
        .env("ARBITER_LAUNCHCTL_BIN", &script)
        .args(["--json", "service", "restart", "demo"])
        .output()
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();
    assert!(
        !output.status.success(),
        "a busy idle gate must time out without --force"
    );
    assert!(
        !invocation_file.exists(),
        "no kickstart may run when the idle gate blocks"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "the gate must actually wait out the idle timeout"
    );
}
