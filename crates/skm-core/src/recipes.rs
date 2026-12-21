use crate::config::AppPaths;
use crate::error::{Result, SkmError};
use crate::ledger::LedgerScope;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const BUILTIN_RECIPES: &[(&str, &str)] = &[("rtk", include_str!("../../../recipes/rtk.toml"))];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecipeAgentCommands {
    #[serde(default)]
    pub install_cmd: Vec<String>,
    #[serde(default)]
    pub global_install_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub project_install_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub uninstall_cmd: Vec<String>,
    #[serde(default)]
    pub global_uninstall_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub project_uninstall_cmd: Option<Vec<String>>,
    /// Substring expected in `status_cmd` output when this agent's hook is installed.
    #[serde(default)]
    pub status_ok_contains: Option<String>,
    /// Files or config paths this recipe may create or modify for this agent (scope-agnostic).
    #[serde(default)]
    pub touches: Vec<String>,
    /// Files or config paths modified in global scope; falls back to `touches`.
    #[serde(default)]
    pub global_touches: Option<Vec<String>>,
    /// Files or config paths modified in project scope; falls back to `touches`.
    #[serde(default)]
    pub project_touches: Option<Vec<String>>,
    /// Display label (`statusMessage`) patched onto matching command hook handlers in
    /// `.codex/hooks.json` when the recipe installer omits it.
    ///
    /// Currently applied only for the `codex` agent (ignored on other agents), and not
    /// included in `recipe_content_hash_for_agent` (changing it alone does not trigger a
    /// reinstall or overwrite an existing non-empty label).
    #[serde(default)]
    pub hook_status_message: Option<String>,
    /// Optional argument prefix required after the recipe binary when matching handlers in
    /// `.codex/hooks.json` for `hook_status_message` (for example `"hook codex"`). Prevents
    /// labeling unrelated user hooks that invoke the same binary.
    #[serde(default)]
    pub hook_command_prefix: Option<String>,
    /// Tool only supports global-scope installation for this agent; skip project-scope sync.
    #[serde(default)]
    pub global_only: bool,
    /// Optional per-agent dry-run command whose output describes dynamic file changes.
    #[serde(default)]
    pub dry_run_cmd: Option<Vec<String>>,
}

impl RecipeAgentCommands {
    pub fn install_command_for(&self, scope: LedgerScope) -> Vec<String> {
        match scope {
            LedgerScope::Global => self
                .global_install_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.install_cmd.clone()),
            LedgerScope::Project => self
                .project_install_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.install_cmd.clone()),
        }
    }

    pub fn uninstall_command_for(&self, scope: LedgerScope) -> Vec<String> {
        match scope {
            LedgerScope::Global => self
                .global_uninstall_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.uninstall_cmd.clone()),
            LedgerScope::Project => self
                .project_uninstall_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.uninstall_cmd.clone()),
        }
    }

    pub fn touches_for(&self, scope: LedgerScope) -> Vec<String> {
        match scope {
            LedgerScope::Global => self
                .global_touches
                .clone()
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| self.touches.clone()),
            LedgerScope::Project => self
                .project_touches
                .clone()
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| self.touches.clone()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecipeDescriptor {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Human category (e.g. "hook", "integration"). Preserves compatibility: recipes are
    /// still stored under `[hooks]`, but non-hook integrations can be labeled accurately.
    #[serde(default)]
    pub category: Option<String>,
    /// Artifact kinds or capabilities this recipe installs (e.g. ["mcp", "plugin", "hooks"]).
    #[serde(default)]
    pub provides: Vec<String>,
    pub binary: String,
    /// Project homepage or install documentation URL shown when the binary is missing.
    #[serde(default)]
    pub homepage: Option<String>,
    /// Optional plain-language installation guidance shown when the binary is missing.
    #[serde(default)]
    pub install_hint: Option<String>,
    #[serde(default)]
    pub min_version: Option<String>,
    #[serde(default = "default_version_args")]
    pub version_args: Vec<String>,
    #[serde(default)]
    pub install_cmd: Vec<String>,
    #[serde(default)]
    pub global_install_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub project_install_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub uninstall_cmd: Vec<String>,
    #[serde(default)]
    pub global_uninstall_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub project_uninstall_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub status_cmd: Vec<String>,
    /// Status command for global installs; falls back to `status_cmd` when unset or empty.
    #[serde(default)]
    pub global_status_cmd: Option<Vec<String>>,
    /// Status command for project installs (run from the workspace root); falls back to
    /// `status_cmd` when unset or empty.
    #[serde(default)]
    pub project_status_cmd: Option<Vec<String>>,
    /// Optional command whose output reports the tool's own version, for tools run through a
    /// runtime (`binary = "node"`). Display only: `min_version` still applies to `binary`.
    #[serde(default)]
    pub tool_version_cmd: Option<Vec<String>>,
    /// Optional text marking the output line that holds the tool's version: the first version
    /// on the first line containing it is used. Without `tool_version_cmd`, skm reads it from
    /// the status command's output, so no extra process runs.
    #[serde(default)]
    pub tool_version_marker: Option<String>,
    /// Optional substrings where at least one must appear in `status_cmd` output for health to pass.
    #[serde(default)]
    pub status_ok_patterns: Vec<String>,
    /// Optional substrings that mark `status_cmd` output as unhealthy even when it exits 0.
    #[serde(default)]
    pub status_fail_patterns: Vec<String>,
    #[serde(default)]
    pub supported_agents: Vec<String>,
    /// Plain-language list of files/configs this recipe may create or edit (scope-agnostic).
    #[serde(default)]
    pub touches: Vec<String>,
    /// Files/configs modified in global scope; falls back to `touches`.
    #[serde(default)]
    pub global_touches: Option<Vec<String>>,
    /// Files/configs modified in project scope; falls back to `touches`.
    #[serde(default)]
    pub project_touches: Option<Vec<String>>,
    /// Optional dry-run command whose output is shown in the confirmation preview alongside
    /// static `touches` (for tools whose affected files vary by version/config).
    #[serde(default)]
    pub dry_run_cmd: Option<Vec<String>>,
    /// Optional per-agent command overrides keyed by agent ID.
    #[serde(default)]
    pub agents: BTreeMap<String, RecipeAgentCommands>,
}

fn default_schema_version() -> u32 {
    1
}

fn default_version_args() -> Vec<String> {
    vec!["--version".to_string()]
}

/// Plain display label for a recipe based on optional category/provides metadata.
pub fn recipe_kind_label(category: Option<&str>, provides: &[String]) -> String {
    if let Some(category) = category.map(str::trim).filter(|c| !c.is_empty()) {
        return category.to_ascii_lowercase();
    }
    if provides
        .iter()
        .any(|p| !matches!(p.to_ascii_lowercase().as_str(), "hook" | "hooks"))
    {
        "integration".to_string()
    } else {
        "recipe".to_string()
    }
}

impl RecipeDescriptor {
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    pub fn kind_label(&self) -> String {
        recipe_kind_label(self.category.as_deref(), &self.provides)
    }

    pub fn is_non_hook_integration(&self) -> bool {
        !matches!(
            self.kind_label().as_str(),
            "hook" | "hook recipe" | "recipe"
        )
    }

    pub fn supports_agent(&self, agent_id: &str) -> bool {
        if !self.supported_agents.is_empty() {
            self.supported_agents.iter().any(|a| a == agent_id)
        } else if !self.agents.is_empty() {
            self.agents.contains_key(agent_id)
        } else {
            true
        }
    }

    pub fn uses_per_agent_commands(&self) -> bool {
        !self.agents.is_empty()
    }

    /// Whether this recipe can actually run for `agent_id` in `scope` (some tools only
    /// support global installation for certain agents).
    pub fn supports_agent_in_scope(&self, agent_id: &str, scope: LedgerScope) -> bool {
        if !self.supports_agent(agent_id) {
            return false;
        }
        if self.uses_per_agent_commands() {
            !self.install_command_for_agent(scope, agent_id).is_empty()
        } else {
            true
        }
    }

    /// True when the recipe supports an agent globally but has no project-scope command for it.
    pub fn is_global_only_for_agent(&self, agent_id: &str) -> bool {
        self.supports_agent_in_scope(agent_id, LedgerScope::Global)
            && !self.supports_agent_in_scope(agent_id, LedgerScope::Project)
    }

    pub fn install_command_for(&self, scope: LedgerScope) -> Vec<String> {
        match scope {
            LedgerScope::Global => self
                .global_install_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.install_cmd.clone()),
            LedgerScope::Project => self
                .project_install_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.install_cmd.clone()),
        }
    }

    pub fn install_command_for_agent(&self, scope: LedgerScope, agent_id: &str) -> Vec<String> {
        if let Some(cfg) = self.agents.get(agent_id) {
            if cfg.global_only && scope != LedgerScope::Global {
                return Vec::new();
            }
            let cmd = cfg.install_command_for(scope);
            if !cmd.is_empty() {
                return cmd;
            }
        }
        self.install_command_for(scope)
    }

    pub fn uninstall_command_for(&self, scope: LedgerScope) -> Vec<String> {
        match scope {
            LedgerScope::Global => self
                .global_uninstall_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.uninstall_cmd.clone()),
            LedgerScope::Project => self
                .project_uninstall_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.uninstall_cmd.clone()),
        }
    }

    pub fn uninstall_command_for_agent(&self, scope: LedgerScope, agent_id: &str) -> Vec<String> {
        if let Some(cfg) = self.agents.get(agent_id) {
            if cfg.global_only && scope != LedgerScope::Global {
                return Vec::new();
            }
            let cmd = cfg.uninstall_command_for(scope);
            if !cmd.is_empty() {
                return cmd;
            }
        }
        self.uninstall_command_for(scope)
    }

    pub fn status_command_for(&self, scope: LedgerScope) -> Vec<String> {
        let scoped = match scope {
            LedgerScope::Global => &self.global_status_cmd,
            LedgerScope::Project => &self.project_status_cmd,
        };
        scoped
            .clone()
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| self.status_cmd.clone())
    }

    pub fn touches_for(&self, scope: LedgerScope) -> Vec<String> {
        match scope {
            LedgerScope::Global => self
                .global_touches
                .clone()
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| self.touches.clone()),
            LedgerScope::Project => self
                .project_touches
                .clone()
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| self.touches.clone()),
        }
    }

    pub fn touches_for_agent(&self, scope: LedgerScope, agent_id: &str) -> Vec<String> {
        if let Some(cfg) = self.agents.get(agent_id) {
            let t = cfg.touches_for(scope);
            if !t.is_empty() {
                return t;
            }
        }
        self.touches_for(scope)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedRecipe {
    pub descriptor: RecipeDescriptor,
    pub binary_path: Option<PathBuf>,
    pub is_custom: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeHealth {
    pub recipe_id: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub install_hint: Option<String>,
    pub binary_found: bool,
    pub binary_path: Option<PathBuf>,
    /// Version of `binary` (the runtime for tools like `node`), checked against `min_version`.
    pub detected_version: Option<String>,
    /// The tool's own version from `tool_version_cmd` / `tool_version_marker`, when configured.
    #[serde(default)]
    pub tool_version: Option<String>,
    pub version_ok: bool,
    pub status_ok: Option<bool>,
    pub status_output: Option<String>,
}

/// Loads embedded built-in hook recipes merged with user overrides in `<config>/recipes/*.toml`.
pub fn load_recipes(paths: &AppPaths) -> Result<Vec<(RecipeDescriptor, bool)>> {
    let mut map: BTreeMap<String, (RecipeDescriptor, bool)> = BTreeMap::new();

    for (name, raw) in BUILTIN_RECIPES {
        let desc: RecipeDescriptor = toml::from_str(raw).map_err(|e| SkmError::Manifest {
            path: PathBuf::from(format!("builtin:recipes/{name}.toml")),
            message: e.to_string(),
        })?;
        map.insert(desc.id.clone(), (desc, false));
    }

    let user_dir = paths.user_recipes_dir();
    if user_dir.is_dir() {
        for entry in std::fs::read_dir(&user_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let raw = std::fs::read_to_string(&path)?;
            let desc: RecipeDescriptor = toml::from_str(&raw).map_err(|e| SkmError::Manifest {
                path: path.clone(),
                message: e.to_string(),
            })?;
            crate::store::validate_skill_id(&desc.id)?;
            map.insert(desc.id.clone(), (desc, true));
        }
    }

    Ok(map.into_values().collect())
}

/// Zero-fork detection of all available recipes (uses `which` only).
pub fn probe_recipes(paths: &AppPaths) -> Result<Vec<ResolvedRecipe>> {
    let loaded = load_recipes(paths)?;
    let mut out = Vec::with_capacity(loaded.len());
    for (descriptor, is_custom) in loaded {
        let binary_path = which::which(&descriptor.binary).ok();
        out.push(ResolvedRecipe {
            descriptor,
            binary_path,
            is_custom,
        });
    }
    Ok(out)
}

/// Runs version and status checks for a recipe (used by `skm doctor` and `skm hooks recipes`).
pub fn check_recipe_health(
    recipe: &ResolvedRecipe,
    scope: LedgerScope,
    working_dir: Option<&Path>,
) -> RecipeHealth {
    check_recipe_health_for_agents(recipe, scope, working_dir, &[])
}

/// Runs version and status checks for a recipe, optionally verifying per-agent status markers
/// for the specific agents that skm installed.
pub fn check_recipe_health_for_agents(
    recipe: &ResolvedRecipe,
    scope: LedgerScope,
    working_dir: Option<&Path>,
    installed_agents: &[String],
) -> RecipeHealth {
    let binary_found = recipe.binary_path.is_some();
    if !binary_found {
        return RecipeHealth {
            recipe_id: recipe.descriptor.id.clone(),
            category: recipe.descriptor.category.clone(),
            provides: recipe.descriptor.provides.clone(),
            homepage: recipe.descriptor.homepage.clone(),
            install_hint: recipe.descriptor.install_hint.clone(),
            binary_found: false,
            binary_path: None,
            detected_version: None,
            tool_version: None,
            version_ok: false,
            status_ok: None,
            status_output: None,
        };
    }

    let detected_version =
        probe_binary_version(&recipe.descriptor.binary, &recipe.descriptor.version_args);
    let version_ok = match (&recipe.descriptor.min_version, &detected_version) {
        (Some(req), Some(found)) => compare_semver(found, req)
            .map(|ord| ord != std::cmp::Ordering::Less)
            .unwrap_or(true),
        (Some(_), None) => true,
        (None, _) => true,
    };

    let desc = &recipe.descriptor;
    let status_cmd = desc.status_command_for(scope);
    let mut raw_status_output = None;
    let (status_ok, status_output) = if status_cmd.is_empty() {
        (None, None)
    } else {
        match run_recipe_command(&status_cmd, working_dir) {
            Ok(out) => {
                raw_status_output = Some(out.clone());
                evaluate_recipe_status_output(desc, installed_agents, out)
            }
            Err(err) => (Some(false), Some(err.to_string())),
        }
    };

    let marker = desc
        .tool_version_marker
        .as_deref()
        .filter(|m| !m.is_empty());
    let tool_version = match desc.tool_version_cmd.as_deref().filter(|c| !c.is_empty()) {
        Some(cmd) => run_recipe_command(cmd, working_dir)
            .ok()
            .and_then(|out| extract_tool_version(&out, marker)),
        None => marker
            .zip(raw_status_output.as_deref())
            .and_then(|(m, out)| extract_tool_version(out, Some(m))),
    };

    RecipeHealth {
        recipe_id: recipe.descriptor.id.clone(),
        category: recipe.descriptor.category.clone(),
        provides: recipe.descriptor.provides.clone(),
        homepage: recipe.descriptor.homepage.clone(),
        install_hint: recipe.descriptor.install_hint.clone(),
        binary_found: true,
        binary_path: recipe.binary_path.clone(),
        detected_version,
        tool_version,
        version_ok,
        status_ok,
        status_output,
    }
}

fn evaluate_recipe_status_output(
    desc: &RecipeDescriptor,
    installed_agents: &[String],
    out: String,
) -> (Option<bool>, Option<String>) {
    // If specific installed agents define `status_ok_contains`, verify every one of them.
    let mut missing_agents = Vec::new();
    let mut checked_per_agent = false;
    for agent_id in installed_agents {
        if let Some(marker) = desc
            .agents
            .get(agent_id)
            .and_then(|cfg| cfg.status_ok_contains.as_deref())
            .filter(|m| !m.is_empty())
        {
            checked_per_agent = true;
            if !out.contains(marker) {
                missing_agents.push(agent_id.as_str());
            }
        }
    }
    if checked_per_agent {
        if !missing_agents.is_empty() {
            let detail = if out.is_empty() {
                format!(
                    "hook not verified as installed for {}",
                    missing_agents.join(", ")
                )
            } else {
                format!(
                    "hook not verified as installed for {}:\n{out}",
                    missing_agents.join(", ")
                )
            };
            return (Some(false), Some(detail));
        }
        return (Some(true), if out.is_empty() { None } else { Some(out) });
    }

    if desc
        .status_fail_patterns
        .iter()
        .any(|p| !p.is_empty() && out.contains(p))
    {
        return (Some(false), if out.is_empty() { None } else { Some(out) });
    }
    let has_per_agent_markers = desc.agents.values().any(|cfg| {
        cfg.status_ok_contains
            .as_deref()
            .is_some_and(|m| !m.is_empty())
    });
    if !installed_agents.is_empty() && has_per_agent_markers {
        // Installed agents all omit `status_ok_contains` on a recipe whose `status_cmd` only
        // emits markers for a subset of agents (e.g. `rtk init --show` does not report agy/pi).
        // Avoid failing against other agents' `status_ok_patterns`.
        return (None, if out.is_empty() { None } else { Some(out) });
    }
    if !desc.status_ok_patterns.is_empty()
        && !desc
            .status_ok_patterns
            .iter()
            .any(|p| !p.is_empty() && out.contains(p))
    {
        return (Some(false), if out.is_empty() { None } else { Some(out) });
    }
    (Some(true), if out.is_empty() { None } else { Some(out) })
}

pub fn probe_binary_version(binary: &str, version_args: &[String]) -> Option<String> {
    let args = if version_args.is_empty() {
        vec!["--version".to_string()]
    } else {
        version_args.to_vec()
    };
    let output = Command::new(binary).args(&args).output().ok()?;
    // A failing version command (e.g. a broken shim) prints someone else's error text; any
    // version in it is not this binary's.
    if !output.status.success() {
        return None;
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    extract_semver(&combined)
}

pub fn run_recipe_command(cmd: &[String], working_dir: Option<&Path>) -> Result<String> {
    let Some((prog, args)) = cmd.split_first() else {
        return Err(SkmError::InvalidArgument("empty recipe command".into()));
    };
    let mut command = Command::new(prog);
    command.args(args);
    if let Some(dir) = working_dir {
        command.current_dir(dir);
    }
    let output = command.output().map_err(|e| {
        SkmError::Other(anyhow::anyhow!(
            "failed to run recipe command '{}': {e}",
            cmd.join(" ")
        ))
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            output.status.to_string()
        };
        return Err(SkmError::Other(anyhow::anyhow!(
            "recipe command '{}' failed: {detail}",
            cmd.join(" ")
        )));
    }
    Ok(match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => format!("{stdout}\n{stderr}"),
        (false, true) => stdout,
        (true, false) => stderr,
        (true, true) => String::new(),
    })
}

/// Resolves Codex's `hooks.json` path for the given scope, honoring `CODEX_HOME` globally.
pub fn codex_hooks_json_path(scope: LedgerScope, workspace_root: Option<&Path>) -> Option<PathBuf> {
    codex_hooks_json_path_with_env(
        scope,
        workspace_root,
        std::env::var("CODEX_HOME").ok().as_deref(),
    )
}

fn codex_hooks_json_path_with_env(
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    codex_home: Option<&str>,
) -> Option<PathBuf> {
    match scope {
        LedgerScope::Project => workspace_root.map(|root| root.join(".codex").join("hooks.json")),
        LedgerScope::Global => {
            if let Some(home) = codex_home.map(str::trim).filter(|s| !s.is_empty()) {
                return Some(PathBuf::from(home).join("hooks.json"));
            }
            Some(crate::config::expand_path("~/.codex/hooks.json"))
        }
    }
}

/// Splits the first command token (supporting leading single or double quotes) from the rest.
fn split_command_program(command: &str) -> Option<(&str, &str)> {
    let trimmed = command.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed.chars().next()?;
    if first == '"' || first == '\'' {
        let rest = &trimmed[first.len_utf8()..];
        let end = rest.find(first)?;
        let program = &rest[..end];
        let args = rest[end + first.len_utf8()..].trim_start();
        (!program.is_empty()).then_some((program, args))
    } else {
        let split_at = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        let program = &trimmed[..split_at];
        let args = trimmed[split_at..].trim_start();
        Some((program, args))
    }
}

fn path_leaf_name(raw: &str) -> &str {
    raw.rsplit(['/', '\\']).next().unwrap_or(raw)
}

fn command_matches_binary(command: &str, binary: &str, args_prefix: Option<&str>) -> bool {
    let Some((program, args)) = split_command_program(command) else {
        return false;
    };
    let prog_leaf = path_leaf_name(program);
    let bin_leaf = path_leaf_name(binary);
    let bin_has_ext = Path::new(bin_leaf).extension().is_some();
    let program_matches = program == binary
        || prog_leaf == bin_leaf
        || (!bin_has_ext
            && Path::new(prog_leaf)
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| stem.eq_ignore_ascii_case(bin_leaf)));
    if !program_matches {
        return false;
    }
    let Some(prefix) = args_prefix.map(str::trim).filter(|p| !p.is_empty()) else {
        return true;
    };
    match args.strip_prefix(prefix) {
        Some(tail) => tail.is_empty() || tail.starts_with(char::is_whitespace),
        None => false,
    }
}

/// Sets `statusMessage` on matching command hook handlers in a Codex `hooks.json` file when
/// missing or empty. Returns `Ok(true)` if the file was updated, or `Ok(false)` if the file
/// does not exist, is not valid JSON, or had no matching unnamed handlers.
///
/// Preserves symlinks (writes to the canonical target) and existing Unix file permissions.
pub fn ensure_codex_hook_status_message(
    hooks_file: &Path,
    binary: &str,
    args_prefix: Option<&str>,
    status_message: &str,
) -> Result<bool> {
    let msg = status_message.trim();
    if msg.is_empty() || binary.trim().is_empty() || !hooks_file.exists() {
        return Ok(false);
    }
    let raw = std::fs::read_to_string(hooks_file)?;
    let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(false);
    };
    let Some(hooks_obj) = doc.get_mut("hooks").and_then(|v| v.as_object_mut()) else {
        return Ok(false);
    };

    let mut changed = false;
    for event_entries in hooks_obj.values_mut() {
        let Some(groups) = event_entries.as_array_mut() else {
            continue;
        };
        for group in groups {
            let Some(handlers) = group.get_mut("hooks").and_then(|v| v.as_array_mut()) else {
                continue;
            };
            for handler in handlers {
                let Some(obj) = handler.as_object_mut() else {
                    continue;
                };
                let is_command = obj.get("type").and_then(|v| v.as_str()) == Some("command");
                let matches = obj
                    .get("command")
                    .and_then(|v| v.as_str())
                    .is_some_and(|cmd| command_matches_binary(cmd, binary, args_prefix));
                let missing_label = obj
                    .get("statusMessage")
                    .and_then(|v| v.as_str())
                    .is_none_or(|s| s.trim().is_empty());
                if is_command && matches && missing_label {
                    obj.insert(
                        "statusMessage".to_string(),
                        serde_json::Value::String(msg.to_string()),
                    );
                    changed = true;
                }
            }
        }
    }

    if !changed {
        return Ok(false);
    }
    let mut rendered = serde_json::to_string_pretty(&doc).map_err(|e| {
        SkmError::Other(anyhow::anyhow!(
            "failed to serialize {}: {e}",
            hooks_file.display()
        ))
    })?;
    rendered.push('\n');
    crate::config::atomic_write_preserving_metadata(hooks_file, rendered.as_bytes())?;
    Ok(true)
}

/// Extracts a tool version from command output: with a marker, from the first line containing
/// it; otherwise the first version anywhere in the output.
pub fn extract_tool_version(text: &str, marker: Option<&str>) -> Option<String> {
    match marker.filter(|m| !m.is_empty()) {
        Some(m) => text
            .lines()
            .find(|line| line.contains(m))
            .and_then(extract_semver),
        None => extract_semver(text),
    }
}

/// Extracts the first `MAJOR.MINOR.PATCH` (or `MAJOR.MINOR`) version token from output text.
pub fn extract_semver(text: &str) -> Option<String> {
    for token in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-') {
        let trimmed = token.trim_start_matches('v').trim_start_matches('V');
        let core = trimmed.split('-').next().unwrap_or(trimmed);
        let parts: Vec<&str> = core.split('.').collect();
        if (parts.len() == 2 || parts.len() == 3)
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        {
            return Some(if parts.len() == 2 {
                format!("{}.{}.0", parts[0], parts[1])
            } else {
                core.to_string()
            });
        }
    }
    None
}

pub fn compare_semver(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let parse = |s: &str| -> Option<(u64, u64, u64)> {
        let core = s.trim_start_matches('v').split('-').next()?;
        let parts: Vec<u64> = core
            .split('.')
            .map(|p| p.parse::<u64>().ok())
            .collect::<Option<Vec<_>>>()?;
        match parts.as_slice() {
            [maj, min] => Some((*maj, *min, 0)),
            [maj, min, pat] => Some((*maj, *min, *pat)),
            _ => None,
        }
    };
    Some(parse(a)?.cmp(&parse(b)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn loads_builtin_rtk_recipe_and_allows_user_override() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let recipes = load_recipes(&paths).unwrap();
        assert!(recipes.iter().any(|(r, custom)| r.id == "rtk" && !custom));

        std::fs::create_dir_all(paths.user_recipes_dir()).unwrap();
        std::fs::write(
            paths.user_recipes_dir().join("custom-tool.toml"),
            r#"
schema_version = 1
id = "custom-tool"
name = "Custom Tool"
binary = "custom-tool"
install_cmd = ["custom-tool", "install"]
uninstall_cmd = ["custom-tool", "uninstall"]
status_cmd = ["custom-tool", "status"]
"#,
        )
        .unwrap();
        let recipes2 = load_recipes(&paths).unwrap();
        assert!(
            recipes2
                .iter()
                .any(|(r, custom)| r.id == "custom-tool" && *custom)
        );
    }

    #[cfg(unix)]
    #[test]
    fn failing_recipe_command_without_output_reports_exit_status_once() {
        let cmd = vec!["sh".to_string(), "-c".to_string(), "exit 3".to_string()];
        let err = run_recipe_command(&cmd, None).unwrap_err().to_string();
        assert!(err.contains("exit status: 3"), "{err}");
        assert!(!err.contains("exit status exit status"), "{err}");
    }

    fn sh_recipe(extra: &str) -> ResolvedRecipe {
        let descriptor: RecipeDescriptor = toml::from_str(&format!(
            r#"
id = "shtool"
binary = "sh"
version_args = ["-c", "echo runtime 26.1.0"]
install_cmd = ["sh", "-c", "true"]
{extra}
"#
        ))
        .unwrap();
        ResolvedRecipe {
            binary_path: which::which("sh").ok(),
            descriptor,
            is_custom: true,
        }
    }

    #[test]
    fn recipe_kind_metadata_distinguishes_hooks_and_generic_integrations() {
        assert_eq!(
            recipe_kind_label(Some("integration"), &["mcp".into(), "plugin".into()]),
            "integration"
        );
        assert_eq!(
            recipe_kind_label(None, &["mcp".into(), "plugin".into(), "hooks".into()]),
            "integration"
        );
        assert_eq!(recipe_kind_label(None, &["hooks".into()]), "recipe");
        assert_eq!(recipe_kind_label(Some("hook"), &[]), "hook");
    }

    #[test]
    fn status_command_for_prefers_scoped_and_falls_back_to_status_cmd() {
        let desc = sh_recipe(
            r#"
status_cmd = ["tool", "status"]
project_status_cmd = ["tool", "status", "--project", "."]
global_status_cmd = []
"#,
        )
        .descriptor;
        assert_eq!(
            desc.status_command_for(LedgerScope::Project),
            vec!["tool", "status", "--project", "."]
        );
        // An empty scoped command falls back, like install/uninstall.
        assert_eq!(
            desc.status_command_for(LedgerScope::Global),
            vec!["tool", "status"]
        );
    }

    #[test]
    fn extract_tool_version_uses_first_line_with_marker() {
        let text =
            "agy-fast health check:\n  - Node.js     : v26.14.0 (OK)\n  - Version     : v0.4.0\n";
        assert_eq!(
            extract_tool_version(text, Some("- Version")),
            Some("0.4.0".into())
        );
        let json = "{\n  \"nodeVersion\": \"26.14.0\",\n  \"version\": \"0.4.0\",\n}";
        assert_eq!(
            extract_tool_version(json, Some("\"version\":")),
            Some("0.4.0".into())
        );
        assert_eq!(extract_tool_version(json, None), Some("26.14.0".into()));
        assert_eq!(extract_tool_version(text, Some("no such line")), None);
    }

    #[cfg(unix)]
    #[test]
    fn health_reads_tool_version_from_status_output_with_marker() {
        let rec = sh_recipe(
            r#"
status_cmd = ["sh", "-c", "printf 'Node : v26.1.0\n- Version : v0.4.0\n'"]
tool_version_marker = "- Version"
"#,
        );
        let h = check_recipe_health(&rec, LedgerScope::Global, None);
        assert_eq!(h.detected_version.as_deref(), Some("26.1.0"));
        assert_eq!(h.tool_version.as_deref(), Some("0.4.0"));
        assert_eq!(h.status_ok, Some(true));
    }

    #[cfg(unix)]
    #[test]
    fn health_reads_tool_version_from_tool_version_cmd() {
        let rec = sh_recipe(
            r#"
tool_version_cmd = ["sh", "-c", "echo '{\"nodeVersion\": \"26.1.0\",'; echo '\"version\": \"0.4.0\"}'"]
tool_version_marker = "\"version\":"
"#,
        );
        let h = check_recipe_health(&rec, LedgerScope::Global, None);
        assert_eq!(h.tool_version.as_deref(), Some("0.4.0"));
        assert_eq!(h.status_ok, None);

        let no_marker = sh_recipe(r#"tool_version_cmd = ["sh", "-c", "echo tool 1.2.3"]"#);
        let h = check_recipe_health(&no_marker, LedgerScope::Global, None);
        assert_eq!(h.tool_version.as_deref(), Some("1.2.3"));
    }

    #[cfg(unix)]
    #[test]
    fn health_has_no_tool_version_without_tool_version_fields() {
        let rec = sh_recipe(r#"status_cmd = ["sh", "-c", "echo tool 9.9.9"]"#);
        let h = check_recipe_health(&rec, LedgerScope::Global, None);
        assert_eq!(h.detected_version.as_deref(), Some("26.1.0"));
        assert_eq!(h.tool_version, None);
    }

    #[cfg(unix)]
    #[test]
    fn health_runs_the_status_command_for_the_given_scope() {
        let rec = sh_recipe(
            r#"
status_cmd = ["sh", "-c", "exit 0"]
project_status_cmd = ["sh", "-c", "echo 'not installed in project'; exit 1"]
"#,
        );
        let global = check_recipe_health(&rec, LedgerScope::Global, None);
        assert_eq!(global.status_ok, Some(true));
        let project = check_recipe_health(&rec, LedgerScope::Project, None);
        assert_eq!(project.status_ok, Some(false));
        assert!(
            project
                .status_output
                .unwrap()
                .contains("not installed in project")
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_binary_version_ignores_failed_version_command() {
        let fail = vec![
            "-c".to_string(),
            "echo 'Version: 9.9.9'; exit 1".to_string(),
        ];
        assert_eq!(probe_binary_version("sh", &fail), None);
        let ok = vec!["-c".to_string(), "echo 'tool 1.2.3'".to_string()];
        assert_eq!(probe_binary_version("sh", &ok), Some("1.2.3".into()));
    }

    #[test]
    fn semver_extraction_and_comparison() {
        assert_eq!(extract_semver("rtk 0.23.4 (abc123)"), Some("0.23.4".into()));
        assert_eq!(extract_semver("tool v1.2"), Some("1.2.0".into()));
        assert_eq!(
            compare_semver("0.23.4", "0.1.0"),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            compare_semver("0.1.0", "0.2.0"),
            Some(std::cmp::Ordering::Less)
        );
    }

    #[test]
    fn rtk_recipe_enforces_supported_agents_per_agent_cmds_and_status_markers() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let rtk = load_recipes(&paths)
            .unwrap()
            .into_iter()
            .find(|(r, _)| r.id == "rtk")
            .unwrap()
            .0;

        assert!(rtk.supports_agent("claude"));
        assert!(rtk.supports_agent("opencode"));
        assert!(rtk.supports_agent("cursor"));
        assert!(rtk.supports_agent("codex"));
        assert!(rtk.supports_agent("pi"));
        assert!(rtk.supports_agent("agy"));
        assert!(!rtk.supports_agent("unknown"));

        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Global, "claude"),
            vec!["rtk", "init", "--global", "--auto-patch"]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Global, "opencode"),
            vec!["rtk", "init", "--global", "--opencode", "--auto-patch"]
        );
        assert!(rtk.is_global_only_for_agent("opencode"));
        assert!(rtk.is_global_only_for_agent("cursor"));
        assert!(
            rtk.install_command_for_agent(LedgerScope::Project, "opencode")
                .is_empty()
        );
        assert!(
            rtk.install_command_for_agent(LedgerScope::Project, "cursor")
                .is_empty()
        );
        assert!(!rtk.supports_agent_in_scope("opencode", LedgerScope::Project));
        assert!(!rtk.supports_agent_in_scope("cursor", LedgerScope::Project));
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Global, "agy"),
            vec!["rtk", "init", "--global", "--agent", "antigravity"]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Project, "agy"),
            vec!["rtk", "init", "--agent", "antigravity"]
        );
        assert_eq!(
            rtk.uninstall_command_for_agent(LedgerScope::Global, "agy"),
            vec![
                "rtk",
                "init",
                "--global",
                "--agent",
                "antigravity",
                "--uninstall"
            ]
        );
        assert_eq!(
            rtk.uninstall_command_for_agent(LedgerScope::Project, "agy"),
            vec!["rtk", "init", "--agent", "antigravity", "--uninstall"]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Global, "pi"),
            vec!["rtk", "init", "--global", "--agent", "pi"]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Project, "pi"),
            vec!["rtk", "init", "--agent", "pi"]
        );
        assert_eq!(
            rtk.uninstall_command_for_agent(LedgerScope::Global, "pi"),
            vec![
                "rtk",
                "init",
                "--global",
                "--agent",
                "pi",
                "--uninstall",
                "--auto-patch"
            ]
        );
        assert_eq!(
            rtk.uninstall_command_for_agent(LedgerScope::Project, "pi"),
            vec![
                "rtk",
                "init",
                "--agent",
                "pi",
                "--uninstall",
                "--auto-patch"
            ]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Global, "codex"),
            vec!["rtk", "init", "--global", "--codex"]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Project, "codex"),
            vec!["rtk", "init", "--codex"]
        );
        assert_eq!(
            rtk.uninstall_command_for_agent(LedgerScope::Global, "codex"),
            vec!["rtk", "init", "--global", "--codex", "--uninstall"]
        );
        assert_eq!(
            rtk.uninstall_command_for_agent(LedgerScope::Project, "codex"),
            vec!["rtk", "init", "--codex", "--uninstall"]
        );
        assert_eq!(
            rtk.agents
                .get("codex")
                .and_then(|c| c.hook_status_message.as_deref()),
            Some("RTK")
        );
        assert_eq!(
            rtk.agents
                .get("codex")
                .and_then(|c| c.hook_command_prefix.as_deref()),
            Some("hook codex")
        );

        // Exact issue #19 repro output: exits 0 with RTK.md ok, but Hook: not found
        let partial_out = "[--] Hook: not found\n[ok] RTK.md: ~/.claude/RTK.md (slim mode)\n[--] OpenCode: plugin not found\n".to_string();
        let (ok, _) = evaluate_recipe_status_output(&rtk, &[], partial_out.clone());
        assert_eq!(ok, Some(false));
        let (ok_claude, detail) =
            evaluate_recipe_status_output(&rtk, &["claude".into()], partial_out);
        assert_eq!(ok_claude, Some(false));
        assert!(detail.unwrap().contains("claude"));

        // Healthy output for Claude passes
        let healthy_claude =
            "[ok] Hook: ~/.claude/hooks/rtk-rewrite.sh\n[ok] RTK.md: ~/.claude/RTK.md\n"
                .to_string();
        let (ok_good, _) = evaluate_recipe_status_output(&rtk, &["claude".into()], healthy_claude);
        assert_eq!(ok_good, Some(true));

        // Agents without per-agent `status_ok_contains` markers (agy, pi, codex) are not reported
        // by `rtk init --show`, so doctor must not fail them against Claude/OpenCode/Cursor
        // `status_ok_patterns` when only those agents are installed.
        let no_claude_out =
            "[--] Hook: not found\n[--] OpenCode: plugin not found\n[--] Cursor hook: not found\n"
                .to_string();
        let (ok_agy_pi, _) = evaluate_recipe_status_output(
            &rtk,
            &["agy".into(), "pi".into()],
            no_claude_out.clone(),
        );
        assert_eq!(ok_agy_pi, None);
        let (ok_codex, _) = evaluate_recipe_status_output(&rtk, &["codex".into()], no_claude_out);
        assert_eq!(ok_codex, None);
    }

    #[test]
    fn codex_hooks_json_path_handles_env_and_defaults() {
        let ws = Path::new("/tmp/ws");
        assert_eq!(
            codex_hooks_json_path_with_env(LedgerScope::Project, Some(ws), Some("/custom")),
            Some(PathBuf::from("/tmp/ws/.codex/hooks.json"))
        );
        assert_eq!(
            codex_hooks_json_path_with_env(LedgerScope::Global, None, Some("/custom/codex")),
            Some(PathBuf::from("/custom/codex/hooks.json"))
        );
        let default_path = codex_hooks_json_path_with_env(LedgerScope::Global, None, None).unwrap();
        assert!(
            default_path.ends_with(".codex/hooks.json"),
            "{default_path:?}"
        );
        assert_eq!(
            codex_hooks_json_path_with_env(LedgerScope::Global, None, Some("")),
            Some(default_path.clone())
        );
        assert_eq!(
            codex_hooks_json_path_with_env(LedgerScope::Global, None, Some("   ")),
            Some(default_path)
        );
    }

    #[test]
    fn ensure_codex_hook_status_message_patches_only_unnamed_matching_entries() {
        let dir = tempfile::tempdir().unwrap();
        let hooks_file = dir.path().join("hooks.json");

        // Missing file is a no-op.
        assert!(
            !ensure_codex_hook_status_message(&hooks_file, "rtk", Some("hook codex"), "RTK")
                .unwrap()
        );

        // Malformed JSON is a no-op.
        std::fs::write(&hooks_file, "{not json").unwrap();
        assert!(
            !ensure_codex_hook_status_message(&hooks_file, "rtk", Some("hook codex"), "RTK")
                .unwrap()
        );

        // Non-object `hooks` field is a no-op.
        std::fs::write(&hooks_file, r#"{"hooks": []}"#).unwrap();
        assert!(
            !ensure_codex_hook_status_message(&hooks_file, "rtk", Some("hook codex"), "RTK")
                .unwrap()
        );

        std::fs::write(
            &hooks_file,
            r#"{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "type": "command", "command": "rtk hook codex" },
          { "type": "command", "command": "/opt/bin/rtk hook codex", "statusMessage": "" },
          { "type": "command", "command": "\"/opt/my tools/rtk\" hook codex" },
          { "type": "command", "command": "C:\\Tools\\rtk.exe hook codex" },
          { "type": "command", "command": "rtk hook codex", "statusMessage": "Custom RTK" },
          { "type": "command", "command": "rtk gain" },
          { "type": "prompt", "command": "rtk hook codex" },
          { "type": "command", "command": "rtk-other hook codex" },
          { "type": "command", "command": "other hook" }
        ]
      }
    ]
  }
}"#,
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hooks_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        assert!(
            ensure_codex_hook_status_message(&hooks_file, "rtk", Some("hook codex"), "RTK")
                .unwrap()
        );
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_file).unwrap()).unwrap();
        let handlers = doc["hooks"]["PreToolUse"][0]["hooks"].as_array().unwrap();
        assert_eq!(handlers[0]["statusMessage"], "RTK");
        assert_eq!(handlers[1]["statusMessage"], "RTK");
        assert_eq!(handlers[2]["statusMessage"], "RTK");
        assert_eq!(handlers[3]["statusMessage"], "RTK");
        assert_eq!(handlers[4]["statusMessage"], "Custom RTK");
        assert!(handlers[5].get("statusMessage").is_none()); // rtk gain
        assert!(handlers[6].get("statusMessage").is_none()); // type: prompt
        assert!(handlers[7].get("statusMessage").is_none()); // rtk-other
        assert!(handlers[8].get("statusMessage").is_none()); // other

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&hooks_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o644);
        }

        // Idempotent second run.
        assert!(
            !ensure_codex_hook_status_message(&hooks_file, "rtk", Some("hook codex"), "RTK")
                .unwrap()
        );

        // Symlinked hooks.json stays a symlink and updates its target.
        #[cfg(unix)]
        {
            let target = dir.path().join("real-hooks.json");
            let link = dir.path().join("linked-hooks.json");
            std::fs::write(
                &target,
                r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook codex"}]}]}}"#,
            )
            .unwrap();
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(
                ensure_codex_hook_status_message(&link, "rtk", Some("hook codex"), "RTK").unwrap()
            );
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            let linked_doc: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
            assert_eq!(
                linked_doc["hooks"]["PreToolUse"][0]["hooks"][0]["statusMessage"],
                "RTK"
            );
        }
    }

    #[test]
    fn ensure_codex_hook_status_message_preserves_key_order() {
        let dir = tempfile::tempdir().unwrap();
        let hooks_file = dir.path().join("hooks.json");
        let original = r#"{
  "zeta": 1,
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "command": "rtk hook codex", "type": "command", "timeout": 5 }
        ]
      }
    ]
  },
  "alpha": 2
}
"#;
        std::fs::write(&hooks_file, original).unwrap();
        assert!(
            ensure_codex_hook_status_message(&hooks_file, "rtk", Some("hook codex"), "RTK")
                .unwrap()
        );
        let raw = std::fs::read_to_string(&hooks_file).unwrap();
        let zeta = raw.find("\"zeta\"").unwrap();
        let hooks = raw.find("\"hooks\"").unwrap();
        let alpha = raw.find("\"alpha\"").unwrap();
        assert!(
            zeta < hooks && hooks < alpha,
            "top-level order changed:\n{raw}"
        );
        let command = raw.find("\"command\"").unwrap();
        let ty = raw.find("\"type\"").unwrap();
        let timeout = raw.find("\"timeout\"").unwrap();
        let status = raw.find("\"statusMessage\"").unwrap();
        assert!(
            command < ty && ty < timeout && timeout < status,
            "handler key order changed:\n{raw}"
        );
        assert!(raw.contains("\"statusMessage\": \"RTK\""), "{raw}");
    }
}
