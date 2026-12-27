use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::process;
use crate::resource::Resource;
use crate::store::{ClaimRequest, LeaseClass, Store};
use crate::util;

pub struct RunOptions {
    pub command: Vec<std::ffi::OsString>,
    pub claims: Vec<Resource>,
    pub class: LeaseClass,
    pub agent: String,
    pub agent_pid: Option<(u32, String)>,
    pub ttl: Duration,
    pub wait: Duration,
    pub reason: String,
}

pub fn run(store: &Store, options: RunOptions) -> Result<i32> {
    if options.command.is_empty() {
        return Err(Error::Usage("no command given; use -- <command>".into()));
    }
    let config = store.config().clone();
    let claims = Resource::dedupe(options.claims);
    let result = store.claim(ClaimRequest {
        agent: options.agent.clone(),
        resources: claims.clone(),
        class: options.class,
        ttl: options.ttl,
        wait: options.wait,
        reason: options.reason.clone(),
        pid: None,
        agent_pid: options.agent_pid.clone(),
        command: Some(render_command(&options.command)),
    })?;
    if result.waited >= Duration::from_millis(500) {
        eprintln!(
            "arbiter: acquired after waiting {}",
            util::format_duration(result.waited)
        );
    }

    let group_id = result.group_id.clone();
    let lease_ids = result
        .leases
        .iter()
        .map(|lease| lease.id.clone())
        .collect::<Vec<_>>()
        .join(",");

    store.log_event(
        "run.start",
        Some(&options.agent),
        Some(&group_id),
        Some(&claims),
        Some(serde_json::json!({
            "command": render_command(&options.command),
            "cwd": std::env::current_dir().ok().map(|p| p.display().to_string()),
        })),
    )?;

    let mut command = Command::new(&options.command[0]);
    command.args(&options.command[1..]);
    command.env("ARBITER_AGENT", &options.agent);
    command.env("ARBITER_LEASE_GROUP", &group_id);
    command.env("ARBITER_LEASE_IDS", &lease_ids);
    if let Ok(dir) = util::state_dir() {
        command.env("ARBITER_STATE_DIR", dir);
    }
    for claim in &claims {
        if let Some(path) = claim.path() {
            if claim.is_worktree() {
                command.env("ARBITER_WORKTREE", path);
            }
        }
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = store.release(&group_id, &options.agent, false, false);
            return Err(Error::Failed(format!(
                "cannot execute {}: {err}",
                options.command[0].to_string_lossy()
            )));
        }
    };
    let child_pid = child.id();
    let attach_error: Option<String> = match process::proc_start(child_pid) {
        Some(start) => store
            .attach_pid(&group_id, child_pid, &start)
            .err()
            .map(|err| err.to_string()),
        None => Some("process start time unavailable".to_string()),
    };
    if let Some(reason) = attach_error {
        if options.class == LeaseClass::Resident {
            // A resident lease without a bound holder pid could only expire
            // on TTL while the child kept running. Fail closed: stop the child
            // we just spawned, release the group, and report the loss.
            let _ = store.log_event(
                "lease.lost",
                Some(&options.agent),
                Some(&group_id),
                Some(&claims),
                Some(serde_json::json!({
                    "reason": "pid_attach_failed",
                    "pid": child_pid,
                    "error": reason,
                })),
            );
            let _ = child.kill();
            let _ = child.wait();
            let _ = store.release(&group_id, &options.agent, false, false);
            return Err(Error::Failed(format!(
                "resident lease requires a bound holder pid; refusing to run unsupervised ({reason})"
            )));
        }
        eprintln!("arbiter: warning: could not attach pid to lease: {reason}");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let heartbeat = spawn_heartbeat(
        config.clone(),
        group_id.clone(),
        options.agent.clone(),
        options.ttl,
        stop.clone(),
    );

    let signal_handle = match Signals::new([SIGINT, SIGTERM, SIGHUP, SIGQUIT]) {
        Ok(mut signals) => {
            let handle = signals.handle();
            thread::spawn(move || {
                for signal in &mut signals {
                    // SIGINT already reaches a same-process-group child through
                    // the terminal; forwarding it again is harmless but noisy.
                    if signal == SIGINT {
                        continue;
                    }
                    unsafe {
                        libc::kill(child_pid as i32, signal);
                    }
                }
            });
            Some(handle)
        }
        Err(err) => {
            eprintln!("arbiter: warning: signal forwarding unavailable: {err}");
            None
        }
    };

    let status = child.wait();
    stop.store(true, Ordering::SeqCst);
    if let Some(handle) = signal_handle {
        handle.close();
    }
    let _ = heartbeat.join();

    let release_result = store.release(&group_id, &options.agent, false, false);
    let code = match &status {
        Ok(status) => status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
        Err(err) => {
            eprintln!("arbiter: waiting for child failed: {err}");
            1
        }
    };
    let _ = store.log_event(
        "run.exit",
        Some(&options.agent),
        Some(&group_id),
        Some(&claims),
        Some(serde_json::json!({ "exit_code": code, "release_ok": release_result.is_ok() })),
    );
    if let Err(err) = release_result {
        let already_gone = matches!(err, Error::Failed(_))
            && err.to_string().contains("no lease or group matches");
        if !already_gone {
            eprintln!("arbiter: warning: lease release failed: {err}");
        }
    }
    Ok(code)
}

fn spawn_heartbeat(
    config: Config,
    group_id: String,
    agent: String,
    ttl: Duration,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let interval = (ttl / 4).clamp(Duration::from_secs(2), Duration::from_secs(30));
        let Ok(store) = Store::open(config) else {
            eprintln!("arbiter: warning: heartbeat could not open the lease store");
            return;
        };
        let mut warned = false;
        while !stop.load(Ordering::SeqCst) {
            let mut slept = Duration::ZERO;
            while slept < interval && !stop.load(Ordering::SeqCst) {
                let slice = Duration::from_millis(200).min(interval - slept);
                thread::sleep(slice);
                slept += slice;
            }
            if stop.load(Ordering::SeqCst) {
                break;
            }
            match store.renew(&group_id, &agent, ttl) {
                Ok(_) => warned = false,
                Err(err) => {
                    // Retry instead of silently dropping protection. Log and
                    // warn once per failure streak; a resident lease with a
                    // live holder is not reaped on TTL expiry, so the retry
                    // can still recover.
                    if !warned {
                        eprintln!("arbiter: warning: lease renewal failed (will retry): {err}");
                        let _ = store.log_event(
                            "lease.lost",
                            Some(&agent),
                            Some(&group_id),
                            None,
                            Some(serde_json::json!({
                                "reason": "renew_failed",
                                "error": err.to_string(),
                            })),
                        );
                        warned = true;
                    }
                }
            }
        }
    })
}

fn render_command(command: &[std::ffi::OsString]) -> String {
    command
        .iter()
        .map(|arg| shell_escape(&arg.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_escape(raw: &str) -> String {
    if raw.is_empty() {
        return "''".into();
    }
    if raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+".contains(c))
    {
        return raw.to_string();
    }
    format!("'{}'", raw.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;
    use std::time::Instant;

    use super::*;

    struct StateDirEnv {
        saved: Option<OsString>,
    }

    impl StateDirEnv {
        fn set(path: &Path) -> Self {
            let saved = std::env::var_os("ARBITER_STATE_DIR");
            // SAFETY: the shared test environment lock is held for this entire
            // guard's lifetime.
            unsafe { std::env::set_var("ARBITER_STATE_DIR", path) };
            Self { saved }
        }
    }

    impl Drop for StateDirEnv {
        fn drop(&mut self) {
            // SAFETY: the shared test environment lock is still held while
            // this guard is dropped.
            unsafe {
                if let Some(saved) = &self.saved {
                    std::env::set_var("ARBITER_STATE_DIR", saved);
                } else {
                    std::env::remove_var("ARBITER_STATE_DIR");
                }
            }
        }
    }

    fn with_temp_store<T>(test: impl FnOnce(&Store, &Path) -> T) -> T {
        let _env_lock = crate::util::test_support::env_test_lock();
        let state = tempfile::tempdir().unwrap();
        let _env = StateDirEnv::set(state.path());
        let store = Store::open(Config::default()).unwrap();
        test(&store, state.path())
    }

    fn options(command: Vec<OsString>, claims: Vec<Resource>) -> RunOptions {
        RunOptions {
            command,
            claims,
            class: LeaseClass::Normal,
            agent: "test-agent".into(),
            agent_pid: None,
            ttl: Duration::from_secs(60),
            wait: Duration::ZERO,
            reason: "unit test".into(),
        }
    }

    #[test]
    fn shell_escape_roundtrips_simple() {
        assert_eq!(shell_escape("git"), "git");
        assert_eq!(shell_escape("a b"), "'a b'");
        assert_eq!(shell_escape("a'b"), "'a'\\''b'");
    }

    #[test]
    fn shell_escape_handles_quotes_spaces_metacharacters_and_empty() {
        assert_eq!(shell_escape(""), "''");
        assert_eq!(
            shell_escape("plain-arg_1.0/x=y:z@p%+"),
            "plain-arg_1.0/x=y:z@p%+"
        );
        assert_eq!(shell_escape("two words"), "'two words'");
        assert_eq!(shell_escape("it's"), "'it'\\''s'");
        assert_eq!(shell_escape("say \"hi\""), "'say \"hi\"'");
        assert_eq!(
            shell_escape("a;b&c|d$e`f\\g*h?i!j<k>l(m)n#o"),
            "'a;b&c|d$e`f\\g*h?i!j<k>l(m)n#o'"
        );
        assert_eq!(shell_escape("line\nbreak\ttab"), "'line\nbreak\ttab'");
    }

    #[test]
    fn render_command_preserves_argument_boundaries() {
        let command = vec![
            OsString::from("git"),
            OsString::from("commit"),
            OsString::from("-m"),
            OsString::from("two words"),
            OsString::from(""),
        ];
        assert_eq!(render_command(&command), "git commit -m 'two words' ''");
    }

    #[test]
    fn child_environment_contains_lease_and_worktree_variables() {
        let worktree = tempfile::tempdir().unwrap();
        let resource = Resource::parse(
            &format!("worktree:{}", worktree.path().display()),
            &Config::default(),
            Path::new("/"),
        )
        .unwrap();
        let script = "printf '%s\\n' \"$ARBITER_AGENT\" \"$ARBITER_LEASE_GROUP\" \
                      \"$ARBITER_LEASE_IDS\" \"$ARBITER_STATE_DIR\" \"$ARBITER_WORKTREE\" > \"$1\"";

        with_temp_store(|store, state_dir| {
            let output = state_dir.join("child-env.txt");
            let command = vec![
                OsString::from("/bin/sh"),
                OsString::from("-c"),
                OsString::from(script),
                OsString::from("sh"),
                output.as_os_str().to_os_string(),
            ];

            let code = run(store, options(command, vec![resource.clone()])).unwrap();
            assert_eq!(code, 0);

            let text = std::fs::read_to_string(&output).unwrap();
            let mut lines = text.lines();
            assert_eq!(lines.next(), Some("test-agent"));
            assert!(!lines.next().unwrap().is_empty(), "lease group");
            assert!(!lines.next().unwrap().is_empty(), "lease ids");
            assert_eq!(lines.next(), Some(state_dir.to_str().unwrap()));
            assert_eq!(
                lines.next(),
                Some(resource.path().unwrap().to_str().unwrap())
            );
            assert_eq!(lines.next(), None);
        });
    }

    #[test]
    fn fast_exit_with_short_ttl_releases_without_waiting_for_heartbeat() {
        let started = Instant::now();

        with_temp_store(|store, _| {
            let resource =
                Resource::parse("name:fast-exit", &Config::default(), Path::new("/")).unwrap();
            let command = vec![
                OsString::from("/bin/sh"),
                OsString::from("-c"),
                OsString::from("exit 7"),
            ];
            let mut run_options = options(command, vec![resource]);
            run_options.agent = "test-fast-exit".into();
            run_options.ttl = Duration::from_millis(1);

            let code = run(store, run_options).unwrap();
            assert_eq!(code, 7);
            assert!(
                store
                    .active()
                    .unwrap()
                    .iter()
                    .all(|lease| lease.agent != "test-fast-exit"),
                "fast-exit lease must be released"
            );
        });

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "fast child should not wait for the minimum heartbeat interval"
        );
    }
}
