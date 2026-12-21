use crate::adapters::patcher::{
    ConfigFormat, encode_key_path, patcher_for_format, read_config_key,
};
use crate::adapters::{ArtifactAdapter, PatchOp};
use crate::agents::ResolvedAgent;
use crate::engine::plan::{
    ConflictReason, ConflictResolution, ManagedConfigRecord, PlanContext, SyncOp,
};
use crate::error::{Result, SkmError};
use crate::ledger::{ArtifactKind, LedgerScope, OwnershipLedger};
use crate::manifest::{AgentSelection, McpServerSpec, McpTransport, ResolvedManifest};
use crate::store::validate_skill_id;
use serde_json::{Map, Value as JsonValue};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Phase 1.5 `McpAdapter` implementing secret hygiene validation, per-agent schema projection,
/// and lossless config patching across JSON, JSONC, and TOML agent files.
pub struct McpAdapter;

/// Extracts all `${ENV_VAR}` references from a string value.
pub fn extract_env_var_refs(input: &str) -> Vec<String> {
    let mut vars = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'$'
            && bytes[i + 1] == b'{'
            && let Some(end_rel) = input[i + 2..].find('}')
        {
            let name = &input[i + 2..i + 2 + end_rel];
            if is_valid_env_var_name(name) && !vars.iter().any(|v| v == name) {
                vars.push(name.to_string());
            }
            i = i + 2 + end_rel + 1;
            continue;
        }
        i += 1;
    }
    vars
}

/// Expands `${VAR}` references using the current process environment, leaving missing refs intact.
pub fn expand_env_refs(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'$'
            && bytes[i + 1] == b'{'
            && let Some(end_rel) = input[i + 2..].find('}')
        {
            let name = &input[i + 2..i + 2 + end_rel];
            if is_valid_env_var_name(name)
                && let Ok(value) = std::env::var(name)
            {
                out.push_str(&value);
                i = i + 3 + end_rel;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out.push_str(&input[i..]);
    out
}

fn safe_url_placeholders(url: &str) -> String {
    let bytes = url.as_bytes();
    let mut out = String::with_capacity(url.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'{'
            && let Some(end_rel) = url[i + 2..].find('}')
        {
            let name = &url[i + 2..i + 2 + end_rel];
            if is_valid_env_var_name(name) {
                let prev = url[..i].chars().next_back();
                let rest = &url[i + 3 + end_rel..];
                let next = rest.chars().next();
                let replacement = if prev == Some(':')
                    && matches!(next, None | Some('/') | Some('?') | Some('#'))
                {
                    "8080"
                } else {
                    "example.invalid"
                };
                out.push_str(replacement);
                i = i + 3 + end_rel;
                continue;
            }
        }
        let ch = url[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Converts `${ENV_VAR}` syntax to each agent adapter's env indirection convention
/// without ever writing resolved plaintext secrets into config files.
///
/// - `standard_mcp` (Claude Code, Antigravity): `${VAR}` is expanded natively, left unchanged.
/// - `cursor_mcp` / `vscode_mcp` / `windsurf_mcp`: `${env:VAR}` interpolation.
/// - `opencode_mcp`: OpenCode interpolates `{env:VAR}`.
pub fn format_env_refs_for_adapter(input: &str, adapter: &str) -> String {
    let (open, close) = match adapter {
        "opencode_mcp" => ("{env:", "}"),
        "cursor_mcp" | "vscode_mcp" | "windsurf_mcp" => ("${env:", "}"),
        _ => return input.to_string(),
    };
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 2 < bytes.len()
            && bytes[i] == b'$'
            && bytes[i + 1] == b'{'
            && let Some(end_rel) = input[i + 2..].find('}')
        {
            let name = &input[i + 2..i + 2 + end_rel];
            if is_valid_env_var_name(name) {
                out.push_str(open);
                out.push_str(name);
                out.push_str(close);
                i = i + 2 + end_rel + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Validates that an MCP server specification contains no raw plaintext secret/token literals
/// where `${ENV_VAR}` indirection is expected.
pub fn validate_mcp_secrets(mcp_id: &str, spec: &McpServerSpec) -> Result<()> {
    if let Some(url) = &spec.url
        && let Some(reason) = detect_url_embedded_secret(url)
    {
        return Err(SkmError::SecretLiteral {
            artifact_id: mcp_id.to_string(),
            field: "url".into(),
            reason,
        });
    }
    if let Some(env) = &spec.env {
        for (k, v) in env {
            if let Some(reason) = detect_secret_literal(k, v) {
                return Err(SkmError::SecretLiteral {
                    artifact_id: mcp_id.to_string(),
                    field: format!("env.{k}"),
                    reason,
                });
            }
        }
    }
    if let Some(headers) = &spec.headers {
        for (k, v) in headers {
            if let Some(reason) = detect_secret_literal(k, v) {
                return Err(SkmError::SecretLiteral {
                    artifact_id: mcp_id.to_string(),
                    field: format!("headers.{k}"),
                    reason,
                });
            }
        }
    }
    if let Some(args) = &spec.args {
        for (idx, arg) in args.iter().enumerate() {
            if let Some(reason) = detect_raw_secret_in_value(arg) {
                return Err(SkmError::SecretLiteral {
                    artifact_id: mcp_id.to_string(),
                    field: format!("args[{idx}]"),
                    reason,
                });
            }
            let (flag, inline_value) = match arg.split_once('=') {
                Some((flag, value)) => (flag, Some((idx, value))),
                None => (arg.as_str(), None),
            };
            if !is_sensitive_flag(flag) {
                continue;
            }
            let (value_idx, value) = if let Some((vidx, value)) = inline_value {
                (vidx, Some(value))
            } else if let Some(next) = args
                .get(idx + 1)
                .filter(|v| !v.starts_with('-') && !looks_like_non_secret_flag_value(v))
            {
                (idx + 1, Some(next.as_str()))
            } else {
                (idx, None)
            };
            if let Some(value) = value.filter(|v| !v.trim().is_empty())
                && extract_env_var_refs(value).is_empty()
            {
                return Err(SkmError::SecretLiteral {
                    artifact_id: mcp_id.to_string(),
                    field: format!("args[{value_idx}]"),
                    reason: format!(
                        "sensitive argument '{flag}' must reference an environment variable (e.g. \"${{VAR}}\")"
                    ),
                });
            }
        }
    }
    Ok(())
}

fn is_sensitive_flag(raw_flag: &str) -> bool {
    let flag = raw_flag.trim().trim_start_matches('-');
    if flag.is_empty() || flag.contains(char::is_whitespace) {
        return false;
    }
    let normalized = flag.to_ascii_lowercase().replace('_', "-");
    if normalized.starts_with("no-") {
        return false;
    }
    // Flags that point at a file/env/mode/type are not raw secret values themselves.
    const NON_SECRET_SUFFIXES: &[&str] = &[
        "-file", "-path", "-dir", "-env", "-var", "-stdin", "-cmd", "-mode", "-type", "-url-env",
    ];
    if NON_SECRET_SUFFIXES
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
    {
        return false;
    }
    is_sensitive_key(flag)
}

fn looks_like_non_secret_flag_value(value: &str) -> bool {
    let value = value.trim();
    let path_like = value.starts_with('/')
        || value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with('~');
    if path_like && !value.contains('+') && !value.ends_with('=') {
        return true;
    }
    [".js", ".py", ".sh", ".mjs", ".cjs", ".ts"]
        .iter()
        .any(|ext| value.ends_with(ext))
}

/// Formats a stdio MCP command line for display with sensitive flag values and raw secret
/// literals redacted.
pub fn redact_mcp_command_line(command: Option<&str>, args: Option<&[String]>) -> String {
    let mut out: Vec<String> = Vec::new();
    if let Some(cmd) = command {
        let cmd = cmd.trim();
        if !cmd.is_empty() {
            out.push(cmd.to_string());
        }
    }
    let mut redact_next = false;
    for arg in args.into_iter().flatten() {
        if redact_next {
            redact_next = false;
            if !arg.starts_with('-') {
                out.push(redact_arg_value(
                    arg,
                    !looks_like_non_secret_flag_value(arg),
                ));
                continue;
            }
        }
        if let Some((flag, value)) = arg.split_once('=')
            && is_sensitive_flag(flag)
        {
            out.push(format!("{flag}={}", redact_arg_value(value, true)));
            continue;
        }
        if is_sensitive_flag(arg) {
            redact_next = true;
            out.push(arg.clone());
            continue;
        }
        out.push(redact_arg_value(arg, false));
    }
    out.join(" ")
}

fn redact_arg_value(value: &str, sensitive_flag: bool) -> String {
    let has_env_ref = !extract_env_var_refs(value).is_empty();
    if detect_raw_secret_in_value(value).is_some() || (sensitive_flag && !has_env_ref) {
        "<redacted>".to_string()
    } else {
        value.to_string()
    }
}

/// Validates required fields for an MCP server specification.
pub fn validate_mcp_spec(mcp_id: &str, spec: &McpServerSpec) -> Result<()> {
    validate_skill_id(mcp_id)?;
    let transport = spec.transport.unwrap_or(McpTransport::Stdio);
    if let Some(env_file) = &spec.env_file {
        crate::mcp_env::validate_env_file_ref(env_file)?;
        if transport != McpTransport::Stdio {
            return Err(SkmError::InvalidArgument(format!(
                "MCP server '{mcp_id}' sets env_file, but env_file is only supported for stdio servers because HTTP/SSE headers cannot use the `skm mcp exec` launcher"
            )));
        }
    }
    match transport {
        McpTransport::Stdio => {
            if spec
                .command
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
            {
                return Err(SkmError::InvalidArgument(format!(
                    "MCP server '{mcp_id}' with transport 'stdio' requires a non-empty 'command'"
                )));
            }
        }
        McpTransport::Http | McpTransport::Sse => {
            let Some(url) = spec.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) else {
                return Err(SkmError::InvalidArgument(format!(
                    "MCP server '{mcp_id}' with transport '{}' requires a non-empty 'url'",
                    transport.as_str()
                )));
            };
            validate_mcp_secrets(mcp_id, spec)?;
            validate_mcp_url(mcp_id, transport, url)?;
            return Ok(());
        }
    }
    validate_mcp_secrets(mcp_id, spec)?;
    Ok(())
}

/// Validates that a remote MCP endpoint URL is a well-formed http(s) URL with a host.
/// `${VAR}` placeholders are substituted with syntactically valid stand-ins before parsing.
pub fn validate_mcp_url(mcp_id: &str, transport: McpTransport, url: &str) -> Result<()> {
    let trimmed = url.trim();
    let expanded;
    let source = if let Some(rest) = trimmed.strip_prefix("${") {
        let Some(end_rel) = rest.find('}') else {
            return Err(SkmError::InvalidArgument(format!(
                "MCP server '{mcp_id}' URL has an unclosed ${{...}} placeholder"
            )));
        };
        if is_valid_env_var_name(&rest[..end_rel]) {
            expanded = expand_env_refs(trimmed);
            if expanded.trim().starts_with("${") {
                // The whole URL/base comes from an unset env var: defer shape validation
                // until the variable is available in the agent's environment.
                return Ok(());
            }
            expanded.trim()
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let candidate = safe_url_placeholders(source);
    let parsed = reqwest::Url::parse(&candidate).map_err(|e| {
        SkmError::InvalidArgument(format!(
            "MCP server '{mcp_id}' has invalid URL for transport '{}': {e}",
            transport.as_str()
        ))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(SkmError::InvalidArgument(format!(
            "MCP server '{mcp_id}' URL must start with http:// or https:// (got '{}')",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none() {
        return Err(SkmError::InvalidArgument(format!(
            "MCP server '{mcp_id}' URL is missing a host"
        )));
    }
    Ok(())
}

/// Returns a safe display form of a remote MCP URL: only `scheme://host[:port]`.
/// Userinfo, path, query, and fragment are dropped so provider tokens in URLs never leak.
pub fn redact_mcp_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("${") {
        let expanded = expand_env_refs(trimmed);
        if expanded.trim().starts_with("${") {
            return match trimmed.find('}') {
                Some(end) => trimmed[..=end].to_string(),
                None => "<invalid URL>".to_string(),
            };
        }
        return redact_mcp_url_inner(expanded.trim());
    }
    redact_mcp_url_inner(trimmed)
}

fn redact_mcp_url_inner(trimmed: &str) -> String {
    let candidate = safe_url_placeholders(trimmed);
    let Ok(parsed) = reqwest::Url::parse(&candidate) else {
        return "<invalid URL>".to_string();
    };
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    let authority = after_scheme
        .split(['/', '?', '#', '\\'])
        .next()
        .unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    if host_port.is_empty() {
        let host = parsed.host_str().unwrap_or("<host>");
        return match parsed.port() {
            Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
            None => format!("{}://{host}", parsed.scheme()),
        };
    }
    format!("{}://{host_port}", parsed.scheme())
}

/// Whether a stdio MCP spec's command is found on `PATH` (or as a relative path under `base`).
///
/// Returns `None` for non-stdio transports or a missing/blank command.
pub fn mcp_command_on_path(spec: &McpServerSpec) -> Option<bool> {
    mcp_command_on_path_in(spec, None)
}

/// Like [`mcp_command_on_path`], resolving relative `./path` commands against `base`.
pub fn mcp_command_on_path_in(
    spec: &McpServerSpec,
    base: Option<&std::path::Path>,
) -> Option<bool> {
    if spec.transport.unwrap_or(McpTransport::Stdio) != McpTransport::Stdio {
        return None;
    }
    let raw = spec.command.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    let cmd = expand_env_refs(raw);
    if cmd.contains('/') || cmd.contains('\\') {
        let candidate = match (base, std::path::Path::new(&cmd)) {
            (Some(base), relative) if relative.is_relative() => base.join(relative),
            (_, path) => path.to_path_buf(),
        };
        return Some(which::which(candidate).is_ok());
    }
    Some(which::which(&cmd).is_ok())
}

fn detect_url_embedded_secret(url: &str) -> Option<String> {
    let (_, after_scheme) = url.split_once("://")?;
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    let (userinfo, _) = authority.split_once('@')?;
    let (_, pass) = userinfo.split_once(':')?;
    if !pass.is_empty() && extract_env_var_refs(pass).is_empty() {
        return Some("URL contains a hardcoded password in userinfo".into());
    }
    None
}

/// Checks a single command/argument value for high-confidence raw secret literals
/// (tokens, embedded URL credentials, JWTs) without requiring a key context.
pub fn detect_raw_secret_in_value(value: &str) -> Option<String> {
    detect_secret_literal("", value)
}

fn detect_secret_literal(key: &str, value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Check embedded credentials in connection URLs
    if let Some(reason) = detect_url_embedded_secret(trimmed) {
        return Some(reason);
    }

    // 2. Check Authorization Bearer / Basic literal without env indirection
    let lower_val = trimmed.to_ascii_lowercase();
    if extract_env_var_refs(trimmed).is_empty() {
        if lower_val.starts_with("bearer ") {
            return Some("authorization header contains a raw Bearer credential literal".into());
        }
        if lower_val.starts_with("basic ") {
            return Some("authorization header contains a raw Basic credential literal".into());
        }
    }

    // 3. Check known high-confidence token prefixes. Match each prefix only at the start of
    //    a token and require a long, random-looking remainder, so ordinary values such as
    //    "my-task-queue" or "ASIA-EAST1" are not mistaken for credentials.
    if extract_env_var_refs(trimmed).is_empty() {
        for token in trimmed
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .filter(|t| !t.is_empty())
        {
            if let Some(prefix) = match_secret_token(token) {
                return Some(format!(
                    "value appears to contain a raw secret token ('{prefix}...')"
                ));
            }
        }
    }
    // JWT literal (`eyJ... . eyJ... . ...`)
    if trimmed.starts_with("eyJ")
        && trimmed.split('.').count() == 3
        && extract_env_var_refs(trimmed).is_empty()
    {
        return Some("value appears to contain a raw JWT token".into());
    }

    // 4. Sensitive key name must use `${ENV_VAR}` indirection. Key names are compared word by
    //    word (split on `_`, `-`, `.` and camelCase boundaries), so `OAUTH_SCOPES` or `AUTHOR`
    //    do not trip the `AUTH` marker.
    if is_sensitive_key(key) && extract_env_var_refs(trimmed).is_empty() {
        let upper_key = key.to_ascii_uppercase().replace(['-', '.'], "_");
        return Some(format!(
            "sensitive field '{key}' must reference an environment variable (e.g. \"${{{upper_key}}}\")"
        ));
    }

    None
}

/// Returns the matched prefix when `token` looks like a well-known credential format.
fn match_secret_token(token: &str) -> Option<&'static str> {
    // AWS access key IDs: exactly 20 uppercase alphanumerics starting with AKIA/ASIA.
    for prefix in ["AKIA", "ASIA"] {
        if token.len() == 20
            && token.starts_with(prefix)
            && token
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            return Some(prefix);
        }
    }
    const PREFIXES: [&str; 15] = [
        "github_pat_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "sk_live_",
        "sk_test_",
        "sk-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "AIza",
        "glpat-",
        "npm_",
        "pypi-",
    ];
    PREFIXES.into_iter().find(|prefix| {
        token
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.len() >= 16 && rest.chars().any(|c| c.is_ascii_digit()))
    })
}

/// Splits a key name into upper-cased words on `_`, `-`, `.`, whitespace and camelCase boundaries.
fn key_words(key: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in key.chars() {
        if c == '_' || c == '-' || c == '.' || c.is_whitespace() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        cur.push(c.to_ascii_uppercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

fn is_sensitive_key(key: &str) -> bool {
    const SINGLE: [&str; 15] = [
        "SECRET",
        "SECRETS",
        "TOKEN",
        "TOKENS",
        "PASSWORD",
        "PASSWORDS",
        "PASSWD",
        "APIKEY",
        "CREDENTIAL",
        "CREDENTIALS",
        "AUTH",
        "AUTHORIZATION",
        "DSN",
        "COOKIE",
        "COOKIES",
    ];
    const PAIRS: [(&str, &str); 5] = [
        ("API", "KEY"),
        ("PRIVATE", "KEY"),
        ("DATABASE", "URL"),
        ("DB", "URL"),
        ("CONNECTION", "STRING"),
    ];
    let words = key_words(key);
    words.iter().any(|w| SINGLE.contains(&w.as_str()))
        || words
            .windows(2)
            .any(|pair| PAIRS.iter().any(|(a, b)| pair[0] == *a && pair[1] == *b))
}

/// Lists all `${ENV_VAR}` references declared across an MCP server spec.
pub fn collect_mcp_env_refs(spec: &McpServerSpec) -> Vec<String> {
    let mut vars = BTreeSet::new();
    if let Some(url) = &spec.url {
        for v in extract_env_var_refs(url) {
            vars.insert(v);
        }
    }
    if let Some(env) = &spec.env {
        for val in env.values() {
            for v in extract_env_var_refs(val) {
                vars.insert(v);
            }
        }
    }
    if let Some(headers) = &spec.headers {
        for val in headers.values() {
            for v in extract_env_var_refs(val) {
                vars.insert(v);
            }
        }
    }
    vars.into_iter().collect()
}

/// Returns the spec to render into agent configs. Servers with an `env_file` launch through
/// `skm mcp exec <id>` so the dotenv values are loaded only into the server child process.
pub fn mcp_render_spec(mcp_id: &str, spec: &McpServerSpec, scope: LedgerScope) -> McpServerSpec {
    if spec.env_file.is_none() {
        return spec.clone();
    }
    let mut rendered = spec.clone();
    rendered.command = Some("skm".to_string());
    let mut args = vec!["mcp".to_string(), "exec".to_string(), mcp_id.to_string()];
    if scope == LedgerScope::Global {
        args.push("--global".to_string());
    }
    rendered.args = Some(args);
    rendered.env = None;
    rendered
}

/// Projects a unified `McpServerSpec` into the JSON payload expected by the given agent adapter.
pub fn render_mcp_entry(spec: &McpServerSpec, adapter: &str) -> Result<JsonValue> {
    let transport = spec.transport.unwrap_or(McpTransport::Stdio);
    let mut obj = Map::new();

    match adapter {
        "opencode_mcp" => match transport {
            McpTransport::Stdio => {
                obj.insert("type".into(), JsonValue::String("local".into()));
                let mut cmd_vec = Vec::new();
                if let Some(cmd) = &spec.command {
                    cmd_vec.push(JsonValue::String(cmd.clone()));
                }
                if let Some(args) = &spec.args {
                    for a in args {
                        cmd_vec.push(JsonValue::String(a.clone()));
                    }
                }
                obj.insert("command".into(), JsonValue::Array(cmd_vec));
                if let Some(env) = &spec.env
                    && !env.is_empty()
                {
                    let mut env_map = Map::new();
                    for (k, v) in env {
                        env_map.insert(
                            k.clone(),
                            JsonValue::String(format_env_refs_for_adapter(v, adapter)),
                        );
                    }
                    obj.insert("environment".into(), JsonValue::Object(env_map));
                }
                obj.insert("enabled".into(), JsonValue::Bool(true));
            }
            McpTransport::Http | McpTransport::Sse => {
                obj.insert("type".into(), JsonValue::String("remote".into()));
                if let Some(url) = &spec.url {
                    obj.insert(
                        "url".into(),
                        JsonValue::String(format_env_refs_for_adapter(url, adapter)),
                    );
                }
                if let Some(headers) = &spec.headers
                    && !headers.is_empty()
                {
                    let mut hmap = Map::new();
                    for (k, v) in headers {
                        hmap.insert(
                            k.clone(),
                            JsonValue::String(format_env_refs_for_adapter(v, adapter)),
                        );
                    }
                    obj.insert("headers".into(), JsonValue::Object(hmap));
                }
                obj.insert("enabled".into(), JsonValue::Bool(true));
            }
        },
        "codex_toml_mcp" => render_codex_entry(spec, transport, &mut obj)?,
        // Grok Build `config.toml` and Zed `settings.json`: standard field names, no `type`.
        // Grok expands `${VAR}` itself; Zed receives the same `${VAR}` references.
        "grok_toml_mcp" | "zed_mcp" => render_plain_entry(spec, transport, &mut obj, adapter),
        // Windsurf `mcp_config.json` uses `${env:VAR}` interpolation and `serverUrl` for
        // remote servers.
        "windsurf_mcp" => render_windsurf_entry(spec, transport, &mut obj, adapter),
        "copilot_mcp" => render_typed_entry(spec, transport, &mut obj, adapter, "local"),
        "vscode_mcp" => render_typed_entry(spec, transport, &mut obj, adapter, "stdio"),
        // Default: `standard_mcp` (Claude Code, Antigravity, custom JSON agents) and
        // `cursor_mcp` (same schema; env references rewritten to `${env:VAR}`).
        _ => {
            let fmt = |v: &str| JsonValue::String(format_env_refs_for_adapter(v, adapter));
            let fmt_map = |m: &BTreeMap<String, String>| {
                JsonValue::Object(m.iter().map(|(k, v)| (k.clone(), fmt(v))).collect())
            };
            match transport {
                McpTransport::Stdio => {
                    if let Some(cmd) = &spec.command {
                        obj.insert("command".into(), fmt(cmd));
                    }
                    if let Some(args) = &spec.args
                        && !args.is_empty()
                    {
                        obj.insert(
                            "args".into(),
                            JsonValue::Array(args.iter().map(|a| fmt(a)).collect()),
                        );
                    }
                    if let Some(env) = &spec.env
                        && !env.is_empty()
                    {
                        obj.insert("env".into(), fmt_map(env));
                    }
                }
                McpTransport::Http | McpTransport::Sse => {
                    obj.insert(
                        "type".into(),
                        JsonValue::String(transport.as_str().to_string()),
                    );
                    if let Some(url) = &spec.url {
                        obj.insert("url".into(), fmt(url));
                    }
                    if let Some(headers) = &spec.headers
                        && !headers.is_empty()
                    {
                        obj.insert("headers".into(), fmt_map(headers));
                    }
                    if let Some(env) = &spec.env
                        && !env.is_empty()
                    {
                        obj.insert("env".into(), fmt_map(env));
                    }
                }
            }
        }
    }

    Ok(JsonValue::Object(obj))
}

/// Renders a standard command/args/env/url/headers entry without a `type` field.
/// Used by agents whose TOML/JSON schema omits transport type keys.
fn render_plain_entry(
    spec: &McpServerSpec,
    transport: McpTransport,
    obj: &mut Map<String, JsonValue>,
    adapter: &str,
) {
    let fmt = |v: &str| JsonValue::String(format_env_refs_for_adapter(v, adapter));
    let fmt_map = |m: &BTreeMap<String, String>| {
        JsonValue::Object(m.iter().map(|(k, v)| (k.clone(), fmt(v))).collect())
    };
    match transport {
        McpTransport::Stdio => {
            if let Some(cmd) = &spec.command {
                obj.insert("command".into(), fmt(cmd));
            }
            if let Some(args) = &spec.args
                && !args.is_empty()
            {
                obj.insert(
                    "args".into(),
                    JsonValue::Array(args.iter().map(|a| fmt(a)).collect()),
                );
            }
            if let Some(env) = &spec.env
                && !env.is_empty()
            {
                obj.insert("env".into(), fmt_map(env));
            }
        }
        McpTransport::Http | McpTransport::Sse => {
            if let Some(url) = &spec.url {
                obj.insert("url".into(), fmt(url));
            }
            if let Some(headers) = &spec.headers
                && !headers.is_empty()
            {
                obj.insert("headers".into(), fmt_map(headers));
            }
            if let Some(env) = &spec.env
                && !env.is_empty()
            {
                obj.insert("env".into(), fmt_map(env));
            }
        }
    }
}

fn render_windsurf_entry(
    spec: &McpServerSpec,
    transport: McpTransport,
    obj: &mut Map<String, JsonValue>,
    adapter: &str,
) {
    render_plain_entry(spec, transport, obj, adapter);
    if matches!(transport, McpTransport::Http | McpTransport::Sse)
        && let Some(url) = obj.remove("url")
    {
        obj.insert("serverUrl".into(), url);
    }
}

/// Renders a standard entry with an explicit `type` field (`local`/`http` for Copilot CLI,
/// `stdio`/`http`/`sse` for VS Code `.vscode/mcp.json`).
fn render_typed_entry(
    spec: &McpServerSpec,
    transport: McpTransport,
    obj: &mut Map<String, JsonValue>,
    adapter: &str,
    stdio_type: &str,
) {
    let fmt = |v: &str| JsonValue::String(format_env_refs_for_adapter(v, adapter));
    let fmt_map = |m: &BTreeMap<String, String>| {
        JsonValue::Object(m.iter().map(|(k, v)| (k.clone(), fmt(v))).collect())
    };
    match transport {
        McpTransport::Stdio => {
            obj.insert("type".into(), JsonValue::String(stdio_type.into()));
            if let Some(cmd) = &spec.command {
                obj.insert("command".into(), fmt(cmd));
            }
            if let Some(args) = &spec.args
                && !args.is_empty()
            {
                obj.insert(
                    "args".into(),
                    JsonValue::Array(args.iter().map(|a| fmt(a)).collect()),
                );
            }
            if let Some(env) = &spec.env
                && !env.is_empty()
            {
                obj.insert("env".into(), fmt_map(env));
            }
        }
        McpTransport::Http | McpTransport::Sse => {
            obj.insert(
                "type".into(),
                JsonValue::String(transport.as_str().to_string()),
            );
            if let Some(url) = &spec.url {
                obj.insert("url".into(), fmt(url));
            }
            if let Some(headers) = &spec.headers
                && !headers.is_empty()
            {
                obj.insert("headers".into(), fmt_map(headers));
            }
            if let Some(env) = &spec.env
                && !env.is_empty()
            {
                obj.insert("env".into(), fmt_map(env));
            }
        }
    }
}

/// Returns `Some(NAME)` when `value` is exactly one `${NAME}` reference.
fn whole_env_ref(value: &str) -> Option<String> {
    let inner = value.trim().strip_prefix("${")?.strip_suffix('}')?;
    is_valid_env_var_name(inner).then(|| inner.to_string())
}

/// Codex `config.toml` does not interpolate `${VAR}` inside values. Env indirection is
/// expressed with dedicated keys instead:
/// - stdio: `env_vars = ["NAME"]` forwards `NAME` from Codex's environment unchanged;
/// - http: `env_http_headers = { Header = "NAME" }` and `bearer_token_env_var = "NAME"`.
///
/// Values that cannot be expressed that way are rejected rather than written as literal
/// `${VAR}` text that the server would receive verbatim.
fn render_codex_entry(
    spec: &McpServerSpec,
    transport: McpTransport,
    obj: &mut Map<String, JsonValue>,
) -> Result<()> {
    let unsupported = |field: &str, hint: &str| {
        SkmError::InvalidArgument(format!(
            "Codex does not expand ${{VAR}} references in '{field}'; {hint}"
        ))
    };
    match transport {
        McpTransport::Stdio => {
            if let Some(cmd) = &spec.command {
                if !extract_env_var_refs(cmd).is_empty() {
                    return Err(unsupported("command", "use a literal command"));
                }
                obj.insert("command".into(), JsonValue::String(cmd.clone()));
            }
            if let Some(args) = &spec.args
                && !args.is_empty()
            {
                if args.iter().any(|a| !extract_env_var_refs(a).is_empty()) {
                    return Err(unsupported(
                        "args",
                        "pass the value through 'env' instead and let the server read it",
                    ));
                }
                obj.insert(
                    "args".into(),
                    JsonValue::Array(args.iter().cloned().map(JsonValue::String).collect()),
                );
            }
            if let Some(env) = &spec.env
                && !env.is_empty()
            {
                let mut env_map = Map::new();
                let mut forwarded = Vec::new();
                for (k, v) in env {
                    if extract_env_var_refs(v).is_empty() {
                        env_map.insert(k.clone(), JsonValue::String(v.clone()));
                    } else if whole_env_ref(v).as_deref() == Some(k.as_str()) {
                        forwarded.push(JsonValue::String(k.clone()));
                    } else {
                        return Err(unsupported(
                            &format!("env.{k}"),
                            &format!(
                                "Codex can only forward a variable under its own name, e.g. {k} = '${{{k}}}'"
                            ),
                        ));
                    }
                }
                if !env_map.is_empty() {
                    obj.insert("env".into(), JsonValue::Object(env_map));
                }
                if !forwarded.is_empty() {
                    obj.insert("env_vars".into(), JsonValue::Array(forwarded));
                }
            }
        }
        McpTransport::Http | McpTransport::Sse => {
            if let Some(url) = &spec.url {
                if !extract_env_var_refs(url).is_empty() {
                    return Err(unsupported(
                        "url",
                        "use a literal URL and move secrets to headers",
                    ));
                }
                obj.insert("url".into(), JsonValue::String(url.clone()));
            }
            if let Some(headers) = &spec.headers
                && !headers.is_empty()
            {
                let mut literal = Map::new();
                let mut from_env = Map::new();
                for (k, v) in headers {
                    if extract_env_var_refs(v).is_empty() {
                        literal.insert(k.clone(), JsonValue::String(v.clone()));
                    } else if let Some(name) = whole_env_ref(v) {
                        from_env.insert(k.clone(), JsonValue::String(name));
                    } else if let Some(name) = k
                        .eq_ignore_ascii_case("authorization")
                        .then(|| v.trim())
                        .and_then(|t| {
                            t.strip_prefix("Bearer ")
                                .or_else(|| t.strip_prefix("bearer "))
                        })
                        .and_then(whole_env_ref)
                    {
                        obj.insert("bearer_token_env_var".into(), JsonValue::String(name));
                    } else {
                        return Err(unsupported(
                            &format!("headers.{k}"),
                            "use either a whole \"${VAR}\" value or \"Bearer ${VAR}\" for Authorization",
                        ));
                    }
                }
                if !literal.is_empty() {
                    obj.insert("http_headers".into(), JsonValue::Object(literal));
                }
                if !from_env.is_empty() {
                    obj.insert("env_http_headers".into(), JsonValue::Object(from_env));
                }
            }
        }
    }
    Ok(())
}

fn canonical_json_string(val: &JsonValue) -> String {
    match val {
        JsonValue::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(*key).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json_string(&map[*key]));
            }
            out.push('}');
            out
        }
        JsonValue::Array(items) => {
            let mut out = String::from("[");
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json_string(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Hashes a JSON value independent of object key insertion order.
pub fn hash_json_value(val: &JsonValue) -> String {
    let canonical = canonical_json_string(val);
    format!("blake3:{}", blake3::hash(canonical.as_bytes()).to_hex())
}

struct DesiredMcpBucket {
    artifact_id: String,
    agent_ids: Vec<String>,
    format: ConfigFormat,
    rendered: JsonValue,
    content_hash: String,
}

struct FilePatchAccumulator {
    format: ConfigFormat,
    artifact_ids: BTreeSet<String>,
    agent_ids: BTreeSet<String>,
    patch_ops: Vec<PatchOp>,
    managed_entries: Vec<ManagedConfigRecord>,
}

impl ArtifactAdapter for McpAdapter {
    fn kind(&self) -> ArtifactKind {
        ArtifactKind::Mcp
    }

    fn plan(
        &self,
        desired: &ResolvedManifest,
        agents: &[ResolvedAgent],
        ledger: &OwnershipLedger,
        ctx: &PlanContext,
    ) -> Result<Vec<SyncOp>> {
        let all_sync_agents: Vec<&ResolvedAgent> = agents
            .iter()
            .filter(|a| a.state.included_in_sync())
            .collect();

        let mut ops = Vec::new();
        let mut desired_buckets: BTreeMap<(PathBuf, String), DesiredMcpBucket> = BTreeMap::new();
        // Servers skipped because their spec is invalid. Their existing managed keys are left
        // alone (not removed) so a bad edit never tears down a working server.
        let mut skipped_ids: BTreeSet<String> = BTreeSet::new();
        let mut skipped_targets: BTreeSet<(PathBuf, String)> = BTreeSet::new();

        for (mcp_id, entry) in &desired.mcp {
            if let Err(err) = validate_mcp_spec(mcp_id, &entry.spec) {
                // One invalid server must not fail the whole sync (skills and other servers
                // still deploy); report it as a per-server conflict instead.
                let mut targets: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
                for agent in all_sync_agents
                    .iter()
                    .filter(|a| entry.agents.matches(a.id()))
                {
                    if let Some(t) = agent.target_mcp_file(ctx.scope, ctx.workspace_root.as_deref())
                    {
                        targets.entry(t).or_default().push(agent.id().to_string());
                    }
                }
                if targets.is_empty() {
                    targets.insert(PathBuf::from(format!("mcp:{mcp_id}")), Vec::new());
                }
                for (target, agent_ids) in targets {
                    ops.push(SyncOp::SkipConflict {
                        artifact_id: mcp_id.clone(),
                        agent_ids,
                        target,
                        reason: ConflictReason::InvalidMcpServer {
                            message: err.to_string(),
                        },
                    });
                }
                skipped_ids.insert(mcp_id.clone());
                continue;
            }
            let render_spec = mcp_render_spec(mcp_id, &entry.spec, ctx.scope);

            for agent in &all_sync_agents {
                if !entry.agents.matches(agent.id()) {
                    continue;
                }
                let Some(target_file) =
                    agent.target_mcp_file(ctx.scope, ctx.workspace_root.as_deref())
                else {
                    if matches!(&entry.agents, AgentSelection::Only(_)) {
                        ops.push(SyncOp::Notice {
                            artifact_kind: ArtifactKind::Mcp,
                            artifact_id: mcp_id.clone(),
                            agent_id: agent.id().to_string(),
                            code: "unsupported_mcp".into(),
                            message: format!(
                                "agent '{}' does not declare MCP config support in its descriptor",
                                agent.id()
                            ),
                        });
                    }
                    continue;
                };
                let format = agent
                    .mcp_format_for_scope(ctx.scope)
                    .unwrap_or(ConfigFormat::Json);
                let root_key = agent
                    .mcp_root_key_for_scope(ctx.scope)
                    .unwrap_or("mcpServers");
                let adapter_name = agent
                    .mcp_adapter_name_for_scope(ctx.scope)
                    .unwrap_or("standard_mcp");
                let managed_key = encode_key_path(&[root_key, mcp_id]);
                let rendered = match render_mcp_entry(&render_spec, adapter_name) {
                    Ok(r) => r,
                    Err(err) => {
                        ops.push(SyncOp::SkipConflict {
                            artifact_id: mcp_id.clone(),
                            agent_ids: vec![agent.id().to_string()],
                            target: target_file.clone(),
                            reason: ConflictReason::InvalidMcpServer {
                                message: err.to_string(),
                            },
                        });
                        skipped_targets.insert((target_file, mcp_id.clone()));
                        continue;
                    }
                };
                let content_hash = hash_json_value(&rendered);

                desired_buckets
                    .entry((target_file, managed_key.clone()))
                    .and_modify(|b| {
                        if !b.agent_ids.iter().any(|id| id == agent.id()) {
                            b.agent_ids.push(agent.id().to_string());
                        }
                    })
                    .or_insert_with(|| DesiredMcpBucket {
                        artifact_id: mcp_id.clone(),
                        agent_ids: vec![agent.id().to_string()],
                        format,
                        rendered,
                        content_hash,
                    });
            }
        }

        let mut file_patches: BTreeMap<PathBuf, FilePatchAccumulator> = BTreeMap::new();

        // 1. Plan inserts / updates / adoptions / conflicts for desired MCP entries
        for ((target_file, managed_key), bucket) in desired_buckets.iter_mut() {
            bucket.agent_ids.sort();
            let ledger_entry = ledger.find_by_target_and_key(target_file, managed_key);
            if let Some(filter) = &ctx.agent_filter {
                let touches_desired = bucket
                    .agent_ids
                    .iter()
                    .any(|id| filter.iter().any(|f| f == id));
                let touches_existing = ledger_entry
                    .is_some_and(|e| e.agent_ids.iter().any(|id| filter.iter().any(|f| f == id)));
                if !touches_desired && !touches_existing {
                    continue;
                }
            }

            let on_disk_val = read_config_key(target_file, bucket.format, managed_key)?;
            let resolution = ctx.resolution_for_entry(target_file, managed_key);
            let resolution_forces = matches!(
                resolution,
                Some(ConflictResolution::Adopt | ConflictResolution::Replace)
            );

            let rendered_str = serde_json::to_string(&bucket.rendered).unwrap_or_default();

            match ledger_entry {
                None => {
                    if let Some(disk_val) = on_disk_val {
                        let disk_matches = disk_val == bucket.rendered;
                        if resolution == Some(ConflictResolution::Skip) {
                            ops.push(SyncOp::SkipConflict {
                                artifact_id: bucket.artifact_id.clone(),
                                agent_ids: bucket.agent_ids.clone(),
                                target: target_file.clone(),
                                reason: ConflictReason::UnmanagedConfigKey {
                                    key: managed_key.clone(),
                                },
                            });
                            continue;
                        }
                        if !(ctx.adopt || ctx.force || resolution_forces) {
                            ops.push(SyncOp::SkipConflict {
                                artifact_id: bucket.artifact_id.clone(),
                                agent_ids: bucket.agent_ids.clone(),
                                target: target_file.clone(),
                                reason: ConflictReason::UnmanagedConfigKey {
                                    key: managed_key.clone(),
                                },
                            });
                            continue;
                        }
                        let acc = file_patches.entry(target_file.clone()).or_insert_with(|| {
                            FilePatchAccumulator {
                                format: bucket.format,
                                artifact_ids: BTreeSet::new(),
                                agent_ids: BTreeSet::new(),
                                patch_ops: Vec::new(),
                                managed_entries: Vec::new(),
                            }
                        });
                        acc.artifact_ids.insert(bucket.artifact_id.clone());
                        for a in &bucket.agent_ids {
                            acc.agent_ids.insert(a.clone());
                        }
                        if !disk_matches {
                            acc.patch_ops.push(PatchOp::SetKey {
                                key: managed_key.clone(),
                                value_json: rendered_str.clone(),
                            });
                        }
                        acc.managed_entries.push(ManagedConfigRecord {
                            artifact_id: bucket.artifact_id.clone(),
                            agent_ids: bucket.agent_ids.clone(),
                            managed_key: managed_key.clone(),
                            content_hash: bucket.content_hash.clone(),
                            managed_value_json: Some(rendered_str),
                            remove: false,
                        });
                    } else {
                        let acc = file_patches.entry(target_file.clone()).or_insert_with(|| {
                            FilePatchAccumulator {
                                format: bucket.format,
                                artifact_ids: BTreeSet::new(),
                                agent_ids: BTreeSet::new(),
                                patch_ops: Vec::new(),
                                managed_entries: Vec::new(),
                            }
                        });
                        acc.artifact_ids.insert(bucket.artifact_id.clone());
                        for a in &bucket.agent_ids {
                            acc.agent_ids.insert(a.clone());
                        }
                        acc.patch_ops.push(PatchOp::SetKey {
                            key: managed_key.clone(),
                            value_json: rendered_str.clone(),
                        });
                        acc.managed_entries.push(ManagedConfigRecord {
                            artifact_id: bucket.artifact_id.clone(),
                            agent_ids: bucket.agent_ids.clone(),
                            managed_key: managed_key.clone(),
                            content_hash: bucket.content_hash.clone(),
                            managed_value_json: Some(rendered_str),
                            remove: false,
                        });
                    }
                }
                Some(existing) => {
                    let needs_patch = match on_disk_val {
                        None => true,
                        Some(disk_val) => {
                            let disk_hash = hash_json_value(&disk_val);
                            if disk_hash != existing.content_hash {
                                let force_this = resolution != Some(ConflictResolution::Skip)
                                    && (ctx.force || resolution_forces);
                                if !force_this {
                                    ops.push(SyncOp::SkipConflict {
                                        artifact_id: bucket.artifact_id.clone(),
                                        agent_ids: bucket.agent_ids.clone(),
                                        target: target_file.clone(),
                                        reason: ConflictReason::ConfigKeyDrift {
                                            key: managed_key.clone(),
                                        },
                                    });
                                    continue;
                                }
                                true
                            } else {
                                existing.content_hash != bucket.content_hash
                                    || existing.agent_ids != bucket.agent_ids
                            }
                        }
                    };

                    if needs_patch {
                        let acc = file_patches.entry(target_file.clone()).or_insert_with(|| {
                            FilePatchAccumulator {
                                format: bucket.format,
                                artifact_ids: BTreeSet::new(),
                                agent_ids: BTreeSet::new(),
                                patch_ops: Vec::new(),
                                managed_entries: Vec::new(),
                            }
                        });
                        acc.artifact_ids.insert(bucket.artifact_id.clone());
                        for a in &bucket.agent_ids {
                            acc.agent_ids.insert(a.clone());
                        }
                        acc.patch_ops.push(PatchOp::SetKey {
                            key: managed_key.clone(),
                            value_json: rendered_str.clone(),
                        });
                        acc.managed_entries.push(ManagedConfigRecord {
                            artifact_id: bucket.artifact_id.clone(),
                            agent_ids: bucket.agent_ids.clone(),
                            managed_key: managed_key.clone(),
                            content_hash: bucket.content_hash.clone(),
                            managed_value_json: Some(rendered_str),
                            remove: false,
                        });
                    }
                }
            }
        }

        // 2. Plan key-level removals for previously managed MCP entries no longer desired
        for entry in
            ledger.entries_for_scope(ctx.scope, ctx.workspace_root.as_deref(), ArtifactKind::Mcp)
        {
            let Some(managed_key) = entry.managed_key.as_ref() else {
                continue;
            };
            if let Some(filter) = &ctx.agent_filter {
                let all_in_filter = entry
                    .agent_ids
                    .iter()
                    .all(|id| filter.iter().any(|f| f == id));
                if !all_in_filter {
                    continue;
                }
            }
            let key_pair = (entry.target_path.clone(), managed_key.clone());
            if desired_buckets.contains_key(&key_pair)
                || skipped_ids.contains(&entry.artifact_id)
                || skipped_targets.contains(&(entry.target_path.clone(), entry.artifact_id.clone()))
            {
                continue;
            }

            let format = infer_format_for_entry(entry, agents);
            let resolution = ctx.resolution_for_entry(&entry.target_path, managed_key);
            let resolution_forces = matches!(
                resolution,
                Some(ConflictResolution::Adopt | ConflictResolution::Replace)
            );
            let drifted = read_config_key(&entry.target_path, format, managed_key)
                .ok()
                .flatten()
                .is_some_and(|v| hash_json_value(&v) != entry.content_hash);
            if drifted
                && (resolution == Some(ConflictResolution::Skip)
                    || !(ctx.force || resolution_forces))
            {
                ops.push(SyncOp::SkipConflict {
                    artifact_id: entry.artifact_id.clone(),
                    agent_ids: entry.agent_ids.clone(),
                    target: entry.target_path.clone(),
                    reason: ConflictReason::ConfigKeyDrift {
                        key: managed_key.clone(),
                    },
                });
                continue;
            }

            let acc = file_patches
                .entry(entry.target_path.clone())
                .or_insert_with(|| FilePatchAccumulator {
                    format,
                    artifact_ids: BTreeSet::new(),
                    agent_ids: BTreeSet::new(),
                    patch_ops: Vec::new(),
                    managed_entries: Vec::new(),
                });
            acc.artifact_ids.insert(entry.artifact_id.clone());
            for a in &entry.agent_ids {
                acc.agent_ids.insert(a.clone());
            }
            acc.patch_ops.push(PatchOp::RemoveKey {
                key: managed_key.clone(),
            });
            acc.managed_entries.push(ManagedConfigRecord {
                artifact_id: entry.artifact_id.clone(),
                agent_ids: entry.agent_ids.clone(),
                managed_key: managed_key.clone(),
                content_hash: entry.content_hash.clone(),
                managed_value_json: entry.managed_value_json.clone(),
                remove: true,
            });
        }

        // 3. Compute lossless FileDiff for each target config file
        for (target_file, acc) in file_patches {
            let patcher = patcher_for_format(acc.format);
            let diff = patcher.plan_patch(&target_file, &acc.patch_ops)?;
            ops.push(SyncOp::PatchConfig {
                artifact_kind: ArtifactKind::Mcp,
                artifact_ids: acc.artifact_ids.into_iter().collect(),
                agent_ids: acc.agent_ids.into_iter().collect(),
                target: target_file,
                format: acc.format,
                patch_ops: acc.patch_ops,
                diff,
                managed_entries: acc.managed_entries,
            });
        }

        Ok(ops)
    }
}

fn infer_format_for_entry(
    entry: &crate::ledger::LedgerEntry,
    agents: &[ResolvedAgent],
) -> ConfigFormat {
    for aid in &entry.agent_ids {
        if let Some(agent) = agents.iter().find(|a| a.id() == aid)
            && let Some(fmt) = agent.mcp_format_for_scope(entry.scope)
        {
            return fmt;
        }
    }
    match entry.target_path.extension().and_then(|e| e.to_str()) {
        Some("toml") => ConfigFormat::Toml,
        Some("jsonc") => ConfigFormat::Jsonc,
        _ => ConfigFormat::Json,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_hygiene_allows_env_indirection_and_blocks_raw_secrets() {
        let mut ok_env = BTreeMap::new();
        ok_env.insert("DATABASE_URL".into(), "${TEAM_DB_URL}".into());
        ok_env.insert("NODE_ENV".into(), "production".into());
        let ok_spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("npx".into()),
            args: Some(vec![
                "-y".into(),
                "@modelcontextprotocol/server-postgres".into(),
            ]),
            env: Some(ok_env),
            ..Default::default()
        };
        assert!(validate_mcp_spec("postgres", &ok_spec).is_ok());

        // Raw DATABASE_URL literal must fail
        let mut bad_env = BTreeMap::new();
        bad_env.insert(
            "DATABASE_URL".into(),
            "postgres://admin:supersecret@db.internal:5432/app".into(),
        );
        let bad_spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("npx".into()),
            env: Some(bad_env),
            ..Default::default()
        };
        assert!(matches!(
            validate_mcp_spec("postgres", &bad_spec),
            Err(SkmError::SecretLiteral { .. })
        ));

        // Raw GitHub token under innocuous key name must fail
        let mut bad_token = BTreeMap::new();
        bad_token.insert("MY_VAR".into(), "ghp_1234567890abcdef".into());
        let bad_tok_spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("npx".into()),
            env: Some(bad_token),
            ..Default::default()
        };
        assert!(matches!(
            validate_mcp_spec("github", &bad_tok_spec),
            Err(SkmError::SecretLiteral { .. })
        ));

        // Bearer header with ${ENV_VAR} is allowed; raw Bearer token is blocked
        let mut ok_hdr = BTreeMap::new();
        ok_hdr.insert("Authorization".into(), "Bearer ${API_TOKEN}".into());
        let ok_http = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://mcp.example.com".into()),
            headers: Some(ok_hdr),
            ..Default::default()
        };
        assert!(validate_mcp_spec("remote", &ok_http).is_ok());

        let mut bad_hdr = BTreeMap::new();
        bad_hdr.insert("Authorization".into(), "Bearer sk-live-secret123".into());
        let bad_http = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://mcp.example.com".into()),
            headers: Some(bad_hdr),
            ..Default::default()
        };
        assert!(matches!(
            validate_mcp_spec("remote", &bad_http),
            Err(SkmError::SecretLiteral { .. })
        ));

        // Raw secret tokens and sensitive flags in stdio args must be rejected.
        let raw_arg_spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("my-server".into()),
            args: Some(vec!["--flag".into(), "ghp_1234567890abcdef".into()]),
            ..Default::default()
        };
        assert!(matches!(
            validate_mcp_spec("svc", &raw_arg_spec),
            Err(SkmError::SecretLiteral { .. })
        ));
        let flag_arg_spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("my-server".into()),
            args: Some(vec!["--api-key".into(), "plain-secret".into()]),
            ..Default::default()
        };
        assert!(matches!(
            validate_mcp_spec("svc", &flag_arg_spec),
            Err(SkmError::SecretLiteral { .. })
        ));
        let inline_flag_spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("my-server".into()),
            args: Some(vec!["--token=plain-secret".into()]),
            ..Default::default()
        };
        assert!(matches!(
            validate_mcp_spec("svc", &inline_flag_spec),
            Err(SkmError::SecretLiteral { .. })
        ));
        let env_ref_arg_spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("my-server".into()),
            args: Some(vec!["--api-key".into(), "${MY_API_KEY}".into()]),
            ..Default::default()
        };
        assert!(validate_mcp_spec("svc", &env_ref_arg_spec).is_ok());
        for safe_args in [
            vec!["--token-file", "/etc/creds/token"],
            vec!["--password-file", "./secret.txt"],
            vec!["--credentials-path", "~/.config/creds"],
            vec!["--github-token-env", "GITHUB_TOKEN"],
            vec!["--auth-mode", "oauth"],
            vec!["--password-stdin", "server.js"],
            vec!["--no-auth"],
        ] {
            let spec = McpServerSpec {
                transport: Some(McpTransport::Stdio),
                command: Some("my-server".into()),
                args: Some(safe_args.iter().map(|s| s.to_string()).collect()),
                ..Default::default()
            };
            assert!(
                validate_mcp_spec("svc", &spec).is_ok(),
                "safe flags rejected: {safe_args:?}"
            );
        }
        let base64_secret = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("my-server".into()),
            args: Some(vec!["--api-key".into(), "/AbC+x9==".into()]),
            ..Default::default()
        };
        assert!(matches!(
            validate_mcp_spec("svc", &base64_secret),
            Err(SkmError::SecretLiteral { .. })
        ));
        let base64_redacted = redact_mcp_command_line(
            Some("my-server"),
            Some(&["--api-key".into(), "/AbC+x9==".into()]),
        );
        assert!(!base64_redacted.contains("/AbC+x9=="), "{base64_redacted}");
        let redacted = redact_mcp_command_line(
            Some("my-server"),
            Some(&[
                "--api-key".into(),
                "plain-secret".into(),
                "ghp_1234567890abcdef".into(),
                "--headers".into(),
                "${SAFE}".into(),
            ]),
        );
        assert!(!redacted.contains("plain-secret"), "{redacted}");
        assert!(!redacted.contains("ghp_1234567890abcdef"), "{redacted}");
        assert!(redacted.contains("<redacted>"), "{redacted}");
        assert!(redacted.contains("${SAFE}"), "{redacted}");
    }

    #[test]
    fn opencode_mcp_translates_env_var_syntax() {
        let mut env = BTreeMap::new();
        env.insert("DATABASE_URL".into(), "${TEAM_DB_URL}".into());
        let spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("npx".into()),
            args: Some(vec!["-y".into(), "server".into()]),
            env: Some(env),
            ..Default::default()
        };
        let rendered = render_mcp_entry(&spec, "opencode_mcp").unwrap();
        assert_eq!(rendered["type"], "local");
        assert_eq!(rendered["command"][0], "npx");
        assert_eq!(rendered["command"][1], "-y");
        assert_eq!(rendered["environment"]["DATABASE_URL"], "{env:TEAM_DB_URL}");
    }

    fn stdio_with_env(pairs: &[(&str, &str)]) -> McpServerSpec {
        McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("npx".into()),
            env: Some(
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn secret_hygiene_does_not_flag_ordinary_values_or_keys() {
        let ok = stdio_with_env(&[
            ("QUEUE", "my-task-queue"),
            ("REGION", "ASIA-EAST1"),
            ("PACKAGE", "npm_config_cache"),
            ("TASK", "risk-assessment"),
            ("OAUTH_SCOPES", "read write"),
            ("AUTHOR", "jane"),
            ("TOKENIZER_PATH", "/models/tok.json"),
        ]);
        assert!(
            validate_mcp_spec("srv", &ok).is_ok(),
            "{:?}",
            validate_mcp_spec("srv", &ok)
        );

        for (k, v) in [
            ("MY_VAR", "ghp_1234567890abcdef1234"),
            ("OPENAI", "sk-proj-abc123def456ghi789jkl"),
            ("AWS", "AKIAIOSFODNN7EXAMPLE"),
            ("GITHUB_TOKEN", "anything"),
            ("x-api-key", "literal"),
            ("Authorization", "Token abc"),
            ("clientSecret", "abc"),
        ] {
            let bad = stdio_with_env(&[(k, v)]);
            assert!(
                matches!(
                    validate_mcp_spec("srv", &bad),
                    Err(SkmError::SecretLiteral { .. })
                ),
                "{k}={v} should be rejected"
            );
        }
    }

    #[test]
    fn cursor_mcp_uses_env_prefixed_interpolation() {
        let spec = stdio_with_env(&[("DATABASE_URL", "${TEAM_DB_URL}")]);
        let rendered = render_mcp_entry(&spec, "cursor_mcp").unwrap();
        assert_eq!(rendered["env"]["DATABASE_URL"], "${env:TEAM_DB_URL}");
        // Claude Code / Antigravity expand `${VAR}` natively
        let rendered = render_mcp_entry(&spec, "standard_mcp").unwrap();
        assert_eq!(rendered["env"]["DATABASE_URL"], "${TEAM_DB_URL}");
        // VS Code and Windsurf use the `${env:VAR}` syntax.
        let rendered = render_mcp_entry(&spec, "vscode_mcp").unwrap();
        assert_eq!(rendered["env"]["DATABASE_URL"], "${env:TEAM_DB_URL}");
        let rendered = render_mcp_entry(&spec, "windsurf_mcp").unwrap();
        assert_eq!(rendered["env"]["DATABASE_URL"], "${env:TEAM_DB_URL}");

        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer ${TOKEN}".into());
        let http = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://mcp.example.com/mcp".into()),
            headers: Some(headers),
            ..Default::default()
        };
        let rendered = render_mcp_entry(&http, "windsurf_mcp").unwrap();
        assert_eq!(rendered["serverUrl"], "https://mcp.example.com/mcp");
        assert!(rendered.get("url").is_none());
        assert_eq!(rendered["headers"]["Authorization"], "Bearer ${env:TOKEN}");
    }

    #[test]
    fn codex_mcp_forwards_env_by_name_and_rejects_inexpressible_refs() {
        let spec = stdio_with_env(&[("DATABASE_URL", "${DATABASE_URL}"), ("MODE", "ro")]);
        let rendered = render_mcp_entry(&spec, "codex_toml_mcp").unwrap();
        assert_eq!(rendered["env_vars"][0], "DATABASE_URL");
        assert_eq!(rendered["env"]["MODE"], "ro");
        assert!(rendered["env"].get("DATABASE_URL").is_none());

        let renamed = stdio_with_env(&[("DATABASE_URL", "${TEAM_DB_URL}")]);
        assert!(render_mcp_entry(&renamed, "codex_toml_mcp").is_err());

        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_string(),
            "Bearer ${API_TOKEN}".to_string(),
        );
        headers.insert("X-Team".to_string(), "${TEAM_ID}".to_string());
        headers.insert("X-Static".to_string(), "v1".to_string());
        let http = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://mcp.example.com".into()),
            headers: Some(headers),
            ..Default::default()
        };
        let rendered = render_mcp_entry(&http, "codex_toml_mcp").unwrap();
        assert_eq!(rendered["bearer_token_env_var"], "API_TOKEN");
        assert_eq!(rendered["env_http_headers"]["X-Team"], "TEAM_ID");
        assert_eq!(rendered["http_headers"]["X-Static"], "v1");
    }

    #[test]
    fn grok_toml_mcp_keeps_env_refs_and_omits_type() {
        let spec = stdio_with_env(&[("DATABASE_URL", "${TEAM_DB_URL}"), ("MODE", "ro")]);
        let rendered = render_mcp_entry(&spec, "grok_toml_mcp").unwrap();
        assert_eq!(rendered["command"], "npx");
        assert_eq!(rendered["env"]["DATABASE_URL"], "${TEAM_DB_URL}");
        assert_eq!(rendered["env"]["MODE"], "ro");
        assert!(rendered.get("type").is_none());
        assert!(rendered.get("env_vars").is_none());

        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_string(),
            "Bearer ${API_TOKEN}".to_string(),
        );
        let http = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://mcp.example.com/mcp".into()),
            headers: Some(headers),
            ..Default::default()
        };
        let rendered = render_mcp_entry(&http, "grok_toml_mcp").unwrap();
        assert_eq!(rendered["url"], "https://mcp.example.com/mcp");
        assert_eq!(rendered["headers"]["Authorization"], "Bearer ${API_TOKEN}");
        assert!(rendered.get("type").is_none());
        assert!(rendered.get("bearer_token_env_var").is_none());
    }

    #[test]
    fn zed_copilot_and_vscode_adapters_render_their_transport_shapes() {
        let spec = stdio_with_env(&[("TOKEN", "${TOKEN}")]);

        let zed = render_mcp_entry(&spec, "zed_mcp").unwrap();
        assert!(zed.get("type").is_none());
        assert_eq!(zed["command"], "npx");
        assert_eq!(zed["env"]["TOKEN"], "${TOKEN}");

        let copilot = render_mcp_entry(&spec, "copilot_mcp").unwrap();
        assert_eq!(copilot["type"], "local");
        assert_eq!(copilot["command"], "npx");

        let vscode = render_mcp_entry(&spec, "vscode_mcp").unwrap();
        assert_eq!(vscode["type"], "stdio");
        assert_eq!(vscode["command"], "npx");

        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer ${TOKEN}".into());
        let http = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://mcp.example.com/mcp".into()),
            headers: Some(headers),
            ..Default::default()
        };
        let zed_http = render_mcp_entry(&http, "zed_mcp").unwrap();
        assert!(zed_http.get("type").is_none());
        assert_eq!(zed_http["url"], "https://mcp.example.com/mcp");
        let copilot_http = render_mcp_entry(&http, "copilot_mcp").unwrap();
        assert_eq!(copilot_http["type"], "http");
        let vscode_http = render_mcp_entry(&http, "vscode_mcp").unwrap();
        assert_eq!(vscode_http["type"], "http");
    }

    #[test]
    fn hash_json_value_is_independent_of_object_key_order() {
        let a: JsonValue = serde_json::from_str(r#"{"b":1,"a":{"y":2,"x":3}}"#).unwrap();
        let b: JsonValue = serde_json::from_str(r#"{"a":{"x":3,"y":2},"b":1}"#).unwrap();
        assert_eq!(hash_json_value(&a), hash_json_value(&b));
    }
    #[test]
    fn env_file_stdio_renders_exec_launcher_and_rejects_remote_transports() {
        let spec = McpServerSpec {
            transport: Some(McpTransport::Stdio),
            command: Some("npx".into()),
            args: Some(vec!["-y".into(), "clickup-mcp-server".into()]),
            env: Some(BTreeMap::from([(
                "CLICKUP_API_KEY".to_string(),
                "${CLICKUP_API_KEY}".to_string(),
            )])),
            env_file: Some(".env.local".into()),
            ..Default::default()
        };
        validate_mcp_spec("clickup", &spec).unwrap();
        let rendered_spec = mcp_render_spec("clickup", &spec, LedgerScope::Project);
        let rendered = render_mcp_entry(&rendered_spec, "standard_mcp").unwrap();
        assert_eq!(rendered["command"], "skm");
        assert_eq!(
            rendered["args"],
            serde_json::json!(["mcp", "exec", "clickup"])
        );
        assert!(rendered.get("env").is_none());
        let global = mcp_render_spec("clickup", &spec, LedgerScope::Global);
        assert_eq!(
            render_mcp_entry(&global, "standard_mcp").unwrap()["args"],
            serde_json::json!(["mcp", "exec", "clickup", "--global"])
        );

        let remote = McpServerSpec {
            transport: Some(McpTransport::Http),
            url: Some("https://example.test/mcp".into()),
            env_file: Some(".env.local".into()),
            ..Default::default()
        };
        let err = validate_mcp_spec("remote", &remote)
            .unwrap_err()
            .to_string();
        assert!(err.contains("only supported for stdio"), "{err}");
    }
}
