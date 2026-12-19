use crate::adapters::hooks::StoredArrayHookMetadata;
use crate::adapters::mcp::{render_mcp_entry, validate_mcp_spec};
use crate::adapters::patcher::{encode_key_path, read_config_key};
use crate::agents::AgentState;
use crate::discovery::discover_skills;
use crate::engine::Engine;
use crate::error::{Result, SkmError};
use crate::ledger::{ArtifactKind, LedgerScope, OwnershipLedger};
use crate::manifest::{
    AgentSelection, HookEvent, HookKind, HookSpec, LocalLinkMode, Manifest, McpServerSpec,
    McpTransport, SkillSpec, upsert_hook_in_manifest, upsert_mcp_in_manifest,
    upsert_skill_in_manifest,
};
use crate::store::validate_skill_id;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportKind {
    Skill,
    Mcp,
    Hook,
}

impl ImportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ImportKind::Skill => "skill",
            ImportKind::Mcp => "mcp",
            ImportKind::Hook => "hook",
        }
    }
}

/// An existing agent file or directory that the import preview inspected.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScannedImportSource {
    pub agent_id: String,
    pub kind: ImportKind,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportedSkill {
    pub id: String,
    /// Manifest `path` value (relative to the project or `~/...`/absolute for Global).
    pub path: String,
    pub display_path: String,
    pub agents: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportedMcp {
    pub id: String,
    pub spec: McpServerSpec,
    pub agents: Vec<String>,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportedHook {
    pub id: String,
    pub spec: HookSpec,
    pub agents: Vec<String>,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportSkip {
    pub kind: ImportKind,
    pub id: Option<String>,
    pub source: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportPreview {
    pub scope: LedgerScope,
    pub workspace_root: Option<PathBuf>,
    pub scanned: Vec<ScannedImportSource>,
    pub skills: Vec<ImportedSkill>,
    pub mcp: Vec<ImportedMcp>,
    pub hooks: Vec<ImportedHook>,
    pub skipped: Vec<ImportSkip>,
}

impl ImportPreview {
    pub fn total_items(&self) -> usize {
        self.skills.len() + self.mcp.len() + self.hooks.len()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ImportSelection {
    /// `None` selects all; `Some(ids)` selects only those IDs.
    pub skills: Option<Vec<String>>,
    pub mcp: Option<Vec<String>>,
    pub hooks: Option<Vec<String>>,
}

impl ImportSelection {
    pub fn all() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportReport {
    pub skills: Vec<String>,
    pub mcp: Vec<String>,
    pub hooks: Vec<String>,
}

impl ImportReport {
    pub fn total(&self) -> usize {
        self.skills.len() + self.mcp.len() + self.hooks.len()
    }
}

/// Scans existing unmanaged agent skills, MCP server entries, and native command hooks for a scope.
pub fn preview_import(
    engine: &Engine,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
) -> Result<ImportPreview> {
    if scope == LedgerScope::Project && workspace_root.is_none() {
        return Err(SkmError::InvalidArgument(
            "project import needs a workspace root (run inside an initialized project or pass --global)"
                .into(),
        ));
    }
    let agents = crate::agents::probe_agents(&engine.paths, &engine.config, workspace_root)?;
    let agents: Vec<_> = agents
        .into_iter()
        .filter(|a| {
            matches!(
                a.state,
                AgentState::Active
                    | AgentState::Pinned
                    | AgentState::ConfigOnly
                    | AgentState::ProjectVisible
            )
        })
        .collect();
    let ledger = OwnershipLedger::load(&engine.paths.ledger_file())?;
    let (base_manifest_path, _, _) = engine.manifest_paths(scope, workspace_root)?;
    let manifest = Manifest::load(&base_manifest_path)?;
    let home = crate::config::home_dir();

    let mut scanned: Vec<ScannedImportSource> = Vec::new();
    let mut skipped: Vec<ImportSkip> = Vec::new();

    let skills = scan_skills(
        scope,
        workspace_root,
        &agents,
        &ledger,
        &manifest,
        home.as_deref(),
        &mut scanned,
        &mut skipped,
    )?;
    let mcp = scan_mcp(
        scope,
        workspace_root,
        &agents,
        &ledger,
        &manifest,
        home.as_deref(),
        &mut scanned,
        &mut skipped,
    )?;
    let hooks = scan_hooks(
        scope,
        workspace_root,
        &agents,
        &ledger,
        &manifest,
        home.as_deref(),
        &mut scanned,
        &mut skipped,
    )?;

    Ok(ImportPreview {
        scope,
        workspace_root: workspace_root.map(Path::to_path_buf),
        scanned,
        skills,
        mcp,
        hooks,
        skipped,
    })
}

/// Returns a copy of `preview` restricted to the IDs selected by `selection` and validates
/// that every requested ID exists.
pub fn filter_import_preview(
    preview: &ImportPreview,
    selection: &ImportSelection,
) -> Result<ImportPreview> {
    let skills = select_import_ids(
        "skill",
        preview.skills.iter().map(|s| s.id.as_str()),
        selection.skills.as_deref(),
    )?;
    let mcp = select_import_ids(
        "MCP server",
        preview.mcp.iter().map(|m| m.id.as_str()),
        selection.mcp.as_deref(),
    )?;
    let hooks = select_import_ids(
        "hook",
        preview.hooks.iter().map(|h| h.id.as_str()),
        selection.hooks.as_deref(),
    )?;
    let mut filtered = preview.clone();
    filtered.skills.retain(|s| skills.contains(s.id.as_str()));
    filtered.mcp.retain(|m| mcp.contains(m.id.as_str()));
    filtered.hooks.retain(|h| hooks.contains(h.id.as_str()));
    Ok(filtered)
}

/// Writes the selected items from `preview` into the scope's base manifest.
pub fn apply_import(
    engine: &Engine,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    preview: &ImportPreview,
    selection: &ImportSelection,
) -> Result<ImportReport> {
    let (manifest_path, _, _) = engine.manifest_paths(scope, workspace_root)?;
    let selected_skills = select_import_ids(
        "skill",
        preview.skills.iter().map(|s| s.id.as_str()),
        selection.skills.as_deref(),
    )?;
    let selected_mcp = select_import_ids(
        "MCP server",
        preview.mcp.iter().map(|m| m.id.as_str()),
        selection.mcp.as_deref(),
    )?;
    let selected_hooks = select_import_ids(
        "hook",
        preview.hooks.iter().map(|h| h.id.as_str()),
        selection.hooks.as_deref(),
    )?;

    let mut report = ImportReport::default();
    for skill in &preview.skills {
        if !selected_skills.contains(skill.id.as_str()) {
            continue;
        }
        upsert_skill_in_manifest(
            &manifest_path,
            &skill.id,
            &SkillSpec {
                path: Some(skill.path.clone()),
                link_mode: Some(LocalLinkMode::Direct),
                agents: Some(AgentSelection::All),
                ..Default::default()
            },
        )?;
        report.skills.push(skill.id.clone());
    }
    for server in &preview.mcp {
        if !selected_mcp.contains(server.id.as_str()) {
            continue;
        }
        upsert_mcp_in_manifest(&manifest_path, &server.id, &server.spec)?;
        report.mcp.push(server.id.clone());
    }
    for hook in &preview.hooks {
        if !selected_hooks.contains(hook.id.as_str()) {
            continue;
        }
        upsert_hook_in_manifest(&manifest_path, &hook.id, &hook.spec)?;
        report.hooks.push(hook.id.clone());
    }
    Ok(report)
}

fn select_import_ids<'a>(
    label: &str,
    available: impl Iterator<Item = &'a str>,
    requested: Option<&[String]>,
) -> Result<HashSet<String>> {
    let available: HashSet<&str> = available.collect();
    match requested {
        None => Ok(available.into_iter().map(str::to_string).collect()),
        Some(ids) => {
            let missing: Vec<&str> = ids
                .iter()
                .map(String::as_str)
                .filter(|id| !available.contains(*id))
                .collect();
            if !missing.is_empty() {
                let mut known: Vec<&str> = available.into_iter().collect();
                known.sort_unstable();
                return Err(SkmError::InvalidArgument(format!(
                    "unknown {label} id(s) to import: {} (previewed: {})",
                    missing.join(", "),
                    if known.is_empty() {
                        "none".to_string()
                    } else {
                        known.join(", ")
                    }
                )));
            }
            Ok(ids.iter().cloned().collect())
        }
    }
}

fn display_path(scope: LedgerScope, ws: Option<&Path>, path: &Path, home: Option<&Path>) -> String {
    if scope == LedgerScope::Project
        && let Some(ws) = ws
        && let Ok(rel) = path.strip_prefix(ws)
    {
        let rel = rel.to_string_lossy().replace('\\', "/");
        return if rel.is_empty() {
            ".".to_string()
        } else {
            format!("./{rel}")
        };
    }
    if let Some(home) = home
        && let Ok(rel) = path.strip_prefix(home)
    {
        let rel = rel.to_string_lossy().replace('\\', "/");
        return if rel.is_empty() {
            "~".to_string()
        } else {
            format!("~/{rel}")
        };
    }
    path.to_string_lossy().replace('\\', "/")
}

#[allow(clippy::too_many_arguments)]
fn scan_skills(
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    agents: &[crate::agents::ResolvedAgent],
    ledger: &OwnershipLedger,
    manifest: &Manifest,
    home: Option<&Path>,
    scanned: &mut Vec<ScannedImportSource>,
    skipped: &mut Vec<ImportSkip>,
) -> Result<Vec<ImportedSkill>> {
    let mut seen_dirs: BTreeSet<(String, PathBuf)> = BTreeSet::new();
    let mut pending: BTreeMap<String, (PathBuf, BTreeSet<String>)> = BTreeMap::new();
    for agent in agents {
        let mut dirs: Vec<PathBuf> = Vec::new();
        match scope {
            LedgerScope::Project => {
                if let Some(ws) = workspace_root {
                    dirs.push(ws.join(&agent.descriptor.skills.project_dir));
                    if let Some(shared) = &agent.descriptor.skills.shared_project_dir {
                        dirs.push(ws.join(shared));
                    }
                }
            }
            LedgerScope::Global => dirs.push(agent.resolved_global_skills_dir.clone()),
        }
        for dir in dirs {
            if !seen_dirs.insert((agent.id().to_string(), dir.clone())) {
                continue;
            }
            if !dir.is_dir() {
                continue;
            }
            scanned.push(ScannedImportSource {
                agent_id: agent.id().to_string(),
                kind: ImportKind::Skill,
                path: dir.clone(),
            });
            for skill in discover_skills(&dir)? {
                let id = skill
                    .leaf_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&skill.name)
                    .to_string();
                if let Err(err) = validate_skill_id(&id) {
                    skipped.push(ImportSkip {
                        kind: ImportKind::Skill,
                        id: Some(id),
                        source: display_path(scope, workspace_root, &skill.leaf_dir, home),
                        reason: format!("invalid skill ID: {err}"),
                    });
                    continue;
                }
                if manifest.skills.contains_key(&id) {
                    continue;
                }
                if ledger
                    .find_by_target(&skill.leaf_dir)
                    .is_some_and(|e| e.artifact_kind == ArtifactKind::Skill)
                {
                    continue;
                }
                pending
                    .entry(id)
                    .and_modify(|(_, ags)| {
                        ags.insert(agent.id().to_string());
                    })
                    .or_insert_with(|| (skill.leaf_dir, BTreeSet::from([agent.id().to_string()])));
            }
        }
    }
    let mut out = Vec::new();
    for (id, (leaf_dir, agents)) in pending {
        let display_path = display_path(scope, workspace_root, &leaf_dir, home);
        out.push(ImportedSkill {
            id,
            path: display_path.clone(),
            display_path,
            agents: agents.into_iter().collect(),
        });
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn scan_mcp(
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    agents: &[crate::agents::ResolvedAgent],
    ledger: &OwnershipLedger,
    manifest: &Manifest,
    home: Option<&Path>,
    scanned: &mut Vec<ScannedImportSource>,
    skipped: &mut Vec<ImportSkip>,
) -> Result<Vec<ImportedMcp>> {
    struct PendingMcp {
        spec: McpServerSpec,
        agents: BTreeSet<String>,
        sources: BTreeSet<String>,
        conflict: bool,
    }
    let mut seen_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut pending: BTreeMap<String, PendingMcp> = BTreeMap::new();
    for agent in agents {
        let Some(file) = agent.target_mcp_file(scope, workspace_root) else {
            continue;
        };
        if !file.is_file() || !seen_files.insert(file.clone()) {
            continue;
        }
        scanned.push(ScannedImportSource {
            agent_id: agent.id().to_string(),
            kind: ImportKind::Mcp,
            path: file.clone(),
        });
        let Some(format) = agent.mcp_format() else {
            continue;
        };
        let root_key = agent.mcp_root_key().unwrap_or("mcpServers");
        let adapter = agent.mcp_adapter_name().unwrap_or("standard_mcp");
        let Some(JsonValue::Object(root)) =
            read_config_key(&file, format, &encode_key_path(&[root_key]))?
        else {
            continue;
        };
        let source = display_path(scope, workspace_root, &file, home);
        for (id, value) in root {
            if !validate_skill_id(&id).is_ok() {
                skipped.push(ImportSkip {
                    kind: ImportKind::Mcp,
                    id: Some(id),
                    source: source.clone(),
                    reason: "invalid MCP server ID".into(),
                });
                continue;
            }
            if manifest.mcp.contains_key(&id) {
                continue;
            }
            let managed_key = encode_key_path(&[root_key, &id]);
            if ledger.find_by_target_and_key(&file, &managed_key).is_some() {
                continue;
            }
            let spec = match parse_mcp_value(adapter, &value) {
                Ok(spec) => spec,
                Err(reason) => {
                    skipped.push(ImportSkip {
                        kind: ImportKind::Mcp,
                        id: Some(id),
                        source: source.clone(),
                        reason,
                    });
                    continue;
                }
            };
            if let Err(err) = validate_mcp_spec(&id, &spec) {
                let reason = match err {
                    SkmError::SecretLiteral { .. } => {
                        "contains a raw secret/token literal; replace it with ${ENV_VAR} in the agent config before importing".to_string()
                    }
                    other => format!(
                        "unsupported MCP config: {}",
                        crate::registry::sanitize_remote_text(
                            other.to_string().lines().next().unwrap_or_default()
                        )
                    ),
                };
                skipped.push(ImportSkip {
                    kind: ImportKind::Mcp,
                    id: Some(id),
                    source: source.clone(),
                    reason,
                });
                continue;
            }
            match pending.get_mut(&id) {
                Some(existing) => {
                    existing.agents.insert(agent.id().to_string());
                    existing.sources.insert(source.clone());
                    if existing.spec != spec {
                        existing.conflict = true;
                    }
                }
                None => {
                    pending.insert(
                        id.clone(),
                        PendingMcp {
                            spec,
                            agents: BTreeSet::from([agent.id().to_string()]),
                            sources: BTreeSet::from([source.clone()]),
                            conflict: false,
                        },
                    );
                }
            }
        }
    }
    let mut out = Vec::new();
    for (id, mut item) in pending {
        if item.conflict {
            skipped.push(ImportSkip {
                kind: ImportKind::Mcp,
                id: Some(id),
                source: item.sources.into_iter().collect::<Vec<_>>().join(", "),
                reason: "different definitions exist across agents; align them before importing"
                    .into(),
            });
            continue;
        }
        let agents: Vec<String> = item.agents.into_iter().collect();
        item.spec.agents = Some(AgentSelection::Only(agents.clone()));
        out.push(ImportedMcp {
            id,
            spec: item.spec,
            agents,
            sources: item.sources.into_iter().collect(),
        });
    }
    Ok(out)
}

fn parse_mcp_value(adapter: &str, value: &JsonValue) -> std::result::Result<McpServerSpec, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "MCP entry is not an object".to_string())?;
    let normalized_str = |key: &str| -> std::result::Result<Option<String>, String> {
        match obj.get(key) {
            None | Some(JsonValue::Null) => Ok(None),
            Some(JsonValue::String(s)) => Ok(Some(normalize_env_refs(s, adapter))),
            Some(_) => Err(format!("field '{key}' must be a string")),
        }
    };
    let normalized_map =
        |key: &str| -> std::result::Result<Option<BTreeMap<String, String>>, String> {
            match obj.get(key) {
                None | Some(JsonValue::Null) => Ok(None),
                Some(JsonValue::Object(map)) => {
                    let mut out = BTreeMap::new();
                    for (k, v) in map {
                        let Some(v) = v.as_str() else {
                            return Err(format!("field '{key}.{k}' must be a string"));
                        };
                        out.insert(k.clone(), normalize_env_refs(v, adapter));
                    }
                    Ok(Some(out))
                }
                Some(_) => Err(format!("field '{key}' must be an object")),
            }
        };
    let string_array = |key: &str| -> std::result::Result<Option<Vec<String>>, String> {
        match obj.get(key) {
            None | Some(JsonValue::Null) => Ok(None),
            Some(JsonValue::Array(arr)) => {
                let mut out = Vec::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(format!("field '{key}' must contain only strings"));
                    };
                    out.push(normalize_env_refs(s, adapter));
                }
                Ok((!out.is_empty()).then_some(out))
            }
            Some(_) => Err(format!("field '{key}' must be an array")),
        }
    };

    let mut spec = match adapter {
        "opencode_mcp" => {
            if let Some(command_val) = obj.get("command") {
                let (command, args) = match command_val {
                    JsonValue::Array(arr) if !arr.is_empty() => {
                        let mut parts = Vec::new();
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return Err("opencode command array must contain strings".into());
                            };
                            parts.push(normalize_env_refs(s, adapter));
                        }
                        let cmd = parts.remove(0);
                        (cmd, (!parts.is_empty()).then_some(parts))
                    }
                    JsonValue::String(s) => (normalize_env_refs(s, adapter), None),
                    _ => {
                        return Err(
                            "opencode command must be a string or non-empty string array".into(),
                        );
                    }
                };
                McpServerSpec {
                    transport: Some(McpTransport::Stdio),
                    command: Some(command),
                    args,
                    env: normalized_map("environment")?,
                    ..Default::default()
                }
            } else if let Some(url) = normalized_str("url")? {
                let transport = if obj.get("type").and_then(JsonValue::as_str) == Some("sse") {
                    McpTransport::Sse
                } else {
                    McpTransport::Http
                };
                McpServerSpec {
                    transport: Some(transport),
                    url: Some(url),
                    headers: normalized_map("headers")?,
                    ..Default::default()
                }
            } else {
                return Err("unsupported opencode MCP entry shape".into());
            }
        }
        "codex_toml_mcp" => {
            if let Some(command) = normalized_str("command")? {
                let mut env = normalized_map("env")?.unwrap_or_default();
                if let Some(JsonValue::Array(vars)) = obj.get("env_vars") {
                    for var in vars {
                        let Some(name) = var.as_str() else {
                            return Err("env_vars must contain only strings".into());
                        };
                        env.entry(name.to_string())
                            .or_insert_with(|| format!("${{{name}}}"));
                    }
                }
                let mut spec = McpServerSpec {
                    transport: Some(McpTransport::Stdio),
                    command: Some(command),
                    args: string_array("args")?,
                    env: (!env.is_empty()).then_some(env),
                    ..Default::default()
                };
                if let Some(JsonValue::Object(extra)) = obj.get("env_http_headers") {
                    let mut headers = BTreeMap::new();
                    for (header, var) in extra {
                        let Some(name) = var.as_str() else {
                            return Err("env_http_headers values must be strings".into());
                        };
                        headers.insert(header.clone(), format!("${{{name}}}"));
                    }
                    if !headers.is_empty() {
                        spec.headers = Some(headers);
                    }
                }
                spec
            } else if let Some(url) = normalized_str("url")? {
                let mut headers = normalized_map("http_headers")?.unwrap_or_default();
                if let Some(JsonValue::Object(extra)) = obj.get("env_http_headers") {
                    for (header, var) in extra {
                        let Some(name) = var.as_str() else {
                            return Err("env_http_headers values must be strings".into());
                        };
                        headers.insert(header.clone(), format!("${{{name}}}"));
                    }
                }
                if let Some(JsonValue::String(name)) = obj.get("bearer_token_env_var") {
                    if !is_env_var_name(name) {
                        return Err("bearer_token_env_var is not a valid env var name".into());
                    }
                    headers.insert("Authorization".into(), format!("Bearer ${{{name}}}"));
                }
                McpServerSpec {
                    transport: Some(McpTransport::Http),
                    url: Some(url),
                    headers: (!headers.is_empty()).then_some(headers),
                    ..Default::default()
                }
            } else {
                return Err("unsupported codex MCP entry shape".into());
            }
        }
        _ => {
            // standard_mcp / cursor_mcp
            if let Some(command) = normalized_str("command")? {
                McpServerSpec {
                    transport: Some(McpTransport::Stdio),
                    command: Some(command),
                    args: string_array("args")?,
                    env: normalized_map("env")?,
                    ..Default::default()
                }
            } else if let Some(url) = normalized_str("url")? {
                let transport = if obj.get("type").and_then(JsonValue::as_str) == Some("sse") {
                    McpTransport::Sse
                } else {
                    McpTransport::Http
                };
                McpServerSpec {
                    transport: Some(transport),
                    url: Some(url),
                    headers: normalized_map("headers")?,
                    env: normalized_map("env")?,
                    ..Default::default()
                }
            } else {
                return Err("unsupported MCP entry shape (needs command or url)".into());
            }
        }
    };
    spec.agents = None;
    let rendered = render_mcp_entry(&spec, adapter).map_err(|e| {
        format!(
            "MCP entry cannot be represented safely in skm: {}",
            crate::registry::sanitize_remote_text(e.to_string().lines().next().unwrap_or_default())
        )
    })?;
    let mut original = value.clone();
    match adapter {
        "opencode_mcp" => {
            if original.get("enabled") == Some(&JsonValue::Bool(false)) {
                return Err("disabled MCP entries are not imported".into());
            }
            if let Some(obj) = original.as_object_mut()
                && !obj.contains_key("enabled")
            {
                obj.insert("enabled".into(), JsonValue::Bool(true));
            }
        }
        "standard_mcp" | "cursor_mcp" => {
            if original.get("type").and_then(JsonValue::as_str) == Some("stdio")
                && let Some(obj) = original.as_object_mut()
            {
                obj.remove("type");
            }
        }
        _ => {}
    }
    if rendered != original {
        return Err("MCP entry has extra fields or values skm cannot preserve losslessly".into());
    }
    Ok(spec)
}

fn is_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn normalize_env_refs(input: &str, adapter: &str) -> String {
    let (prefix, suffix) = match adapter {
        "cursor_mcp" => ("${env:", "}"),
        "opencode_mcp" => ("{env:", "}"),
        _ => return input.to_string(),
    };
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(prefix) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + prefix.len()..];
        if let Some(end) = after.find(suffix) {
            let name = &after[..end];
            if is_env_var_name(name) {
                out.push_str("${");
                out.push_str(name);
                out.push('}');
                rest = &after[end + suffix.len()..];
                continue;
            }
        }
        out.push_str(prefix);
        rest = after;
    }
    out.push_str(rest);
    out
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct HookFingerprint {
    event: HookEventKey,
    matcher: Option<String>,
    command: String,
    timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum HookEventKey {
    PreToolUse,
    PostToolUse,
    UserPromptSubmit,
    Stop,
    SessionStart,
}

impl HookEventKey {
    fn from_event(event: HookEvent) -> Self {
        match event {
            HookEvent::PreToolUse => HookEventKey::PreToolUse,
            HookEvent::PostToolUse => HookEventKey::PostToolUse,
            HookEvent::UserPromptSubmit => HookEventKey::UserPromptSubmit,
            HookEvent::Stop => HookEventKey::Stop,
            HookEvent::SessionStart => HookEventKey::SessionStart,
        }
    }

    fn to_event(&self) -> HookEvent {
        match self {
            HookEventKey::PreToolUse => HookEvent::PreToolUse,
            HookEventKey::PostToolUse => HookEvent::PostToolUse,
            HookEventKey::UserPromptSubmit => HookEvent::UserPromptSubmit,
            HookEventKey::Stop => HookEvent::Stop,
            HookEventKey::SessionStart => HookEvent::SessionStart,
        }
    }
}

struct PendingHook {
    agents: BTreeSet<String>,
    sources: BTreeSet<String>,
    preferred_id: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn scan_hooks(
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    agents: &[crate::agents::ResolvedAgent],
    ledger: &OwnershipLedger,
    manifest: &Manifest,
    home: Option<&Path>,
    scanned: &mut Vec<ScannedImportSource>,
    skipped: &mut Vec<ImportSkip>,
) -> Result<Vec<ImportedHook>> {
    let mut seen_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut pending: BTreeMap<HookFingerprint, PendingHook> = BTreeMap::new();
    for agent in agents {
        let Some(file) = agent.target_hooks_file(scope, workspace_root) else {
            continue;
        };
        if !file.is_file() || !seen_files.insert(file.clone()) {
            continue;
        }
        scanned.push(ScannedImportSource {
            agent_id: agent.id().to_string(),
            kind: ImportKind::Hook,
            path: file.clone(),
        });
        let Some(driver) = agent.hooks_driver() else {
            continue;
        };
        if !agent.supports_native_hooks() {
            continue;
        }
        let source = display_path(scope, workspace_root, &file, home);
        let ledger_entries: Vec<_> = ledger
            .entries_for_scope(scope, workspace_root, ArtifactKind::Hook)
            .into_iter()
            .filter(|e| e.target_path == file)
            .collect();
        let managed_keys: HashSet<String> = ledger_entries
            .iter()
            .filter_map(|e| e.managed_key.clone())
            .collect();
        let managed_items: HashSet<String> = ledger_entries
            .iter()
            .filter_map(|e| e.managed_value_json.as_deref())
            .filter_map(|raw| serde_json::from_str::<StoredArrayHookMetadata>(raw).ok())
            .map(|meta| meta.item_json)
            .collect();
        let format = match driver {
            "codex_hooks" => crate::adapters::patcher::ConfigFormat::Toml,
            _ => crate::adapters::patcher::ConfigFormat::Json,
        };
        let Ok(Some(JsonValue::Object(root))) =
            read_config_key(&file, format, &encode_key_path(&["hooks"]))
        else {
            continue;
        };
        match driver {
            "claude_settings" | "hooks_json" => {
                for (event_name, groups) in &root {
                    let Some(event) = claude_event_from_name(event_name) else {
                        continue;
                    };
                    let Some(groups) = groups.as_array() else {
                        continue;
                    };
                    for group in groups {
                        let Some(group_obj) = group.as_object() else {
                            continue;
                        };
                        let matcher =
                            normalize_matcher(group_obj.get("matcher").and_then(JsonValue::as_str));
                        let Some(hooks) = group_obj.get("hooks").and_then(JsonValue::as_array)
                        else {
                            continue;
                        };
                        for item in hooks {
                            let Some(obj) = item.as_object() else {
                                continue;
                            };
                            if obj.get("type").and_then(JsonValue::as_str) != Some("command") {
                                skipped.push(ImportSkip {
                                    kind: ImportKind::Hook,
                                    id: None,
                                    source: source.clone(),
                                    reason: "non-command hook type skipped".into(),
                                });
                                continue;
                            }
                            let Some(command) = obj.get("command").and_then(JsonValue::as_str)
                            else {
                                continue;
                            };
                            let item_json = serde_json::to_string(item).unwrap_or_default();
                            if managed_items.contains(&item_json) {
                                continue;
                            }
                            let timeout_secs = obj.get("timeout").and_then(JsonValue::as_u64);
                            add_hook_pending(
                                &mut pending,
                                manifest,
                                HookFingerprint {
                                    event: HookEventKey::from_event(event),
                                    matcher: matcher.clone(),
                                    command: command.to_string(),
                                    timeout_secs,
                                },
                                agent.id(),
                                &source,
                                None,
                            );
                        }
                    }
                }
            }
            "cursor_hooks" => {
                for (event_name, items) in &root {
                    let Some(event) = cursor_event_from_name(event_name) else {
                        continue;
                    };
                    let Some(items) = items.as_array() else {
                        continue;
                    };
                    for item in items {
                        let Some(obj) = item.as_object() else {
                            continue;
                        };
                        let Some(command) = obj.get("command").and_then(JsonValue::as_str) else {
                            continue;
                        };
                        let item_json = serde_json::to_string(item).unwrap_or_default();
                        if managed_items.contains(&item_json) {
                            continue;
                        }
                        let fingerprint = HookFingerprint {
                            event: HookEventKey::from_event(event),
                            matcher: normalize_matcher(
                                obj.get("matcher").and_then(JsonValue::as_str),
                            ),
                            command: command.to_string(),
                            timeout_secs: obj.get("timeout").and_then(JsonValue::as_u64),
                        };
                        add_hook_pending(
                            &mut pending,
                            manifest,
                            fingerprint,
                            agent.id(),
                            &source,
                            None,
                        );
                    }
                }
            }
            "codex_hooks" => {
                for (id, value) in &root {
                    if validate_skill_id(id).is_err() {
                        continue;
                    }
                    if manifest.hooks.contains_key(id) {
                        continue;
                    }
                    let key = encode_key_path(&["hooks", id]);
                    if managed_keys.contains(&key) {
                        continue;
                    }
                    let Some(obj) = value.as_object() else {
                        continue;
                    };
                    let Some(event) = obj
                        .get("event")
                        .and_then(JsonValue::as_str)
                        .and_then(hook_event_from_str)
                    else {
                        continue;
                    };
                    let Some(command) = obj.get("command").and_then(JsonValue::as_str) else {
                        continue;
                    };
                    let fingerprint = HookFingerprint {
                        event: HookEventKey::from_event(event),
                        matcher: normalize_matcher(obj.get("matcher").and_then(JsonValue::as_str)),
                        command: command.to_string(),
                        timeout_secs: obj.get("timeout_secs").and_then(JsonValue::as_u64),
                    };
                    add_hook_pending(
                        &mut pending,
                        manifest,
                        fingerprint,
                        agent.id(),
                        &source,
                        Some(id.clone()),
                    );
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    let mut used_ids: HashSet<String> = manifest.hooks.keys().cloned().collect();
    for (fingerprint, pending) in pending {
        if hook_already_declared(manifest, &fingerprint) {
            continue;
        }
        let mut chosen_id = pending
            .preferred_id
            .filter(|id| !used_ids.contains(id) && validate_skill_id(id).is_ok());
        if chosen_id.is_none() {
            let mut n = 1usize;
            loop {
                let candidate = format!("imported-hook-{n}");
                if !used_ids.contains(&candidate) {
                    chosen_id = Some(candidate);
                    break;
                }
                n += 1;
            }
        }
        let id = chosen_id.unwrap_or_else(|| "imported-hook".to_string());
        used_ids.insert(id.clone());
        let agents: Vec<String> = pending.agents.into_iter().collect();
        out.push(ImportedHook {
            id,
            spec: HookSpec {
                kind: Some(HookKind::Command),
                event: Some(fingerprint.event.to_event()),
                matcher: fingerprint.matcher,
                command: Some(fingerprint.command),
                timeout_secs: fingerprint.timeout_secs,
                agents: Some(AgentSelection::Only(agents.clone())),
                ..Default::default()
            },
            agents,
            sources: pending.sources.into_iter().collect(),
        });
    }
    Ok(out)
}

fn add_hook_pending(
    pending: &mut BTreeMap<HookFingerprint, PendingHook>,
    _manifest: &Manifest,
    fingerprint: HookFingerprint,
    agent_id: &str,
    source: &str,
    preferred_id: Option<String>,
) {
    pending
        .entry(fingerprint)
        .and_modify(|p| {
            p.agents.insert(agent_id.to_string());
            p.sources.insert(source.to_string());
            if p.preferred_id.is_none() {
                p.preferred_id = preferred_id.clone();
            }
        })
        .or_insert_with(|| PendingHook {
            agents: BTreeSet::from([agent_id.to_string()]),
            sources: BTreeSet::from([source.to_string()]),
            preferred_id,
        });
}

fn normalize_matcher(matcher: Option<&str>) -> Option<String> {
    matcher
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "*")
        .map(str::to_string)
}

fn hook_already_declared(manifest: &Manifest, fp: &HookFingerprint) -> bool {
    manifest.hooks.values().any(|spec| {
        spec.resolved_kind() == Some(HookKind::Command)
            && spec.event == Some(fp.event.to_event())
            && spec.command.as_deref() == Some(fp.command.as_str())
            && normalize_matcher(spec.matcher.as_deref()) == fp.matcher
            && spec.timeout_secs == fp.timeout_secs
    })
}

fn claude_event_from_name(name: &str) -> Option<HookEvent> {
    match name {
        "PreToolUse" => Some(HookEvent::PreToolUse),
        "PostToolUse" => Some(HookEvent::PostToolUse),
        "UserPromptSubmit" => Some(HookEvent::UserPromptSubmit),
        "Stop" => Some(HookEvent::Stop),
        "SessionStart" => Some(HookEvent::SessionStart),
        _ => None,
    }
}

fn cursor_event_from_name(name: &str) -> Option<HookEvent> {
    match name {
        "preToolUse" => Some(HookEvent::PreToolUse),
        "postToolUse" => Some(HookEvent::PostToolUse),
        "beforeSubmitPrompt" => Some(HookEvent::UserPromptSubmit),
        "stop" => Some(HookEvent::Stop),
        "sessionStart" => Some(HookEvent::SessionStart),
        _ => None,
    }
}

fn hook_event_from_str(value: &str) -> Option<HookEvent> {
    match value {
        "pre_tool_use" => Some(HookEvent::PreToolUse),
        "post_tool_use" => Some(HookEvent::PostToolUse),
        "user_prompt_submit" => Some(HookEvent::UserPromptSubmit),
        "stop" => Some(HookEvent::Stop),
        "session_start" => Some(HookEvent::SessionStart),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppPaths;
    use tempfile::TempDir;

    fn test_engine() -> (TempDir, Engine) {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_file(),
            "schema_version = 1\n[agents.overrides]\npinned = [\"claude\"]\nignored = [\"agy\", \"codex\", \"cursor\", \"opencode\", \"pi\"]\n",
        )
        .unwrap();
        let engine = Engine::open(paths).unwrap();
        (tmp, engine)
    }

    #[test]
    fn preview_and_apply_import_skills_mcp_hooks_and_skips_unsafe_entries() {
        let (tmp, engine) = test_engine();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join(".claude/skills/old-skill")).unwrap();
        std::fs::write(
            ws.join(".claude/skills/old-skill/SKILL.md"),
            "---\nname: old-skill\ndescription: Existing\n---\n# Old\n",
        )
        .unwrap();
        std::fs::write(ws.join("skm.toml"), "schema_version = 1\n").unwrap();
        std::fs::write(
            ws.join(".mcp.json"),
            r#"{
  "mcpServers": {
    "postgres": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-postgres"],
      "env": { "DATABASE_URL": "${TEAM_DB_URL}" }
    },
    "secretone": {
      "command": "srv",
      "env": { "API_TOKEN": "raw-literal" }
    },
    "badschema": {
      "foo": "bar"
    }
  }
}"#,
        )
        .unwrap();
        std::fs::write(
            ws.join(".claude/settings.json"),
            r#"{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "type": "command", "command": "./scripts/check.sh", "timeout": 5 }
        ]
      }
    ]
  }
}"#,
        )
        .unwrap();

        let preview = preview_import(&engine, LedgerScope::Project, Some(&ws)).unwrap();
        assert!(
            preview
                .scanned
                .iter()
                .any(|s| s.kind == ImportKind::Skill && s.agent_id == "claude"),
            "{:?}",
            preview.scanned
        );
        assert!(
            preview
                .scanned
                .iter()
                .any(|s| s.kind == ImportKind::Mcp && s.path == ws.join(".mcp.json")),
            "{:?}",
            preview.scanned
        );
        assert_eq!(preview.skills.len(), 1);
        assert_eq!(preview.skills[0].id, "old-skill");
        assert_eq!(preview.skills[0].path, "./.claude/skills/old-skill");
        assert_eq!(preview.mcp.len(), 1);
        assert_eq!(preview.mcp[0].id, "postgres");
        assert_eq!(preview.mcp[0].agents, vec!["claude"]);
        assert_eq!(
            preview.mcp[0]
                .spec
                .env
                .as_ref()
                .unwrap()
                .get("DATABASE_URL"),
            Some(&"${TEAM_DB_URL}".to_string())
        );
        assert_eq!(preview.hooks.len(), 1);
        assert_eq!(preview.hooks[0].id, "imported-hook-1");
        assert_eq!(preview.hooks[0].spec.event, Some(HookEvent::PreToolUse));
        assert_eq!(preview.hooks[0].spec.matcher.as_deref(), Some("Bash"));
        assert_eq!(
            preview.hooks[0].spec.command.as_deref(),
            Some("./scripts/check.sh")
        );
        assert_eq!(preview.hooks[0].spec.timeout_secs, Some(5));
        assert!(
            preview
                .skipped
                .iter()
                .any(|s| s.id.as_deref() == Some("secretone") && s.reason.contains("raw secret")),
            "{:?}",
            preview.skipped
        );
        assert!(
            preview
                .skipped
                .iter()
                .any(|s| s.id.as_deref() == Some("badschema")),
            "{:?}",
            preview.skipped
        );

        // Selective apply: only the skill and hook, then all.
        let report = apply_import(
            &engine,
            LedgerScope::Project,
            Some(&ws),
            &preview,
            &ImportSelection {
                skills: Some(vec!["old-skill".into()]),
                mcp: Some(vec![]),
                hooks: Some(vec!["imported-hook-1".into()]),
            },
        )
        .unwrap();
        assert_eq!(report.skills, vec!["old-skill"]);
        assert!(report.mcp.is_empty());
        assert_eq!(report.hooks, vec!["imported-hook-1"]);
        let manifest = std::fs::read_to_string(ws.join("skm.toml")).unwrap();
        assert!(manifest.contains("[skills.old-skill]"), "{manifest}");
        assert!(!manifest.contains("[mcp.postgres]"), "{manifest}");

        let report_all = apply_import(
            &engine,
            LedgerScope::Project,
            Some(&ws),
            &preview,
            &ImportSelection::all(),
        )
        .unwrap();
        assert_eq!(report_all.mcp, vec!["postgres"]);
        let manifest = std::fs::read_to_string(ws.join("skm.toml")).unwrap();
        assert!(manifest.contains("[mcp.postgres]"), "{manifest}");
        assert!(
            manifest.contains("agents = [\"claude\"]")
                || manifest.contains("agents = [\"claude\"]\n"),
            "{manifest}"
        );
        assert!(manifest.contains("[hooks.imported-hook-1]"), "{manifest}");

        let err = apply_import(
            &engine,
            LedgerScope::Project,
            Some(&ws),
            &preview,
            &ImportSelection {
                skills: Some(vec!["nope".into()]),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown skill id(s) to import"),
            "{err}"
        );
    }

    #[test]
    fn parse_mcp_value_accepts_common_default_forms() {
        let opencode_no_enabled = serde_json::json!({
            "type": "local",
            "command": ["npx", "srv"]
        });
        assert!(parse_mcp_value("opencode_mcp", &opencode_no_enabled).is_ok());
        let opencode_disabled = serde_json::json!({
            "type": "local",
            "command": ["npx", "srv"],
            "enabled": false
        });
        assert!(parse_mcp_value("opencode_mcp", &opencode_disabled).is_err());
        let claude_stdio = serde_json::json!({
            "type": "stdio",
            "command": "npx",
            "args": ["srv"]
        });
        assert!(parse_mcp_value("standard_mcp", &claude_stdio).is_ok());
        let claude_extra = serde_json::json!({
            "command": "npx",
            "args": ["srv"],
            "unknown_field": true
        });
        assert!(parse_mcp_value("standard_mcp", &claude_extra).is_err());
    }

    #[test]
    fn parse_mcp_value_roundtrips_all_supported_adapters() {
        let opencode = serde_json::json!({
            "type": "local",
            "command": ["npx", "-y", "srv"],
            "environment": { "DB": "{env:DB_URL}" },
            "enabled": true
        });
        let spec = parse_mcp_value("opencode_mcp", &opencode).unwrap();
        assert_eq!(spec.command.as_deref(), Some("npx"));
        assert_eq!(
            spec.args.as_ref().unwrap(),
            &vec!["-y".to_string(), "srv".to_string()]
        );
        assert_eq!(
            spec.env.as_ref().unwrap().get("DB"),
            Some(&"${DB_URL}".to_string())
        );

        let cursor = serde_json::json!({
            "command": "npx",
            "args": ["srv"],
            "env": { "TOKEN": "${env:TOKEN}" }
        });
        let spec = parse_mcp_value("cursor_mcp", &cursor).unwrap();
        assert_eq!(
            spec.env.as_ref().unwrap().get("TOKEN"),
            Some(&"${TOKEN}".to_string())
        );

        let codex = serde_json::json!({
            "command": "npx",
            "args": ["srv"],
            "env_vars": ["API_KEY"]
        });
        let spec = parse_mcp_value("codex_toml_mcp", &codex).unwrap();
        assert_eq!(
            spec.env.as_ref().unwrap().get("API_KEY"),
            Some(&"${API_KEY}".to_string())
        );

        let codex_remote = serde_json::json!({
            "url": "https://example.com/mcp",
            "http_headers": { "X-Team": "core" },
            "env_http_headers": { "Authorization": "TOKEN" }
        });
        let spec = parse_mcp_value("codex_toml_mcp", &codex_remote).unwrap();
        let headers = spec.headers.as_ref().unwrap();
        assert_eq!(headers.get("X-Team"), Some(&"core".to_string()));
        assert_eq!(headers.get("Authorization"), Some(&"${TOKEN}".to_string()));
    }
}
