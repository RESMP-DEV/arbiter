use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, params};
use serde_json::Value;
use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
}

fn isolate_git(command: &mut Command) -> &mut Command {
    // The fixture repositories must be reachable regardless of the
    // caller's ambient Git overrides: these variables redirect repository
    // location and index state before any cwd takes effect.
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
    ] {
        command.env_remove(key);
    }
    command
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

    fn db(&self) -> PathBuf {
        self.state().join("state.sqlite3")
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
        isolate_git(&mut command);
        command
    }

    fn run(&self, agent: &str, args: &[&str]) -> Output {
        self.arb(agent).args(args).output().unwrap()
    }

    fn json(&self, agent: &str, args: &[&str]) -> Value {
        let output = self.arb(agent).arg("--json").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "command failed: {args:?}\nstdout: {}\nstderr: {}",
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

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn json_output(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "command failed\nstdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn error_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stderr)
        .unwrap_or_else(|_| panic!("stderr is not JSON: {}", stderr(output)))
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

fn wait_for_file(path: &Path) {
    wait_until(|| path.exists().then_some(()));
}

fn finish(mut child: Child) -> Output {
    wait_until(|| child.try_wait().unwrap().is_some().then_some(()));
    child.wait_with_output().unwrap()
}

fn active_agents(fixture: &Fixture) -> Vec<String> {
    fixture.status()["leases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|lease| lease["agent"].as_str().unwrap().to_string())
        .collect()
}

fn first_lease_id(fixture: &Fixture) -> String {
    fixture.status()["leases"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn db_scalar_string(fixture: &Fixture, sql: &str, parameter: &str) -> String {
    let conn = Connection::open(fixture.db()).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.query_row(sql, params![parameter], |row| row.get(0))
        .unwrap()
}

fn db_lease_count(fixture: &Fixture) -> usize {
    let conn = Connection::open(fixture.db()).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    let count: i64 = conn
        .query_row("SELECT count(*) FROM leases", [], |row| row.get(0))
        .unwrap();
    count as usize
}

fn read_meta(fixture: &Fixture, lease_id: &str) -> String {
    db_scalar_string(fixture, "SELECT meta FROM leases WHERE id = ?1", lease_id)
}

fn write_meta(fixture: &Fixture, lease_id: &str, raw: &str) {
    let conn = Connection::open(fixture.db()).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute(
        "UPDATE leases SET meta = ?1 WHERE id = ?2",
        params![raw, lease_id],
    )
    .unwrap();
}

fn init_repo(root: &Path) {
    let git = |args: &[&str]| {
        let mut command = Command::new("git");
        let status = isolate_git(&mut command)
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

const GATE_SCRIPT: &str = r#"while [ ! -e "$1" ]; do sleep 0.01; done; shift; exec "$@""#;

fn gated_arb(fixture: &Fixture, agent: &str, args: &[&str], release: &Path) -> Child {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(GATE_SCRIPT)
        .arg("sh")
        .arg(release)
        .arg(env!("CARGO_BIN_EXE_arbiter"))
        .arg("--state-dir")
        .arg(fixture.state())
        .arg("--config")
        .arg(fixture.config())
        .arg("--agent")
        .arg(agent)
        .arg("--json")
        .args(args)
        .env("ARBITER_CONFIG", fixture.config())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.spawn().unwrap()
}

#[test]
fn arb_oracle_01_disjoint_scoped_writes_allowed_and_overlap_denied() {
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

    let active = active_agents(&fixture);
    assert!(
        active.iter().any(|agent| agent == "writer-a"),
        "writer-a missing from active leases: {active:?}"
    );
    assert!(
        active.iter().any(|agent| agent == "writer-b"),
        "writer-b missing from active leases: {active:?}"
    );

    fs::write(&release_a, b"go").unwrap();
    fs::write(&release_b, b"go").unwrap();
    let first_output = finish(first);
    assert!(
        first_output.status.success(),
        "disjoint writer-a failed: {}",
        stderr(&first_output)
    );
    let second_output = finish(second);
    assert!(
        second_output.status.success(),
        "disjoint writer-b failed: {}",
        stderr(&second_output)
    );
    assert_eq!(fixture.lease_count(), 0);

    let started_c = fixture.dir.path().join("started-c");
    let started_d = fixture.dir.path().join("started-d");
    let release_c = fixture.dir.path().join("release-c");
    let release_d = fixture.dir.path().join("release-d");
    let holder = spawn_barrier_run(
        &fixture,
        "overlap-a",
        &repo,
        &["--auto", "--scoped-path", "c.txt"],
        &started_c,
        &release_c,
    );
    wait_for_file(&started_c);

    let denied = spawn_barrier_run(
        &fixture,
        "overlap-b",
        &repo,
        &["--auto", "--scoped-path", "c.txt"],
        &started_d,
        &release_d,
    );
    let denied_output = finish(denied);
    assert_eq!(
        denied_output.status.code(),
        Some(3),
        "overlapping scoped write was not denied: {}",
        stderr(&denied_output)
    );
    assert!(
        !started_d.exists(),
        "denied writer spawned its child command"
    );

    fs::write(&release_c, b"go").unwrap();
    let holder_output = finish(holder);
    assert!(
        holder_output.status.success(),
        "overlap holder failed: {}",
        stderr(&holder_output)
    );
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn arb_oracle_02_scoped_path_rejects_modifiers_and_prefixes() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let plain = repo.join("plain.txt");
    let plain_marker = fixture.dir.path().join("plain-marker");
    let output = fixture.run(
        "plain",
        &[
            "run",
            "--claim",
            "name:oracle-02-plain",
            "--scoped-path",
            plain.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            &format!("touch {}", plain_marker.display()),
        ],
    );
    assert!(
        output.status.success(),
        "plain scoped path failed: {}",
        stderr(&output)
    );
    assert!(plain_marker.exists());
    assert_eq!(fixture.lease_count(), 0);

    for (index, bad) in [
        "/tmp/scoped:ro",
        "/tmp/scoped:rw",
        "/tmp/scoped:shared",
        "/tmp/scoped:exclusive",
        "/tmp/scoped:exact",
        "port:8000",
        "service:demo",
    ]
    .iter()
    .enumerate()
    {
        let marker = fixture.dir.path().join(format!("bad-marker-{index}"));
        let output = fixture.run(
            "bad",
            &[
                "run",
                "--claim",
                "name:oracle-02-bad",
                "--scoped-path",
                bad,
                "--",
                "sh",
                "-c",
                &format!("touch {}", marker.display()),
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(2),
            "scoped path {bad:?} was not rejected as usage: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("must be a plain path"),
            "unexpected error for {bad:?}: {}",
            stderr(&output)
        );
        assert!(!marker.exists(), "rejected path {bad:?} spawned a child");
    }
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn arb_oracle_03_dedupe_dominance_and_identity() {
    let fixture = Fixture::new();
    let path_a = fixture.dir.path().join("a");
    let path_b = fixture.dir.path().join("b");
    let path_c = fixture.dir.path().join("c");
    let path_d = fixture.dir.path().join("d");
    for path in [&path_a, &path_b, &path_c, &path_d] {
        fs::create_dir(path).unwrap();
    }

    let mode_cases = [
        (
            &path_a,
            format!("path:{}:ro", path_a.display()),
            format!("path:{}:rw", path_a.display()),
        ),
        (
            &path_b,
            format!("path:{}:rw", path_b.display()),
            format!("path:{}:ro", path_b.display()),
        ),
    ];
    for (_, first, second) in mode_cases {
        let value = fixture.json("dedupe-mode", &["claim", &first, &second]);
        let leases = value["leases"].as_array().unwrap();
        assert_eq!(
            leases.len(),
            1,
            "mode duplicates were not merged: {leases:?}"
        );
        assert_eq!(leases[0]["mode"], "exclusive");
        assert_eq!(leases[0]["exact"], false);
        let group = value["group_id"].as_str().unwrap();
        assert!(
            fixture
                .run("dedupe-mode", &["release", group])
                .status
                .success()
        );
    }

    let exact_cases = [
        (
            &path_c,
            format!("path:{}:exact", path_c.display()),
            format!("path:{}", path_c.display()),
        ),
        (
            &path_d,
            format!("path:{}", path_d.display()),
            format!("path:{}:exact", path_d.display()),
        ),
    ];
    for (_, first, second) in exact_cases {
        let value = fixture.json("dedupe-exact", &["claim", &first, &second]);
        let leases = value["leases"].as_array().unwrap();
        assert_eq!(
            leases.len(),
            1,
            "coverage duplicates were not merged: {leases:?}"
        );
        assert_eq!(leases[0]["exact"], false);
        let group = value["group_id"].as_str().unwrap();
        assert!(
            fixture
                .run("dedupe-exact", &["release", group])
                .status
                .success()
        );
    }

    let ports = fixture.json(
        "dedupe-ports",
        &[
            "claim",
            "port:8000@127.0.0.1",
            "port:8000@10.0.0.5",
            "port:8001/tcp",
            "port:8001/udp",
        ],
    );
    let leases = ports["leases"].as_array().unwrap();
    assert_eq!(
        leases.len(),
        4,
        "distinct hosts or protocols were collapsed: {leases:?}"
    );
    let hosts: Vec<&str> = leases
        .iter()
        .filter_map(|lease| lease["host"].as_str())
        .collect();
    assert!(hosts.contains(&"127.0.0.1"));
    assert!(hosts.contains(&"10.0.0.5"));
    let protos: Vec<&str> = leases
        .iter()
        .filter_map(|lease| lease["proto"].as_str())
        .collect();
    assert!(protos.contains(&"tcp"));
    assert!(protos.contains(&"udp"));
}

#[test]
fn arb_oracle_04_concurrent_claims_serialize_and_respect_exclusivity() {
    let fixture = Fixture::new();
    let release = fixture.dir.path().join("release-disjoint");
    let mut children = Vec::new();
    for index in 0..6 {
        let resource = format!("name:disjoint-{index}");
        let agent = format!("writer-{index}");
        children.push(gated_arb(
            &fixture,
            &agent,
            &["claim", resource.as_str()],
            &release,
        ));
    }
    fs::write(&release, b"go").unwrap();
    for child in children {
        let output = finish(child);
        assert!(
            output.status.success(),
            "disjoint concurrent claim failed: {}",
            stderr(&output)
        );
    }
    assert_eq!(fixture.lease_count(), 6);

    let fixture = Fixture::new();
    let release = fixture.dir.path().join("release-contended");
    let mut children = Vec::new();
    for index in 0..6 {
        let agent = format!("contender-{index}");
        children.push(gated_arb(
            &fixture,
            &agent,
            &["claim", "name:contended"],
            &release,
        ));
    }
    fs::write(&release, b"go").unwrap();
    let mut codes = Vec::new();
    for child in children {
        codes.push(finish(child).status.code());
    }
    assert_eq!(
        codes.iter().filter(|code| **code == Some(0)).count(),
        1,
        "exactly one contender must win: {codes:?}"
    );
    assert_eq!(
        codes.iter().filter(|code| **code == Some(3)).count(),
        5,
        "losers must report conflict, not a database error: {codes:?}"
    );
    assert_eq!(fixture.lease_count(), 1);
}

#[test]
fn arb_oracle_05_pid_start_mismatch_is_reaped() {
    let fixture = Fixture::new();
    let fake_ps = fixture.dir.path().join("ps");
    fs::write(
        &fake_ps,
        r#"#!/usr/bin/env bash
if [ "$1" = "-p" ] && [ "$#" -ge 3 ]; then
  echo "process-start-$2"
  exit 0
fi
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_ps, fs::Permissions::from_mode(0o755)).unwrap();
    let pid = std::process::id().to_string();
    let mut command = fixture.arb("pid-owner");
    command
        .env("ARBITER_PS", &fake_ps)
        .args(["claim", "name:pid-start", "--pid", &pid]);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "live PID claim failed: {}",
        stderr(&output)
    );

    let mut command = fixture.arb("observer");
    command
        .env("ARBITER_PS", &fake_ps)
        .arg("--json")
        .arg("status");
    let output = command.output().unwrap();
    let status = json_output(&output);
    let leases = status["leases"].as_array().unwrap();
    assert_eq!(leases.len(), 1, "live PID lease was not retained");
    assert_eq!(
        leases[0]["pid"].as_u64(),
        Some(u64::from(std::process::id()))
    );
    assert!(
        !leases[0]["pid_start"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "live PID lease has no start identity"
    );

    let lease_id = leases[0]["id"].as_str().unwrap().to_string();
    let conn = Connection::open(fixture.db()).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute(
        "UPDATE leases SET pid_start = ?1 WHERE id = ?2",
        params!["not-the-deterministic-live-start", lease_id],
    )
    .unwrap();
    drop(conn);

    let mut command = fixture.arb("observer");
    command.env("ARBITER_PS", &fake_ps).arg("status");
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "status failed after pid_start corruption: {}",
        stderr(&output)
    );
    // Read the database directly: a second `status` without the fake `ps`
    // could reap the lease itself and mask a regression in expected_start.
    assert_eq!(
        db_lease_count(&fixture),
        0,
        "a reused PID with a stale start identity was not reaped"
    );
    let mut command = fixture.arb("observer");
    command
        .env("ARBITER_PS", &fake_ps)
        .arg("--json")
        .args(["log", "--limit", "100"]);
    let output = command.output().unwrap();
    let events = json_output(&output);
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["kind"] == "lease.reaped_dead" }),
        "stale PID reuse left no dead-holder audit event: {events:?}"
    );
}

#[test]
fn arb_oracle_06_corrupt_lease_class_fails_closed() {
    let fixture = Fixture::new();
    let output = fixture.run("owner", &["claim", "name:class-oracle"]);
    assert!(
        output.status.success(),
        "class oracle claim failed: {}",
        stderr(&output)
    );
    let status = fixture.status();
    assert_eq!(status["leases"][0]["class"], "normal");
    let lease_id = first_lease_id(&fixture);

    let conn = Connection::open(fixture.db()).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    // The current schema correctly rejects unknown classes. Bypass the CHECK
    // only for this direct write to model the corrupt historical row that
    // strict parsing must still refuse to downgrade to Normal.
    conn.pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    conn.execute(
        "UPDATE leases SET class = 'bogus' WHERE id = ?1",
        params![lease_id],
    )
    .unwrap();
    drop(conn);

    let output = fixture
        .arb("observer")
        .arg("--json")
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(5),
        "corrupt lease class did not fail closed: {}",
        stderr(&output)
    );
    let error = error_json(&output);
    assert_eq!(error["error"]["kind"], "failed");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("corrupt lease class"),
        "unexpected error: {error}"
    );

    let class = db_scalar_string(
        &fixture,
        "SELECT class FROM leases WHERE id = ?1",
        &lease_id,
    );
    assert_eq!(
        class, "bogus",
        "corrupt class was silently rewritten to normal"
    );
    assert_eq!(db_lease_count(&fixture), 1);

    let output = fixture
        .arb("contender")
        .arg("--json")
        .arg("claim")
        .arg("name:class-oracle")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(5),
        "claim ignored a corrupt lease class: {}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("corrupt lease class"),
        "claim did not surface the corrupt class: {}",
        stderr(&output)
    );
}

#[test]
fn arb_oracle_07_metadata_update_never_repairs_corrupt_rows() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);

    let output = fixture.run(
        "meta-owner",
        &["claim", &format!("worktree:{}", repo.display())],
    );
    assert!(
        output.status.success(),
        "worktree claim failed: {}",
        stderr(&output)
    );
    let lease_id = first_lease_id(&fixture);
    let before: Value = serde_json::from_str(&read_meta(&fixture, &lease_id)).unwrap();
    assert!(
        before.get("branch").is_some(),
        "worktree claim did not record branch metadata: {before}"
    );

    let output = fixture.run(
        "meta-owner",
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
    assert!(
        output.status.success(),
        "checkout failed: {}",
        stderr(&output)
    );
    let after: Value = serde_json::from_str(&read_meta(&fixture, &lease_id)).unwrap();
    assert_eq!(
        after["branch"], "next",
        "valid metadata was not updated after checkout"
    );

    write_meta(&fixture, &lease_id, "{not json");
    let output = fixture.run(
        "meta-owner",
        &[
            "git",
            "-C",
            repo.to_str().unwrap(),
            "checkout",
            "-q",
            "-b",
            "after-corrupt",
        ],
    );
    assert!(
        output.status.success(),
        "checkout after metadata corruption failed: {}",
        stderr(&output)
    );
    assert_eq!(
        read_meta(&fixture, &lease_id),
        "{not json",
        "corrupt metadata was silently reset or overwritten"
    );

    let conn = Connection::open(fixture.db()).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute("DELETE FROM leases WHERE id = ?1", params![lease_id])
        .unwrap();
    drop(conn);

    let output = fixture.run(
        "meta-owner",
        &[
            "git",
            "-C",
            repo.to_str().unwrap(),
            "checkout",
            "-q",
            "-b",
            "missing",
        ],
    );
    assert!(
        output.status.success(),
        "checkout after lease removal failed: {}",
        stderr(&output)
    );
    assert_eq!(
        fixture.lease_count(),
        0,
        "a missing lease id was silently recreated"
    );
}

#[test]
fn arb_oracle_08_log_limit_rejects_values_above_i64_max() {
    let fixture = Fixture::new();
    let output = fixture.run("limit-owner", &["claim", "name:limit-oracle"]);
    assert!(
        output.status.success(),
        "limit oracle claim failed: {}",
        stderr(&output)
    );
    let group = fixture.status()["leases"][0]["group_id"]
        .as_str()
        .unwrap()
        .to_string();
    let output = fixture.run("limit-owner", &["release", &group]);
    assert!(
        output.status.success(),
        "limit oracle release failed: {}",
        stderr(&output)
    );

    for limit in ["0", "1", "2", "9223372036854775807"] {
        let events = fixture.json("observer", &["log", "--limit", limit]);
        let events = events.as_array().unwrap();
        let requested: usize = limit.parse().unwrap();
        if limit == "0" {
            assert!(events.is_empty(), "limit 0 returned events");
        } else {
            assert!(!events.is_empty(), "limit {limit} returned no events");
        }
        assert!(
            events.len() <= requested,
            "limit {limit} returned {} events, above the requested limit",
            events.len()
        );
        assert!(
            events.len() <= 2,
            "limit {limit} returned an unbounded result: {} events",
            events.len()
        );
    }

    for limit in ["9223372036854775808", "18446744073709551615"] {
        let output = fixture.run("observer", &["log", "--limit", limit]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "limit {limit} was not rejected as usage: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("exceeds the maximum"),
            "unexpected limit error for {limit}: {}",
            stderr(&output)
        );
        assert!(
            stdout(&output).is_empty(),
            "rejected limit {limit} still produced event output"
        );
    }
}

#[test]
fn arb_oracle_09_gitguard_guards_mutations_but_allows_reads() {
    let fixture = Fixture::new();
    let repo = fixture.dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    fs::write(repo.join("mutate.txt"), "x").unwrap();

    let output = fixture.run(
        "holder",
        &["claim", &format!("worktree:{}", repo.display())],
    );
    assert!(
        output.status.success(),
        "gitguard holder claim failed: {}",
        stderr(&output)
    );

    let output = fixture.run(
        "reader",
        &["git", "-C", repo.to_str().unwrap(), "status", "--short"],
    );
    assert!(
        output.status.success(),
        "read-only git command was blocked: {}",
        stderr(&output)
    );

    let output = fixture.run(
        "writer",
        &["git", "-C", repo.to_str().unwrap(), "add", "mutate.txt"],
    );
    assert_eq!(
        output.status.code(),
        Some(3),
        "mutating git command was not guarded: {}",
        stderr(&output)
    );
    assert!(
        stderr(&output).contains("held by holder"),
        "guard denial did not name the holder: {}",
        stderr(&output)
    );

    let staged = Command::new("git")
        .args(["diff", "--cached", "--name-only"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        stdout(&staged).trim().is_empty(),
        "guarded git add changed the index: {}",
        stdout(&staged)
    );

    let output = fixture.run(
        "writer",
        &["git", "-C", repo.to_str().unwrap(), "commit", "-m", "nope"],
    );
    assert_eq!(
        output.status.code(),
        Some(3),
        "commit mutation was not guarded: {}",
        stderr(&output)
    );
}

#[test]
fn arb_oracle_10_service_idle_gate_blocks_busy_and_force_bypasses() {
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
                        ("200 OK", "ccr_active_requests 5\n")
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
            r#"#!/usr/bin/env bash
state="{state}"
invocations="{invocations}"
if [ "$1" = "list" ]; then
  if [ -f "$state" ]; then printf '"PID" = %s;\n' "$(cat "$state")"; else echo '"PID" = 0;'; fi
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

    let blocked = fixture
        .arb("a")
        .env("ARBITER_LAUNCHCTL_BIN", &script)
        .args(["--json", "service", "restart", "demo"])
        .output()
        .unwrap();
    assert!(
        !blocked.status.success(),
        "busy idle gate did not block the restart"
    );
    assert!(
        !invocation_file.exists(),
        "busy idle gate allowed a kickstart"
    );
    assert_eq!(fixture.lease_count(), 0);

    let forced = fixture
        .arb("a")
        .env("ARBITER_LAUNCHCTL_BIN", &script)
        .args(["--json", "service", "restart", "demo", "--force"])
        .output()
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();

    assert!(
        forced.status.success(),
        "forced restart failed: {}",
        stderr(&forced)
    );
    let report: Value = serde_json::from_slice(&forced.stdout).unwrap();
    assert_eq!(report["forced"], true);
    assert!(
        invocation_file.exists(),
        "forced restart did not kickstart the service"
    );
    assert_eq!(fixture.lease_count(), 0);
}
