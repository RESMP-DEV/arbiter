use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::ServiceConfig;
use crate::error::{Error, Result};
use crate::identity::Agent;
use crate::process;
use crate::resource::{Kind, Mode, Resource};
use crate::store::{ClaimRequest, LeaseClass, Store};
use crate::util;

#[derive(Clone, Debug, Serialize)]
pub struct ServiceStatus {
    pub label: String,
    pub launchd_label: String,
    pub pid: Option<u32>,
    pub port: Option<u16>,
    pub claimed_by: Option<String>,
    pub health_url: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RestartReport {
    pub label: String,
    pub before_pid: Option<u32>,
    pub after_pid: Option<u32>,
    pub idle_waited_secs: f64,
    pub health_ok: bool,
    pub dry_run: bool,
    /// True when `--force` skipped the idle gate and cut in-flight requests.
    pub forced: bool,
}

pub fn list(store: &Store) -> Result<Vec<ServiceStatus>> {
    let leases = store.active()?;
    Ok(store
        .config()
        .services
        .iter()
        .map(|(label, config)| {
            let launchd_label = config.label(label).to_string();
            let claimed_by = leases
                .iter()
                .find(|lease| lease.kind == Kind::Service && lease.key == *label)
                .map(|lease| lease.agent.clone());
            ServiceStatus {
                label: label.clone(),
                launchd_label: launchd_label.clone(),
                pid: process::launchctl_pid(&launchd_label),
                port: config.port,
                claimed_by,
                health_url: config.health_url.clone(),
            }
        })
        .collect())
}

pub fn restart(
    store: &Store,
    agent: &Agent,
    label: &str,
    wait: Duration,
    health_timeout: Option<Duration>,
    dry_run: bool,
    force: bool,
) -> Result<RestartReport> {
    let config = store.config().service(label).cloned().ok_or_else(|| {
        Error::Usage(format!(
            "service {label:?} is not configured under [services.{label:?}]"
        ))
    })?;
    let launchd_label = config.label(label).to_string();
    if config.idle_url.is_some() && config.idle_key.is_none() {
        return Err(Error::Usage(format!(
            "service {label:?} sets idle_url without idle_key"
        )));
    }
    let before_pid = process::launchctl_pid(&launchd_label);

    if dry_run {
        return Ok(RestartReport {
            label: label.to_string(),
            before_pid,
            after_pid: before_pid,
            idle_waited_secs: 0.0,
            health_ok: true,
            dry_run: true,
            forced: force,
        });
    }

    let claims = service_claims(label, &config)?;
    let result = store.claim(ClaimRequest {
        agent: agent.id.clone(),
        resources: Resource::dedupe(claims.clone()),
        class: LeaseClass::Normal,
        ttl: Duration::from_secs(10 * 60),
        wait,
        reason: format!("restart service {label}"),
        pid: None,
        agent_pid: Some((agent.pid, agent.pid_start.clone().unwrap_or_default())),
        command: Some(format!("service restart {label}")),
    })?;
    let group_id = result.group_id.clone();

    let outcome = restart_locked(&config, &launchd_label, before_pid, health_timeout, force);
    let release = store.release(&group_id, &agent.id, false, false);
    match outcome {
        Ok((after_pid, idle_waited, health_ok)) => {
            let _ = store.log_event(
                "service.restart",
                Some(&agent.id),
                Some(&group_id),
                Some(&claims),
                Some(serde_json::json!({
                    "label": label,
                    "before_pid": before_pid,
                    "after_pid": after_pid,
                    "idle_waited_secs": idle_waited,
                    "health_ok": health_ok,
                })),
            );
            if let Err(err) = release {
                eprintln!("arbiter: warning: could not release service lease: {err}");
            }
            Ok(RestartReport {
                label: label.to_string(),
                before_pid,
                after_pid,
                idle_waited_secs: idle_waited,
                health_ok,
                dry_run: false,
                forced: force,
            })
        }
        Err(err) => {
            let _ = store.log_event(
                "service.restart.failed",
                Some(&agent.id),
                Some(&group_id),
                Some(&claims),
                Some(serde_json::json!({
                    "label": label,
                    "before_pid": before_pid,
                    "error": err.to_string(),
                })),
            );
            if let Err(release_err) = release {
                eprintln!("arbiter: warning: could not release service lease: {release_err}");
            }
            Err(err)
        }
    }
}

fn service_claims(label: &str, config: &ServiceConfig) -> Result<Vec<Resource>> {
    let mut claims = vec![Resource {
        kind: Kind::Service,
        key: label.to_string(),
        display: format!("service:{label}"),
        mode: Mode::Exclusive,
        exact: true,
        host: None,
        proto: None,
        meta: serde_json::json!({ "service": label }),
    }];
    if let Some(port) = config.port {
        claims.push(Resource {
            kind: Kind::Port,
            key: format!("{port}/tcp"),
            display: format!("port:{port}"),
            mode: Mode::Exclusive,
            exact: false,
            host: Some("*".into()),
            proto: Some("tcp".into()),
            meta: serde_json::json!({ "port": port }),
        });
    }
    Ok(claims)
}

fn restart_locked(
    config: &ServiceConfig,
    launchd_label: &str,
    before_pid: Option<u32>,
    health_timeout: Option<Duration>,
    force: bool,
) -> Result<(Option<u32>, f64, bool)> {
    let idle_started = Instant::now();
    if idle_gate_applies(config, force) {
        let url = config
            .idle_url
            .as_ref()
            .expect("idle_url checked by idle_gate_applies");
        let key = config
            .idle_key
            .as_ref()
            .expect("idle_key checked by idle_gate_applies");
        poll_until(config.idle_timeout, "service to become idle", || {
            let (status, body) = http_get(url, Duration::from_secs(3))?;
            if !(200..300).contains(&status) {
                return Ok(false);
            }
            idle_matches(&body, key, &config.idle_value)
        })?;
    }
    let idle_waited = idle_started.elapsed().as_secs_f64();

    let status = process::launchctl_kickstart(launchd_label)
        .map_err(|e| Error::Failed(format!("cannot run launchctl: {e}")))?;
    if !status.success() {
        return Err(Error::Failed(format!(
            "launchctl kickstart {launchd_label} failed with {status}"
        )));
    }

    let timeout = health_timeout.unwrap_or(config.health_timeout);
    poll_until(timeout, "restarted service to become healthy", || {
        let current = process::launchctl_pid(launchd_label);
        let pid_replaced = match before_pid {
            Some(before) => current.map(|pid| pid != before).unwrap_or(false),
            None => current.is_some(),
        };
        if !pid_replaced {
            return Ok(false);
        }
        if let Some(url) = &config.health_url {
            let (status, _) = http_get(url, Duration::from_secs(3))?;
            return Ok((200..300).contains(&status));
        }
        Ok(true)
    })?;

    let after_pid = process::launchctl_pid(launchd_label);
    Ok((after_pid, idle_waited, true))
}

/// Whether the idle gate runs before a kickstart. An explicit `--force` is
/// the only thing that skips it, and it skips only this gate: claim
/// serialization, the new-PID check, and health verification still run, so a
/// forced restart still proves the service came back on a new process.
fn idle_gate_applies(config: &ServiceConfig, force: bool) -> bool {
    !force && config.idle_url.is_some() && config.idle_key.is_some()
}

fn poll_until<F>(timeout: Duration, what: &str, mut probe: F) -> Result<()>
where
    F: FnMut() -> Result<bool>,
{
    let started = Instant::now();
    let mut last_error: Option<String> = None;
    loop {
        match probe() {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(err) => last_error = Some(err.to_string()),
        }
        if started.elapsed() >= timeout {
            return Err(Error::Timeout(match last_error {
                Some(error) => format!(
                    "timed out after {} waiting for {what}; last error: {error}",
                    util::format_duration(timeout)
                ),
                None => format!(
                    "timed out after {} waiting for {what}",
                    util::format_duration(timeout)
                ),
            }));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Idle endpoints may return JSON or Prometheus text exposition. CCR's
/// /metrics endpoint is Prometheus text; accept both rather than assuming JSON.
fn idle_matches(body: &str, key: &str, expected: &serde_json::Value) -> Result<bool> {
    let expected_number = expected
        .as_f64()
        .ok_or_else(|| Error::Failed("idle_value must be numeric".into()))?;
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(body.trim()) {
        let value = json_path(&json, key)
            .ok_or_else(|| Error::Failed(format!("idle key {key:?} missing from JSON response")))?;
        return Ok(value
            .as_f64()
            .map(|value| (value - expected_number).abs() <= f64::EPSILON)
            .unwrap_or(false));
    }
    let mut found = false;
    let mut all_idle = true;
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(metric) = fields.next() else {
            continue;
        };
        let name = metric.split('{').next().unwrap_or(metric);
        if name != key {
            continue;
        }
        let raw_value = fields
            .next()
            .ok_or_else(|| Error::Failed(format!("metric {key} is missing a numeric value")))?;
        found = true;
        let value: f64 = raw_value.parse().map_err(|_| {
            Error::Failed(format!(
                "metric {key} has a non-numeric value {raw_value:?}"
            ))
        })?;
        if (value - expected_number).abs() > f64::EPSILON {
            all_idle = false;
        }
    }
    if !found {
        return Err(Error::Failed(format!(
            "idle metric {key:?} was not present in the response"
        )));
    }
    Ok(all_idle)
}

fn json_path<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut cursor = value;
    for part in path.split('.') {
        cursor = cursor.get(part)?;
    }
    Some(cursor)
}

fn http_get(url: &str, timeout: Duration) -> Result<(u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| Error::Usage(format!("only http:// URLs are supported: {url}")))?;
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = split_authority(authority)?;
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| Error::Failed(format!("cannot resolve {host}:{port}: {e}")))?
        .next()
        .ok_or_else(|| Error::Failed(format!("no address for {host}:{port}")))?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| Error::Failed(format!("cannot connect to {host}:{port}: {e}")))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let host_header = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nUser-Agent: arbiter\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| Error::Failed(format!("malformed HTTP response from {url}")))?;
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

fn split_authority(authority: &str) -> Result<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| Error::Usage(format!("invalid IPv6 authority {authority:?}")))?;
        let port = tail
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(80);
        return Ok((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Ok((
            host.to_string(),
            port.parse()
                .map_err(|_| Error::Usage(format!("invalid port in {authority:?}")))?,
        )),
        None => Ok((authority.to_string(), 80)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_paths_navigate() {
        let value = serde_json::json!({"a": {"b": 0}, "c": 2});
        assert_eq!(json_path(&value, "a.b"), Some(&serde_json::json!(0)));
        assert_eq!(json_path(&value, "c"), Some(&serde_json::json!(2)));
        assert_eq!(json_path(&value, "a.x"), None);
    }

    #[test]
    fn parses_prometheus_idle_metrics() {
        let idle =
            "# HELP ccr_active_requests in flight\nccr_active_requests 0\nccr_active_streams 2\n";
        assert!(idle_matches(idle, "ccr_active_requests", &serde_json::json!(0)).unwrap());
        let busy = "ccr_active_requests 3\n";
        assert!(!idle_matches(busy, "ccr_active_requests", &serde_json::json!(0)).unwrap());
        let labelled = "ccr_active_requests{model=\"x\"} 0\n";
        assert!(idle_matches(labelled, "ccr_active_requests", &serde_json::json!(0)).unwrap());
        assert!(idle_matches("other 0\n", "ccr_active_requests", &serde_json::json!(0)).is_err());
    }

    #[test]
    fn parses_json_idle_metrics() {
        let body = r#"{"active": 0}"#;
        assert!(idle_matches(body, "active", &serde_json::json!(0)).unwrap());
        assert!(!idle_matches(body, "active", &serde_json::json!(1)).unwrap());
    }

    #[test]
    fn idle_gate_is_skipped_only_by_force() {
        let mut config = crate::config::ServiceConfig {
            idle_url: Some("http://127.0.0.1:1/metrics".into()),
            idle_key: Some("ccr_active_requests".into()),
            ..Default::default()
        };
        assert!(
            idle_gate_applies(&config, false),
            "gate applies without force"
        );
        assert!(
            !idle_gate_applies(&config, true),
            "force is the only thing that skips the gate"
        );
        config.idle_key = None;
        assert!(
            !idle_gate_applies(&config, false),
            "no idle_key means there is no gate to run"
        );
    }

    #[test]
    fn parses_authorities() {
        assert_eq!(
            split_authority("127.0.0.1:3456").unwrap(),
            ("127.0.0.1".into(), 3456)
        );
        assert_eq!(split_authority("[::1]:8000").unwrap(), ("::1".into(), 8000));
        assert_eq!(
            split_authority("localhost").unwrap(),
            ("localhost".into(), 80)
        );
    }

    #[test]
    fn rejects_invalid_authority_ports_and_ipv6() {
        assert!(split_authority("127.0.0.1:not-a-port").is_err());
        assert!(split_authority("[::1:8000").is_err());
        assert_eq!(split_authority("[::1]").unwrap(), ("::1".into(), 80));
        assert!(http_get("https://127.0.0.1/metrics", Duration::ZERO).is_err());
    }

    #[test]
    fn rejects_non_2xx_http_responses() {
        let (status, _body) =
            serve_once("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n").unwrap();
        assert_eq!(status, 503);
        assert!(!(200..300).contains(&status));
    }

    #[test]
    fn reports_malformed_http_responses() {
        assert!(serve_once("not HTTP at all\r\n\r\n").is_err());
    }

    #[test]
    fn malformed_json_is_treated_as_prometheus_and_fails() {
        let body = "{\"active\": 0";
        assert!(idle_matches(body, "active", &serde_json::json!(0)).is_err());
    }

    #[test]
    fn malformed_prometheus_values_are_rejected() {
        assert!(idle_matches("active not-a-number\n", "active", &serde_json::json!(0)).is_err());
        assert!(idle_matches("active{model=\"x\"\n", "active", &serde_json::json!(0)).is_err());
    }

    #[test]
    fn missing_idle_key_is_an_explicit_failure() {
        let config = crate::config::ServiceConfig {
            idle_url: Some("http://127.0.0.1:1/metrics".into()),
            idle_key: None,
            ..Default::default()
        };
        assert!(!idle_gate_applies(&config, false));
        assert!(idle_matches("{\"other\": 0}", "active", &serde_json::json!(0)).is_err());
    }

    #[test]
    fn health_only_service_has_no_idle_gate() {
        let config = crate::config::ServiceConfig {
            health_url: Some("http://127.0.0.1:1/health".into()),
            ..Default::default()
        };
        assert!(config.idle_url.is_none());
        assert!(config.idle_key.is_none());
        assert!(!idle_gate_applies(&config, false));
    }

    #[test]
    fn bracketed_ipv6_authority_is_sent_as_a_host_header() {
        let listener = std::net::TcpListener::bind("[::1]:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = String::new();
            socket.read_to_string(&mut request).unwrap();
            assert!(request.contains("Host: [::1]\r\n"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let (status, _) = http_get(
            &format!("http://[::1]:{port}/health"),
            Duration::from_secs(2),
        )
        .unwrap();
        thread.join().unwrap();
        assert_eq!(status, 200);
    }

    fn serve_once(response: &str) -> Result<(u16, String)> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let response = response.to_string();
        let thread = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = String::new();
            socket.read_to_string(&mut request).unwrap();
            socket.write_all(response.as_bytes()).unwrap();
        });
        let result = http_get(
            &format!("http://127.0.0.1:{port}/metrics"),
            Duration::from_secs(2),
        );
        thread.join().unwrap();
        result
    }
}
