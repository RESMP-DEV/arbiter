use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

/// `ps` binary. `ARBITER_PS` overrides it for sandboxed environments that
/// cannot exec the setuid `/bin/ps`; the default is unchanged.
fn ps_binary() -> PathBuf {
    std::env::var_os("ARBITER_PS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/bin/ps"))
}

/// A row from `ps -axo pid=,ppid=,command=`.
#[derive(Clone, Debug)]
pub struct ProcInfo {
    pub ppid: u32,
    pub command: String,
}

pub fn ps_table() -> BTreeMap<u32, ProcInfo> {
    let output = Command::new(ps_binary())
        .args(["-axo", "pid=,ppid=,command="])
        .output();
    let Ok(output) = output else {
        return BTreeMap::new();
    };
    let mut table = BTreeMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut rest = line.trim_start();
        let Some(pid) = take_token(&mut rest).and_then(|v| v.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = take_token(&mut rest).and_then(|v| v.parse::<u32>().ok()) else {
            continue;
        };
        table.insert(
            pid,
            ProcInfo {
                ppid,
                command: rest.trim().to_string(),
            },
        );
    }
    table
}

fn take_token<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let trimmed = rest.trim_start();
    if trimmed.is_empty() {
        *rest = "";
        return None;
    }
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let token = &trimmed[..end];
    *rest = &trimmed[end..];
    Some(token)
}

pub fn proc_start(pid: u32) -> Option<String> {
    let output = Command::new(ps_binary())
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

pub fn is_alive(pid: u32, expected_start: Option<&str>) -> bool {
    if pid == 0 {
        return false;
    }
    let Some(start) = proc_start(pid) else {
        return false;
    };
    match expected_start {
        Some(expected) => start == expected,
        None => true,
    }
}

pub fn current_pid_start() -> Option<String> {
    proc_start(std::process::id())
}

pub fn uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn cwd_of(pid: u32) -> Option<PathBuf> {
    let output = Command::new("/usr/sbin/lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(path) = line.strip_prefix('n') {
            return Some(PathBuf::from(path));
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Listener {
    pub pid: u32,
    pub command: String,
    pub host: String,
    pub port: u16,
    pub proto: String,
}

pub fn listeners() -> Vec<Listener> {
    let mut out = Vec::new();
    out.extend(listeners_for("TCP"));
    out.extend(listeners_for("UDP"));
    out
}

fn listeners_for(proto: &str) -> Vec<Listener> {
    let filter = format!("-i{proto}");
    let mut args = vec!["-nP", filter.as_str(), "-Fpcn"];
    if proto == "TCP" {
        args.push("-sTCP:LISTEN");
    }
    let output = Command::new("/usr/sbin/lsof").args(args).output();
    let Ok(output) = output else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut pid = 0u32;
    let mut command = String::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((field, value)) = line.split_at_checked(1) else {
            continue;
        };
        match field {
            "p" => pid = value.parse().unwrap_or(0),
            "c" => command = value.to_string(),
            "n" => {
                if let Some((host, port)) = split_endpoint(value) {
                    out.push(Listener {
                        pid,
                        command: command.clone(),
                        host,
                        port,
                        proto: proto.to_ascii_lowercase(),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn split_endpoint(value: &str) -> Option<(String, u16)> {
    let value = value.trim();
    if let Some((host, port)) = value.rsplit_once(':') {
        let port = port.parse::<u16>().ok()?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let host = if host.is_empty() || host == "*" || host == "::" {
            "*".to_string()
        } else {
            host.to_string()
        };
        return Some((host, port));
    }
    None
}

/// Returns the PID launchd reports for a job, if it is running.
pub fn launchctl_pid(label: &str) -> Option<u32> {
    let binary = std::env::var("ARBITER_LAUNCHCTL_BIN").unwrap_or_else(|_| "launchctl".into());
    let output = Command::new(binary).args(["list", label]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let marker = "\"PID\" =";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

pub fn launchctl_kickstart(label: &str) -> std::io::Result<std::process::ExitStatus> {
    let binary = std::env::var("ARBITER_LAUNCHCTL_BIN").unwrap_or_else(|_| "launchctl".into());
    Command::new(binary)
        .args(["kickstart", "-k", &format!("gui/{}/{}", uid(), label)])
        .status()
}

/// Walk the parent chain, returning ancestors from child to init.
pub fn ancestors(pid: u32, table: &BTreeMap<u32, ProcInfo>) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cursor = pid;
    let mut guard = 0;
    while let Some(info) = table.get(&cursor) {
        if info.ppid == 0 || info.ppid == cursor {
            break;
        }
        out.push(info.ppid);
        cursor = info.ppid;
        guard += 1;
        if guard > 64 {
            break;
        }
    }
    out
}

pub fn command_basename(command: &str) -> String {
    let first = command.split_whitespace().next().unwrap_or("");
    let base = first.rsplit('/').next().unwrap_or(first);
    base.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    /// Tests that install command overrides mutate process-global state, so
    /// serialize them; unrelated tests can still run in parallel.
    static COMMAND_OVERRIDE_LOCK: Mutex<()> = Mutex::new(());

    fn write_executable_script(name: &str, body: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "arbiter-process-test-{}-{}-{}",
            std::process::id(),
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn cleanup_script(path: &PathBuf) {
        drop(std::fs::remove_file(path));
    }

    #[test]
    fn parses_endpoints() {
        assert_eq!(
            split_endpoint("127.0.0.1:8000"),
            Some(("127.0.0.1".into(), 8000))
        );
        assert_eq!(split_endpoint("*:5000"), Some(("*".into(), 5000)));
        assert_eq!(split_endpoint("[::1]:3456"), Some(("::1".into(), 3456)));
        assert_eq!(split_endpoint("nonsense"), None);
    }

    #[test]
    fn basename_handles_flags() {
        assert_eq!(
            command_basename("/Users/kearm/.cargo/bin/ccr-rust --x"),
            "ccr-rust"
        );
        assert_eq!(command_basename("zcode-cli"), "zcode-cli");
    }

    #[test]
    fn parses_ipv6_and_wildcard_endpoints() {
        assert_eq!(split_endpoint("[::1]:18317"), Some(("::1".into(), 18317)));
        assert_eq!(split_endpoint("[::]:3456"), Some(("*".into(), 3456)));
        assert_eq!(split_endpoint("*:8000"), Some(("*".into(), 8000)));
        assert_eq!(
            split_endpoint("localhost:18317"),
            Some(("localhost".into(), 18317))
        );
    }

    #[test]
    fn rejects_malformed_endpoints() {
        assert_eq!(split_endpoint(""), None);
        assert_eq!(split_endpoint("   "), None);
        assert_eq!(split_endpoint("[::1]:not-a-port"), None);
        assert_eq!(split_endpoint("[::1]:70000"), None);
        assert_eq!(split_endpoint("127.0.0.1:"), None);
        assert_eq!(split_endpoint("::1:18317"), Some(("::1".into(), 18317)));
    }

    #[test]
    fn take_token_splits_whitespace_and_reports_exhaustion() {
        let mut rest = "  42  command ";
        assert_eq!(take_token(&mut rest), Some("42"));
        assert_eq!(take_token(&mut rest), Some("command"));
        assert_eq!(rest, " ");
        assert_eq!(take_token(&mut rest), None);
        assert_eq!(rest, "");
    }

    #[test]
    fn ps_table_parses_rows_and_skips_malformed_lines() {
        let _guard = COMMAND_OVERRIDE_LOCK.lock().unwrap();
        let script = write_executable_script(
            "ps",
            "#!/bin/sh\ncat <<'EOF'\n  1     0 /sbin/launchd\nnot-a-pid junk\n  7\nbad-pid 1 command\n  42  7 /usr/local/bin/agent --flag value with  spaces\n\nEOF\n",
        );
        let old = std::env::var_os("ARBITER_PS");
        unsafe { std::env::set_var("ARBITER_PS", &script) };
        let table = ps_table();
        if let Some(old) = old {
            unsafe { std::env::set_var("ARBITER_PS", old) };
        } else {
            unsafe { std::env::remove_var("ARBITER_PS") };
        }
        cleanup_script(&script);

        assert_eq!(table.len(), 2);
        assert_eq!(table[&1].ppid, 0);
        assert_eq!(table[&1].command, "/sbin/launchd");
        assert_eq!(table[&42].ppid, 7);
        assert_eq!(
            table[&42].command,
            "/usr/local/bin/agent --flag value with  spaces"
        );
    }

    #[test]
    fn ps_table_returns_empty_when_process_binary_fails() {
        let _guard = COMMAND_OVERRIDE_LOCK.lock().unwrap();
        let script = write_executable_script("ps-fail", "#!/bin/sh\nexit 3\n");
        let old = std::env::var_os("ARBITER_PS");
        unsafe { std::env::set_var("ARBITER_PS", &script) };
        assert!(ps_table().is_empty());
        if let Some(old) = old {
            unsafe { std::env::set_var("ARBITER_PS", old) };
        } else {
            unsafe { std::env::remove_var("ARBITER_PS") };
        }
        cleanup_script(&script);
    }

    #[test]
    fn ancestors_walks_child_to_root_and_stops_on_cycles() {
        let mut table = BTreeMap::new();
        table.insert(
            1,
            ProcInfo {
                ppid: 0,
                command: "launchd".into(),
            },
        );
        table.insert(
            10,
            ProcInfo {
                ppid: 1,
                command: "parent".into(),
            },
        );
        table.insert(
            20,
            ProcInfo {
                ppid: 10,
                command: "child".into(),
            },
        );
        table.insert(
            30,
            ProcInfo {
                ppid: 31,
                command: "cycle-a".into(),
            },
        );
        table.insert(
            31,
            ProcInfo {
                ppid: 30,
                command: "cycle-b".into(),
            },
        );
        table.insert(
            40,
            ProcInfo {
                ppid: 40,
                command: "self-parent".into(),
            },
        );

        assert!(ancestors(1, &table).is_empty());
        assert_eq!(ancestors(20, &table), vec![10, 1]);
        let cycle = ancestors(30, &table);
        assert_eq!(cycle.len(), 65);
        assert_eq!(&cycle[..4], &[31, 30, 31, 30]);
        assert!(ancestors(40, &table).is_empty());
        assert!(ancestors(999, &table).is_empty());
    }

    #[test]
    fn command_basename_handles_empty_and_whitespace() {
        assert_eq!(command_basename(""), "");
        assert_eq!(command_basename("   "), "");
        assert_eq!(command_basename("/PATH/TO/Agent"), "agent");
    }

    #[test]
    fn launchctl_pid_parses_launchd_output() {
        let _guard = COMMAND_OVERRIDE_LOCK.lock().unwrap();
        let script = write_executable_script(
            "launchctl-ok",
            "#!/bin/sh\ncat <<'EOF'\n{\n\t\"Label\" = \"com.example.agent\";\n\t\"PID\" = 18317;\n\t\"State\" = \"running\";\n};\nEOF\n",
        );
        let old = std::env::var_os("ARBITER_LAUNCHCTL_BIN");
        unsafe { std::env::set_var("ARBITER_LAUNCHCTL_BIN", &script) };
        let pid = launchctl_pid("com.example.agent");
        if let Some(old) = old {
            unsafe { std::env::set_var("ARBITER_LAUNCHCTL_BIN", old) };
        } else {
            unsafe { std::env::remove_var("ARBITER_LAUNCHCTL_BIN") };
        }
        cleanup_script(&script);
        assert_eq!(pid, Some(18317));
    }

    #[test]
    fn launchctl_pid_rejects_error_and_missing_pid() {
        let _guard = COMMAND_OVERRIDE_LOCK.lock().unwrap();
        let failing = write_executable_script(
            "launchctl-error",
            "#!/bin/sh\necho \"com.example.agent: No such process\" >&2\nexit 3\n",
        );
        let no_pid = write_executable_script(
            "launchctl-no-pid",
            "#!/bin/sh\ncat <<'EOF'\n{\n\t\"Label\" = \"com.example.agent\";\n\t\"State\" = \"not running\";\n};\nEOF\n",
        );
        let old = std::env::var_os("ARBITER_LAUNCHCTL_BIN");

        unsafe { std::env::set_var("ARBITER_LAUNCHCTL_BIN", &failing) };
        assert_eq!(launchctl_pid("com.example.agent"), None);
        unsafe { std::env::set_var("ARBITER_LAUNCHCTL_BIN", &no_pid) };
        assert_eq!(launchctl_pid("com.example.agent"), None);

        if let Some(old) = old {
            unsafe { std::env::set_var("ARBITER_LAUNCHCTL_BIN", old) };
        } else {
            unsafe { std::env::remove_var("ARBITER_LAUNCHCTL_BIN") };
        }
        cleanup_script(&failing);
        cleanup_script(&no_pid);
    }

    #[test]
    fn launchctl_pid_returns_none_for_missing_binary() {
        let _guard = COMMAND_OVERRIDE_LOCK.lock().unwrap();
        let old = std::env::var_os("ARBITER_LAUNCHCTL_BIN");
        unsafe { std::env::set_var("ARBITER_LAUNCHCTL_BIN", "/nonexistent/arbiter-launchctl") };
        assert_eq!(launchctl_pid("com.example.agent"), None);
        assert!(launchctl_kickstart("com.example.agent").is_err());
        if let Some(old) = old {
            unsafe { std::env::set_var("ARBITER_LAUNCHCTL_BIN", old) };
        } else {
            unsafe { std::env::remove_var("ARBITER_LAUNCHCTL_BIN") };
        }
    }
}
