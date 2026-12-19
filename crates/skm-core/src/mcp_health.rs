use crate::adapters::mcp::{
    collect_mcp_env_refs, expand_env_refs, extract_env_var_refs, redact_mcp_url, validate_mcp_spec,
};
use crate::manifest::{McpServerSpec, McpTransport};
use crate::registry::sanitize_remote_text;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// Plain-language outcome of a live MCP server health check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpHealthStatus {
    Healthy,
    Warning,
    Unhealthy,
}

impl McpHealthStatus {
    pub fn label(self) -> &'static str {
        match self {
            McpHealthStatus::Healthy => "ok",
            McpHealthStatus::Warning => "warn",
            McpHealthStatus::Unhealthy => "error",
        }
    }

    pub fn is_healthy(self) -> bool {
        self == McpHealthStatus::Healthy
    }
}

/// Result of checking one configured MCP server. Messages never include secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpHealthReport {
    pub mcp_id: String,
    pub transport: McpTransport,
    pub status: McpHealthStatus,
    pub summary: String,
}

impl McpHealthReport {
    pub fn is_healthy(&self) -> bool {
        self.status.is_healthy()
    }
}

/// Probes a configured MCP server:
/// - stdio: checks the command exists on `PATH`, then attempts an MCP `initialize` handshake.
/// - http/sse: resolves the host and attempts a TCP connection with the given timeout.
pub fn check_mcp_server_health(
    mcp_id: &str,
    spec: &McpServerSpec,
    timeout: Duration,
) -> McpHealthReport {
    check_mcp_server_health_in(mcp_id, spec, timeout, None)
}

/// Like [`check_mcp_server_health`], resolving relative stdio commands and running them in
/// `working_dir` (the workspace root for project scope).
pub fn check_mcp_server_health_in(
    mcp_id: &str,
    spec: &McpServerSpec,
    timeout: Duration,
    working_dir: Option<&std::path::Path>,
) -> McpHealthReport {
    let transport = spec.transport.unwrap_or(McpTransport::Stdio);
    let report = |status: McpHealthStatus, summary: String| McpHealthReport {
        mcp_id: mcp_id.to_string(),
        transport,
        status,
        summary,
    };

    if let Err(err) = validate_mcp_spec(mcp_id, spec) {
        let first = err.to_string().lines().next().unwrap_or("").to_string();
        return report(
            McpHealthStatus::Unhealthy,
            format!("Configuration is invalid: {}", sanitize_remote_text(&first)),
        );
    }

    let missing_env: Vec<String> = collect_mcp_env_refs(spec)
        .into_iter()
        .filter(|name| std::env::var(name).is_err())
        .collect();
    let env_warning = (!missing_env.is_empty()).then(|| {
        format!(
            "missing environment variable(s): {}",
            missing_env.join(", ")
        )
    });

    match transport {
        McpTransport::Stdio => {
            let cmd = expand_env_refs(spec.command.as_deref().map(str::trim).unwrap_or_default());
            let candidate = match (working_dir, std::path::Path::new(&cmd)) {
                (Some(base), rel)
                    if rel.is_relative() && (cmd.contains('/') || cmd.contains('\\')) =>
                {
                    base.join(rel)
                }
                (_, rel) => rel.to_path_buf(),
            };
            let Ok(resolved_cmd) = which::which(&candidate) else {
                let message = if cmd.contains('/') || cmd.contains('\\') {
                    format!(
                        "Command '{cmd}' was not found (checked {}).",
                        candidate.display()
                    )
                } else {
                    format!("Command '{cmd}' was not found on PATH.")
                };
                return report(McpHealthStatus::Unhealthy, message);
            };
            match probe_stdio_initialize(spec, &resolved_cmd, timeout, working_dir) {
                Ok(()) => match env_warning {
                    Some(warn) => report(
                        McpHealthStatus::Warning,
                        format!("Command '{cmd}' responded to MCP initialize, but {warn}."),
                    ),
                    None => report(
                        McpHealthStatus::Healthy,
                        format!("Command '{cmd}' responded to MCP initialize."),
                    ),
                },
                Err(reason) => report(
                    McpHealthStatus::Unhealthy,
                    format!("Command '{cmd}' did not complete MCP initialize: {reason}"),
                ),
            }
        }
        McpTransport::Http | McpTransport::Sse => {
            let raw = spec.url.as_deref().unwrap_or("").trim();
            let url_missing: Vec<String> = extract_env_var_refs(raw)
                .into_iter()
                .filter(|name| std::env::var(name).is_err())
                .collect();
            if !url_missing.is_empty() {
                return report(
                    McpHealthStatus::Unhealthy,
                    format!(
                        "Endpoint URL references unset environment variable(s): {}.",
                        url_missing.join(", ")
                    ),
                );
            }
            let expanded = expand_env_refs(raw);
            let Ok(url) = reqwest::Url::parse(&expanded) else {
                return report(
                    McpHealthStatus::Unhealthy,
                    "Endpoint URL is invalid.".to_string(),
                );
            };
            let host = url.host_str().unwrap_or("<host>").to_string();
            let port = url
                .port_or_known_default()
                .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
            let addrs = match resolve_addrs_with_timeout(url, timeout) {
                Ok(addrs) if !addrs.is_empty() => addrs,
                Ok(_) => {
                    return report(
                        McpHealthStatus::Unhealthy,
                        format!("Could not resolve host '{host}:{port}'."),
                    );
                }
                Err(reason) => {
                    return report(
                        McpHealthStatus::Unhealthy,
                        format!("Could not resolve host '{host}:{port}': {reason}."),
                    );
                }
            };
            let mut last_err = None;
            for addr in addrs {
                match TcpStream::connect_timeout(&addr, timeout) {
                    Ok(_) => {
                        let mut summary = format!(
                            "Reachable at {host}:{port} ({}) — TCP connection succeeded; MCP protocol handshake not performed.",
                            redact_mcp_url(raw)
                        );
                        if let Some(warn) = &env_warning {
                            summary.push_str(&format!(" Also {warn}."));
                        }
                        return report(McpHealthStatus::Warning, summary);
                    }
                    Err(err) => last_err = Some(err),
                }
            }
            let detail = last_err
                .map(|e| sanitize_remote_text(&e.to_string()))
                .unwrap_or_else(|| "connection failed".to_string());
            report(
                McpHealthStatus::Unhealthy,
                format!("Could not connect to {host}:{port}: {detail}."),
            )
        }
    }
}

fn resolve_addrs_with_timeout(
    url: reqwest::Url,
    timeout: Duration,
) -> std::result::Result<Vec<SocketAddr>, String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(url.socket_addrs(|| None));
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(addrs)) => Ok(addrs),
        Ok(Err(err)) => Err(sanitize_remote_text(&err.to_string())),
        Err(mpsc::RecvTimeoutError::Timeout) => Err("timed out resolving host".to_string()),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("host resolution thread exited".to_string())
        }
    }
}

fn probe_stdio_initialize(
    spec: &McpServerSpec,
    resolved_cmd: &std::path::Path,
    timeout: Duration,
    working_dir: Option<&std::path::Path>,
) -> std::result::Result<(), String> {
    let mut command = Command::new(resolved_cmd);
    if let Some(dir) = working_dir {
        command.current_dir(dir);
    }
    if let Some(args) = &spec.args {
        for arg in args {
            command.arg(expand_env_refs(arg));
        }
    }
    if let Some(env) = &spec.env {
        for (key, value) in env {
            command.env(key, expand_env_refs(value));
        }
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_process_group(&mut command);
    let mut child = command.spawn().map_err(|err| {
        format!(
            "failed to start process: {}",
            sanitize_remote_text(&err.to_string())
        )
    })?;
    let mut stdin = match child.stdin.take() {
        Some(stdin) => stdin,
        None => {
            terminate_process_tree(&mut child);
            return Err("failed to open child stdin".to_string());
        }
    };
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            terminate_process_tree(&mut child);
            return Err("failed to open child stdout".to_string());
        }
    };
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "skm", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    let outcome = (|| -> std::result::Result<(), String> {
        let line = serde_json::to_string(&request).map_err(|e| e.to_string())?;
        writeln!(stdin, "{line}").map_err(|_| "failed to send initialize request".to_string())?;
        stdin
            .flush()
            .map_err(|_| "failed to send initialize request".to_string())?;
        let (tx, rx) = mpsc::channel();
        // The reader thread is detached: on timeout a launcher's grandchild may still hold the
        // stdout pipe open, and joining would defeat the timeout.
        let _reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut response = String::new();
            let outcome = reader.read_line(&mut response).map(|_| response);
            let _ = tx.send(outcome);
        });
        let received = rx.recv_timeout(timeout);
        match received {
            Ok(Ok(response)) => parse_initialize_response(&response),
            Ok(Err(err)) => Err(format!(
                "failed to read response: {}",
                sanitize_remote_text(&err.to_string())
            )),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(format!("timed out after {}s", timeout.as_secs().max(1)))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("process exited before responding".to_string())
            }
        }
    })();
    // Always tear down the whole process tree and close stdin so launchers and their children
    // cannot linger after a timeout or a successful probe.
    drop(stdin);
    terminate_process_tree(&mut child);
    outcome
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command) {}

fn terminate_process_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if pid > 0 {
            // Negative pid signals the process group created by `process_group(0)`.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn parse_initialize_response(raw: &str) -> std::result::Result<(), String> {
    let line = raw.trim();
    if line.is_empty() {
        return Err("process exited before responding".to_string());
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        let sample: String = sanitize_remote_text(line).chars().take(120).collect();
        return Err(format!("process output was not JSON (got: {sample})"));
    };
    if value.get("result").is_some() {
        return Ok(());
    }
    if let Some(err) = value.get("error") {
        let detail: String = sanitize_remote_text(&err.to_string())
            .chars()
            .take(200)
            .collect();
        return Err(format!("server returned an error: {detail}"));
    }
    Err("response was not an MCP JSON-RPC result".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_initialize_response_accepts_result_and_rejects_errors() {
        assert!(parse_initialize_response(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#).is_ok());
        assert!(
            parse_initialize_response(
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"nope"}}"#
            )
            .unwrap_err()
            .contains("server returned an error")
        );
        assert!(
            parse_initialize_response("not json")
                .unwrap_err()
                .contains("not JSON")
        );
        assert!(
            parse_initialize_response("")
                .unwrap_err()
                .contains("exited before responding")
        );
    }

    #[test]
    fn expand_env_refs_handles_known_and_missing_vars() {
        let expanded = expand_env_refs("v=${PATH}");
        assert!(
            expanded.starts_with("v=") && expanded.len() > 2,
            "{expanded}"
        );
        assert_eq!(
            expand_env_refs("x=${SKM_DEFINITELY_MISSING_VAR_XYZ}"),
            "x=${SKM_DEFINITELY_MISSING_VAR_XYZ}"
        );
    }

    #[test]
    fn validate_mcp_url_rejects_invalid_shapes_and_allows_env_placeholders() {
        use crate::adapters::mcp::{
            mcp_command_on_path, redact_mcp_url, validate_mcp_spec, validate_mcp_url,
        };
        use crate::manifest::{McpServerSpec, McpTransport};

        let base = |url: &str| McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some(url.to_string()),
            ..Default::default()
        };
        assert!(validate_mcp_spec("web", &base("https://example.com/mcp")).is_ok());
        assert!(validate_mcp_spec("web", &base("not a url")).is_err());
        assert!(validate_mcp_spec("web", &base("ftp://example.com/mcp")).is_err());
        assert!(validate_mcp_spec("web", &base("https://")).is_err());
        assert!(
            validate_mcp_url(
                "web",
                McpTransport::Http,
                "http://localhost:${MCP_PORT}/mcp"
            )
            .is_ok()
        );
        assert!(validate_mcp_url("web", McpTransport::Http, "https://${MCP_HOST}/mcp").is_ok());
        assert_eq!(
            redact_mcp_url(
                "https://user:${PASS}@example.com:8443/mcp/sk-ak-abcdefghijklmnopqrstuvwxyz0123456789/sse?token=secret#frag"
            ),
            "https://example.com:8443"
        );
        assert_eq!(
            redact_mcp_url("https://${MCP_HOST}:${MCP_PORT}/mcp/secret-token"),
            "https://${MCP_HOST}:${MCP_PORT}"
        );
        assert_eq!(
            redact_mcp_url("https://example.com\\sk-secret-token-abcdefghijklmnop"),
            "https://example.com"
        );
        // Whole-URL or leading env placeholders are accepted without strict shape checks.
        assert!(validate_mcp_spec("web", &base("${REMOTE_MCP_URL}")).is_ok());
        assert!(validate_mcp_spec("web", &base("${MCP_BASE}/mcp")).is_ok());
        assert_eq!(redact_mcp_url("${MCP_BASE}/mcp/secret"), "${MCP_BASE}");
        assert!(validate_mcp_spec("web", &base("${MCP_BASE/sk-secret-xyz")).is_err());
        assert_eq!(redact_mcp_url("${MCP_BASE/sk-secret-xyz"), "<invalid URL>");

        let stdio = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("skm_definitely_missing_binary_xyz".into()),
            ..Default::default()
        };
        assert_eq!(mcp_command_on_path(&stdio), Some(false));
        let health = check_mcp_server_health("broken", &stdio, Duration::from_secs(1));
        assert_eq!(health.status, McpHealthStatus::Unhealthy);
        assert!(
            health.summary.contains("not found on PATH"),
            "{}",
            health.summary
        );
    }

    #[cfg(unix)]
    #[test]
    fn check_mcp_health_runs_stdio_initialize_handshake() {
        use crate::manifest::{McpServerSpec, McpTransport};
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let good = tmp.path().join("good-mcp");
        std::fs::write(
            &good,
            "#!/bin/sh\nIFS= read -r line || exit 1\necho '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some(good.to_string_lossy().to_string()),
            ..Default::default()
        };
        let health = check_mcp_server_health("good", &spec, Duration::from_secs(3));
        assert_eq!(
            health.status,
            McpHealthStatus::Healthy,
            "{}",
            health.summary
        );
        assert!(
            health.summary.contains("responded to MCP initialize"),
            "{}",
            health.summary
        );

        let bad = tmp.path().join("bad-mcp");
        std::fs::write(
            &bad,
            "#!/bin/sh\nIFS= read -r line || exit 1\necho '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-1,\"message\":\"bad\"}}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bad_spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some(bad.to_string_lossy().to_string()),
            ..Default::default()
        };
        let bad_health = check_mcp_server_health("bad", &bad_spec, Duration::from_secs(3));
        assert_eq!(bad_health.status, McpHealthStatus::Unhealthy);
        assert!(
            bad_health.summary.contains("server returned an error"),
            "{}",
            bad_health.summary
        );
    }

    #[cfg(unix)]
    #[test]
    fn check_mcp_health_timeout_kills_launcher_children() {
        use crate::manifest::{McpServerSpec, McpTransport};
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let hang = tmp.path().join("hang-mcp");
        std::fs::write(&hang, "#!/bin/sh\n(sleep 12) &\nsleep 12\n").unwrap();
        std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some(hang.to_string_lossy().to_string()),
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let health = check_mcp_server_health("hang", &spec, Duration::from_secs(1));
        let elapsed = started.elapsed();
        assert_eq!(health.status, McpHealthStatus::Unhealthy);
        assert!(health.summary.contains("timed out"), "{}", health.summary);
        assert!(
            elapsed < std::time::Duration::from_secs(4),
            "probe took too long: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn check_mcp_health_resolves_relative_command_against_working_dir() {
        use crate::manifest::{McpServerSpec, McpTransport};
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let script = tmp.path().join("relative-mcp");
        std::fs::write(
            &script,
            "#!/bin/sh\nIFS= read -r line || exit 1\necho '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("./relative-mcp".into()),
            ..Default::default()
        };
        let health =
            check_mcp_server_health_in("relative", &spec, Duration::from_secs(3), Some(tmp.path()));
        assert_eq!(
            health.status,
            McpHealthStatus::Healthy,
            "{}",
            health.summary
        );
    }

    #[cfg(unix)]
    #[test]
    fn stdio_probe_expands_args_env_refs() {
        use crate::manifest::{McpServerSpec, McpTransport};
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let script = tmp.path().join("arg-mcp");
        std::fs::write(
            &script,
            "#!/bin/sh\nIFS= read -r line || exit 1\nif [ \"$1\" = \"$PATH\" ]; then echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}'; else echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":1,\"message\":\"bad arg\"}}'; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some(script.to_string_lossy().to_string()),
            args: Some(vec!["${PATH}".into()]),
            ..Default::default()
        };
        let health = check_mcp_server_health("arg", &spec, Duration::from_secs(3));
        assert_eq!(
            health.status,
            McpHealthStatus::Healthy,
            "{}",
            health.summary
        );
    }
}
