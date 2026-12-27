use std::env;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};

static STATE_DIR_OVERRIDE: OnceLock<Option<PathBuf>> = OnceLock::new();

pub fn set_state_dir_override(path: Option<PathBuf>) {
    let _ = STATE_DIR_OVERRIDE.set(path);
}

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn home_dir() -> Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| Error::Env("HOME is not set".into()))
}

pub fn state_dir() -> Result<PathBuf> {
    if let Some(Some(path)) = STATE_DIR_OVERRIDE.get() {
        return Ok(path.clone());
    }
    if let Some(raw) = env::var_os("ARBITER_STATE_DIR") {
        return Ok(expand_tilde(Path::new(&raw)));
    }
    if let Some(raw) = env::var_os("XDG_STATE_HOME") {
        return Ok(PathBuf::from(raw).join("arbiter"));
    }
    Ok(home_dir()?.join(".local/state/arbiter"))
}

pub fn config_path() -> Result<PathBuf> {
    if let Some(raw) = env::var_os("ARBITER_CONFIG") {
        return Ok(expand_tilde(Path::new(&raw)));
    }
    if let Some(raw) = env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(raw).join("arbiter/config.toml"));
    }
    Ok(home_dir()?.join(".config/arbiter/config.toml"))
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    let Some(first) = path.components().next() else {
        return path.to_path_buf();
    };
    if first != Component::Normal("~".as_ref()) {
        return path.to_path_buf();
    }
    let Ok(home) = home_dir() else {
        return path.to_path_buf();
    };
    home.join(path.strip_prefix("~").unwrap_or(path))
}

/// Canonicalize an existing path, or resolve the nearest existing ancestor and
/// append the missing remainder. Claims often name paths that do not exist yet.
pub fn canonicalize_lenient(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    let normalized = normalize_lexically(&absolute);
    if let Ok(canon) = normalized.canonicalize() {
        return Ok(canon);
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = normalized.as_path();
    loop {
        if let Some(name) = cursor.file_name() {
            missing.push(name.to_os_string());
        }
        match cursor.parent() {
            Some(parent) => {
                if let Ok(mut base) = parent.canonicalize() {
                    for part in missing.iter().rev() {
                        base.push(part);
                    }
                    return Ok(normalize_lexically(&base));
                }
                cursor = parent;
            }
            None => {
                return Err(Error::Usage(format!(
                    "cannot resolve path {}",
                    path.display()
                )));
            }
        }
    }
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

pub fn parse_duration(raw: &str) -> Result<Duration> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(Error::Usage("empty duration".into()));
    }
    if let Ok(seconds) = raw.parse::<u64>() {
        return Ok(Duration::from_secs(seconds));
    }
    humantime::parse_duration(raw)
        .map_err(|e| Error::Usage(format!("invalid duration {raw:?}: {e}")))
}

pub fn format_duration(d: Duration) -> String {
    humantime::format_duration(d).to_string()
}

pub fn format_timestamp(secs: f64) -> String {
    let Ok(ts) = time::OffsetDateTime::from_unix_timestamp(secs.round() as i64) else {
        return "?".into();
    };
    let format =
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
    ts.to_offset(time::UtcOffset::UTC)
        .format(&format)
        .unwrap_or_else(|_| "?".into())
}

pub fn format_age(secs: f64) -> String {
    if secs < 0.0 {
        return "0s".into();
    }
    let d = Duration::from_secs(secs.round().max(0.0) as u64);
    if d.as_secs() < 60 {
        format!("{}s", d.as_secs())
    } else if d.as_secs() < 3600 {
        format!("{}m", d.as_secs() / 60)
    } else if d.as_secs() < 86_400 {
        format!("{}h", d.as_secs() / 3600)
    } else {
        format!("{}d", d.as_secs() / 86_400)
    }
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        if let Ok(name) = std::str::from_utf8(&buf[..end]) {
            return name.to_string();
        }
    }
    "unknown".into()
}

pub fn current_user() -> String {
    env::var("USER")
        .or_else(|_| env::var("LOGNAME"))
        .unwrap_or_else(|_| "unknown".into())
}

pub fn tty_name() -> Option<String> {
    unsafe {
        if libc::isatty(libc::STDIN_FILENO) != 1 {
            return None;
        }
        let ptr = libc::ttyname(libc::STDIN_FILENO);
        if ptr.is_null() {
            return None;
        }
        let cstr = std::ffi::CStr::from_ptr(ptr);
        cstr.to_str().ok().map(|s| s.to_string())
    }
}

pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn env_test_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::time::Duration;

    use tempfile::TempDir;

    use super::*;

    struct EnvVarGuard {
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvVarGuard {
        fn new(keys: &[&'static str]) -> Self {
            Self {
                saved: keys.iter().map(|key| (*key, env::var_os(key))).collect(),
            }
        }

        fn set(&self, key: &str, value: impl AsRef<std::ffi::OsStr>) {
            // SAFETY: every env-mutating test holds the shared env mutex, and
            // no test reads these variables without holding that mutex.
            unsafe { env::set_var(key, value) };
        }

        fn remove(&self, key: &str) {
            // SAFETY: see `set`; the caller owns the shared env mutex.
            unsafe { env::remove_var(key) };
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: the mutex guard is dropped after this value, so this
            // restore still happens under the shared env mutex.
            for (key, value) in &self.saved {
                if let Some(value) = value {
                    unsafe { env::set_var(key, value) };
                } else {
                    unsafe { env::remove_var(key) };
                }
            }
        }
    }

    #[test]
    fn canonicalizes_existing_paths() {
        let temp = TempDir::new().unwrap();
        let file = temp.path().join("file");
        std::fs::write(&file, "x").unwrap();

        assert_eq!(
            canonicalize_lenient(&file).unwrap(),
            file.canonicalize().unwrap()
        );
    }

    #[test]
    fn canonicalizes_nested_missing_paths_from_nearest_existing_ancestor() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("a/./b/../missing/deeper");

        assert_eq!(
            canonicalize_lenient(&path).unwrap(),
            temp.path().canonicalize().unwrap().join("a/missing/deeper")
        );
    }

    #[test]
    fn normalizes_dot_components_lexically() {
        assert_eq!(
            normalize_lexically(Path::new("/tmp/./a/../b")),
            PathBuf::from("/tmp/b")
        );
        assert_eq!(normalize_lexically(Path::new("/../x")), PathBuf::from("/x"));
    }

    #[test]
    fn parses_valid_durations() {
        assert_eq!(parse_duration("5").unwrap(), Duration::from_secs(5));
        assert_eq!(parse_duration(" 1m 30s ").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7_200));
    }

    #[test]
    fn rejects_invalid_durations() {
        for raw in ["", "abc", "12 potatoes", "-1s"] {
            assert!(
                parse_duration(raw).is_err(),
                "expected {raw:?} to be invalid"
            );
        }
    }

    #[test]
    fn parses_zero_durations() {
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("0s").unwrap(), Duration::ZERO);
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(Duration::ZERO), "0s");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m 30s");
        assert_eq!(format_duration(Duration::from_secs(3_600)), "1h");
    }

    #[test]
    fn expands_only_a_leading_tilde_component() {
        let _lock = test_support::env_test_lock();
        let env = EnvVarGuard::new(&["HOME"]);
        env.set("HOME", "/tmp/arbiter-home");

        assert_eq!(
            expand_tilde(Path::new("~/cache")),
            PathBuf::from("/tmp/arbiter-home/cache")
        );
        assert_eq!(
            expand_tilde(Path::new("~")),
            PathBuf::from("/tmp/arbiter-home")
        );
        assert_eq!(
            expand_tilde(Path::new("prefix/~")),
            PathBuf::from("prefix/~")
        );
        assert_eq!(
            expand_tilde(Path::new("~other/cache")),
            PathBuf::from("~other/cache")
        );
        assert_eq!(expand_tilde(Path::new("")), PathBuf::from(""));
    }

    #[test]
    fn state_dir_env_overrides_follow_precedence() {
        let _lock = test_support::env_test_lock();
        let env = EnvVarGuard::new(&["HOME", "ARBITER_STATE_DIR", "XDG_STATE_HOME"]);
        env.set("HOME", "/tmp/arbiter-home");
        env.set("ARBITER_STATE_DIR", "~/state");
        env.set("XDG_STATE_HOME", "/tmp/xdg-state");

        assert_eq!(
            state_dir().unwrap(),
            PathBuf::from("/tmp/arbiter-home/state")
        );

        env.remove("ARBITER_STATE_DIR");
        assert_eq!(
            state_dir().unwrap(),
            PathBuf::from("/tmp/xdg-state/arbiter")
        );

        env.remove("XDG_STATE_HOME");
        assert_eq!(
            state_dir().unwrap(),
            PathBuf::from("/tmp/arbiter-home/.local/state/arbiter")
        );
    }

    #[test]
    fn config_path_env_overrides_follow_precedence() {
        let _lock = test_support::env_test_lock();
        let env = EnvVarGuard::new(&["HOME", "ARBITER_CONFIG", "XDG_CONFIG_HOME"]);
        env.set("HOME", "/tmp/arbiter-home");
        env.set("ARBITER_CONFIG", "~/arbiter.toml");
        env.set("XDG_CONFIG_HOME", "/tmp/xdg-config");

        assert_eq!(
            config_path().unwrap(),
            PathBuf::from("/tmp/arbiter-home/arbiter.toml")
        );

        env.remove("ARBITER_CONFIG");
        assert_eq!(
            config_path().unwrap(),
            PathBuf::from("/tmp/xdg-config/arbiter/config.toml")
        );

        env.remove("XDG_CONFIG_HOME");
        assert_eq!(
            config_path().unwrap(),
            PathBuf::from("/tmp/arbiter-home/.config/arbiter/config.toml")
        );
    }

    #[test]
    fn truncates_by_character_count() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("éèêë", 3), "éè…");
        assert_eq!(truncate("abc", 0), "…");
    }

    #[test]
    fn one_line_collapses_all_whitespace() {
        assert_eq!(one_line("  a\tb\n\nc  \n"), "a b c");
        assert_eq!(one_line("single"), "single");
        assert_eq!(one_line(" \t\n"), "");
    }
}
