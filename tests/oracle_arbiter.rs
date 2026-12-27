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

fn ephemeral_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn serve_until_stopped<F>(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    respond: F,
) -> thread::JoinHandle<()>
where
    F: Fn(&str) -> (&'static str, String) + Send + 'static,
{
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while raw.len() < 8192 {
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                raw.extend_from_slice(&chunk[..n]);
                                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let request = String::from_utf8_lossy(&raw);
                    let (status, body) = respond(&request);
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    })
}

fn write_fake_launchctl(script: &Path, pid_state: &Path, invocations: &Path) {
    fs::write(
        script,
        format!(
            r#"#!/usr/bin/env bash
state="{state}"
invocations="{invocations}"
if [ "$1" = "list" ]; then
  if [ -f "$state" ]; then printf '"PID" = %s;\n' "$(cat "$state")"; else echo '"PID" = 0;'; fi
  exit 0
fi
if [ "$1" = "kickstart" ]; then
  if [ -f "$state" ]; then pid=$(( $(cat "$state") + 1 )); else pid=4242; fi
  echo "$pid" > "$state"
  printf '%s\n' "$*" >> "$invocations"
  exit 0
fi
exit 1
"#,
            state = pid_state.display(),
            invocations = invocations.display()
        ),
    )
    .unwrap();
    fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
}

fn check_conflict(fixture: &Fixture, resource: &str) -> Value {
    let output = fixture
        .arb("check-observer")
        .arg("--json")
        .args(["check", resource])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(3),
        "conflicting resource {resource:?} did not exit 3: {}",
        stderr(&output)
    );
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("conflict check stdout is not JSON: {}", stdout(&output)));
    assert_eq!(
        value["free"], false,
        "conflict reported a free resource: {value}"
    );
    value
}

fn check_free(fixture: &Fixture, resource: &str) -> Value {
    let output = fixture
        .arb("check-observer")
        .arg("--json")
        .args(["check", resource])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "free resource {resource:?} was rejected: {}",
        stderr(&output)
    );
    let value = json_output(&output);
    assert_eq!(
        value["free"], true,
        "free resource was reported held: {value}"
    );
    value
}

#[test]
fn arb_oracle_11_network_port_collision_and_wildcard_exclusivity() {
    let fixture = Fixture::new();
    let port = ephemeral_port();
    let other_port = ephemeral_port();

    let wildcard = fixture.json("tcp-owner", &["claim", &format!("port:*:{port}")]);
    let wildcard_group = wildcard["group_id"].as_str().unwrap().to_string();

    check_conflict(&fixture, &format!("port:127.0.0.1:{port}"));
    check_conflict(&fixture, &format!("port:0.0.0.0:{port}"));

    let loopback_denied = fixture.run("contender", &["claim", &format!("port:127.0.0.1:{port}")]);
    assert_eq!(
        loopback_denied.status.code(),
        Some(3),
        "loopback claim was not denied by the wildcard: {}",
        stderr(&loopback_denied)
    );
    let any_host_denied = fixture.run("contender", &["claim", &format!("port:0.0.0.0:{port}")]);
    assert_eq!(
        any_host_denied.status.code(),
        Some(3),
        "any-host claim was not denied by the wildcard: {}",
        stderr(&any_host_denied)
    );

    let other = fixture.json("tcp-owner", &["claim", &format!("port:*:{other_port}")]);
    let other_group = other["group_id"].as_str().unwrap().to_string();
    assert!(
        fixture
            .run("tcp-owner", &["release", &other_group])
            .status
            .success(),
        "different-port wildcard claim could not be released"
    );

    assert!(
        fixture
            .run("tcp-owner", &["release", &wildcard_group])
            .status
            .success(),
        "wildcard claim could not be released"
    );
    check_free(&fixture, &format!("port:127.0.0.1:{port}"));

    let loopback = fixture.json("tcp-owner", &["claim", &format!("port:127.0.0.1:{port}")]);
    let tcp_group = loopback["group_id"].as_str().unwrap().to_string();
    let leases = loopback["leases"].as_array().unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0]["host"], "127.0.0.1");
    assert_eq!(leases[0]["proto"], "tcp");

    let udp = fixture.json("udp-owner", &["claim", &format!("port:{port}/udp")]);
    let udp_group = udp["group_id"].as_str().unwrap().to_string();
    check_conflict(&fixture, &format!("port:{port}/udp"));
    check_conflict(&fixture, &format!("port:*:{port}/udp"));
    check_conflict(&fixture, &format!("port:127.0.0.1:{port}"));

    assert!(
        fixture
            .run("tcp-owner", &["release", &tcp_group])
            .status
            .success(),
        "tcp claim could not be released"
    );
    assert!(
        fixture
            .run("udp-owner", &["release", &udp_group])
            .status
            .success(),
        "udp claim could not be released"
    );

    let both = fixture.json(
        "dual-owner",
        &[
            "claim",
            &format!("port:{port}/tcp"),
            &format!("port:{port}/udp"),
        ],
    );
    let leases = both["leases"].as_array().unwrap();
    assert_eq!(leases.len(), 2, "tcp and udp claims were collapsed");
    let group = both["group_id"].as_str().unwrap().to_string();
    assert!(
        fixture
            .run("dual-owner", &["release", &group])
            .status
            .success(),
        "dual protocol claim could not be released"
    );
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn arb_oracle_12_live_loopback_listener_scan_oracle() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    fs::write(
        fixture.config(),
        format!(
            "[scan]\nknown_ports = [{port}]\nroots = [\"{}\"]\n",
            fixture.dir.path().display()
        ),
    )
    .unwrap();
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

    let mut command = fixture.arb("scan-observer");
    command
        .env("ARBITER_PS", &fake_ps)
        .arg("--json")
        .args(["scan", "--check"])
        .current_dir(fixture.dir.path());
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "scan over an unclaimed known listener failed: {}",
        stderr(&output)
    );
    let report = json_output(&output);
    let observed = report["ports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["port"].as_u64() == Some(u64::from(port)))
        .unwrap_or_else(|| panic!("scan did not observe the live listener on {port}: {report}"));
    assert_eq!(observed["known"], true);
    assert_eq!(observed["claimed_by"], Value::Null);
    assert!(
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["code"] == "unclaimed_listener"),
        "an unclaimed known listener produced no finding: {report}"
    );

    let mut claim = fixture.arb("scan-holder");
    claim
        .env("ARBITER_PS", &fake_ps)
        .arg("--json")
        .arg("claim")
        .arg(format!("port:127.0.0.1:{port}"))
        .arg("--pid")
        .arg(std::process::id().to_string());
    let output = claim.output().unwrap();
    let claimed = json_output(&output);
    let group = claimed["group_id"].as_str().unwrap().to_string();

    let mut command = fixture.arb("scan-observer");
    command
        .env("ARBITER_PS", &fake_ps)
        .arg("--json")
        .args(["scan", "--check"])
        .current_dir(fixture.dir.path());
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "scan failed while the live listener was claimed: {}",
        stderr(&output)
    );
    let report = json_output(&output);
    let observed = report["ports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["port"].as_u64() == Some(u64::from(port)))
        .unwrap_or_else(|| panic!("scan lost the live listener on {port}: {report}"));
    assert_eq!(observed["claimed_by"], "scan-holder");
    assert_eq!(observed["known"], true);
    assert!(
        report["leases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|lease| lease["agent"] == "scan-holder"),
        "scan did not associate the lease with the live port: {report}"
    );
    let findings = report["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .all(|finding| finding["code"] != "port_owner_mismatch"),
        "a single matching holder produced a conflict finding: {findings:?}"
    );
    assert!(
        findings
            .iter()
            .all(|finding| !(finding["code"] == "unclaimed_listener"
                && finding["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(&port.to_string()))),
        "a claimed listener still reported unclaimed: {findings:?}"
    );

    let mut release = fixture.arb("scan-holder");
    release
        .env("ARBITER_PS", &fake_ps)
        .arg("release")
        .arg(&group);
    let output = release.output().unwrap();
    assert!(
        output.status.success(),
        "scan holder claim could not be released: {}",
        stderr(&output)
    );
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn arb_oracle_13_tunnel_health_only_service_restart_oracle() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mode = fixture.dir.path().join("mode");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let mode_path = mode.clone();
    let server = serve_until_stopped(listener, stop_thread, move |request| {
        let healthy = fs::read_to_string(&mode_path)
            .map(|text| text.trim() == "ok")
            .unwrap_or(false);
        if request.starts_with("GET /v1/models") {
            if healthy {
                ("200 OK", "{\"model\":\"tunnel\"}".to_string())
            } else {
                ("503 Service Unavailable", "unavailable".to_string())
            }
        } else {
            ("404 Not Found", "no".to_string())
        }
    });

    let launchctl = fixture.dir.path().join("launchctl");
    let pid_state = fixture.dir.path().join("launchd.pid");
    let invocations = fixture.dir.path().join("launchctl-invocations");
    write_fake_launchctl(&launchctl, &pid_state, &invocations);
    fs::write(
        fixture.config(),
        format!(
            r#"[services.tunnel]
port = {port}
health_url = "http://127.0.0.1:{port}/v1/models"
health_timeout = "1s"
"#
        ),
    )
    .unwrap();

    fs::write(&mode, "fail").unwrap();
    let blocked = fixture
        .arb("operator")
        .env("ARBITER_LAUNCHCTL_BIN", &launchctl)
        .args(["--json", "service", "restart", "tunnel"])
        .output()
        .unwrap();
    assert_eq!(
        blocked.status.code(),
        Some(4),
        "an unhealthy health-only restart did not fail closed: {}",
        stderr(&blocked)
    );
    assert!(
        stderr(&blocked).contains("timed out"),
        "unhealthy restart failed for an unexpected reason: {}",
        stderr(&blocked)
    );
    assert!(
        !stdout(&blocked).contains("\"health_ok\""),
        "unhealthy restart reported a health verdict: {}",
        stdout(&blocked)
    );
    assert_eq!(
        fs::read_to_string(&invocations).unwrap().lines().count(),
        1,
        "the failed restart did not attempt exactly one kickstart"
    );
    assert_eq!(fixture.lease_count(), 0);

    fs::write(&mode, "ok").unwrap();
    let restarted = fixture
        .arb("operator")
        .env("ARBITER_LAUNCHCTL_BIN", &launchctl)
        .args(["--json", "service", "restart", "tunnel"])
        .output()
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();

    assert!(
        restarted.status.success(),
        "healthy health-only restart failed: {}",
        stderr(&restarted)
    );
    let report = json_output(&restarted);
    assert_eq!(report["health_ok"], true);
    assert_eq!(report["forced"], false);
    assert_eq!(report["before_pid"], 4242);
    assert_eq!(report["after_pid"], 4243);
    assert_eq!(
        fs::read_to_string(&invocations).unwrap().lines().count(),
        2,
        "the healthy restart did not kickstart on a new pid"
    );
    assert_eq!(fixture.lease_count(), 0);
}

#[test]
fn arb_oracle_14_service_idle_gate_http_error_and_json_oracles() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mode = fixture.dir.path().join("mode");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let mode_path = mode.clone();
    let server = serve_until_stopped(listener, stop_thread, move |request| {
        let mode = fs::read_to_string(&mode_path).unwrap_or_default();
        let mode = mode.trim().to_string();
        if request.starts_with("GET /metrics") {
            match mode.as_str() {
                "500" => ("500 Internal Server Error", "boom".to_string()),
                "busy" => ("200 OK", "{\"active_requests\": 2}".to_string()),
                "malformed" => ("200 OK", "not-json{".to_string()),
                _ => ("200 OK", "{\"active_requests\": 0}".to_string()),
            }
        } else if request.starts_with("GET /health") {
            ("200 OK", "ok".to_string())
        } else {
            ("404 Not Found", "no".to_string())
        }
    });

    let launchctl = fixture.dir.path().join("launchctl");
    let pid_state = fixture.dir.path().join("launchd.pid");
    let invocations = fixture.dir.path().join("launchctl-invocations");
    write_fake_launchctl(&launchctl, &pid_state, &invocations);
    fs::write(
        fixture.config(),
        format!(
            r#"[services.gated]
port = {port}
idle_url = "http://127.0.0.1:{port}/metrics"
idle_key = "active_requests"
health_url = "http://127.0.0.1:{port}/health"
idle_timeout = "1s"
health_timeout = "1s"
"#
        ),
    )
    .unwrap();

    for scenario in ["500", "busy", "malformed"] {
        fs::write(&mode, scenario).unwrap();
        let output = fixture
            .arb("operator")
            .env("ARBITER_LAUNCHCTL_BIN", &launchctl)
            .args(["--json", "service", "restart", "gated"])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(4),
            "idle scenario {scenario:?} did not block the restart: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("timed out"),
            "idle scenario {scenario:?} failed for an unexpected reason: {}",
            stderr(&output)
        );
        assert!(
            !stdout(&output).contains("\"health_ok\""),
            "idle scenario {scenario:?} reported a restart verdict: {}",
            stdout(&output)
        );
    }
    assert!(
        !invocations.exists(),
        "a blocked idle gate still kickstarted the service"
    );
    assert_eq!(fixture.lease_count(), 0);

    fs::write(&mode, "idle").unwrap();
    let restarted = fixture
        .arb("operator")
        .env("ARBITER_LAUNCHCTL_BIN", &launchctl)
        .args(["--json", "service", "restart", "gated"])
        .output()
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    let _ = server.join();

    assert!(
        restarted.status.success(),
        "idle restart failed: {}",
        stderr(&restarted)
    );
    let report = json_output(&restarted);
    assert_eq!(report["health_ok"], true);
    assert_eq!(report["forced"], false);
    assert_eq!(report["before_pid"], 0);
    assert_eq!(report["after_pid"], 4242);
    assert_eq!(
        fs::read_to_string(&invocations).unwrap().lines().count(),
        1,
        "the idle restart did not kickstart exactly once"
    );
    assert_eq!(fixture.lease_count(), 0);
}

const CHURN_SCRIPT: &str =
    r#"log="$1"; printf 'start %s\n' "$$" >> "$log"; sleep 0.1; printf 'end %s\n' "$$" >> "$log""#;
const CHURN_SCOPED_SCRIPT: &str = r#"target="$1"; printf 'scoped %s\n' "$$" >> "$target""#;

#[test]
fn arb_oracle_15_fast_burst_churn_and_short_ttl_reclaim_oracle() {
    let fixture = Fixture::new();

    let ttl_holder = fixture.json(
        "ttl-holder",
        &["claim", "device:tetra:gpu:0", "--ttl", "1s"],
    );
    let ttl_group = ttl_holder["group_id"].as_str().unwrap().to_string();
    check_conflict(&fixture, "device:tetra:gpu:0");
    wait_until(|| (fixture.lease_count() == 0).then_some(()));
    check_free(&fixture, "device:tetra:gpu:0");

    let reclaimed = fixture.json(
        "ttl-reclaimer",
        &["claim", "device:tetra:gpu:0", "--ttl", "30s"],
    );
    let reclaimed_group = reclaimed["group_id"].as_str().unwrap().to_string();
    assert!(
        fixture
            .run("ttl-reclaimer", &["release", &reclaimed_group])
            .status
            .success(),
        "expired device lease was not immediately reclaimable"
    );
    assert!(
        !fixture
            .run("ttl-holder", &["release", &ttl_group])
            .status
            .success(),
        "the expired device group was still releasable, so expiry was not proven"
    );

    let release = fixture.dir.path().join("release-burst");
    let log = fixture.dir.path().join("churn.log");
    let mut children = Vec::new();
    for index in 0..12 {
        let agent = format!("churn-{index}");
        children.push(gated_arb(
            &fixture,
            &agent,
            &[
                "run",
                "--claim",
                "device:tetra:gpu:0",
                "--wait",
                "30s",
                "--ttl",
                "1s",
                "--",
                "sh",
                "-c",
                CHURN_SCRIPT,
                "sh",
                log.to_str().unwrap(),
            ],
            &release,
        ));
    }
    for index in 0..4 {
        let agent = format!("scoped-{index}");
        let scoped = fixture.dir.path().join(format!("scoped-{index}.txt"));
        children.push(gated_arb(
            &fixture,
            &agent,
            &[
                "run",
                "--claim",
                &format!("name:churn-scoped-{index}"),
                "--scoped-path",
                scoped.to_str().unwrap(),
                "--wait",
                "30s",
                "--ttl",
                "30s",
                "--",
                "sh",
                "-c",
                CHURN_SCOPED_SCRIPT,
                "sh",
                scoped.to_str().unwrap(),
            ],
            &release,
        ));
    }

    fs::write(&release, b"go").unwrap();
    for child in children {
        let output = finish(child);
        let text = stderr(&output);
        assert!(
            !text.contains("panicked")
                && !text.contains("database is locked")
                && !text.contains("SQLITE_BUSY"),
            "concurrent churn surfaced a database failure: {text}"
        );
        assert!(
            output.status.success(),
            "a churn worker failed: {text}\nstdout: {}",
            stdout(&output)
        );
    }

    let log_text = fs::read_to_string(&log).unwrap();
    let mut depth = 0i32;
    let mut max_depth = 0i32;
    let mut starts = 0usize;
    for line in log_text.lines() {
        if line.starts_with("start ") {
            starts += 1;
            depth += 1;
            max_depth = max_depth.max(depth);
        } else if line.starts_with("end ") {
            depth -= 1;
        }
    }
    assert_eq!(starts, 12, "not every device contender ran its command");
    assert_eq!(depth, 0, "device holder accounting leaked an open interval");
    assert_eq!(
        max_depth, 1,
        "device:tetra:gpu:0 had overlapping holders: {}",
        log_text
    );
    for index in 0..4 {
        let scoped = fixture.dir.path().join(format!("scoped-{index}.txt"));
        assert!(
            scoped.exists(),
            "disjoint scoped worker {index} did not run its command"
        );
    }

    let status = fixture.status();
    assert_eq!(status["leases"].as_array().unwrap().len(), 0);
    assert_eq!(status["waiters"].as_array().unwrap().len(), 0);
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
