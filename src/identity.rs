use std::collections::BTreeMap;
use std::env;

use crate::process::{self, ProcInfo};
use crate::util;

#[derive(Clone, Debug)]
pub struct Agent {
    pub id: String,
    pub pid: u32,
    pub pid_start: Option<String>,
}

const HARNESSES: &[&str] = &[
    "codex",
    "claude",
    "zcode-cli",
    "qoder",
    "cursor-agent",
    "gemini",
    "aider",
    "opencode",
    "kimi",
    "grok",
    "crush",
];

pub fn resolve(explicit: Option<&str>) -> Agent {
    resolve_with(explicit, std::process::id(), process::ps_table(), |key| {
        env::var(key).ok()
    })
}

fn resolve_with<F>(
    explicit: Option<&str>,
    current_pid: u32,
    table: BTreeMap<u32, ProcInfo>,
    env_get: F,
) -> Agent
where
    F: Fn(&str) -> Option<String>,
{
    let tty = util::tty_name();
    if let Some(id) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Agent {
            id: id.to_string(),
            pid: current_pid,
            pid_start: process::current_pid_start(),
        };
    }
    if let Some(id) = env_get("ARBITER_AGENT")
        .map(|value| value.trim().to_string())
        .filter(|id| !id.is_empty())
    {
        return Agent {
            id,
            pid: current_pid,
            pid_start: process::current_pid_start(),
        };
    }

    let ancestry = process::ancestors(current_pid, &table);
    let nearest_harness = ancestry
        .iter()
        .find_map(|pid| harness_for(*pid, &table))
        .map(|(pid, kind)| (pid, kind.to_string()));
    let worker_ancestor = ancestry.iter().any(|pid| {
        table
            .get(pid)
            .map(|info| is_worker(&info.command))
            .unwrap_or(false)
    });

    let env_session = [
        ("CODEX_THREAD_ID", "codex"),
        ("CODEX_SESSION_ID", "codex"),
        ("CLAUDE_SESSION_ID", "claude"),
        ("CLAUDE_CODE_SESSION_ID", "claude"),
        ("ZCODE_SESSION_ID", "zcode"),
        ("ZCODE_THREAD_ID", "zcode"),
        ("QODER_SESSION_ID", "qoder"),
        ("QODER_THREAD_ID", "qoder"),
    ]
    .iter()
    .find_map(|(key, kind)| {
        env_get(key)
            .map(|value| (value.trim().to_string(), kind.to_string()))
            .filter(|(value, _)| !value.is_empty())
    });

    if let Some((session, kind)) = env_session {
        let kind = if worker_ancestor {
            "ccr-worker"
        } else {
            kind.as_str()
        };
        let pid = nearest_harness
            .as_ref()
            .map(|(pid, _)| *pid)
            .unwrap_or(current_pid);
        return Agent {
            id: format!("{kind}:{session}"),
            pid,
            pid_start: process::proc_start(pid),
        };
    }

    if let Some((pid, kind)) = nearest_harness {
        return Agent {
            id: format!("{kind}:pid{pid}"),
            pid,
            pid_start: process::proc_start(pid),
        };
    }

    let user = util::current_user();
    let host = util::hostname();
    let suffix = tty
        .as_deref()
        .map(|value| value.trim_start_matches("/dev/").replace('/', "-"))
        .unwrap_or_else(|| format!("pid{current_pid}"));
    Agent {
        id: format!("human:{user}@{host}:{suffix}"),
        pid: current_pid,
        pid_start: process::current_pid_start(),
    }
}

fn harness_for(pid: u32, table: &BTreeMap<u32, ProcInfo>) -> Option<(u32, &'static str)> {
    let info = table.get(&pid)?;
    let kind = harness_kind(&info.command)?;
    Some((pid, kind))
}

fn noisy_command(command: &str) -> bool {
    // Desktop app helpers, extension hosts, and app-server daemons share a
    // parent with real sessions but are not independent workspaces.
    command.contains("Helper")
        || command.contains("app-server")
        || command.contains("chrome-extension")
        || command.contains("qoder-search.bundle")
        || command.contains("qoder-worker-runtime")
        || command.contains("qoder-agent-sdk")
        || command.contains(" --eval ")
        || command.contains("/.qoder/plugins/")
        || command.contains("/.codex/plugins/")
}

fn harness_static(harness: &str) -> &'static str {
    match harness {
        "codex" => "codex",
        "claude" => "claude",
        "zcode-cli" => "zcode",
        "qoder" => "qoder",
        "cursor-agent" => "cursor-agent",
        "gemini" => "gemini",
        "aider" => "aider",
        "opencode" => "opencode",
        "kimi" => "kimi",
        "grok" => "grok",
        "crush" => "crush",
        _ => "agent",
    }
}

pub fn is_worker(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    lower.contains("ccr-worker") || lower.contains("ccr_worker")
}

pub fn harness_kind(command: &str) -> Option<&'static str> {
    if noisy_command(command) {
        return None;
    }
    let base = process::command_basename(command);
    for harness in HARNESSES {
        if base == *harness {
            return Some(harness_static(harness));
        }
    }
    if is_worker(command) {
        return Some("ccr-worker");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_agent_wins() {
        let agent = resolve(Some("test:unit"));
        assert_eq!(agent.id, "test:unit");
    }

    #[test]
    fn detects_worker_commands() {
        assert!(is_worker("/Users/kearm/.local/bin/ccr-worker --consumer x"));
        assert!(is_worker("python ccr_worker.py"));
        assert!(!is_worker("codex exec"));
    }

    #[test]
    fn harness_detection_uses_basename() {
        assert_eq!(harness_kind("/opt/homebrew/bin/codex --x"), Some("codex"));
        assert_eq!(harness_kind("zcode-cli"), Some("zcode"));
        assert_eq!(harness_kind("python receiver.py"), None);
    }

    fn proc(ppid: u32, command: &str) -> ProcInfo {
        ProcInfo {
            ppid,
            command: command.to_string(),
        }
    }

    fn table(entries: &[(u32, u32, &str)]) -> BTreeMap<u32, ProcInfo> {
        entries
            .iter()
            .map(|(pid, ppid, command)| (*pid, proc(*ppid, command)))
            .collect()
    }

    fn no_env(_key: &str) -> Option<String> {
        None
    }

    fn codex_ancestry_table() -> BTreeMap<u32, ProcInfo> {
        table(&[
            (100, 200, "arbiter run --auto"),
            (200, 1, "/opt/homebrew/bin/codex --tui"),
        ])
    }

    fn all_env<'a>(entries: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key: &str| {
            entries
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_string())
        }
    }

    #[test]
    fn explicit_agent_beats_env_and_ancestry() {
        let env = all_env(&[
            ("ARBITER_AGENT", "from-env"),
            ("CODEX_THREAD_ID", "thread-env"),
        ]);
        let agent = resolve_with(Some("explicit-agent"), 100, codex_ancestry_table(), env);
        assert_eq!(agent.id, "explicit-agent");
        assert_eq!(agent.pid, 100);
    }

    #[test]
    fn blank_explicit_agent_falls_through_to_environment() {
        let env = all_env(&[("ARBITER_AGENT", "from-env")]);
        let agent = resolve_with(Some("   "), 100, codex_ancestry_table(), env);
        assert_eq!(agent.id, "from-env");
    }

    #[test]
    fn arbiter_agent_beats_ancestry_and_session_environment() {
        let env = all_env(&[
            ("ARBITER_AGENT", "  env-agent  "),
            ("CODEX_THREAD_ID", "thread-env"),
        ]);
        let agent = resolve_with(None, 100, codex_ancestry_table(), env);
        assert_eq!(agent.id, "env-agent");
        assert_eq!(agent.pid, 100);
    }

    #[test]
    fn blank_arbiter_agent_falls_through_to_ancestry() {
        let env = all_env(&[("ARBITER_AGENT", "   ")]);
        let agent = resolve_with(None, 100, codex_ancestry_table(), env);
        assert_eq!(agent.id, "codex:pid200");
        assert_eq!(agent.pid, 200);
    }

    #[test]
    fn harness_ancestry_beats_fallback() {
        let agent = resolve_with(None, 100, codex_ancestry_table(), no_env);
        assert_eq!(agent.id, "codex:pid200");
        assert_eq!(agent.pid, 200);
    }

    #[test]
    fn session_environment_uses_nearest_harness_pid() {
        let env = all_env(&[("CODEX_THREAD_ID", " thread-123 ")]);
        let agent = resolve_with(None, 100, codex_ancestry_table(), env);
        assert_eq!(agent.id, "codex:thread-123");
        assert_eq!(agent.pid, 200);
    }

    #[test]
    fn session_environment_without_ancestry_uses_current_pid() {
        let env = all_env(&[("CLAUDE_SESSION_ID", "session-456")]);
        let agent = resolve_with(None, 100, BTreeMap::new(), env);
        assert_eq!(agent.id, "claude:session-456");
        assert_eq!(agent.pid, 100);
    }

    #[test]
    fn worker_ancestor_overrides_session_kind() {
        let entries = [
            (100, 200, "arbiter run --auto"),
            (
                200,
                1,
                "/Users/kearm/.local/bin/ccr-worker --consumer lease",
            ),
        ];
        let env = all_env(&[("CODEX_THREAD_ID", "thread-789")]);
        let agent = resolve_with(None, 100, table(&entries), env);
        assert_eq!(agent.id, "ccr-worker:thread-789");
        assert_eq!(agent.pid, 200);
    }

    #[test]
    fn worker_ancestry_without_session_names_harness_pid() {
        let entries = [
            (100, 200, "arbiter run --auto"),
            (200, 1, "python /opt/ccr_worker.py"),
        ];
        let agent = resolve_with(None, 100, table(&entries), no_env);
        assert_eq!(agent.id, "ccr-worker:pid200");
        assert_eq!(agent.pid, 200);
    }

    #[test]
    fn blank_session_environment_skips_to_next_key() {
        let env = all_env(&[
            ("CODEX_THREAD_ID", "   "),
            ("CLAUDE_SESSION_ID", "claude-1"),
        ]);
        let agent = resolve_with(None, 100, BTreeMap::new(), env);
        assert_eq!(agent.id, "claude:claude-1");
    }

    #[test]
    fn first_configured_session_key_wins() {
        let env = all_env(&[
            ("CODEX_SESSION_ID", "codex-2"),
            ("CLAUDE_SESSION_ID", "claude-2"),
        ]);
        let agent = resolve_with(None, 100, BTreeMap::new(), env);
        assert_eq!(agent.id, "codex:codex-2");
    }

    #[test]
    fn fallback_without_ancestry_is_human_pid() {
        let agent = resolve_with(None, 12345, BTreeMap::new(), no_env);
        assert!(agent.id.starts_with("human:"));
        assert_eq!(agent.pid, 12345);
    }

    #[test]
    fn noisy_ancestor_is_not_treated_as_harness() {
        let entries = [
            (100, 200, "arbiter run --auto"),
            (
                200,
                1,
                "/Applications/Qoder.app/Contents/MacOS/Qoder Helper (Renderer) --x",
            ),
        ];
        let agent = resolve_with(None, 100, table(&entries), no_env);
        assert!(agent.id.starts_with("human:"));
        assert_eq!(agent.pid, 100);
    }

    #[test]
    fn harness_kind_maps_every_known_harness() {
        for harness in HARNESSES {
            assert_eq!(harness_kind(harness), Some(harness_static(harness)));
        }
    }

    #[test]
    fn noisy_commands_are_not_harnesses() {
        let noisy = [
            "/Applications/Claude.app/Contents/MacOS/Claude Helper",
            "/Applications/Codex.app/Contents/MacOS/codex app-server",
            "chromium --type=renderer --chrome-extension",
            "qoder-search.bundle/Contents/MacOS/qoder-search",
            "qoder-worker-runtime --job 7",
            "qoder-agent-sdk --socket /tmp/qoder.sock",
            "codex --eval 'print(1)'",
            "node /.qoder/plugins/agent/index.js",
            "node /.codex/plugins/agent/index.js",
        ];
        for command in noisy {
            assert_eq!(harness_kind(command), None, "{command}");
        }
    }

    #[test]
    fn is_worker_is_case_insensitive_and_specific() {
        assert!(is_worker("/bin/CCR-WORKER --lease x"));
        assert!(is_worker("python ccr_worker.py"));
        assert!(!is_worker("workers"));
        assert!(!is_worker("worker"));
    }
}
