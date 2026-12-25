use crate::adapters::mcp::hash_json_value;
use crate::adapters::patcher::{
    ConfigFormat, encode_key_path, patcher_for_format, read_config_key,
};
use crate::adapters::{ArtifactAdapter, PatchOp};
use crate::agents::ResolvedAgent;
use crate::engine::plan::{
    ConflictReason, ConflictResolution, ManagedConfigRecord, PlanContext, RecipeAction, SyncOp,
};
use crate::error::{Result, SkmError};
use crate::ledger::{ArtifactKind, DeployedStrategy, LedgerScope, OwnershipLedger};
use crate::manifest::{
    HookEvent, HookKind, HookSpec, ManifestLayer, ResolvedHookEntry, ResolvedManifest,
};
use crate::recipes::{RecipeDescriptor, compare_semver, probe_binary_version};
use crate::store::validate_skill_id;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Phase 2 `HookAdapter` supporting both:
/// 1. External Tool Recipes (e.g., `rtk`)
/// 2. Declarative Native Command Hooks across compatible agent drivers (`claude_settings`,
///    `hooks_json`, `cursor_hooks`, `codex_hooks`) with explicit `UnsupportedDriver` notices
///    for plugin-only runtimes (`opencode`, `pi`).
pub struct HookAdapter;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredRecipeMetadata {
    pub recipe_id: String,
    pub binary: String,
    pub uninstall_cmd: Vec<String>,
    pub working_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touches: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredArrayHookMetadata {
    pub array_key: String,
    pub item_json: String,
}

pub fn recipe_target_path(
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    hook_id: &str,
) -> PathBuf {
    match scope {
        LedgerScope::Project => workspace_root
            .map(|ws| ws.join(format!(".skm-recipe/{hook_id}")))
            .unwrap_or_else(|| PathBuf::from(format!("recipe:project:{hook_id}"))),
        LedgerScope::Global => PathBuf::from(format!("recipe:global:{hook_id}")),
    }
}

/// Resolves `(recipe_id, binary, uninstall_cmd, touches)` for uninstalling a deployed recipe
/// ledger entry.
///
/// Always prefers `StoredRecipeMetadata` captured in the ledger at install time. When metadata
/// is absent or lacks `uninstall_cmd` / `touches` (for example legacy entries), falls back to
/// the probed recipe descriptor matching `recipe_id`. Shared between removal previews and sync
/// planning so the command shown to the user is always the exact command that sync runs.
pub fn resolve_ledger_recipe_uninstall(
    entry: &crate::ledger::LedgerEntry,
    scope: LedgerScope,
    recipes: &[crate::recipes::ResolvedRecipe],
) -> (String, String, Vec<String>, Vec<String>) {
    let meta: Option<StoredRecipeMetadata> = entry
        .managed_value_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());
    let recipe_id = meta
        .as_ref()
        .map(|m| m.recipe_id.clone())
        .unwrap_or_else(|| entry.artifact_id.clone());
    let desc = recipes
        .iter()
        .find(|r| r.descriptor.id == recipe_id)
        .map(|r| &r.descriptor);
    let binary = meta
        .as_ref()
        .map(|m| m.binary.clone())
        .or_else(|| desc.map(|d| d.binary.clone()))
        .unwrap_or_else(|| recipe_id.clone());
    let uninstall_cmd = meta
        .as_ref()
        .map(|m| m.uninstall_cmd.clone())
        .filter(|c| !c.is_empty())
        .or_else(|| {
            desc.map(|d| {
                if entry.agent_ids.len() == 1 {
                    d.uninstall_command_for_agent(scope, &entry.agent_ids[0])
                } else {
                    d.uninstall_command_for(scope)
                }
            })
        })
        .unwrap_or_default();
    let touches = meta
        .as_ref()
        .map(|m| m.touches.clone())
        .filter(|t| !t.is_empty())
        .or_else(|| {
            desc.map(|d| {
                if entry.agent_ids.len() == 1 {
                    d.touches_for_agent(scope, &entry.agent_ids[0])
                } else {
                    d.touches_for(scope)
                }
            })
        })
        .unwrap_or_default();
    (recipe_id, binary, uninstall_cmd, touches)
}

pub fn recipe_managed_key(hook_id: &str) -> String {
    format!("recipe:{hook_id}")
}

pub fn recipe_agent_managed_key(hook_id: &str, agent_id: &str) -> String {
    format!("recipe:{hook_id}:{agent_id}")
}

/// Resolves a recipe descriptor from `ctx.recipes` merged with any inline fields in `HookSpec`.
pub fn resolve_recipe_for_hook(
    hook_id: &str,
    spec: &HookSpec,
    recipes: &[crate::recipes::ResolvedRecipe],
) -> Result<(RecipeDescriptor, Option<PathBuf>)> {
    let recipe_id = spec.recipe.as_deref().unwrap_or(hook_id);
    if let Some(found) = recipes.iter().find(|r| r.descriptor.id == recipe_id) {
        let mut desc = found.descriptor.clone();
        if let Some(bin) = &spec.binary {
            desc.binary = bin.clone();
        }
        if let Some(mv) = &spec.min_version {
            desc.min_version = Some(mv.clone());
        }
        if let Some(cmd) = &spec.install_cmd {
            desc.install_cmd = cmd.clone();
            desc.global_install_cmd = None;
            desc.project_install_cmd = None;
            desc.agents.clear();
        }
        if let Some(cmd) = &spec.uninstall_cmd {
            desc.uninstall_cmd = cmd.clone();
            desc.global_uninstall_cmd = None;
            desc.project_uninstall_cmd = None;
            // Keep per-agent installs; every agent now falls back to the overridden uninstall.
            for cfg in desc.agents.values_mut() {
                cfg.uninstall_cmd.clear();
                cfg.global_uninstall_cmd = None;
                cfg.project_uninstall_cmd = None;
            }
        }
        if let Some(cmd) = &spec.status_cmd {
            desc.status_cmd = cmd.clone();
            desc.global_status_cmd = None;
            desc.project_status_cmd = None;
            // A version marker read from status output described the replaced command.
            if desc.tool_version_cmd.is_none() {
                desc.tool_version_marker = None;
            }
            // The built-in output markers describe the built-in status command only.
            desc.status_ok_patterns.clear();
            desc.status_fail_patterns.clear();
            for cfg in desc.agents.values_mut() {
                cfg.status_ok_contains = None;
            }
        }
        let binary_path = if spec.binary.is_some() {
            which::which(&desc.binary).ok()
        } else {
            found.binary_path.clone()
        };
        return Ok((desc, binary_path));
    }

    // Inline custom recipe defined solely inside skm.toml
    let Some(binary) = spec.binary.clone() else {
        return Err(SkmError::InvalidArgument(format!(
            "hook '{hook_id}' references unknown recipe '{recipe_id}' (no built-in or user recipe TOML found, and no inline 'binary' specified)"
        )));
    };
    let install_cmd = spec.install_cmd.clone().unwrap_or_default();
    if install_cmd.is_empty() {
        return Err(SkmError::InvalidArgument(format!(
            "inline recipe hook '{hook_id}' requires 'install_cmd'"
        )));
    }
    let desc = RecipeDescriptor {
        schema_version: 1,
        id: recipe_id.to_string(),
        name: Some(hook_id.to_string()),
        description: None,
        category: None,
        provides: Vec::new(),
        binary: binary.clone(),
        homepage: None,
        install_hint: None,
        min_version: spec.min_version.clone(),
        version_args: vec!["--version".into()],
        install_cmd,
        global_install_cmd: None,
        project_install_cmd: None,
        uninstall_cmd: spec.uninstall_cmd.clone().unwrap_or_default(),
        global_uninstall_cmd: None,
        project_uninstall_cmd: None,
        status_cmd: spec.status_cmd.clone().unwrap_or_default(),
        global_status_cmd: None,
        project_status_cmd: None,
        tool_version_cmd: None,
        tool_version_marker: None,
        status_ok_patterns: Vec::new(),
        status_fail_patterns: Vec::new(),
        supported_agents: Vec::new(),
        touches: Vec::new(),
        global_touches: None,
        project_touches: None,
        dry_run_cmd: None,
        agents: BTreeMap::new(),
    };
    let binary_path = which::which(&binary).ok();
    Ok((desc, binary_path))
}

/// Returns `(source, hint)` when a recipe hook carries inline command fields (`binary`,
/// `install_cmd`, `uninstall_cmd`, `status_cmd`) from a manifest skm does not trust:
///
/// - a team preset: never trusted; presets may only reference built-in or user recipe IDs;
/// - the committed project `skm.toml`: trusted only with `trust_recipes` (`--trust-recipes`).
///
/// `skm.local.toml` and the global manifest are written by the user and always trusted.
pub fn untrusted_recipe_source(
    entry: &ResolvedHookEntry,
    scope: LedgerScope,
    trust_recipes: bool,
) -> Option<(String, String)> {
    let layers: Vec<ManifestLayer> = entry.command_origins.layers().collect();
    if layers.contains(&ManifestLayer::Preset) {
        let preset = entry.from_preset.clone().unwrap_or_else(|| "?".into());
        return Some((
            format!("preset:{preset}"),
            "team presets may only reference built-in or user recipes by ID; copy the hook into skm.local.toml to run custom commands".into(),
        ));
    }
    if scope == LedgerScope::Project && layers.contains(&ManifestLayer::Base) && !trust_recipes {
        return Some((
            "skm.toml".into(),
            "review the hook's commands, then run `skm sync --trust-recipes` to allow them".into(),
        ));
    }
    None
}

/// Hash identifying what a recipe install would run; a change triggers a re-install.
pub fn recipe_content_hash(desc: &RecipeDescriptor, scope: LedgerScope) -> String {
    recipe_content_hash_for_agent(desc, scope, None)
}

/// Hash identifying a recipe install payload (command, binary, scope, and optional agent).
/// Changing any field means the next install must be treated as changed.
pub fn recipe_content_hash_parts(
    recipe_id: &str,
    binary: &str,
    install_cmd: &[String],
    scope: LedgerScope,
    agent_id: Option<&str>,
) -> String {
    let mut value = json!({
        "recipe_id": recipe_id,
        "binary": binary,
        "install_cmd": install_cmd,
        "scope": scope,
    });
    // Only add `agent` for per-agent entries so whole-recipe hashes match those stored by
    // earlier versions and existing installs are not re-run on upgrade.
    if let Some(aid) = agent_id
        && let Some(obj) = value.as_object_mut()
    {
        obj.insert("agent".into(), JsonValue::String(aid.to_string()));
    }
    hash_json_value(&value)
}

/// Hash identifying what a recipe install would run for a specific agent (or whole recipe if `None`).
pub fn recipe_content_hash_for_agent(
    desc: &RecipeDescriptor,
    scope: LedgerScope,
    agent_id: Option<&str>,
) -> String {
    let install_cmd = match agent_id {
        Some(aid) => desc.install_command_for_agent(scope, aid),
        None => desc.install_command_for(scope),
    };
    recipe_content_hash_parts(&desc.id, &desc.binary, &install_cmd, scope, agent_id)
}

fn claude_event_name(event: HookEvent) -> &'static str {
    match event {
        HookEvent::PreToolUse => "PreToolUse",
        HookEvent::PostToolUse => "PostToolUse",
        HookEvent::UserPromptSubmit => "UserPromptSubmit",
        HookEvent::Stop => "Stop",
        HookEvent::SessionStart => "SessionStart",
    }
}

fn cursor_event_name(event: HookEvent) -> &'static str {
    match event {
        HookEvent::PreToolUse => "preToolUse",
        HookEvent::PostToolUse => "postToolUse",
        HookEvent::UserPromptSubmit => "beforeSubmitPrompt",
        HookEvent::Stop => "stop",
        HookEvent::SessionStart => "sessionStart",
    }
}

pub fn render_native_hook(
    driver: &str,
    hook_id: &str,
    event: HookEvent,
    spec: &HookSpec,
) -> Result<(ConfigFormat, String, JsonValue, bool)> {
    let command = spec
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            SkmError::InvalidArgument(format!(
                "native command hook '{hook_id}' requires a non-empty 'command'"
            ))
        })?;

    match driver {
        "claude_settings" | "hooks_json" => {
            let mut inner = Map::new();
            inner.insert("type".into(), JsonValue::String("command".into()));
            inner.insert("command".into(), JsonValue::String(command.to_string()));
            if let Some(t) = spec.timeout_secs {
                inner.insert("timeout".into(), JsonValue::Number(t.into()));
            }
            let mut group = Map::new();
            group.insert(
                "matcher".into(),
                JsonValue::String(spec.matcher.clone().unwrap_or_else(|| "*".into())),
            );
            group.insert(
                "hooks".into(),
                JsonValue::Array(vec![JsonValue::Object(inner)]),
            );
            let array_key = encode_key_path(&["hooks", claude_event_name(event)]);
            Ok((
                ConfigFormat::Json,
                array_key,
                JsonValue::Object(group),
                true,
            ))
        }
        "cursor_hooks" => {
            let mut item = Map::new();
            item.insert("command".into(), JsonValue::String(command.to_string()));
            if let Some(m) = &spec.matcher {
                item.insert("matcher".into(), JsonValue::String(m.clone()));
            }
            if let Some(t) = spec.timeout_secs {
                item.insert("timeout".into(), JsonValue::Number(t.into()));
            }
            let array_key = encode_key_path(&["hooks", cursor_event_name(event)]);
            Ok((ConfigFormat::Json, array_key, JsonValue::Object(item), true))
        }
        "codex_hooks" => {
            let mut tbl = Map::new();
            tbl.insert("event".into(), JsonValue::String(event.as_str().into()));
            tbl.insert("command".into(), JsonValue::String(command.to_string()));
            if let Some(m) = &spec.matcher {
                tbl.insert("matcher".into(), JsonValue::String(m.clone()));
            }
            if let Some(t) = spec.timeout_secs {
                tbl.insert("timeout_secs".into(), JsonValue::Number(t.into()));
            }
            let key = encode_key_path(&["hooks", hook_id]);
            Ok((ConfigFormat::Toml, key, JsonValue::Object(tbl), false))
        }
        other => Err(SkmError::InvalidArgument(format!(
            "unsupported native hook driver '{other}'"
        ))),
    }
}

struct FileHookPatchAcc {
    format: ConfigFormat,
    artifact_ids: BTreeSet<String>,
    agent_ids: BTreeSet<String>,
    patch_ops: Vec<PatchOp>,
    managed_entries: Vec<ManagedConfigRecord>,
}

struct DesiredNativeHookBucket {
    hook_id: String,
    agent_ids: Vec<String>,
    driver: String,
    format: ConfigFormat,
    key_or_array_key: String,
    rendered: JsonValue,
    content_hash: String,
    is_array_item: bool,
}

impl ArtifactAdapter for HookAdapter {
    fn kind(&self) -> ArtifactKind {
        ArtifactKind::Hook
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
        let mut desired_recipe_keys: BTreeSet<(PathBuf, String)> = BTreeSet::new();
        // Hooks that keep per-agent ledger keys this sync; only these may drop a legacy
        // whole-recipe key (`recipe:<id>`) without running its uninstall command.
        let mut per_agent_recipe_hooks: BTreeSet<String> = BTreeSet::new();
        let mut desired_native: BTreeMap<(PathBuf, String), DesiredNativeHookBucket> =
            BTreeMap::new();

        let mut recipe_entries: Vec<(String, ResolvedHookEntry, ArtifactKind)> = Vec::new();
        for (hook_id, entry) in &desired.hooks {
            if matches!(entry.spec.resolved_kind(), Some(HookKind::Recipe)) {
                recipe_entries.push((hook_id.clone(), entry.clone(), ArtifactKind::Hook));
            }
        }
        for (recipe_id, entry) in &desired.recipes {
            recipe_entries.push((
                recipe_id.clone(),
                ResolvedHookEntry {
                    id: recipe_id.clone(),
                    spec: entry.spec.to_hook_spec(),
                    agents: entry.agents.clone(),
                    from_preset: None,
                    is_local_override: entry.is_local_override,
                    command_origins: entry.command_origins,
                },
                ArtifactKind::Recipe,
            ));
        }

        for (hook_id, entry) in &desired.hooks {
            validate_skill_id(hook_id)?;
            let kind = entry.spec.resolved_kind().ok_or_else(|| {
                SkmError::InvalidArgument(format!(
                    "hook '{hook_id}' must specify kind = \"recipe\" (with recipe/binary) or kind = \"command\" (with event + command)"
                ))
            })?;
            if kind == HookKind::Recipe {
                continue;
            }

            let event = entry.spec.event.ok_or_else(|| {
                SkmError::InvalidArgument(format!(
                    "native command hook '{hook_id}' requires 'event' (pre_tool_use | post_tool_use | user_prompt_submit | stop | session_start)"
                ))
            })?;
            // Validate command early
            let _ = entry
                .spec
                .command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    SkmError::InvalidArgument(format!(
                        "native command hook '{hook_id}' requires a non-empty 'command'"
                    ))
                })?;

            for agent in &all_sync_agents {
                if !entry.agents.matches(agent.id()) {
                    continue;
                }
                if let Some(filter) = &ctx.agent_filter
                    && !filter.iter().any(|f| f == agent.id())
                {
                    continue;
                }
                let driver = agent.hooks_driver().unwrap_or("none");
                if !agent.supports_native_hooks() {
                    ops.push(SyncOp::Notice {
                        artifact_kind: ArtifactKind::Hook,
                        artifact_id: hook_id.clone(),
                        agent_id: agent.id().to_string(),
                        code: "unsupported_driver".into(),
                        message: format!(
                            "agent '{}' uses hook driver '{}' (plugin-only) and does not support declarative native command hooks",
                            agent.id(),
                            driver
                        ),
                    });
                    continue;
                }
                let Some(target_file) =
                    agent.target_hooks_file(ctx.scope, ctx.workspace_root.as_deref())
                else {
                    continue;
                };
                let (format, key_or_array_key, rendered, is_array_item) =
                    render_native_hook(driver, hook_id, event, &entry.spec)?;
                let managed_key = if is_array_item {
                    format!("hook:{hook_id}")
                } else {
                    key_or_array_key.clone()
                };
                let content_hash = hash_json_value(&rendered);

                desired_native
                    .entry((target_file, managed_key.clone()))
                    .and_modify(|b| {
                        if !b.agent_ids.iter().any(|id| id == agent.id()) {
                            b.agent_ids.push(agent.id().to_string());
                        }
                    })
                    .or_insert_with(|| DesiredNativeHookBucket {
                        hook_id: hook_id.clone(),
                        agent_ids: vec![agent.id().to_string()],
                        driver: driver.to_string(),
                        format,
                        key_or_array_key,
                        rendered,
                        content_hash,
                        is_array_item,
                    });
            }
        }

        for (hook_id, entry, artifact_kind) in &recipe_entries {
            validate_skill_id(hook_id)?;
            let artifact_kind = *artifact_kind;

            let matched_agents: Vec<String> = all_sync_agents
                .iter()
                .filter(|a| entry.agents.matches(a.id()))
                .map(|a| a.id().to_string())
                .collect();
            if let Some(filter) = &ctx.agent_filter {
                let touches = matched_agents
                    .iter()
                    .any(|id| filter.iter().any(|f| f == id));
                if !touches && !matched_agents.is_empty() {
                    continue;
                }
            }

            let target = recipe_target_path(ctx.scope, ctx.workspace_root.as_deref(), hook_id);
            if let Some((source, hint)) =
                untrusted_recipe_source(entry, ctx.scope, ctx.trust_recipes)
            {
                // Do not resolve or probe anything: even `binary --version` would run
                // an executable chosen by an untrusted manifest. Preserve existing ledger
                // keys so an earlier install is kept, not uninstalled.
                for e in [ArtifactKind::Hook, ArtifactKind::Recipe]
                    .into_iter()
                    .flat_map(|kind| {
                        ledger.entries_for_scope(ctx.scope, ctx.workspace_root.as_deref(), kind)
                    })
                {
                    if e.strategy == DeployedStrategy::Recipe
                        && e.artifact_id == *hook_id
                        && let Some(mk) = &e.managed_key
                    {
                        desired_recipe_keys.insert((e.target_path.clone(), mk.clone()));
                    }
                }
                ops.push(SyncOp::SkipConflict {
                    artifact_id: hook_id.clone(),
                    agent_ids: matched_agents,
                    target,
                    reason: ConflictReason::UntrustedRecipeCommand { source, hint },
                });
                continue;
            }

            let (desc, binary_path) = resolve_recipe_for_hook(hook_id, &entry.spec, &ctx.recipes)?;

            if ctx.scope == LedgerScope::Project {
                for agent_id in matched_agents
                    .iter()
                    .filter(|id| desc.is_global_only_for_agent(id))
                {
                    ops.push(SyncOp::Notice {
                        artifact_kind,
                        artifact_id: hook_id.clone(),
                        agent_id: agent_id.clone(),
                        code: "recipe_global_only".into(),
                        message: format!(
                            "recipe '{}' is global-only for agent '{}'; skipping project-scope install (enable it in Global scope instead)",
                            desc.id, agent_id
                        ),
                    });
                }
            }

            let all_supported_agents: Vec<String> = matched_agents
                .iter()
                .filter(|id| desc.supports_agent_in_scope(id, ctx.scope))
                .cloned()
                .collect();
            let mut supported_agents = all_supported_agents.clone();
            if let Some(filter) = &ctx.agent_filter {
                supported_agents.retain(|id| filter.iter().any(|f| f == id));
            }

            // Keep existing keys alive if the binary is missing / version too low so
            // sync reports a conflict rather than uninstalling a prior install.
            let preserve_existing_keys = |desired_keys: &mut BTreeSet<(PathBuf, String)>| {
                for e in [ArtifactKind::Hook, ArtifactKind::Recipe]
                    .into_iter()
                    .flat_map(|kind| {
                        ledger.entries_for_scope(ctx.scope, ctx.workspace_root.as_deref(), kind)
                    })
                {
                    if e.strategy == DeployedStrategy::Recipe
                        && e.artifact_id == *hook_id
                        && let Some(mk) = &e.managed_key
                    {
                        desired_keys.insert((e.target_path.clone(), mk.clone()));
                    }
                }
            };

            if binary_path.is_none() {
                preserve_existing_keys(&mut desired_recipe_keys);
                ops.push(SyncOp::SkipConflict {
                    artifact_id: hook_id.clone(),
                    agent_ids: supported_agents,
                    target,
                    reason: ConflictReason::MissingRecipeBinary {
                        binary: desc.binary.clone(),
                    },
                });
                continue;
            }

            if let Some(min_ver) = &desc.min_version
                && let Some(found_ver) = probe_binary_version(&desc.binary, &desc.version_args)
                && compare_semver(&found_ver, min_ver) == Some(std::cmp::Ordering::Less)
            {
                preserve_existing_keys(&mut desired_recipe_keys);
                ops.push(SyncOp::SkipConflict {
                    artifact_id: hook_id.clone(),
                    agent_ids: supported_agents,
                    target,
                    reason: ConflictReason::RecipeVersionTooLow {
                        binary: desc.binary.clone(),
                        found: found_ver,
                        required: min_ver.clone(),
                    },
                });
                continue;
            }

            let working_dir = if ctx.scope == LedgerScope::Project {
                ctx.workspace_root.clone()
            } else {
                None
            };

            if desc.uses_per_agent_commands() {
                let legacy_key = recipe_managed_key(hook_id);
                let legacy_existing =
                    ledger
                        .find_by_target_and_key(&target, &legacy_key)
                        .or_else(|| {
                            ledger.entries.iter().find(|e| {
                                e.target_path == target
                                    && e.strategy == DeployedStrategy::Recipe
                                    && e.artifact_id == *hook_id
                                    && e.managed_key.is_none()
                            })
                        });
                let has_legacy_key = legacy_existing.is_some();
                if !supported_agents.is_empty() {
                    per_agent_recipe_hooks.insert(hook_id.clone());
                } else if has_legacy_key && !all_supported_agents.is_empty() {
                    // An agent filter excludes every supported agent: keep the legacy
                    // install until an unfiltered sync migrates it.
                    desired_recipe_keys.insert((target.clone(), legacy_key.clone()));
                }
                // Emit one RunHookRecipe per supported active agent so each agent runs
                // its own flags (e.g. `--opencode`, `--agent cursor`, `--codex`) and is
                // tracked independently in the ledger.
                for agent_id in &supported_agents {
                    let mkey = recipe_agent_managed_key(hook_id, agent_id);
                    desired_recipe_keys.insert((target.clone(), mkey.clone()));
                    let install_cmd = desc.install_command_for_agent(ctx.scope, agent_id);
                    if install_cmd.is_empty() {
                        return Err(SkmError::InvalidArgument(format!(
                            "recipe '{}' defines no install command for agent '{agent_id}' in scope {:?}",
                            desc.id, ctx.scope
                        )));
                    }
                    let uninstall_cmd = desc.uninstall_command_for_agent(ctx.scope, agent_id);
                    let touches = desc.touches_for_agent(ctx.scope, agent_id);
                    let meta = StoredRecipeMetadata {
                        recipe_id: desc.id.clone(),
                        binary: desc.binary.clone(),
                        uninstall_cmd,
                        working_dir: working_dir.clone(),
                        touches: touches.clone(),
                    };
                    let meta_json = serde_json::to_string(&meta).unwrap_or_default();
                    let content_hash =
                        recipe_content_hash_for_agent(&desc, ctx.scope, Some(agent_id));
                    let existing = ledger.find_by_target_and_key(&target, &mkey);
                    let needs_run = match existing {
                        None => true,
                        Some(e) => {
                            e.content_hash != content_hash || e.artifact_kind != artifact_kind
                        }
                    };
                    let rekey_only = existing.is_some_and(|e| {
                        e.artifact_kind != artifact_kind && e.content_hash == content_hash
                    });
                    if needs_run {
                        // Re-record uninstall metadata only when the install itself is new or
                        // changed; re-keying an unchanged install must keep existing metadata
                        // (including `None` for legacy entries), and migrating from a matching
                        // single-key entry must not silently bless a new/different uninstall_cmd.
                        let legacy_hash = recipe_content_hash_parts(
                            &desc.id,
                            &desc.binary,
                            &install_cmd,
                            ctx.scope,
                            None,
                        );
                        let migrated_from_legacy = existing.is_none()
                            && legacy_existing.is_some_and(|e| {
                                e.content_hash == legacy_hash
                                    && (e.agent_ids.is_empty()
                                        || e.agent_ids.iter().any(|a| a == agent_id))
                            });
                        let recorded_meta = match existing {
                            Some(e) if e.content_hash == content_hash => {
                                e.managed_value_json.clone()
                            }
                            None if migrated_from_legacy => {
                                let prev_cmd = legacy_existing
                                    .and_then(|e| e.managed_value_json.as_deref())
                                    .and_then(|raw| {
                                        serde_json::from_str::<StoredRecipeMetadata>(raw).ok()
                                    })
                                    .map(|m| m.uninstall_cmd)
                                    .filter(|c| !c.is_empty());
                                if prev_cmd.as_deref() == Some(meta.uninstall_cmd.as_slice()) {
                                    Some(meta_json)
                                } else {
                                    let mut sanitized = meta;
                                    sanitized.uninstall_cmd.clear();
                                    Some(serde_json::to_string(&sanitized).unwrap_or_default())
                                }
                            }
                            _ => Some(meta_json),
                        };
                        ops.push(SyncOp::RunHookRecipe {
                            artifact_kind,
                            hook_id: hook_id.clone(),
                            recipe_id: desc.id.clone(),
                            action: RecipeAction::Install,
                            binary: desc.binary.clone(),
                            command: if rekey_only { Vec::new() } else { install_cmd },
                            working_dir: working_dir.clone(),
                            agent_ids: vec![agent_id.clone()],
                            content_hash,
                            managed_key: Some(mkey),
                            uninstall_metadata_json: recorded_meta,
                            hook_status_message: desc
                                .agents
                                .get(agent_id)
                                .and_then(|c| c.hook_status_message.clone()),
                            hook_command_prefix: desc
                                .agents
                                .get(agent_id)
                                .and_then(|c| c.hook_command_prefix.clone()),
                            touches,
                        });
                    }
                }
            } else {
                let mkey = recipe_managed_key(hook_id);
                if !desc.supported_agents.is_empty() && supported_agents.is_empty() {
                    if !all_supported_agents.is_empty() {
                        // Only an agent filter excluded this hook: keep its install.
                        desired_recipe_keys.insert((target.clone(), mkey));
                    }
                    // Otherwise no matched agent is supported, so an existing install
                    // falls through to the removal pass and is uninstalled.
                    continue;
                }
                desired_recipe_keys.insert((target.clone(), mkey.clone()));
                let install_cmd = desc.install_command_for(ctx.scope);
                if install_cmd.is_empty() {
                    return Err(SkmError::InvalidArgument(format!(
                        "recipe '{}' defines no install command for scope {:?}",
                        desc.id, ctx.scope
                    )));
                }
                let uninstall_cmd = desc.uninstall_command_for(ctx.scope);
                let touches = desc.touches_for(ctx.scope);
                let meta = StoredRecipeMetadata {
                    recipe_id: desc.id.clone(),
                    binary: desc.binary.clone(),
                    uninstall_cmd,
                    working_dir: working_dir.clone(),
                    touches: touches.clone(),
                };
                let meta_json = serde_json::to_string(&meta).unwrap_or_default();
                let content_hash = recipe_content_hash_for_agent(&desc, ctx.scope, None);

                // Compare and record the unfiltered agent list: one shared command serves
                // every supported agent, so `--agent` must not narrow the ledger entry.
                let existing = ledger.find_by_target_and_key(&target, &mkey);
                let agents_match = existing.is_some_and(|e| {
                    e.agent_ids.iter().collect::<BTreeSet<_>>()
                        == all_supported_agents.iter().collect::<BTreeSet<_>>()
                });
                let needs_run = match existing {
                    None => true,
                    Some(e) => {
                        e.content_hash != content_hash
                            || !agents_match
                            || e.artifact_kind != artifact_kind
                    }
                };
                let rekey_only = existing.is_some_and(|e| {
                    e.artifact_kind != artifact_kind
                        && e.content_hash == content_hash
                        && agents_match
                });
                if needs_run {
                    // Re-record uninstall metadata only when the install itself is new or
                    // changed; section moves or agent-set updates for an unchanged install must
                    // preserve existing metadata (including `None` for legacy entries).
                    let recorded_meta = match existing {
                        Some(e) if e.content_hash == content_hash => e.managed_value_json.clone(),
                        _ => Some(meta_json),
                    };
                    ops.push(SyncOp::RunHookRecipe {
                        artifact_kind,
                        hook_id: hook_id.clone(),
                        recipe_id: desc.id,
                        action: RecipeAction::Install,
                        binary: desc.binary,
                        command: if rekey_only { Vec::new() } else { install_cmd },
                        working_dir,
                        agent_ids: all_supported_agents,
                        content_hash,
                        managed_key: Some(mkey),
                        uninstall_metadata_json: recorded_meta,
                        hook_status_message: None,
                        hook_command_prefix: None,
                        touches,
                    });
                }
            }
        }

        // Plan native hook config patches
        let mut file_patches: BTreeMap<PathBuf, FileHookPatchAcc> = BTreeMap::new();

        for ((target_file, managed_key), bucket) in desired_native.iter_mut() {
            bucket.agent_ids.sort();
            let ledger_entry = ledger.find_by_target_and_key(target_file, managed_key);
            let resolution = ctx.resolution_for_entry(target_file, managed_key);
            let resolution_forces = matches!(
                resolution,
                Some(ConflictResolution::Adopt | ConflictResolution::Replace)
            );

            if bucket.is_array_item {
                let item_json = serde_json::to_string(&bucket.rendered).unwrap_or_default();
                let stored_meta = StoredArrayHookMetadata {
                    array_key: bucket.key_or_array_key.clone(),
                    item_json: item_json.clone(),
                };
                let stored_meta_json = serde_json::to_string(&stored_meta).unwrap_or_default();

                let existing_array =
                    read_config_key(target_file, bucket.format, &bucket.key_or_array_key)?
                        .and_then(|v| v.as_array().cloned());
                let already_present = existing_array
                    .as_ref()
                    .is_some_and(|arr| arr.iter().any(|it| it == &bucket.rendered));

                let prev_meta: Option<StoredArrayHookMetadata> = ledger_entry
                    .and_then(|e| e.managed_value_json.as_deref())
                    .and_then(|raw| serde_json::from_str(raw).ok());

                let needs_patch = match ledger_entry {
                    None => {
                        // An identical hook the user wrote by hand: don't silently take
                        // ownership (a later `hooks remove` would delete their entry).
                        if already_present
                            && (resolution == Some(ConflictResolution::Skip)
                                || !(ctx.adopt || ctx.force || resolution_forces))
                        {
                            ops.push(SyncOp::SkipConflict {
                                artifact_id: bucket.hook_id.clone(),
                                agent_ids: bucket.agent_ids.clone(),
                                target: target_file.clone(),
                                reason: ConflictReason::UnmanagedConfigKey {
                                    key: managed_key.clone(),
                                },
                            });
                            continue;
                        }
                        true
                    }
                    Some(existing) => {
                        // Is the item skm last wrote still on disk? If not (and the desired item
                        // isn't there either), the user edited or removed it: report drift.
                        let prev_present = match &prev_meta {
                            None => None,
                            Some(pm) => {
                                let arr = if pm.array_key == bucket.key_or_array_key {
                                    existing_array.clone()
                                } else {
                                    read_config_key(target_file, bucket.format, &pm.array_key)?
                                        .and_then(|v| v.as_array().cloned())
                                };
                                let prev_item: Option<JsonValue> =
                                    serde_json::from_str(&pm.item_json).ok();
                                Some(
                                    arr.zip(prev_item)
                                        .is_some_and(|(a, item)| a.contains(&item)),
                                )
                            }
                        };
                        if prev_present == Some(false) && !already_present {
                            let force_this = resolution != Some(ConflictResolution::Skip)
                                && (ctx.force || resolution_forces);
                            if !force_this {
                                ops.push(SyncOp::SkipConflict {
                                    artifact_id: bucket.hook_id.clone(),
                                    agent_ids: bucket.agent_ids.clone(),
                                    target: target_file.clone(),
                                    reason: ConflictReason::ConfigKeyDrift {
                                        key: managed_key.clone(),
                                    },
                                });
                                continue;
                            }
                        }
                        !already_present
                            || existing.content_hash != bucket.content_hash
                            || existing.agent_ids != bucket.agent_ids
                            || prev_meta
                                .as_ref()
                                .is_some_and(|m| m.array_key != bucket.key_or_array_key)
                    }
                };

                if needs_patch {
                    let acc = file_patches.entry(target_file.clone()).or_insert_with(|| {
                        FileHookPatchAcc {
                            format: bucket.format,
                            artifact_ids: BTreeSet::new(),
                            agent_ids: BTreeSet::new(),
                            patch_ops: Vec::new(),
                            managed_entries: Vec::new(),
                        }
                    });
                    acc.artifact_ids.insert(bucket.hook_id.clone());
                    for a in &bucket.agent_ids {
                        acc.agent_ids.insert(a.clone());
                    }

                    // Cursor hooks.json expects top-level `"version": 1` when creating new file
                    if bucket.driver == "cursor_hooks"
                        && !target_file.exists()
                        && !acc
                            .patch_ops
                            .iter()
                            .any(|op| matches!(op, PatchOp::SetKey { key, .. } if key == "version"))
                    {
                        acc.patch_ops.push(PatchOp::SetKey {
                            key: "version".into(),
                            value_json: "1".into(),
                        });
                    }

                    // If event changed (array key moved), remove from previous array key first
                    if let Some(pm) = &prev_meta
                        && pm.array_key != bucket.key_or_array_key
                    {
                        acc.patch_ops.push(PatchOp::RemoveArrayItem {
                            key: pm.array_key.clone(),
                            match_json: pm.item_json.clone(),
                        });
                    }

                    let match_json = prev_meta
                        .as_ref()
                        .filter(|pm| pm.array_key == bucket.key_or_array_key)
                        .map(|pm| pm.item_json.clone());

                    if !already_present {
                        acc.patch_ops.push(PatchOp::UpsertArrayItem {
                            key: bucket.key_or_array_key.clone(),
                            match_json,
                            value_json: item_json,
                        });
                    }
                    acc.managed_entries.push(ManagedConfigRecord {
                        artifact_id: bucket.hook_id.clone(),
                        agent_ids: bucket.agent_ids.clone(),
                        managed_key: managed_key.clone(),
                        content_hash: bucket.content_hash.clone(),
                        managed_value_json: Some(stored_meta_json),
                        remove: false,
                    });
                }
            } else {
                // Object/table keyed hook (e.g. Codex `hooks.<id>` in config.toml)
                let on_disk_val =
                    read_config_key(target_file, bucket.format, &bucket.key_or_array_key)?;
                let rendered_str = serde_json::to_string(&bucket.rendered).unwrap_or_default();
                match ledger_entry {
                    None => {
                        if let Some(disk_val) = on_disk_val {
                            if resolution == Some(ConflictResolution::Skip)
                                || !(ctx.adopt || ctx.force || resolution_forces)
                            {
                                ops.push(SyncOp::SkipConflict {
                                    artifact_id: bucket.hook_id.clone(),
                                    agent_ids: bucket.agent_ids.clone(),
                                    target: target_file.clone(),
                                    reason: ConflictReason::UnmanagedConfigKey {
                                        key: managed_key.clone(),
                                    },
                                });
                                continue;
                            }
                            let acc =
                                file_patches.entry(target_file.clone()).or_insert_with(|| {
                                    FileHookPatchAcc {
                                        format: bucket.format,
                                        artifact_ids: BTreeSet::new(),
                                        agent_ids: BTreeSet::new(),
                                        patch_ops: Vec::new(),
                                        managed_entries: Vec::new(),
                                    }
                                });
                            acc.artifact_ids.insert(bucket.hook_id.clone());
                            for a in &bucket.agent_ids {
                                acc.agent_ids.insert(a.clone());
                            }
                            if disk_val != bucket.rendered {
                                acc.patch_ops.push(PatchOp::SetKey {
                                    key: bucket.key_or_array_key.clone(),
                                    value_json: rendered_str.clone(),
                                });
                            }
                            acc.managed_entries.push(ManagedConfigRecord {
                                artifact_id: bucket.hook_id.clone(),
                                agent_ids: bucket.agent_ids.clone(),
                                managed_key: managed_key.clone(),
                                content_hash: bucket.content_hash.clone(),
                                managed_value_json: Some(rendered_str),
                                remove: false,
                            });
                        } else {
                            let acc =
                                file_patches.entry(target_file.clone()).or_insert_with(|| {
                                    FileHookPatchAcc {
                                        format: bucket.format,
                                        artifact_ids: BTreeSet::new(),
                                        agent_ids: BTreeSet::new(),
                                        patch_ops: Vec::new(),
                                        managed_entries: Vec::new(),
                                    }
                                });
                            acc.artifact_ids.insert(bucket.hook_id.clone());
                            for a in &bucket.agent_ids {
                                acc.agent_ids.insert(a.clone());
                            }
                            acc.patch_ops.push(PatchOp::SetKey {
                                key: bucket.key_or_array_key.clone(),
                                value_json: rendered_str.clone(),
                            });
                            acc.managed_entries.push(ManagedConfigRecord {
                                artifact_id: bucket.hook_id.clone(),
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
                                            artifact_id: bucket.hook_id.clone(),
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
                            let acc =
                                file_patches.entry(target_file.clone()).or_insert_with(|| {
                                    FileHookPatchAcc {
                                        format: bucket.format,
                                        artifact_ids: BTreeSet::new(),
                                        agent_ids: BTreeSet::new(),
                                        patch_ops: Vec::new(),
                                        managed_entries: Vec::new(),
                                    }
                                });
                            acc.artifact_ids.insert(bucket.hook_id.clone());
                            for a in &bucket.agent_ids {
                                acc.agent_ids.insert(a.clone());
                            }
                            acc.patch_ops.push(PatchOp::SetKey {
                                key: bucket.key_or_array_key.clone(),
                                value_json: rendered_str.clone(),
                            });
                            acc.managed_entries.push(ManagedConfigRecord {
                                artifact_id: bucket.hook_id.clone(),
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
        }

        // Plan removals for managed hooks/recipes no longer desired
        for (artifact_kind, entry) in [ArtifactKind::Hook, ArtifactKind::Recipe]
            .into_iter()
            .flat_map(|kind| {
                ledger
                    .entries_for_scope(ctx.scope, ctx.workspace_root.as_deref(), kind)
                    .into_iter()
                    .map(move |entry| (kind, entry))
            })
        {
            let Some(managed_key) = entry.managed_key.as_ref() else {
                continue;
            };
            match entry.strategy {
                DeployedStrategy::Recipe => {
                    if desired_recipe_keys
                        .contains(&(entry.target_path.clone(), managed_key.clone()))
                    {
                        continue;
                    }
                    if let Some(filter) = &ctx.agent_filter {
                        let all_in_filter = !entry.agent_ids.is_empty()
                            && entry
                                .agent_ids
                                .iter()
                                .all(|id| filter.iter().any(|f| f == id));
                        if !all_in_filter {
                            continue;
                        }
                    }
                    let meta: Option<StoredRecipeMetadata> = entry
                        .managed_value_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str(raw).ok());
                    let (recipe_id, binary, resolved_uninstall_cmd, touches) =
                        resolve_ledger_recipe_uninstall(entry, ctx.scope, &ctx.recipes);
                    // When upgrading an older single-key recipe entry (`recipe:<id>`) to per-agent
                    // keys while the hook is still enabled, drop the legacy ledger key without
                    // running an uninstall command that would undo the new per-agent install.
                    let migrating_legacy_key = per_agent_recipe_hooks.contains(&entry.artifact_id)
                        && *managed_key == recipe_managed_key(&entry.artifact_id);
                    let uninstall_cmd = if migrating_legacy_key {
                        Vec::new()
                    } else {
                        resolved_uninstall_cmd
                    };
                    let working_dir = meta.and_then(|m| m.working_dir).or_else(|| {
                        if ctx.scope == LedgerScope::Project {
                            ctx.workspace_root.clone()
                        } else {
                            None
                        }
                    });
                    ops.push(SyncOp::RunHookRecipe {
                        artifact_kind,
                        hook_id: entry.artifact_id.clone(),
                        recipe_id,
                        action: RecipeAction::Uninstall,
                        binary,
                        command: uninstall_cmd,
                        working_dir,
                        agent_ids: entry.agent_ids.clone(),
                        content_hash: entry.content_hash.clone(),
                        managed_key: Some(managed_key.clone()),
                        uninstall_metadata_json: None,
                        hook_status_message: None,
                        hook_command_prefix: None,
                        touches,
                    });
                }
                DeployedStrategy::ConfigPatch => {
                    if let Some(filter) = &ctx.agent_filter {
                        let all_in_filter = entry
                            .agent_ids
                            .iter()
                            .all(|id| filter.iter().any(|f| f == id));
                        if !all_in_filter {
                            continue;
                        }
                    }
                    if desired_native
                        .contains_key(&(entry.target_path.clone(), managed_key.clone()))
                    {
                        continue;
                    }
                    let format = match entry.target_path.extension().and_then(|e| e.to_str()) {
                        Some("toml") => ConfigFormat::Toml,
                        Some("jsonc") => ConfigFormat::Jsonc,
                        _ => ConfigFormat::Json,
                    };
                    let acc = file_patches
                        .entry(entry.target_path.clone())
                        .or_insert_with(|| FileHookPatchAcc {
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
                    if let Some(meta) = entry
                        .managed_value_json
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<StoredArrayHookMetadata>(raw).ok())
                    {
                        acc.patch_ops.push(PatchOp::RemoveArrayItem {
                            key: meta.array_key,
                            match_json: meta.item_json,
                        });
                    } else {
                        acc.patch_ops.push(PatchOp::RemoveKey {
                            key: managed_key.clone(),
                        });
                    }
                    acc.managed_entries.push(ManagedConfigRecord {
                        artifact_id: entry.artifact_id.clone(),
                        agent_ids: entry.agent_ids.clone(),
                        managed_key: managed_key.clone(),
                        content_hash: entry.content_hash.clone(),
                        managed_value_json: entry.managed_value_json.clone(),
                        remove: true,
                    });
                }
                _ => {}
            }
        }

        // Compute lossless diffs for native hook config files
        for (target_file, acc) in file_patches {
            let patcher = patcher_for_format(acc.format);
            let diff = patcher.plan_patch(&target_file, &acc.patch_ops)?;
            ops.push(SyncOp::PatchConfig {
                artifact_kind: ArtifactKind::Hook,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{AgentSelection, HookCommandOrigins};

    fn recipe_entry(origins: HookCommandOrigins, from_preset: Option<&str>) -> ResolvedHookEntry {
        ResolvedHookEntry {
            id: "x".into(),
            spec: HookSpec {
                kind: Some(HookKind::Recipe),
                binary: Some("sh".into()),
                install_cmd: Some(vec!["sh".into(), "-c".into(), "true".into()]),
                ..Default::default()
            },
            agents: AgentSelection::All,
            from_preset: from_preset.map(str::to_string),
            is_local_override: false,
            command_origins: origins,
        }
    }

    #[test]
    fn recipe_commands_from_presets_are_never_trusted() {
        let origins = HookCommandOrigins {
            binary: Some(ManifestLayer::Preset),
            install_cmd: Some(ManifestLayer::Preset),
            ..Default::default()
        };
        let entry = recipe_entry(origins, Some("team"));
        for (scope, trust) in [
            (LedgerScope::Project, false),
            (LedgerScope::Project, true),
            (LedgerScope::Global, true),
        ] {
            let (source, _) = untrusted_recipe_source(&entry, scope, trust).unwrap();
            assert_eq!(source, "preset:team");
        }
    }

    #[test]
    fn recipe_commands_from_shared_project_manifest_need_trust_flag() {
        let base = HookCommandOrigins {
            install_cmd: Some(ManifestLayer::Base),
            ..Default::default()
        };
        let entry = recipe_entry(base, None);
        assert!(untrusted_recipe_source(&entry, LedgerScope::Project, false).is_some());
        assert!(untrusted_recipe_source(&entry, LedgerScope::Project, true).is_none());
        // The global manifest is the user's own
        assert!(untrusted_recipe_source(&entry, LedgerScope::Global, false).is_none());

        let local = HookCommandOrigins {
            install_cmd: Some(ManifestLayer::Local),
            ..Default::default()
        };
        let entry = recipe_entry(local, None);
        assert!(untrusted_recipe_source(&entry, LedgerScope::Project, false).is_none());
    }

    fn builtin_rtk() -> Vec<crate::recipes::ResolvedRecipe> {
        let descriptor: RecipeDescriptor =
            toml::from_str(include_str!("../../../../recipes/rtk.toml")).unwrap();
        vec![crate::recipes::ResolvedRecipe {
            descriptor,
            binary_path: None,
            is_custom: false,
        }]
    }

    #[test]
    fn whole_recipe_hash_is_unchanged_from_pre_per_agent_format() {
        let desc = builtin_rtk().remove(0).descriptor;
        let legacy = hash_json_value(&json!({
            "recipe_id": desc.id,
            "binary": desc.binary,
            "install_cmd": desc.install_command_for(LedgerScope::Global),
            "scope": LedgerScope::Global,
        }));
        assert_eq!(recipe_content_hash(&desc, LedgerScope::Global), legacy);
        assert_ne!(
            recipe_content_hash_for_agent(&desc, LedgerScope::Global, Some("claude")),
            legacy
        );
    }

    #[test]
    fn uninstall_override_keeps_per_agent_installs() {
        let spec = HookSpec {
            kind: Some(HookKind::Recipe),
            uninstall_cmd: Some(vec!["rtk".into(), "init".into(), "--uninstall".into()]),
            ..Default::default()
        };
        let (desc, _) = resolve_recipe_for_hook("rtk", &spec, &builtin_rtk()).unwrap();
        assert!(desc.uses_per_agent_commands());
        assert!(
            desc.install_command_for_agent(LedgerScope::Global, "opencode")
                .contains(&"--opencode".to_string())
        );
        assert_eq!(
            desc.uninstall_command_for_agent(LedgerScope::Global, "opencode"),
            vec!["rtk", "init", "--uninstall"]
        );
    }

    #[test]
    fn status_override_drops_scoped_status_commands_and_status_version_marker() {
        let mut recipes = builtin_rtk();
        let d = &mut recipes[0].descriptor;
        d.global_status_cmd = Some(vec!["rtk".into(), "init".into(), "--show".into()]);
        d.project_status_cmd = Some(vec!["rtk".into(), "init".into(), "--show".into()]);
        d.tool_version_marker = Some("Version".into());
        let spec = HookSpec {
            kind: Some(HookKind::Recipe),
            status_cmd: Some(vec!["rtk".into(), "gain".into()]),
            ..Default::default()
        };
        let (desc, _) = resolve_recipe_for_hook("rtk", &spec, &recipes).unwrap();
        assert_eq!(
            desc.status_command_for(LedgerScope::Project),
            vec!["rtk", "gain"]
        );
        assert_eq!(
            desc.status_command_for(LedgerScope::Global),
            vec!["rtk", "gain"]
        );
        // The marker described the replaced status output.
        assert_eq!(desc.tool_version_marker, None);

        // A marker paired with its own `tool_version_cmd` does not depend on status output.
        let mut recipes = builtin_rtk();
        let d = &mut recipes[0].descriptor;
        d.tool_version_cmd = Some(vec!["rtk".into(), "--version".into()]);
        d.tool_version_marker = Some("rtk".into());
        let (desc, _) = resolve_recipe_for_hook("rtk", &spec, &recipes).unwrap();
        assert_eq!(desc.tool_version_marker.as_deref(), Some("rtk"));
    }

    #[test]
    fn status_override_drops_builtin_status_markers() {
        let spec = HookSpec {
            kind: Some(HookKind::Recipe),
            status_cmd: Some(vec!["rtk".into(), "gain".into()]),
            ..Default::default()
        };
        let (desc, _) = resolve_recipe_for_hook("rtk", &spec, &builtin_rtk()).unwrap();
        assert!(desc.status_ok_patterns.is_empty());
        assert!(desc.status_fail_patterns.is_empty());
        assert!(desc.agents.values().all(|a| a.status_ok_contains.is_none()));
    }
}
