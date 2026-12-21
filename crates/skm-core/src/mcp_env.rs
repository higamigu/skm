use crate::error::{Result, SkmError};
use crate::ledger::LedgerScope;
use crate::manifest::{McpServerSpec, McpTransport};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn normalized_env_file_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SkmError::InvalidArgument(
            "mcp env_file cannot be empty".into(),
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c == '\0') {
        return Err(SkmError::InvalidArgument(
            "mcp env_file contains control characters".into(),
        ));
    }
    // Accept Windows-style separators consistently on every platform.
    let normalized = trimmed.replace('\\', "/");
    let path = Path::new(&normalized);
    if path.is_absolute() {
        return Err(SkmError::InvalidArgument(format!(
            "mcp env_file '{trimmed}' must be a relative path inside the project/config directory"
        )));
    }
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_string_lossy();
                if part.starts_with('!') || part.starts_with('#') {
                    return Err(SkmError::InvalidArgument(format!(
                        "mcp env_file '{trimmed}' cannot contain a path component starting with '!' or '#'"
                    )));
                }
                if part.chars().any(|c| matches!(c, '*' | '?' | '[' | ']')) {
                    return Err(SkmError::InvalidArgument(format!(
                        "mcp env_file '{trimmed}' cannot contain gitignore wildcard characters"
                    )));
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SkmError::InvalidArgument(format!(
                    "mcp env_file '{trimmed}' must stay inside the project (no '..' or absolute paths)"
                )));
            }
        }
    }
    Ok(path.to_path_buf())
}

/// Validates that `env_file` is a relative path without parent traversal, wildcards, or
/// control characters.
pub fn validate_env_file_ref(raw: &str) -> Result<()> {
    normalized_env_file_path(raw).map(|_| ())
}

/// Returns a normalized workspace-relative path for git exclude entries.
pub fn normalize_env_file_entry(raw: &str) -> Option<String> {
    let path = normalized_env_file_path(raw).ok()?;
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .filter(|part| !part.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Resolves an `env_file` reference to a concrete path for the given scope.
pub fn resolve_env_file_path(
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    config_dir: &Path,
    raw: &str,
) -> Result<PathBuf> {
    let rel = normalized_env_file_path(raw)?;
    let base = match scope {
        LedgerScope::Project => workspace_root.ok_or_else(|| {
            SkmError::InvalidArgument(
                "MCP env_file requires a project workspace (project scope)".into(),
            )
        })?,
        LedgerScope::Global => config_dir,
    };
    let path = base.join(&rel);
    let canonical_base = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    let check_path = if path.exists() {
        path.canonicalize().ok()
    } else if let Some(parent) = path.parent()
        && parent.exists()
    {
        parent
            .canonicalize()
            .ok()
            .and_then(|parent| path.file_name().map(|name| parent.join(name)))
    } else {
        None
    };
    if let Some(check_path) = check_path
        && !check_path.starts_with(&canonical_base)
    {
        return Err(SkmError::InvalidArgument(format!(
            "mcp env_file '{raw}' resolves outside the project/config directory and is not allowed"
        )));
    }
    Ok(path)
}

fn parse_dotenv_value(raw: &str, line_no: usize, path: &Path) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        let quote = trimmed.chars().next().unwrap();
        let rest = &trimmed[1..];
        let mut out = String::new();
        let mut chars = rest.char_indices();
        let mut closed_at = None;
        while let Some((idx, ch)) = chars.next() {
            if quote == '\'' {
                if ch == '\'' {
                    closed_at = Some(1 + idx + ch.len_utf8());
                    break;
                }
                out.push(ch);
                continue;
            }
            if ch == '\\' {
                match chars.next().map(|(_, c)| c) {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
                continue;
            }
            if ch == '"' {
                closed_at = Some(1 + idx + ch.len_utf8());
                break;
            }
            out.push(ch);
        }
        let Some(closed_at) = closed_at else {
            let kind = if quote == '"' { "double" } else { "single" };
            return Err(SkmError::InvalidArgument(format!(
                "invalid env_file '{}' line {line_no}: unterminated {kind}-quoted value",
                path.display()
            )));
        };
        let remainder = trimmed[closed_at..].trim();
        if !remainder.is_empty() && !remainder.starts_with('#') {
            return Err(SkmError::InvalidArgument(format!(
                "invalid env_file '{}' line {line_no}: unexpected trailing text after quoted value",
                path.display()
            )));
        }
        return Ok(out);
    }
    let mut out = String::new();
    let mut prev_ws = false;
    for ch in trimmed.chars() {
        if ch == '#' && prev_ws {
            break;
        }
        out.push(ch);
        prev_ws = ch.is_whitespace();
    }
    Ok(out.trim_end().to_string())
}

/// Parses a dotenv-style `KEY=VALUE` file without logging or echoing values.
pub fn parse_env_file(path: &Path) -> Result<BTreeMap<String, String>> {
    let raw = std::fs::read_to_string(path).map_err(|err| {
        SkmError::InvalidArgument(format!(
            "could not read MCP env_file '{}': {err}",
            path.display()
        ))
    })?;
    parse_env_content(&raw, path)
}

pub fn parse_env_content(raw: &str, path: &Path) -> Result<BTreeMap<String, String>> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut vars = BTreeMap::new();
    for (idx, raw_line) in raw.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(line);
        let Some((key_raw, value_raw)) = line.split_once('=') else {
            return Err(SkmError::InvalidArgument(format!(
                "invalid env_file '{}' line {line_no}: expected KEY=VALUE",
                path.display()
            )));
        };
        let key = key_raw.trim();
        if !is_valid_env_var_name(key) {
            return Err(SkmError::InvalidArgument(format!(
                "invalid env_file '{}' line {line_no}: invalid variable name",
                path.display()
            )));
        }
        let value = parse_dotenv_value(value_raw, line_no, path)?;
        vars.insert(key.to_string(), value);
    }
    Ok(vars)
}

fn expand_lookup(input: &str, lookup: &BTreeMap<String, String>) -> (String, Vec<String>) {
    let mut out = String::with_capacity(input.len());
    let mut missing = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'{'
            && let Some(end_rel) = input[i + 2..].find('}')
        {
            let name = &input[i + 2..i + 2 + end_rel];
            if is_valid_env_var_name(name) {
                if let Some(value) = lookup
                    .get(name)
                    .cloned()
                    .or_else(|| std::env::var(name).ok())
                {
                    out.push_str(&value);
                } else {
                    out.push_str(&input[i..i + 3 + end_rel]);
                    if !missing.iter().any(|existing| existing == name) {
                        missing.push(name.to_string());
                    }
                }
                i = i + 3 + end_rel;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, missing)
}

/// Expands `${VAR}` references using `lookup` first and then the process environment,
/// leaving unresolved references intact (used by best-effort health probes).
pub fn expand_env_refs_lenient_with_lookup(
    input: &str,
    lookup: &BTreeMap<String, String>,
) -> String {
    expand_lookup(input, lookup).0
}

/// Expands `${VAR}` references using `lookup` first and then the process environment.
/// Returns an error naming missing variables without including any secret values.
pub fn expand_env_refs_with_lookup(
    input: &str,
    lookup: &BTreeMap<String, String>,
) -> Result<String> {
    let (expanded, missing) = expand_lookup(input, lookup);
    if missing.is_empty() {
        Ok(expanded)
    } else {
        Err(SkmError::InvalidArgument(format!(
            "missing environment variable reference(s): {}",
            missing.join(", ")
        )))
    }
}

/// Lenient environment resolver for health probes: unresolved `${VAR}` references stay intact
/// and missing variables are reported separately by `missing_mcp_env_vars`.
pub fn build_mcp_stdio_probe_environment(
    spec: &McpServerSpec,
    env_file_path: Option<&Path>,
) -> Result<(BTreeMap<String, String>, BTreeMap<String, String>)> {
    let mut file_vars = BTreeMap::new();
    if let Some(path) = env_file_path {
        if path.is_file() {
            file_vars = parse_env_file(path)?;
        } else {
            return Err(SkmError::InvalidArgument(format!(
                "MCP env_file '{}' was not found",
                path.display()
            )));
        }
    }
    let mut child_env = file_vars.clone();
    if let Some(env) = &spec.env {
        for (key, value) in env {
            let resolved = expand_env_refs_lenient_with_lookup(value, &file_vars);
            child_env.insert(key.clone(), resolved);
        }
    }
    Ok((file_vars, child_env))
}

/// Loads `env_file` (when configured) and resolves all `env` entries for a stdio MCP server.
pub fn build_mcp_stdio_environment(
    spec: &McpServerSpec,
    env_file_path: Option<&Path>,
) -> Result<BTreeMap<String, String>> {
    let mut file_vars = BTreeMap::new();
    if let Some(path) = env_file_path {
        if !path.is_file() {
            return Err(SkmError::InvalidArgument(format!(
                "MCP env_file '{}' was not found; create it with KEY=VALUE lines or remove env_file from the manifest",
                path.display()
            )));
        }
        file_vars = parse_env_file(path)?;
    }
    let mut child_env = file_vars.clone();
    if let Some(env) = &spec.env {
        for (key, value) in env {
            let resolved = expand_env_refs_with_lookup(value, &file_vars)
                .map_err(|err| SkmError::InvalidArgument(format!("MCP env.{key}: {err}")))?;
            child_env.insert(key.clone(), resolved);
        }
    }
    Ok(child_env)
}

/// Returns variables required by a spec that are provided neither by `env_file_vars` nor the
/// current process environment.
pub fn missing_mcp_env_vars(
    spec: &McpServerSpec,
    env_file_vars: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut vars: std::collections::BTreeSet<String> =
        crate::adapters::mcp::collect_mcp_env_refs(spec)
            .into_iter()
            .collect();
    if let Some(env) = &spec.env {
        for value in env.values() {
            vars.extend(crate::adapters::mcp::extract_env_var_refs(value));
        }
    }
    vars.into_iter()
        .filter(|name| !env_file_vars.contains_key(name) && std::env::var(name).is_err())
        .collect()
}

pub fn mcp_is_stdio(spec: &McpServerSpec) -> bool {
    spec.transport.unwrap_or(McpTransport::Stdio) == McpTransport::Stdio
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::McpServerSpec;
    use std::path::Path;

    #[test]
    fn parse_env_content_supports_export_quotes_and_comments() {
        let vars = parse_env_content(
            r#"
# comment
export CLICKUP_API_KEY='secret-value'
QUOTED="line\nvalue"
PLAIN=hello # trailing comment
EMPTY=
"#,
            Path::new(".env.local"),
        )
        .unwrap();
        assert_eq!(
            vars.get("CLICKUP_API_KEY").map(String::as_str),
            Some("secret-value")
        );
        assert_eq!(vars.get("QUOTED").map(String::as_str), Some("line\nvalue"));
        assert_eq!(vars.get("PLAIN").map(String::as_str), Some("hello"));
        assert_eq!(vars.get("EMPTY").map(String::as_str), Some(""));
    }

    #[test]
    fn parse_env_content_handles_bom_and_comments_after_quotes() {
        let vars = parse_env_content(
            "\u{feff}FIRST='one' # note\nSECOND=\"two\" # another\n",
            Path::new(".env.local"),
        )
        .unwrap();
        assert_eq!(vars.get("FIRST").map(String::as_str), Some("one"));
        assert_eq!(vars.get("SECOND").map(String::as_str), Some("two"));
    }

    #[test]
    fn parse_env_content_errors_do_not_echo_values() {
        let err = parse_env_content("NOT-A-KEY=super-secret-value\n", Path::new(".env.local"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("invalid variable name"), "{err}");
        assert!(!err.contains("super-secret-value"), "{err}");

        let unterminated =
            parse_env_content("TOKEN=\"super-secret-value\n", Path::new(".env.local"))
                .unwrap_err()
                .to_string();
        assert!(unterminated.contains("unterminated"), "{unterminated}");
        assert!(
            !unterminated.contains("super-secret-value"),
            "{unterminated}"
        );
    }

    #[test]
    fn env_file_refs_must_stay_relative_inside_project() {
        assert!(validate_env_file_ref(".env.local").is_ok());
        assert_eq!(
            normalize_env_file_entry("./config/.env.local").as_deref(),
            Some("config/.env.local")
        );
        assert!(validate_env_file_ref("../outside.env").is_err());
        assert!(validate_env_file_ref("/tmp/outside.env").is_err());
        assert!(validate_env_file_ref("").is_err());
        assert!(validate_env_file_ref(".env*").is_err());
        assert!(validate_env_file_ref("#.env").is_err());
        assert_eq!(
            normalize_env_file_entry(r"config\.env.local").as_deref(),
            Some("config/.env.local")
        );
    }

    #[test]
    fn stdio_environment_loads_file_and_resolves_spec_env_refs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let env_file = tmp.path().join(".env.local");
        std::fs::write(&env_file, "CLICKUP_API_KEY=from-file\n").unwrap();
        let spec = McpServerSpec {
            command: Some("sh".into()),
            env: Some(BTreeMap::from([(
                "CLICKUP_API_KEY".to_string(),
                "${CLICKUP_API_KEY}".to_string(),
            )])),
            env_file: Some(".env.local".into()),
            ..Default::default()
        };
        let env = build_mcp_stdio_environment(&spec, Some(&env_file)).unwrap();
        assert_eq!(
            env.get("CLICKUP_API_KEY").map(String::as_str),
            Some("from-file")
        );
        let err = build_mcp_stdio_environment(&spec, Some(&tmp.path().join("missing.env")))
            .unwrap_err()
            .to_string();
        assert!(err.contains("was not found"), "{err}");
    }

    #[test]
    fn expansion_prefers_lookup_and_reports_missing_names() {
        let lookup = BTreeMap::from([("FROM_FILE".to_string(), "value".to_string())]);
        assert_eq!(
            expand_env_refs_with_lookup("${FROM_FILE}", &lookup).unwrap(),
            "value"
        );
        let err = expand_env_refs_with_lookup("${DEFINITELY_MISSING_VAR}", &lookup)
            .unwrap_err()
            .to_string();
        assert!(err.contains("DEFINITELY_MISSING_VAR"), "{err}");
    }
    #[cfg(unix)]
    #[test]
    fn resolve_env_file_rejects_symlink_escaping_workspace() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside.env");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(&outside, "SECRET=1\n").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join(".env.link")).unwrap();
        let err = resolve_env_file_path(
            LedgerScope::Project,
            Some(&ws),
            &tmp.path().join("config"),
            ".env.link",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("outside"), "{err}");
    }
}
