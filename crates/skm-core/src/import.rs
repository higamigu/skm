use crate::adapters::hooks::{StoredArrayHookMetadata, render_native_hook};
use crate::adapters::mcp::{detect_raw_secret_in_value, render_mcp_entry, validate_mcp_spec};
use crate::adapters::patcher::{ConfigFormat, encode_key_path, read_config_key};
use crate::agents::{AgentState, probe_agents};
use crate::discovery::discover_skills_following_symlinks;
use crate::engine::Engine;
use crate::engine::plan::{ConflictKey, ConflictResolution};
use crate::error::{Result, SkmError};
use crate::ledger::{ArtifactKind, LedgerScope, OwnershipLedger};
use crate::manifest::{
    AgentSelection, HookEvent, HookKind, HookSpec, LocalLinkMode, Manifest, McpServerSpec,
    McpTransport, SkillSpec, upsert_hook_in_manifest, upsert_mcp_in_manifest,
    upsert_skill_in_manifest,
};
use crate::store::{hash_directory, validate_skill_id};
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
    /// True when every source came from Claude's local-only project config
    /// (e.g. `~/.claude.json` `projects.<path>.mcpServers`).
    #[serde(default)]
    pub local_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportedHook {
    pub id: String,
    pub spec: HookSpec,
    pub agents: Vec<String>,
    pub sources: Vec<String>,
    /// True when every source came from Claude's local-only project config
    /// (e.g. `.claude/settings.local.json`).
    #[serde(default)]
    pub local_only: bool,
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

#[derive(Default)]
struct Declared {
    skills: HashSet<String>,
    mcp: HashSet<String>,
    hook_keys: HashSet<String>,
    hook_specs: Vec<HookSpec>,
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
    let (base_manifest_path, local_manifest_path, _) =
        engine.manifest_paths(scope, workspace_root)?;
    let base_manifest = Manifest::load(&base_manifest_path)?;
    let local_manifest = if local_manifest_path.is_file() {
        Some(Manifest::load(&local_manifest_path)?)
    } else {
        None
    };
    let resolved = engine.resolved_manifest_cached(scope, workspace_root)?;
    let mut declared = Declared::default();
    declared.skills.extend(resolved.skills.keys().cloned());
    declared.mcp.extend(resolved.mcp.keys().cloned());
    declared
        .hook_specs
        .extend(resolved.hooks.values().map(|entry| entry.spec.clone()));
    for manifest in std::iter::once(&base_manifest).chain(local_manifest.as_ref()) {
        declared.skills.extend(manifest.skills.keys().cloned());
        declared.mcp.extend(manifest.mcp.keys().cloned());
        declared.hook_keys.extend(manifest.hooks.keys().cloned());
        declared.hook_specs.extend(manifest.hooks.values().cloned());
    }
    let home = crate::config::home_dir();

    let mut scanned: Vec<ScannedImportSource> = Vec::new();
    let mut skipped: Vec<ImportSkip> = Vec::new();

    let skills = scan_skills(
        scope,
        workspace_root,
        &agents,
        &ledger,
        &declared,
        home.as_deref(),
        &mut scanned,
        &mut skipped,
    )?;
    let mcp = scan_mcp(
        scope,
        workspace_root,
        &agents,
        &ledger,
        &declared,
        home.as_deref(),
        &mut scanned,
        &mut skipped,
    )?;
    let hooks = scan_hooks(
        scope,
        workspace_root,
        &agents,
        &ledger,
        &declared,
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

/// Builds per-target Adopt resolutions only for targets/keys of the imported items so
/// post-import sync does not adopt unrelated unmanaged conflicts in the same scope.
pub fn import_sync_resolutions(
    engine: &Engine,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    preview: &ImportPreview,
) -> Result<BTreeMap<ConflictKey, ConflictResolution>> {
    let agents = probe_agents(&engine.paths, &engine.config, workspace_root)?;
    let active: Vec<_> = agents
        .into_iter()
        .filter(|a| a.state.included_in_sync())
        .collect();
    let resolved = engine.resolved_manifest_cached(scope, workspace_root)?;
    let link_mode = resolved
        .project
        .link_mode
        .unwrap_or(engine.config.deploy.link_mode);
    let mut out = BTreeMap::new();
    for skill in &preview.skills {
        let selection = AgentSelection::Only(skill.agents.clone());
        for agent in &active {
            if !selection.matches(agent.id()) {
                continue;
            }
            if let Some(root) = agent.target_skills_dir(scope, workspace_root, link_mode) {
                out.insert(
                    ConflictKey::path(root.join(&skill.id)),
                    ConflictResolution::Adopt,
                );
            }
        }
    }
    for server in &preview.mcp {
        let selection = server.spec.agents.clone().unwrap_or(AgentSelection::All);
        for agent in &active {
            if !selection.matches(agent.id()) {
                continue;
            }
            let Some(file) = agent.target_mcp_file(scope, workspace_root) else {
                continue;
            };
            let root_key = agent.mcp_root_key_for_scope(scope).unwrap_or("mcpServers");
            let managed_key = encode_key_path(&[root_key, server.id.as_str()]);
            out.insert(
                ConflictKey::entry(file, managed_key),
                ConflictResolution::Adopt,
            );
        }
    }
    for hook in &preview.hooks {
        let Some(event) = hook.spec.event else {
            continue;
        };
        let selection = hook.spec.agents.clone().unwrap_or(AgentSelection::All);
        for agent in &active {
            if !selection.matches(agent.id()) {
                continue;
            }
            let Some(driver) = agent.hooks_driver() else {
                continue;
            };
            let Some(file) = agent.target_hooks_file(scope, workspace_root) else {
                continue;
            };
            let Ok((_, key, _, is_array_item)) =
                render_native_hook(driver, &hook.id, event, &hook.spec)
            else {
                continue;
            };
            let managed_key = if is_array_item {
                format!("hook:{}", hook.id)
            } else {
                key
            };
            out.insert(
                ConflictKey::entry(file, managed_key),
                ConflictResolution::Adopt,
            );
        }
    }
    Ok(out)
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
    let _operation_lock = engine.acquire_operation_lock(scope, workspace_root)?;
    let (manifest_path, local_manifest_path, _) = engine.manifest_paths(scope, workspace_root)?;
    let current_manifest = Manifest::load(&manifest_path)?;
    let current_local = if local_manifest_path.is_file() {
        Some(Manifest::load(&local_manifest_path)?)
    } else {
        None
    };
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
    // Validate every selected ID against both manifest layers before writing anything.
    let stale_in = |label: &str, id: &str| -> Option<SkmError> {
        let in_base = match label {
            "skill" => current_manifest.skills.contains_key(id),
            "MCP server" => current_manifest.mcp.contains_key(id),
            _ => current_manifest.hooks.contains_key(id),
        };
        let in_local = current_local.as_ref().is_some_and(|m| match label {
            "skill" => m.skills.contains_key(id),
            "MCP server" => m.mcp.contains_key(id),
            _ => m.hooks.contains_key(id),
        });
        (in_base || in_local).then(|| {
            SkmError::InvalidArgument(format!(
                "{label} '{id}' was added to the manifest since preview; re-run `skm import`"
            ))
        })
    };
    for skill in &preview.skills {
        if selected_skills.contains(skill.id.as_str())
            && let Some(err) = stale_in("skill", &skill.id)
        {
            return Err(err);
        }
    }
    for server in &preview.mcp {
        if selected_mcp.contains(server.id.as_str())
            && let Some(err) = stale_in("MCP server", &server.id)
        {
            return Err(err);
        }
    }
    for hook in &preview.hooks {
        if selected_hooks.contains(hook.id.as_str())
            && let Some(err) = stale_in("hook", &hook.id)
        {
            return Err(err);
        }
    }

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
                agents: Some(AgentSelection::Only(skill.agents.clone())),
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
    declared: &Declared,
    home: Option<&Path>,
    scanned: &mut Vec<ScannedImportSource>,
    skipped: &mut Vec<ImportSkip>,
) -> Result<Vec<ImportedSkill>> {
    struct PendingSkill {
        leaf_dir: PathBuf,
        agents: BTreeSet<String>,
        sources: BTreeSet<String>,
        hash: String,
        conflict: bool,
    }
    let mut seen_dirs: BTreeSet<(String, PathBuf)> = BTreeSet::new();
    let mut pending: BTreeMap<String, PendingSkill> = BTreeMap::new();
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
            let discovered = match discover_skills_following_symlinks(&dir) {
                Ok(found) => found,
                Err(err) => {
                    skipped.push(ImportSkip {
                        kind: ImportKind::Skill,
                        id: None,
                        source: display_path(scope, workspace_root, &dir, home),
                        reason: format!(
                            "could not parse skill(s) in directory: {}",
                            crate::registry::sanitize_remote_text(
                                err.to_string().lines().next().unwrap_or_default()
                            )
                        ),
                    });
                    continue;
                }
            };
            for skill in discovered {
                let id = skill
                    .leaf_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&skill.name)
                    .to_string();
                let source_dir = skill.resolved_dir.as_deref().unwrap_or(&skill.leaf_dir);
                let source = display_path(scope, workspace_root, source_dir, home);
                if let Err(err) = validate_skill_id(&id) {
                    skipped.push(ImportSkip {
                        kind: ImportKind::Skill,
                        id: Some(id),
                        source,
                        reason: format!("invalid skill ID: {err}"),
                    });
                    continue;
                }
                if declared.skills.contains(&id) {
                    continue;
                }
                if ledger
                    .find_by_target(&skill.leaf_dir)
                    .is_some_and(|e| e.artifact_kind == ArtifactKind::Skill)
                {
                    continue;
                }
                let hash = match hash_directory(source_dir) {
                    Ok(hash) => hash,
                    Err(err) => {
                        skipped.push(ImportSkip {
                            kind: ImportKind::Skill,
                            id: Some(id),
                            source,
                            reason: format!("could not read skill contents: {err}"),
                        });
                        continue;
                    }
                };
                match pending.get_mut(&id) {
                    Some(existing) => {
                        existing.agents.insert(agent.id().to_string());
                        existing.sources.insert(source);
                        if existing.hash != hash {
                            existing.conflict = true;
                        }
                    }
                    None => {
                        pending.insert(
                            id.clone(),
                            PendingSkill {
                                leaf_dir: source_dir.to_path_buf(),
                                agents: BTreeSet::from([agent.id().to_string()]),
                                sources: BTreeSet::from([source]),
                                hash,
                                conflict: false,
                            },
                        );
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for (id, item) in pending {
        if item.conflict {
            skipped.push(ImportSkip {
                kind: ImportKind::Skill,
                id: Some(id),
                source: item.sources.into_iter().collect::<Vec<_>>().join(", "),
                reason: "different skill contents exist across agents; align them before importing"
                    .into(),
            });
            continue;
        }
        let display_path = display_path(scope, workspace_root, &item.leaf_dir, home);
        out.push(ImportedSkill {
            id,
            path: display_path.clone(),
            display_path,
            agents: item.agents.into_iter().collect(),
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
    declared: &Declared,
    home: Option<&Path>,
    scanned: &mut Vec<ScannedImportSource>,
    skipped: &mut Vec<ImportSkip>,
) -> Result<Vec<ImportedMcp>> {
    struct PendingMcp {
        spec: McpServerSpec,
        agents: BTreeSet<String>,
        sources: BTreeSet<String>,
        local_only: bool,
        conflict: bool,
    }
    let mut pending: BTreeMap<String, PendingMcp> = BTreeMap::new();
    for agent in agents {
        let Some(format) = agent.mcp_format_for_scope(scope) else {
            continue;
        };
        let root_key = agent.mcp_root_key_for_scope(scope).unwrap_or("mcpServers");
        let adapter = agent
            .mcp_adapter_name_for_scope(scope)
            .unwrap_or("standard_mcp");
        let mut sources: Vec<(PathBuf, BTreeMap<String, JsonValue>, bool)> = Vec::new();
        if let Some(file) = agent.target_mcp_file(scope, workspace_root)
            && file.is_file()
        {
            scanned.push(ScannedImportSource {
                agent_id: agent.id().to_string(),
                kind: ImportKind::Mcp,
                path: file.clone(),
            });
            if let Some(JsonValue::Object(root)) =
                read_config_key(&file, format, &encode_key_path(&[root_key]))?
            {
                sources.push((file, root.into_iter().collect(), false));
            }
        }
        // Claude stores project-scoped MCP servers in ~/.claude.json under
        // `projects.<absolute workspace path>.mcpServers`.
        if scope == LedgerScope::Project
            && agent.id() == "claude"
            && let Some(global_file) = agent.target_mcp_file(LedgerScope::Global, None)
            && global_file.is_file()
            && let Some(entries) = claude_project_mcp_servers(&global_file, workspace_root)?
        {
            scanned.push(ScannedImportSource {
                agent_id: agent.id().to_string(),
                kind: ImportKind::Mcp,
                path: global_file.clone(),
            });
            sources.push((global_file, entries, true));
        }
        for (file, root, local_only) in sources {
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
                if declared.mcp.contains(&id) {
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
                if let Some(args) = &spec.args
                    && args
                        .iter()
                        .any(|arg| detect_raw_secret_in_value(arg).is_some())
                {
                    skipped.push(ImportSkip {
                        kind: ImportKind::Mcp,
                        id: Some(id),
                        source: source.clone(),
                        reason: "contains a raw secret/token literal in args; use an environment variable before importing".into(),
                    });
                    continue;
                }
                match pending.get_mut(&id) {
                    Some(existing) => {
                        existing.agents.insert(agent.id().to_string());
                        existing.sources.insert(source.clone());
                        existing.local_only &= local_only;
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
                                local_only,
                                conflict: false,
                            },
                        );
                    }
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
            local_only: item.local_only,
        });
    }
    Ok(out)
}

fn normalize_workspace_key(raw: &str) -> String {
    let mut out = raw.replace('\\', "/");
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    if cfg!(windows) {
        out.make_ascii_lowercase();
    }
    out
}

fn workspace_path_variants(workspace_root: &Path) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    keys.insert(normalize_workspace_key(&workspace_root.to_string_lossy()));
    keys.insert(normalize_workspace_key(
        &crate::config::normalize_lexical_path(workspace_root).to_string_lossy(),
    ));
    if let Ok(canonical) = workspace_root.canonicalize() {
        keys.insert(normalize_workspace_key(&canonical.to_string_lossy()));
    }
    keys
}

fn claude_project_mcp_servers(
    file: &Path,
    workspace_root: Option<&Path>,
) -> Result<Option<BTreeMap<String, JsonValue>>> {
    let Some(workspace_root) = workspace_root else {
        return Ok(None);
    };
    let Some(JsonValue::Object(projects)) =
        read_config_key(file, ConfigFormat::Json, &encode_key_path(&["projects"]))?
    else {
        return Ok(None);
    };
    let workspace_keys = workspace_path_variants(workspace_root);
    for (project_path, project_value) in projects {
        let key_matches = workspace_keys.contains(&normalize_workspace_key(&project_path))
            || std::fs::canonicalize(&project_path).is_ok_and(|canonical| {
                workspace_keys.contains(&normalize_workspace_key(&canonical.to_string_lossy()))
            });
        if !key_matches {
            continue;
        }
        let Some(JsonValue::Object(servers)) = project_value.get("mcpServers") else {
            continue;
        };
        return Ok(Some(servers.clone().into_iter().collect()));
    }
    Ok(None)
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
                    Ok((!out.is_empty()).then_some(out))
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
            // standard_mcp / cursor_mcp / grok_toml_mcp / zed_mcp / windsurf_mcp /
            // copilot_mcp / vscode_mcp
            if let Some(command) = normalized_str("command")? {
                McpServerSpec {
                    transport: Some(McpTransport::Stdio),
                    command: Some(command),
                    args: string_array("args")?,
                    env: normalized_map("env")?,
                    ..Default::default()
                }
            } else if let Some(url) = normalized_str(
                if adapter == "windsurf_mcp" && obj.get("serverUrl").is_some() {
                    "serverUrl"
                } else {
                    "url"
                },
            )? {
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
        "windsurf_mcp" => {
            if let Some(obj) = original.as_object_mut() {
                if obj.get("serverUrl").is_none()
                    && let Some(url) = obj.remove("url")
                {
                    obj.insert("serverUrl".into(), url);
                }
                if matches!(
                    obj.get("type").and_then(JsonValue::as_str),
                    Some("stdio" | "sse" | "http")
                ) {
                    obj.remove("type");
                }
            }
        }
        _ => {}
    }
    strip_empty_mcp_fields(&mut original);
    if rendered != original {
        return Err("MCP entry has extra fields or values skm cannot preserve losslessly".into());
    }
    Ok(spec)
}

fn strip_empty_mcp_fields(value: &mut JsonValue) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    for key in [
        "args",
        "env",
        "headers",
        "environment",
        "http_headers",
        "env_http_headers",
        "env_vars",
    ] {
        let empty = obj.get(key).is_some_and(|v| match v {
            JsonValue::Array(arr) => arr.is_empty(),
            JsonValue::Object(map) => map.is_empty(),
            JsonValue::Null => true,
            _ => false,
        });
        if empty {
            obj.remove(key);
        }
    }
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
        "cursor_mcp" | "vscode_mcp" | "windsurf_mcp" => ("${env:", "}"),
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
    local_only: bool,
}

#[allow(clippy::too_many_arguments)]
fn scan_hooks(
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    agents: &[crate::agents::ResolvedAgent],
    ledger: &OwnershipLedger,
    declared: &Declared,
    home: Option<&Path>,
    scanned: &mut Vec<ScannedImportSource>,
    skipped: &mut Vec<ImportSkip>,
) -> Result<Vec<ImportedHook>> {
    let mut pending: BTreeMap<HookFingerprint, PendingHook> = BTreeMap::new();
    for agent in agents {
        let Some(driver) = agent.hooks_driver() else {
            continue;
        };
        if !agent.supports_native_hooks() {
            continue;
        }
        let mut files: Vec<(PathBuf, bool)> = Vec::new();
        if let Some(file) = agent.target_hooks_file(scope, workspace_root)
            && file.is_file()
        {
            files.push((file, false));
        }
        // Claude project hooks can also live in .claude/settings.local.json.
        if scope == LedgerScope::Project
            && agent.id() == "claude"
            && let Some(ws) = workspace_root
        {
            let local = ws.join(".claude/settings.local.json");
            if local.is_file() && !files.iter().any(|(f, _)| f == &local) {
                files.push((local, true));
            }
        }
        for (file, local_only) in files {
            scanned.push(ScannedImportSource {
                agent_id: agent.id().to_string(),
                kind: ImportKind::Hook,
                path: file.clone(),
            });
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
            let managed_items: Vec<JsonValue> = ledger_entries
                .iter()
                .filter_map(|e| e.managed_value_json.as_deref())
                .filter_map(|raw| serde_json::from_str::<StoredArrayHookMetadata>(raw).ok())
                .filter_map(|meta| serde_json::from_str::<JsonValue>(&meta.item_json).ok())
                .collect();
            let format = match driver {
                "codex_hooks" => ConfigFormat::Toml,
                _ => ConfigFormat::Json,
            };
            let Ok(Some(JsonValue::Object(root))) =
                read_config_key(&file, format, &encode_key_path(&["hooks"]))
            else {
                continue;
            };
            match driver {
                "claude_settings" | "hooks_json" => {
                    for (event_name, groups_val) in &root {
                        let Some(event) = claude_event_from_name(event_name) else {
                            skipped.push(ImportSkip {
                                kind: ImportKind::Hook,
                                id: None,
                                source: source.clone(),
                                reason: format!("unsupported hook event '{event_name}' skipped"),
                            });
                            continue;
                        };
                        let Some(groups) = groups_val.as_array() else {
                            continue;
                        };
                        for group in groups {
                            if managed_items.iter().any(|v| v == group) {
                                continue;
                            }
                            let Some(group_obj) = group.as_object() else {
                                continue;
                            };
                            let Some(hooks_arr) =
                                group_obj.get("hooks").and_then(JsonValue::as_array)
                            else {
                                skipped.push(ImportSkip {
                                    kind: ImportKind::Hook,
                                    id: None,
                                    source: source.clone(),
                                    reason: "hook group is missing a hooks array".into(),
                                });
                                continue;
                            };
                            if hooks_arr.len() != 1 {
                                skipped.push(ImportSkip {
                                kind: ImportKind::Hook,
                                id: None,
                                source: source.clone(),
                                reason: format!(
                                    "hook group contains {} hooks; split it into one hook per group before importing",
                                    hooks_arr.len()
                                ),
                            });
                                continue;
                            }
                            let Some(item_obj) = hooks_arr[0].as_object() else {
                                continue;
                            };
                            if item_obj.get("type").and_then(JsonValue::as_str) != Some("command") {
                                skipped.push(ImportSkip {
                                    kind: ImportKind::Hook,
                                    id: None,
                                    source: source.clone(),
                                    reason: "non-command hook type skipped".into(),
                                });
                                continue;
                            }
                            let Some(command) = item_obj.get("command").and_then(JsonValue::as_str)
                            else {
                                skipped.push(ImportSkip {
                                    kind: ImportKind::Hook,
                                    id: None,
                                    source: source.clone(),
                                    reason: "command hook is missing a command string".into(),
                                });
                                continue;
                            };
                            if detect_raw_secret_in_value(command).is_some() {
                                skipped.push(ImportSkip {
                                kind: ImportKind::Hook,
                                id: None,
                                source: source.clone(),
                                reason: "hook command contains a raw secret/token literal; use an environment variable in the hook command before importing".into(),
                            });
                                continue;
                            }
                            let matcher = normalize_matcher(
                                group_obj.get("matcher").and_then(JsonValue::as_str),
                            );
                            let timeout_secs = item_obj.get("timeout").and_then(JsonValue::as_u64);
                            let spec = HookSpec {
                                kind: Some(HookKind::Command),
                                event: Some(event),
                                matcher: matcher.clone(),
                                command: Some(command.to_string()),
                                timeout_secs,
                                ..Default::default()
                            };
                            let rendered =
                                match render_native_hook(driver, "imported-hook", event, &spec) {
                                    Ok((_, _, rendered, _)) => rendered,
                                    Err(err) => {
                                        skipped.push(ImportSkip {
                                            kind: ImportKind::Hook,
                                            id: None,
                                            source: source.clone(),
                                            reason: format!(
                                                "hook cannot be represented safely: {err}"
                                            ),
                                        });
                                        continue;
                                    }
                                };
                            if &rendered != group {
                                let reason = if group_obj
                                    .get("matcher")
                                    .and_then(JsonValue::as_str)
                                    .is_none()
                                {
                                    "hook group has no matcher; add \"matcher\": \"*\" to import this hook safely"
                                } else {
                                    "hook group has extra fields or a shape skm cannot preserve losslessly (importing could duplicate it)"
                                };
                                skipped.push(ImportSkip {
                                    kind: ImportKind::Hook,
                                    id: None,
                                    source: source.clone(),
                                    reason: reason.into(),
                                });
                                continue;
                            }
                            add_hook_pending(
                                &mut pending,
                                declared,
                                HookFingerprint {
                                    event: HookEventKey::from_event(event),
                                    matcher,
                                    command: command.to_string(),
                                    timeout_secs,
                                },
                                agent.id(),
                                &source,
                                None,
                                local_only,
                            );
                        }
                    }
                }
                "cursor_hooks" => {
                    for (event_name, items_val) in &root {
                        let Some(event) = cursor_event_from_name(event_name) else {
                            skipped.push(ImportSkip {
                                kind: ImportKind::Hook,
                                id: None,
                                source: source.clone(),
                                reason: format!("unsupported hook event '{event_name}' skipped"),
                            });
                            continue;
                        };
                        let Some(items) = items_val.as_array() else {
                            continue;
                        };
                        for item in items {
                            if managed_items.iter().any(|v| v == item) {
                                continue;
                            }
                            let Some(obj) = item.as_object() else {
                                continue;
                            };
                            let Some(command) = obj.get("command").and_then(JsonValue::as_str)
                            else {
                                skipped.push(ImportSkip {
                                    kind: ImportKind::Hook,
                                    id: None,
                                    source: source.clone(),
                                    reason: "cursor hook is missing a command string".into(),
                                });
                                continue;
                            };
                            if detect_raw_secret_in_value(command).is_some() {
                                skipped.push(ImportSkip {
                                kind: ImportKind::Hook,
                                id: None,
                                source: source.clone(),
                                reason: "hook command contains a raw secret/token literal; use an environment variable in the hook command before importing".into(),
                            });
                                continue;
                            }
                            let matcher =
                                normalize_matcher(obj.get("matcher").and_then(JsonValue::as_str));
                            let timeout_secs = obj.get("timeout").and_then(JsonValue::as_u64);
                            let spec = HookSpec {
                                kind: Some(HookKind::Command),
                                event: Some(event),
                                matcher: matcher.clone(),
                                command: Some(command.to_string()),
                                timeout_secs,
                                ..Default::default()
                            };
                            let rendered = match render_native_hook(
                                "cursor_hooks",
                                "imported-hook",
                                event,
                                &spec,
                            ) {
                                Ok((_, _, rendered, _)) => rendered,
                                Err(err) => {
                                    skipped.push(ImportSkip {
                                        kind: ImportKind::Hook,
                                        id: None,
                                        source: source.clone(),
                                        reason: format!("hook cannot be represented safely: {err}"),
                                    });
                                    continue;
                                }
                            };
                            if &rendered != item {
                                skipped.push(ImportSkip {
                                kind: ImportKind::Hook,
                                id: None,
                                source: source.clone(),
                                reason: "hook item has extra fields or a shape skm cannot preserve losslessly (importing could duplicate it)".into(),
                            });
                                continue;
                            }
                            add_hook_pending(
                                &mut pending,
                                declared,
                                HookFingerprint {
                                    event: HookEventKey::from_event(event),
                                    matcher,
                                    command: command.to_string(),
                                    timeout_secs,
                                },
                                agent.id(),
                                &source,
                                None,
                                local_only,
                            );
                        }
                    }
                }
                "codex_hooks" => {
                    for (id, value) in &root {
                        if validate_skill_id(id).is_err() {
                            skipped.push(ImportSkip {
                                kind: ImportKind::Hook,
                                id: Some(id.clone()),
                                source: source.clone(),
                                reason: "invalid hook ID skipped".into(),
                            });
                            continue;
                        }
                        if declared.hook_keys.contains(id) {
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
                            skipped.push(ImportSkip {
                                kind: ImportKind::Hook,
                                id: Some(id.clone()),
                                source: source.clone(),
                                reason: "unsupported or missing hook event skipped".into(),
                            });
                            continue;
                        };
                        let Some(command) = obj.get("command").and_then(JsonValue::as_str) else {
                            skipped.push(ImportSkip {
                                kind: ImportKind::Hook,
                                id: Some(id.clone()),
                                source: source.clone(),
                                reason: "hook is missing a command string".into(),
                            });
                            continue;
                        };
                        if detect_raw_secret_in_value(command).is_some() {
                            skipped.push(ImportSkip {
                            kind: ImportKind::Hook,
                            id: Some(id.clone()),
                            source: source.clone(),
                            reason: "hook command contains a raw secret/token literal; use an environment variable in the hook command before importing".into(),
                        });
                            continue;
                        }
                        let matcher =
                            normalize_matcher(obj.get("matcher").and_then(JsonValue::as_str));
                        let timeout_secs = obj.get("timeout_secs").and_then(JsonValue::as_u64);
                        let spec = HookSpec {
                            kind: Some(HookKind::Command),
                            event: Some(event),
                            matcher: matcher.clone(),
                            command: Some(command.to_string()),
                            timeout_secs,
                            ..Default::default()
                        };
                        let rendered = match render_native_hook("codex_hooks", id, event, &spec) {
                            Ok((_, _, rendered, _)) => rendered,
                            Err(err) => {
                                skipped.push(ImportSkip {
                                    kind: ImportKind::Hook,
                                    id: Some(id.clone()),
                                    source: source.clone(),
                                    reason: format!("hook cannot be represented safely: {err}"),
                                });
                                continue;
                            }
                        };
                        if &rendered != value {
                            skipped.push(ImportSkip {
                            kind: ImportKind::Hook,
                            id: Some(id.clone()),
                            source: source.clone(),
                            reason: "hook table has extra fields or a shape skm cannot preserve losslessly".into(),
                        });
                            continue;
                        }
                        add_hook_pending(
                            &mut pending,
                            declared,
                            HookFingerprint {
                                event: HookEventKey::from_event(event),
                                matcher,
                                command: command.to_string(),
                                timeout_secs,
                            },
                            agent.id(),
                            &source,
                            Some(id.clone()),
                            local_only,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    let mut out = Vec::new();
    let mut used_ids: HashSet<String> = declared.hook_keys.clone();
    for (fingerprint, pending) in pending {
        if hook_already_declared(&declared.hook_specs, &fingerprint) {
            continue;
        }
        let mut chosen_id = pending
            .preferred_id
            .filter(|id| !used_ids.contains(id) && validate_skill_id(id).is_ok());
        if chosen_id.is_none() {
            let event_str = fingerprint.event.to_event().as_str();
            let mut hasher = blake3::Hasher::new();
            hasher.update(event_str.as_bytes());
            hasher.update(&[0]);
            hasher.update(fingerprint.matcher.as_deref().unwrap_or("").as_bytes());
            hasher.update(&[0]);
            hasher.update(fingerprint.command.as_bytes());
            hasher.update(&[0]);
            if let Some(timeout) = fingerprint.timeout_secs {
                hasher.update(&timeout.to_le_bytes());
            }
            let digest = hasher.finalize().to_hex();
            let base = format!("imported-{}-{}", event_str.replace('_', "-"), &digest[..8]);
            let mut candidate = base.clone();
            let mut n = 2usize;
            while used_ids.contains(&candidate) {
                candidate = format!("{base}-{n}");
                n += 1;
            }
            chosen_id = Some(candidate);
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
            local_only: pending.local_only,
        });
    }
    Ok(out)
}

fn add_hook_pending(
    pending: &mut BTreeMap<HookFingerprint, PendingHook>,
    _declared: &Declared,
    fingerprint: HookFingerprint,
    agent_id: &str,
    source: &str,
    preferred_id: Option<String>,
    local_only: bool,
) {
    pending
        .entry(fingerprint)
        .and_modify(|p| {
            p.agents.insert(agent_id.to_string());
            p.sources.insert(source.to_string());
            p.local_only &= local_only;
            if p.preferred_id.is_none() {
                p.preferred_id = preferred_id.clone();
            }
        })
        .or_insert_with(|| PendingHook {
            agents: BTreeSet::from([agent_id.to_string()]),
            sources: BTreeSet::from([source.to_string()]),
            preferred_id,
            local_only,
        });
}

fn normalize_matcher(matcher: Option<&str>) -> Option<String> {
    matcher
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "*")
        .map(str::to_string)
}

fn hook_already_declared(declared_specs: &[HookSpec], fp: &HookFingerprint) -> bool {
    declared_specs.iter().any(|spec| {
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
        let hook_id = preview.hooks[0].id.clone();
        assert!(hook_id.starts_with("imported-pre-tool-use-"), "{hook_id}");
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

        // Selective apply: only the skill and hook, then the MCP server.
        let report = apply_import(
            &engine,
            LedgerScope::Project,
            Some(&ws),
            &preview,
            &ImportSelection {
                skills: Some(vec!["old-skill".into()]),
                mcp: Some(vec![]),
                hooks: Some(vec![hook_id.clone()]),
            },
        )
        .unwrap();
        assert_eq!(report.skills, vec!["old-skill"]);
        assert!(report.mcp.is_empty());
        assert_eq!(report.hooks, vec![hook_id.clone()]);
        let manifest = std::fs::read_to_string(ws.join("skm.toml")).unwrap();
        assert!(manifest.contains("[skills.old-skill]"), "{manifest}");
        assert!(!manifest.contains("[mcp.postgres]"), "{manifest}");

        let report_mcp = apply_import(
            &engine,
            LedgerScope::Project,
            Some(&ws),
            &preview,
            &ImportSelection {
                skills: Some(vec![]),
                mcp: Some(vec!["postgres".into()]),
                hooks: Some(vec![]),
            },
        )
        .unwrap();
        assert_eq!(report_mcp.mcp, vec!["postgres"]);
        let manifest = std::fs::read_to_string(ws.join("skm.toml")).unwrap();
        assert!(manifest.contains("[mcp.postgres]"), "{manifest}");
        assert!(manifest.contains("agents = [\"claude\"]"), "{manifest}");
        assert!(
            manifest.contains(&format!("[hooks.{hook_id}]")),
            "{manifest}"
        );

        // Re-applying a stale preview does not overwrite ids that already appeared.
        let stale = apply_import(
            &engine,
            LedgerScope::Project,
            Some(&ws),
            &preview,
            &ImportSelection {
                skills: Some(vec!["old-skill".into()]),
                mcp: Some(vec![]),
                hooks: Some(vec![]),
            },
        )
        .unwrap_err();
        assert!(
            stale
                .to_string()
                .contains("added to the manifest since preview"),
            "{stale}"
        );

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
        let claude_defaults = serde_json::json!({
            "type": "stdio",
            "command": "npx",
            "args": [],
            "env": {}
        });
        assert!(parse_mcp_value("standard_mcp", &claude_defaults).is_ok());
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

        let grok = serde_json::json!({
            "command": "npx",
            "args": ["srv"],
            "env": { "TOKEN": "${TOKEN}" }
        });
        let spec = parse_mcp_value("grok_toml_mcp", &grok).unwrap();
        assert_eq!(
            spec.env.as_ref().unwrap().get("TOKEN"),
            Some(&"${TOKEN}".to_string())
        );
        let grok_remote = serde_json::json!({
            "url": "https://example.com/mcp",
            "headers": { "Authorization": "Bearer ${TOKEN}" }
        });
        let spec = parse_mcp_value("grok_toml_mcp", &grok_remote).unwrap();
        assert_eq!(
            spec.headers.as_ref().unwrap().get("Authorization"),
            Some(&"Bearer ${TOKEN}".to_string())
        );

        let zed = serde_json::json!({
            "command": "npx",
            "args": ["srv"],
            "env": { "TOKEN": "${TOKEN}" }
        });
        assert!(parse_mcp_value("zed_mcp", &zed).is_ok());

        let copilot = serde_json::json!({
            "type": "local",
            "command": "npx",
            "args": ["srv"]
        });
        assert!(parse_mcp_value("copilot_mcp", &copilot).is_ok());

        let vscode = serde_json::json!({
            "type": "stdio",
            "command": "npx",
            "args": ["srv"],
            "env": { "TOKEN": "${env:TOKEN}" }
        });
        let spec = parse_mcp_value("vscode_mcp", &vscode).unwrap();
        assert_eq!(
            spec.env.as_ref().unwrap().get("TOKEN"),
            Some(&"${TOKEN}".to_string())
        );

        let windsurf = serde_json::json!({
            "command": "npx",
            "args": ["srv"],
            "env": { "TOKEN": "${env:TOKEN}" }
        });
        let spec = parse_mcp_value("windsurf_mcp", &windsurf).unwrap();
        assert_eq!(
            spec.env.as_ref().unwrap().get("TOKEN"),
            Some(&"${TOKEN}".to_string())
        );
        let windsurf_stdio_typed = serde_json::json!({
            "type": "stdio",
            "command": "npx",
            "args": ["srv"]
        });
        assert!(parse_mcp_value("windsurf_mcp", &windsurf_stdio_typed).is_ok());
        let windsurf_remote = serde_json::json!({
            "serverUrl": "https://example.com/mcp",
            "headers": { "Authorization": "Bearer ${env:TOKEN}" }
        });
        let spec = parse_mcp_value("windsurf_mcp", &windsurf_remote).unwrap();
        assert_eq!(spec.url.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(
            spec.headers.as_ref().unwrap().get("Authorization"),
            Some(&"Bearer ${TOKEN}".to_string())
        );
        let windsurf_legacy = serde_json::json!({
            "type": "sse",
            "url": "https://example.com/mcp",
            "headers": { "Authorization": "Bearer ${env:TOKEN}" }
        });
        let spec = parse_mcp_value("windsurf_mcp", &windsurf_legacy).unwrap();
        assert_eq!(spec.transport, Some(McpTransport::Sse));
        assert_eq!(spec.url.as_deref(), Some("https://example.com/mcp"));
    }
    #[test]
    fn import_skips_hook_groups_that_would_duplicate_on_sync() {
        let (tmp, engine) = test_engine();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join(".claude")).unwrap();
        std::fs::write(ws.join("skm.toml"), "schema_version = 1\n").unwrap();
        std::fs::write(
            ws.join(".claude/settings.json"),
            r#"{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "type": "command", "command": "./a.sh" },
          { "type": "command", "command": "./b.sh" }
        ]
      }
    ],
    "Stop": [
      { "hooks": [ { "type": "command", "command": "./stop.sh" } ] }
    ]
  }
}"#,
        )
        .unwrap();
        let preview = preview_import(&engine, LedgerScope::Project, Some(&ws)).unwrap();
        assert!(preview.hooks.is_empty(), "{:?}", preview.hooks);
        let reasons: Vec<&str> = preview
            .skipped
            .iter()
            .filter(|s| s.kind == ImportKind::Hook)
            .map(|s| s.reason.as_str())
            .collect();
        assert!(reasons.iter().any(|r| r.contains("2 hooks")), "{reasons:?}");
        assert!(
            reasons.iter().any(|r| r.contains("no matcher")),
            "{reasons:?}"
        );
    }

    #[test]
    fn import_skips_same_skill_id_with_different_content_across_agents() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_file(),
            "schema_version = 1\n[agents.overrides]\npinned = [\"claude\", \"cursor\"]\nignored = [\"agy\", \"codex\", \"opencode\", \"pi\"]\n",
        )
        .unwrap();
        let engine = Engine::open(paths).unwrap();
        let ws = tmp.path().join("ws");
        for (dir, body) in [
            (".claude/skills/foo", "CLAUDE VERSION"),
            (".cursor/skills/foo", "CURSOR VERSION"),
        ] {
            let leaf = ws.join(dir);
            std::fs::create_dir_all(&leaf).unwrap();
            std::fs::write(
                leaf.join("SKILL.md"),
                format!("---\nname: foo\ndescription: Foo\n---\n{body}\n"),
            )
            .unwrap();
        }
        std::fs::write(ws.join("skm.toml"), "schema_version = 1\n").unwrap();
        let preview = preview_import(&engine, LedgerScope::Project, Some(&ws)).unwrap();
        assert!(preview.skills.is_empty(), "{:?}", preview.skills);
        assert!(
            preview
                .skipped
                .iter()
                .any(|s| s.id.as_deref() == Some("foo")
                    && s.reason.contains("different skill contents")),
            "{:?}",
            preview.skipped
        );
    }

    #[test]
    fn import_sync_resolutions_do_not_adopt_unrelated_conflicts() {
        let (tmp, engine) = test_engine();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join(".claude/skills/bar")).unwrap();
        std::fs::write(
            ws.join(".claude/skills/bar/SKILL.md"),
            "---\nname: bar\ndescription: Hand written\n---\n# Hand\n",
        )
        .unwrap();
        std::fs::create_dir_all(ws.join("vendor/bar")).unwrap();
        std::fs::write(
            ws.join("vendor/bar/SKILL.md"),
            "---\nname: bar\ndescription: Vendor\n---\n# Vendor\n",
        )
        .unwrap();
        std::fs::create_dir_all(ws.join(".claude/skills/newone")).unwrap();
        std::fs::write(
            ws.join(".claude/skills/newone/SKILL.md"),
            "---\nname: newone\ndescription: New\n---\n# New\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("skm.toml"),
            r#"schema_version = 1
[skills.bar]
path = "./vendor/bar"
agents = ["claude"]
"#,
        )
        .unwrap();
        let preview = preview_import(&engine, LedgerScope::Project, Some(&ws)).unwrap();
        assert_eq!(preview.skills.len(), 1);
        assert_eq!(preview.skills[0].id, "newone");
        apply_import(
            &engine,
            LedgerScope::Project,
            Some(&ws),
            &preview,
            &ImportSelection::all(),
        )
        .unwrap();
        let resolutions =
            import_sync_resolutions(&engine, LedgerScope::Project, Some(&ws), &preview).unwrap();
        let report = engine
            .sync(
                LedgerScope::Project,
                Some(&ws),
                &crate::engine::SyncOptions {
                    conflict_resolutions: resolutions,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(
            report.skipped_conflicts >= 1,
            "unrelated bar conflict must remain: {}",
            report.skipped_conflicts
        );
        let bar = std::fs::read_to_string(ws.join(".claude/skills/bar/SKILL.md")).unwrap();
        assert!(bar.contains("# Hand"), "bar was overwritten: {bar}");
    }

    #[test]
    fn claude_project_mcp_servers_matches_workspace_path_variants() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let file = tmp.path().join("claude.json");

        let write = |key: &str| {
            std::fs::write(
                &file,
                serde_json::json!({
                    "projects": {
                        key: {
                            "mcpServers": {
                                "srv": { "command": "probe" }
                            }
                        }
                    }
                })
                .to_string(),
            )
            .unwrap();
        };
        let ws_str = ws.to_string_lossy().replace('\\', "/");

        write(&format!("{ws_str}/"));
        let entries = claude_project_mcp_servers(&file, Some(&ws))
            .unwrap()
            .expect("trailing slash should match");
        assert!(entries.contains_key("srv"), "{entries:?}");

        write(&ws_str.replace('/', "\\"));
        let entries = claude_project_mcp_servers(&file, Some(&ws))
            .unwrap()
            .expect("backslash key should match");
        assert!(entries.contains_key("srv"), "{entries:?}");

        // A symlinked workspace path still matches the canonical key.
        #[cfg(unix)]
        {
            let canonical = ws.canonicalize().unwrap();
            let link = tmp.path().join("ws-link");
            std::os::unix::fs::symlink(&ws, &link).unwrap();
            write(&canonical.to_string_lossy());
            let entries = claude_project_mcp_servers(&file, Some(&link))
                .unwrap()
                .expect("canonical key should match symlinked workspace");
            assert!(entries.contains_key("srv"), "{entries:?}");

            // The reverse also works: a symlink key matches a canonical workspace path.
            write(&link.to_string_lossy());
            let entries = claude_project_mcp_servers(&file, Some(&canonical))
                .unwrap()
                .expect("symlink key should match canonical workspace");
            assert!(entries.contains_key("srv"), "{entries:?}");
        }
    }
}
