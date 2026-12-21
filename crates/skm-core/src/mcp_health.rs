use crate::adapters::mcp::{
    expand_env_refs, extract_env_var_refs, hash_json_value, redact_mcp_url, validate_mcp_spec,
};
use crate::config::{AppPaths, atomic_write};
use crate::error::Result;
use crate::ledger::{LedgerScope, StateLock};
use crate::manifest::{McpServerSpec, McpTransport};
use crate::registry::sanitize_remote_text;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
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

/// One cached result from the most recent `skm mcp test` run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedMcpHealth {
    pub scope: LedgerScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<PathBuf>,
    /// Hash of the MCP spec that was tested; entries whose current spec hash differs are stale.
    #[serde(default)]
    pub spec_hash: String,
    pub report: McpHealthReport,
    pub tested_at: DateTime<Utc>,
}

/// Stable hash of the behavior-affecting fields of an MCP server spec.
pub fn mcp_spec_hash(spec: &McpServerSpec) -> String {
    let value = serde_json::json!({
        "transport": spec.transport.unwrap_or(McpTransport::Stdio),
        "command": spec.command,
        "args": spec.args,
        "url": spec.url,
        "headers": spec.headers,
        "env": spec.env,
    });
    hash_json_value(&value)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpHealthCache {
    #[serde(default = "default_cache_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub entries: Vec<CachedMcpHealth>,
}

fn default_cache_schema_version() -> u32 {
    1
}

pub fn mcp_health_cache_file(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("mcp_health.json")
}

fn mcp_health_cache_lock_file(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("locks").join("mcp_health.lock")
}

fn normalized_workspace(workspace_root: Option<&Path>) -> Option<PathBuf> {
    workspace_root.map(|ws| {
        std::fs::canonicalize(ws).unwrap_or_else(|_| crate::config::normalize_lexical_path(ws))
    })
}

pub fn load_mcp_health_cache(paths: &AppPaths) -> Result<McpHealthCache> {
    let path = mcp_health_cache_file(paths);
    if !path.is_file() {
        return Ok(McpHealthCache {
            schema_version: 1,
            entries: Vec::new(),
        });
    }
    let raw = std::fs::read_to_string(&path)?;
    serde_json::from_str(&raw).map_err(|e| crate::error::SkmError::Manifest {
        path,
        message: format!("invalid MCP health cache: {e}"),
    })
}

pub fn save_mcp_health_cache(paths: &AppPaths, cache: &McpHealthCache) -> Result<()> {
    let path = mcp_health_cache_file(paths);
    let raw = serde_json::to_string_pretty(cache)
        .map_err(|e| crate::error::SkmError::Other(anyhow::anyhow!("serialize MCP cache: {e}")))?;
    atomic_write(&path, raw.as_bytes())
}

/// Persists a `skm mcp test` result for status/TUI display without rerunning probes.
pub fn record_mcp_health_result(
    paths: &AppPaths,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    spec: &McpServerSpec,
    report: &McpHealthReport,
) -> Result<()> {
    let _lock = StateLock::acquire(&mcp_health_cache_lock_file(paths))?;
    let mut cache = load_mcp_health_cache(paths).unwrap_or_default();
    let ws = normalized_workspace(workspace_root);
    cache.entries.retain(|entry| {
        !(entry.scope == scope
            && entry.workspace_root == ws
            && entry.report.mcp_id == report.mcp_id)
    });
    cache.entries.push(CachedMcpHealth {
        scope,
        workspace_root: ws,
        spec_hash: mcp_spec_hash(spec),
        report: report.clone(),
        tested_at: Utc::now(),
    });
    save_mcp_health_cache(paths, &cache)
}

pub fn clear_cached_mcp_health(
    paths: &AppPaths,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    mcp_id: &str,
) -> Result<()> {
    let _lock = StateLock::acquire(&mcp_health_cache_lock_file(paths))?;
    let mut cache = load_mcp_health_cache(paths).unwrap_or_default();
    let ws = normalized_workspace(workspace_root);
    let before = cache.entries.len();
    cache.entries.retain(|entry| {
        !(entry.scope == scope && entry.workspace_root == ws && entry.report.mcp_id == mcp_id)
    });
    if cache.entries.len() != before {
        save_mcp_health_cache(paths, &cache)?;
    }
    Ok(())
}

/// Removes cached test results for `scope` whose server was removed or whose spec changed.
pub fn clear_stale_mcp_health_entries(
    paths: &AppPaths,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    specs: &BTreeMap<String, McpServerSpec>,
) -> Result<usize> {
    let _lock = StateLock::acquire(&mcp_health_cache_lock_file(paths))?;
    let mut cache = load_mcp_health_cache(paths).unwrap_or_default();
    let ws = normalized_workspace(workspace_root);
    let before = cache.entries.len();
    cache.entries.retain(|entry| {
        if entry.scope != scope || entry.workspace_root != ws {
            return true;
        }
        match specs.get(&entry.report.mcp_id) {
            Some(spec) => {
                entry.spec_hash == mcp_spec_hash(spec)
                    && entry.report.transport == spec.transport.unwrap_or(McpTransport::Stdio)
            }
            None => false,
        }
    });
    let removed = before.saturating_sub(cache.entries.len());
    if removed > 0 {
        save_mcp_health_cache(paths, &cache)?;
    }
    Ok(removed)
}

pub fn find_cached_mcp_health<'a>(
    cache: &'a McpHealthCache,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    spec: &McpServerSpec,
    mcp_id: &str,
) -> Option<&'a CachedMcpHealth> {
    let ws = normalized_workspace(workspace_root);
    let transport = spec.transport.unwrap_or(McpTransport::Stdio);
    let expected_hash = mcp_spec_hash(spec);
    cache.entries.iter().find(|entry| {
        entry.scope == scope
            && entry.workspace_root == ws
            && entry.report.mcp_id == mcp_id
            && entry.report.transport == transport
            && entry.spec_hash == expected_hash
    })
}

/// Returns a cached entry for the same server whose spec hash no longer matches the current spec.
pub fn find_stale_cached_mcp_health<'a>(
    cache: &'a McpHealthCache,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    spec: &McpServerSpec,
    mcp_id: &str,
) -> Option<&'a CachedMcpHealth> {
    let ws = normalized_workspace(workspace_root);
    let expected_hash = mcp_spec_hash(spec);
    let transport = spec.transport.unwrap_or(McpTransport::Stdio);
    cache.entries.iter().find(|entry| {
        entry.scope == scope
            && entry.workspace_root == ws
            && entry.report.mcp_id == mcp_id
            && (entry.spec_hash != expected_hash || entry.report.transport != transport)
    })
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
#[doc(hidden)]
pub fn check_mcp_server_health_in(
    mcp_id: &str,
    spec: &McpServerSpec,
    timeout: Duration,
    working_dir: Option<&std::path::Path>,
) -> McpHealthReport {
    let scope = if working_dir.is_some() {
        LedgerScope::Project
    } else {
        LedgerScope::Global
    };
    check_mcp_server_health_in_scope(mcp_id, spec, timeout, working_dir, scope, Path::new("."))
}

/// Scope-aware health probe used by CLI/TUI so global `env_file` paths resolve against the
/// global config directory instead of the current working directory.
pub fn check_mcp_server_health_in_scope(
    mcp_id: &str,
    spec: &McpServerSpec,
    timeout: Duration,
    workspace_root: Option<&std::path::Path>,
    scope: LedgerScope,
    config_dir: &std::path::Path,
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

    let env_file_path = match spec.env_file.as_deref() {
        Some(raw) => {
            match crate::mcp_env::resolve_env_file_path(scope, workspace_root, config_dir, raw) {
                Ok(path) => Some(path),
                Err(err) => {
                    return report(
                        McpHealthStatus::Unhealthy,
                        err.to_string()
                            .lines()
                            .next()
                            .unwrap_or("invalid env_file")
                            .to_string(),
                    );
                }
            }
        }
        None => None,
    };
    let mut env_file_vars = BTreeMap::new();
    let mut probe_env = BTreeMap::new();
    if transport == McpTransport::Stdio {
        match crate::mcp_env::build_mcp_stdio_probe_environment(spec, env_file_path.as_deref()) {
            Ok((file_vars, child_env)) => {
                env_file_vars = file_vars;
                probe_env = child_env;
            }
            Err(err) => {
                return report(
                    McpHealthStatus::Unhealthy,
                    err.to_string()
                        .lines()
                        .next()
                        .unwrap_or("env_file is invalid")
                        .to_string(),
                );
            }
        }
    }
    let missing_env: Vec<String> = crate::mcp_env::missing_mcp_env_vars(spec, &env_file_vars);
    let env_warning = (!missing_env.is_empty()).then(|| {
        format!(
            "missing environment variable(s): {}",
            missing_env.join(", ")
        )
    });

    match transport {
        McpTransport::Stdio => {
            let cmd = crate::mcp_env::expand_env_refs_lenient_with_lookup(
                spec.command.as_deref().map(str::trim).unwrap_or_default(),
                &probe_env,
            );
            let candidate = match (workspace_root, std::path::Path::new(&cmd)) {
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
            match probe_stdio_initialize(spec, &resolved_cmd, timeout, workspace_root, &probe_env) {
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
            if reqwest::Url::parse(&expanded).is_err() {
                return report(
                    McpHealthStatus::Unhealthy,
                    "Endpoint URL is invalid.".to_string(),
                );
            }
            let redacted = redact_mcp_url(raw);
            match probe_http_initialize(spec, &expanded, timeout) {
                Ok(()) => match env_warning {
                    Some(warn) => report(
                        McpHealthStatus::Warning,
                        format!("Endpoint {redacted} responded to MCP initialize, but {warn}."),
                    ),
                    None => report(
                        McpHealthStatus::Healthy,
                        format!("Endpoint {redacted} responded to MCP initialize."),
                    ),
                },
                Err(reason) => {
                    let safe_reason = reason.replace(&expanded, &redacted);
                    report(
                        McpHealthStatus::Unhealthy,
                        format!(
                            "Endpoint {redacted} did not complete MCP initialize: {safe_reason}."
                        ),
                    )
                }
            }
        }
    }
}

fn probe_http_initialize(
    spec: &McpServerSpec,
    expanded_url: &str,
    timeout: Duration,
) -> std::result::Result<(), String> {
    let spec = spec.clone();
    let url = expanded_url.to_string();
    let (tx, rx) = mpsc::channel();
    let _handle = std::thread::spawn(move || {
        let outcome = (|| -> std::result::Result<(), String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("failed to start HTTP runtime: {e}"))?;
            rt.block_on(http_initialize_request(&spec, &url, timeout))
        })();
        let _ = tx.send(outcome);
    });
    match rx.recv_timeout(timeout + Duration::from_millis(250)) {
        Ok(outcome) => outcome,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err(format!("timed out after {}s", timeout.as_secs().max(1)))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("HTTP probe exited before responding".to_string())
        }
    }
}

async fn http_initialize_request(
    spec: &McpServerSpec,
    url: &str,
    timeout: Duration,
) -> std::result::Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| {
            format!(
                "failed to create HTTP client: {}",
                sanitize_reqwest_error(e.without_url(), timeout)
            )
        })?;
    let request = initialize_request_json();
    tokio::time::timeout(timeout, async {
        if spec.transport.unwrap_or(McpTransport::Http) == McpTransport::Sse {
            sse_initialize(&client, spec, url, &request, timeout).await
        } else {
            streamable_http_initialize(&client, spec, url, &request, timeout).await
        }
    })
    .await
    .map_err(|_| format!("timed out after {}s", timeout.as_secs().max(1)))?
}

fn sanitize_reqwest_error(err: reqwest::Error, timeout: Duration) -> String {
    if err.is_timeout() {
        format!("timed out after {}s", timeout.as_secs().max(1))
    } else {
        sanitize_remote_text(&err.without_url().to_string())
    }
}

fn apply_mcp_headers(
    mut builder: reqwest::RequestBuilder,
    spec: &McpServerSpec,
) -> reqwest::RequestBuilder {
    if let Some(headers) = &spec.headers {
        for (key, value) in headers {
            builder = builder.header(key.as_str(), expand_env_refs(value));
        }
    }
    builder
}

async fn streamable_http_initialize(
    client: &reqwest::Client,
    spec: &McpServerSpec,
    url: &str,
    request: &serde_json::Value,
    timeout: Duration,
) -> std::result::Result<(), String> {
    let builder = client
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .json(request);
    let response = apply_mcp_headers(builder, spec)
        .send()
        .await
        .map_err(|e| sanitize_reqwest_error(e, timeout))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP endpoint returned status {}", status.as_u16()));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("text/event-stream") {
        let mut stream = response.bytes_stream();
        let mut parser = SseParser::default();
        let mut buffer = String::new();
        let mut last_error = None;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| sanitize_reqwest_error(e, timeout))?;
            for (event, data) in parser.push_chunk(&mut buffer, &String::from_utf8_lossy(&chunk)) {
                if let Some(result) = handle_sse_json_event(&event, &data, &mut last_error) {
                    return result;
                }
            }
        }
        return Err(last_error
            .unwrap_or_else(|| "SSE response did not include an MCP JSON-RPC result".to_string()));
    }
    let body = response
        .text()
        .await
        .map_err(|e| sanitize_reqwest_error(e, timeout))?;
    if body.lines().any(|l| l.trim_start().starts_with("data:")) {
        parse_sse_initialize_body(&body)
    } else {
        parse_initialize_response(&body)
    }
}

async fn sse_initialize(
    client: &reqwest::Client,
    spec: &McpServerSpec,
    url: &str,
    request: &serde_json::Value,
    timeout: Duration,
) -> std::result::Result<(), String> {
    let base_url = reqwest::Url::parse(url).map_err(|_| "Endpoint URL is invalid".to_string())?;
    let builder = client.get(url).header("Accept", "text/event-stream");
    let response = apply_mcp_headers(builder, spec)
        .send()
        .await
        .map_err(|e| sanitize_reqwest_error(e, timeout))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("SSE endpoint returned status {}", status.as_u16()));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !content_type.contains("text/event-stream") {
        return Err("SSE endpoint did not return text/event-stream".to_string());
    }
    let mut stream = response.bytes_stream();
    let mut parser = SseParser::default();
    let mut buffer = String::new();
    let mut endpoint_posted = false;
    let mut last_error = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| sanitize_reqwest_error(e, timeout))?;
        for (event, data) in parser.push_chunk(&mut buffer, &String::from_utf8_lossy(&chunk)) {
            if !endpoint_posted && event == "endpoint" {
                let endpoint_data = data.trim();
                if endpoint_data.is_empty() || endpoint_data.starts_with('{') {
                    continue;
                }
                let endpoint = base_url
                    .join(endpoint_data)
                    .map_err(|_| "SSE endpoint event contained an invalid URL".to_string())?;
                if endpoint.origin() != base_url.origin() {
                    return Err("SSE endpoint event pointed to a different origin".to_string());
                }
                let post = apply_mcp_headers(
                    client
                        .post(endpoint)
                        .header("Content-Type", "application/json")
                        .json(request),
                    spec,
                );
                let post_response = post
                    .send()
                    .await
                    .map_err(|e| sanitize_reqwest_error(e, timeout))?;
                if !post_response.status().is_success() {
                    return Err(format!(
                        "SSE message endpoint returned status {}",
                        post_response.status().as_u16()
                    ));
                }
                endpoint_posted = true;
                continue;
            }
            if let Some(result) = handle_sse_json_event(&event, &data, &mut last_error) {
                return result;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        if endpoint_posted {
            "SSE stream ended before the initialize response".to_string()
        } else {
            "SSE stream ended before an endpoint event".to_string()
        }
    }))
}

fn handle_sse_json_event(
    _event: &str,
    data: &str,
    last_error: &mut Option<String>,
) -> Option<std::result::Result<(), String>> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" || !trimmed.starts_with('{') {
        return None;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        *last_error = Some("SSE message was not valid JSON".to_string());
        return None;
    };
    if value.get("result").is_none() && value.get("error").is_none() {
        return None;
    }
    Some(parse_initialize_value(&value))
}

fn initialize_request_json() -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "skm", "version": env!("CARGO_PKG_VERSION") }
        }
    })
}

fn parse_sse_initialize_body(body: &str) -> std::result::Result<(), String> {
    let mut parser = SseParser::default();
    let mut buffer = String::new();
    let mut last_error = None;
    for (event, data) in parser.push_chunk(&mut buffer, &format!("{body}\n\n")) {
        if let Some(result) = handle_sse_json_event(&event, &data, &mut last_error) {
            return result;
        }
    }
    Err(last_error
        .unwrap_or_else(|| "SSE response did not include an MCP JSON-RPC result".to_string()))
}

#[derive(Default)]
struct SseParser {
    event: String,
    data: Vec<String>,
}

impl SseParser {
    fn push_chunk(&mut self, buffer: &mut String, chunk: &str) -> Vec<(String, String)> {
        buffer.push_str(chunk);
        let mut events = Vec::new();
        while let Some(pos) = buffer.find('\n') {
            let line = buffer[..pos].trim_end_matches('\r').to_string();
            buffer.drain(..=pos);
            if let Some(event) = self.push_line(&line) {
                events.push(event);
            }
        }
        events
    }

    fn push_line(&mut self, line: &str) -> Option<(String, String)> {
        if line.is_empty() {
            if self.event.is_empty() && self.data.is_empty() {
                return None;
            }
            let event = std::mem::take(&mut self.event);
            let data = std::mem::take(&mut self.data).join("\n");
            return Some((event, data));
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            self.data
                .push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
        None
    }
}

fn probe_stdio_initialize(
    spec: &McpServerSpec,
    resolved_cmd: &std::path::Path,
    timeout: Duration,
    working_dir: Option<&std::path::Path>,
    probe_env: &BTreeMap<String, String>,
) -> std::result::Result<(), String> {
    let mut command = Command::new(resolved_cmd);
    if let Some(dir) = working_dir {
        command.current_dir(dir);
    }
    if let Some(args) = &spec.args {
        for arg in args {
            command.arg(crate::mcp_env::expand_env_refs_lenient_with_lookup(
                arg, probe_env,
            ));
        }
    }
    for (key, value) in probe_env {
        command.env(key, value);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_process_group(&mut command);
    // On Unix a freshly written executable may briefly return ETXTBSY when another thread is
    // mid-fork; retry a few times before surfacing the error as an unhealthy server.
    let mut spawn_attempts = 0u8;
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(err) if is_executable_file_busy(&err) && spawn_attempts < 4 => {
                spawn_attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(err) => {
                return Err(format!(
                    "failed to start process: {}",
                    sanitize_remote_text(&err.to_string())
                ));
            }
        }
    };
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

fn is_executable_file_busy(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(26)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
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
    parse_initialize_value(&value)
}

fn parse_initialize_value(value: &serde_json::Value) -> std::result::Result<(), String> {
    if let Some(id) = value.get("id")
        && id != &serde_json::json!(1)
    {
        return Err("response id did not match the initialize request".to_string());
    }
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

    #[test]
    fn check_mcp_health_runs_http_initialize_handshake_and_sse_response() {
        use crate::manifest::{McpServerSpec, McpTransport};
        use std::collections::BTreeMap;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let spawn_server = |expect_header: bool, sse: bool| -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                assert!(request.contains("\"method\":\"initialize\""), "{request}");
                if expect_header {
                    assert!(
                        request
                            .to_ascii_lowercase()
                            .contains("x-test-header: test-header-value"),
                        "{request}"
                    );
                }
                let (content_type, body) = if sse {
                    (
                        "text/event-stream",
                        "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n",
                    )
                } else {
                    (
                        "application/json",
                        "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2024-11-05\"}}",
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            });
            format!("http://{addr}/mcp")
        };

        let url = spawn_server(true, false);
        let mut headers = BTreeMap::new();
        headers.insert("X-Test-Header".to_string(), "test-header-value".to_string());
        let spec = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some(url),
            headers: Some(headers),
            ..Default::default()
        };
        let health = check_mcp_server_health("web", &spec, Duration::from_secs(3));
        assert_eq!(
            health.status,
            McpHealthStatus::Healthy,
            "{}",
            health.summary
        );
        assert!(
            health.summary.contains("MCP initialize"),
            "{}",
            health.summary
        );

        let sse_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let sse_addr = sse_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let write_chunk = |stream: &mut std::net::TcpStream, text: &str| {
                let _ = write!(stream, "{:x}\r\n{}\r\n", text.len(), text);
                let _ = stream.flush();
            };
            let (mut get_stream, _) = sse_listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = get_stream.read(&mut buf).unwrap_or(0);
            let get_req = String::from_utf8_lossy(&buf[..n]);
            assert!(get_req.starts_with("GET /sse "), "{get_req}");
            assert!(
                get_req
                    .to_ascii_lowercase()
                    .contains("accept: text/event-stream"),
                "{get_req}"
            );
            let _ = write!(
                get_stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
            );
            write_chunk(
                &mut get_stream,
                "event: endpoint\ndata: /messages?sessionId=abc\n\n",
            );
            let (mut post_stream, _) = sse_listener.accept().unwrap();
            let n = post_stream.read(&mut buf).unwrap_or(0);
            let post_req = String::from_utf8_lossy(&buf[..n]);
            assert!(
                post_req.starts_with("POST /messages?sessionId=abc "),
                "{post_req}"
            );
            assert!(post_req.contains("\"method\":\"initialize\""), "{post_req}");
            let _ = write!(
                post_stream,
                "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            write_chunk(
                &mut get_stream,
                "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n",
            );
            let _ = write!(get_stream, "0\r\n\r\n");
            let _ = get_stream.flush();
        });
        let sse_spec = McpServerSpec {
            transport: Some(McpTransport::Sse),
            url: Some(format!("http://{sse_addr}/sse")),
            ..Default::default()
        };
        let sse_health = check_mcp_server_health("sse", &sse_spec, Duration::from_secs(3));
        assert_eq!(
            sse_health.status,
            McpHealthStatus::Healthy,
            "{}",
            sse_health.summary
        );
        assert!(
            sse_health.summary.contains("MCP initialize"),
            "{}",
            sse_health.summary
        );
    }

    #[test]
    fn http_probe_does_not_leak_expanded_url_secret_into_summary_or_cache() {
        use crate::manifest::{McpServerSpec, McpTransport};
        let var = "SKM_TEST_HTTP_SECRET_VALUE";
        // SAFETY: test-only unique env variable; restored before returning.
        unsafe {
            std::env::set_var(var, "SUPERSECRET123");
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let spec = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some(format!("http://127.0.0.1:1/mcp?token=${{{var}}}")),
            ..Default::default()
        };
        let health = check_mcp_server_health("web", &spec, Duration::from_secs(2));
        assert_eq!(health.status, McpHealthStatus::Unhealthy);
        assert!(
            !health.summary.contains("SUPERSECRET123"),
            "{}",
            health.summary
        );
        record_mcp_health_result(
            &paths,
            LedgerScope::Project,
            Some(tmp.path()),
            &spec,
            &health,
        )
        .unwrap();
        let cache_raw = std::fs::read_to_string(mcp_health_cache_file(&paths)).unwrap();
        assert!(!cache_raw.contains("SUPERSECRET123"), "{cache_raw}");
        unsafe {
            std::env::remove_var(var);
        }
    }

    #[test]
    fn mcp_health_cache_records_looks_up_and_clears_results() {
        use crate::ledger::LedgerScope;
        use crate::manifest::{McpServerSpec, McpTransport};

        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let spec = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://example.test/mcp".into()),
            ..Default::default()
        };
        let report = McpHealthReport {
            mcp_id: "web".into(),
            transport: McpTransport::Http,
            status: McpHealthStatus::Warning,
            summary: "responded, but missing env".into(),
        };
        record_mcp_health_result(
            &paths,
            LedgerScope::Project,
            Some(tmp.path()),
            &spec,
            &report,
        )
        .unwrap();
        let cache = load_mcp_health_cache(&paths).unwrap();
        let found =
            find_cached_mcp_health(&cache, LedgerScope::Project, Some(tmp.path()), &spec, "web")
                .expect("cached result");
        assert_eq!(found.report, report);
        assert!(find_cached_mcp_health(&cache, LedgerScope::Global, None, &spec, "web").is_none());
        clear_cached_mcp_health(&paths, LedgerScope::Project, Some(tmp.path()), "web").unwrap();
        let cache = load_mcp_health_cache(&paths).unwrap();
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn mcp_health_cache_invalidates_stale_spec_and_clears_stale_entries() {
        use crate::ledger::LedgerScope;
        use crate::manifest::{McpServerSpec, McpTransport};

        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let spec_a = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://example.test/a".into()),
            ..Default::default()
        };
        let spec_b = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://example.test/b".into()),
            ..Default::default()
        };
        let report = McpHealthReport {
            mcp_id: "web".into(),
            transport: McpTransport::Http,
            status: McpHealthStatus::Healthy,
            summary: "ok".into(),
        };
        record_mcp_health_result(
            &paths,
            LedgerScope::Project,
            Some(tmp.path()),
            &spec_a,
            &report,
        )
        .unwrap();
        let cache = load_mcp_health_cache(&paths).unwrap();
        assert!(
            find_cached_mcp_health(
                &cache,
                LedgerScope::Project,
                Some(tmp.path()),
                &spec_a,
                "web"
            )
            .is_some()
        );
        assert!(
            find_cached_mcp_health(
                &cache,
                LedgerScope::Project,
                Some(tmp.path()),
                &spec_b,
                "web"
            )
            .is_none(),
            "changed spec must not reuse the old cached result"
        );
        assert!(
            find_stale_cached_mcp_health(
                &cache,
                LedgerScope::Project,
                Some(tmp.path()),
                &spec_b,
                "web"
            )
            .is_some()
        );

        let specs = BTreeMap::from([("web".to_string(), spec_b)]);
        let removed =
            clear_stale_mcp_health_entries(&paths, LedgerScope::Project, Some(tmp.path()), &specs)
                .unwrap();
        assert_eq!(removed, 1);
        let cache = load_mcp_health_cache(&paths).unwrap();
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn mcp_health_cache_treats_legacy_entries_without_spec_hash_as_stale() {
        use crate::ledger::LedgerScope;
        use crate::manifest::{McpServerSpec, McpTransport};

        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let legacy = serde_json::json!({
            "schema_version": 1,
            "entries": [{
                "scope": "project",
                "workspace_root": std::fs::canonicalize(tmp.path()).unwrap(),
                "report": {
                    "mcp_id": "web",
                    "transport": "http",
                    "status": "healthy",
                    "summary": "old result"
                },
                "tested_at": "2026-01-01T00:00:00Z"
            }]
        });
        std::fs::write(
            mcp_health_cache_file(&paths),
            serde_json::to_string_pretty(&legacy).unwrap(),
        )
        .unwrap();
        let spec = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://example.test/mcp".into()),
            ..Default::default()
        };
        let cache = load_mcp_health_cache(&paths).unwrap();
        assert!(
            find_cached_mcp_health(&cache, LedgerScope::Project, Some(tmp.path()), &spec, "web")
                .is_none()
        );
        assert!(
            find_stale_cached_mcp_health(
                &cache,
                LedgerScope::Project,
                Some(tmp.path()),
                &spec,
                "web"
            )
            .is_some()
        );
        let specs = BTreeMap::from([("web".to_string(), spec)]);
        assert_eq!(
            clear_stale_mcp_health_entries(&paths, LedgerScope::Project, Some(tmp.path()), &specs)
                .unwrap(),
            1
        );
        assert!(load_mcp_health_cache(&paths).unwrap().entries.is_empty());
    }

    #[test]
    fn mcp_health_cache_serializes_concurrent_writers() {
        use crate::ledger::LedgerScope;
        use crate::manifest::{McpServerSpec, McpTransport};

        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let handles: Vec<_> = (0..8)
            .map(|idx| {
                let paths = paths.clone();
                let ws = tmp.path().to_path_buf();
                std::thread::spawn(move || {
                    let id = format!("srv-{idx}");
                    let spec = McpServerSpec {
                        transport: Some(McpTransport::Http),
                        url: Some(format!("https://example.test/{id}")),
                        ..Default::default()
                    };
                    let report = McpHealthReport {
                        mcp_id: id,
                        transport: McpTransport::Http,
                        status: McpHealthStatus::Healthy,
                        summary: "ok".into(),
                    };
                    record_mcp_health_result(
                        &paths,
                        LedgerScope::Project,
                        Some(&ws),
                        &spec,
                        &report,
                    )
                    .unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let cache = load_mcp_health_cache(&paths).unwrap();
        assert_eq!(cache.entries.len(), 8);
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
    #[cfg(unix)]
    #[test]
    fn check_mcp_health_resolves_global_env_file_against_config_dir() {
        use crate::manifest::{McpServerSpec, McpTransport};
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::TempDir::new().unwrap();
        let config_dir = home.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let script = home.path().join("global-env-mcp");
        std::fs::write(
            &script,
            "#!/bin/sh\nIFS= read -r line || exit 1\nif [ \"$CLICKUP_API_KEY\" = \"global-file-value\" ]; then echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}'; else exit 2; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            config_dir.join(".env.global"),
            "CLICKUP_API_KEY=global-file-value\n",
        )
        .unwrap();
        let spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some(script.to_string_lossy().to_string()),
            env: Some(BTreeMap::from([(
                "CLICKUP_API_KEY".to_string(),
                "${CLICKUP_API_KEY}".to_string(),
            )])),
            env_file: Some(".env.global".into()),
            ..Default::default()
        };
        let health = check_mcp_server_health_in_scope(
            "global-env-file",
            &spec,
            Duration::from_secs(3),
            None,
            LedgerScope::Global,
            &config_dir,
        );
        assert_eq!(
            health.status,
            McpHealthStatus::Healthy,
            "{}",
            health.summary
        );
    }

    #[cfg(unix)]
    #[test]
    fn check_mcp_health_loads_env_file_for_stdio_probe() {
        use crate::manifest::{McpServerSpec, McpTransport};
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let script = tmp.path().join("env-mcp");
        std::fs::write(
            &script,
            "#!/bin/sh\nIFS= read -r line || exit 1\nif [ \"$CLICKUP_API_KEY\" = \"from-file\" ]; then echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}'; else echo '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":1,\"message\":\"missing env\"}}'; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(tmp.path().join(".env.local"), "CLICKUP_API_KEY=from-file\n").unwrap();
        let spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some(script.to_string_lossy().to_string()),
            env: Some(BTreeMap::from([(
                "CLICKUP_API_KEY".to_string(),
                "${CLICKUP_API_KEY}".to_string(),
            )])),
            env_file: Some(".env.local".into()),
            ..Default::default()
        };
        let health =
            check_mcp_server_health_in("env-file", &spec, Duration::from_secs(3), Some(tmp.path()));
        assert_eq!(
            health.status,
            McpHealthStatus::Healthy,
            "{}",
            health.summary
        );
    }
}
