use crate::config::{AppPaths, GlobalConfig, LinkMode, expand_path};
use crate::error::{Result, SkmError};
use crate::ledger::LedgerScope;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const BUILTIN_DESCRIPTORS: &[(&str, &str)] = &[
    ("agy", include_str!("../../../../agents/agy.toml")),
    ("claude", include_str!("../../../../agents/claude.toml")),
    ("codex", include_str!("../../../../agents/codex.toml")),
    ("cursor", include_str!("../../../../agents/cursor.toml")),
    ("grok", include_str!("../../../../agents/grok.toml")),
    ("opencode", include_str!("../../../../agents/opencode.toml")),
    ("pi", include_str!("../../../../agents/pi.toml")),
];

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppPathsDetect {
    #[serde(default)]
    pub macos: Vec<String>,
    #[serde(default)]
    pub windows: Vec<String>,
    #[serde(default)]
    pub linux: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentDetectConfig {
    #[serde(default)]
    pub binaries: Vec<String>,
    #[serde(default)]
    pub config_dirs: Vec<String>,
    #[serde(default)]
    pub env_home: Option<String>,
    /// Optional subdirectory under the env home override (e.g. `GEMINI_CLI_HOME` points at
    /// a home directory whose config lives in `.gemini/`).
    #[serde(default)]
    pub env_home_subdir: Option<String>,
    #[serde(default)]
    pub app_paths: AppPathsDetect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSkillsConfig {
    pub global_dir: String,
    pub project_dir: String,
    #[serde(default)]
    pub shared_project_dir: Option<String>,
    #[serde(default)]
    pub shared_root_only: bool,
    #[serde(default = "default_layout")]
    pub layout: String,
    #[serde(default = "default_true")]
    pub supports_symlinks: bool,
}

fn default_layout() -> String {
    "flat".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentMcpConfig {
    #[serde(default)]
    pub global_file: Option<String>,
    #[serde(default)]
    pub project_file: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub root_key: Option<String>,
    #[serde(default)]
    pub adapter: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentHooksConfig {
    #[serde(default)]
    pub driver: Option<String>,
    #[serde(default)]
    pub global_file: Option<String>,
    #[serde(default)]
    pub project_file: Option<String>,
    #[serde(default)]
    pub global_plugins_dir: Option<String>,
    #[serde(default)]
    pub project_plugins_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentDescriptor {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub detect: AgentDetectConfig,
    pub skills: AgentSkillsConfig,
    #[serde(default)]
    pub mcp: Option<AgentMcpConfig>,
    #[serde(default)]
    pub hooks: Option<AgentHooksConfig>,
}

fn default_schema_version() -> u32 {
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Active,
    ConfigOnly,
    ProjectVisible,
    NotFound,
    Pinned,
    Ignored,
}

impl AgentState {
    pub fn included_in_sync(&self) -> bool {
        matches!(self, AgentState::Active | AgentState::Pinned)
    }

    pub fn visible_in_matrix(&self) -> bool {
        matches!(
            self,
            AgentState::Active | AgentState::Pinned | AgentState::ProjectVisible
        )
    }

    pub fn plain_label(&self) -> &'static str {
        match self {
            AgentState::Active => "Installed",
            AgentState::ConfigOnly => "Config found (app not detected)",
            AgentState::ProjectVisible => "Project folder only",
            AgentState::NotFound => "Not installed",
            AgentState::Pinned => "Pinned (always sync)",
            AgentState::Ignored => "Ignored (excluded)",
        }
    }

    pub fn plain_short_label(&self) -> &'static str {
        match self {
            AgentState::Active => "Installed",
            AgentState::ConfigOnly => "Config found",
            AgentState::ProjectVisible => "Project folder only",
            AgentState::NotFound => "Not installed",
            AgentState::Pinned => "Pinned (always sync)",
            AgentState::Ignored => "Ignored (excluded)",
        }
    }

    pub fn plain_detail_label(&self) -> &'static str {
        match self {
            AgentState::Active => "Installed (syncing automatically)",
            AgentState::ConfigOnly => "Config found (app not detected)",
            AgentState::ProjectVisible => "Project folder only (not syncing)",
            AgentState::NotFound => "Not installed",
            AgentState::Pinned => "Pinned (always sync)",
            AgentState::Ignored => "Ignored (excluded from sync)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedAgent {
    pub descriptor: AgentDescriptor,
    pub state: AgentState,
    pub matched_probe: Option<String>,
    /// Plain-language list of locations inspected during detection, for self-diagnosis.
    #[serde(default)]
    pub checked_locations: Vec<String>,
    pub resolved_global_skills_dir: PathBuf,
    pub resolved_project_skills_dir: Option<PathBuf>,
    pub resolved_shared_project_skills_dir: Option<PathBuf>,
    pub is_custom: bool,
}

impl ResolvedAgent {
    pub fn id(&self) -> &str {
        &self.descriptor.id
    }

    /// Resolves the target skills root directory for this agent in the given scope & link_mode.
    pub fn target_skills_dir(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        link_mode: LinkMode,
    ) -> Option<PathBuf> {
        match scope {
            LedgerScope::Global => Some(self.resolved_global_skills_dir.clone()),
            LedgerScope::Project => {
                let ws = workspace_root?;
                if self.descriptor.skills.shared_root_only {
                    let rel = self
                        .descriptor
                        .skills
                        .shared_project_dir
                        .as_deref()
                        .unwrap_or(&self.descriptor.skills.project_dir);
                    return Some(ws.join(rel));
                }
                match link_mode {
                    LinkMode::SharedRoot => {
                        if let Some(shared) = &self.descriptor.skills.shared_project_dir {
                            Some(ws.join(shared))
                        } else {
                            Some(ws.join(&self.descriptor.skills.project_dir))
                        }
                    }
                    LinkMode::Isolated => Some(ws.join(&self.descriptor.skills.project_dir)),
                }
            }
        }
    }

    /// Resolves the target MCP config file for this agent in the given scope, if supported.
    pub fn target_mcp_file(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
    ) -> Option<PathBuf> {
        let mcp = self.descriptor.mcp.as_ref()?;
        match scope {
            LedgerScope::Global => mcp
                .global_file
                .as_deref()
                .map(|raw| resolve_agent_global_file(&self.descriptor, raw)),
            LedgerScope::Project => {
                let ws = workspace_root?;
                mcp.project_file.as_deref().map(|rel| ws.join(rel))
            }
        }
    }

    pub fn mcp_format(&self) -> Option<crate::adapters::patcher::ConfigFormat> {
        let raw = self.descriptor.mcp.as_ref()?.format.as_deref()?;
        crate::adapters::patcher::ConfigFormat::parse_format(raw).ok()
    }

    pub fn mcp_root_key(&self) -> Option<&str> {
        self.descriptor.mcp.as_ref()?.root_key.as_deref()
    }

    pub fn mcp_adapter_name(&self) -> Option<&str> {
        self.descriptor.mcp.as_ref()?.adapter.as_deref()
    }

    pub fn supports_mcp(&self) -> bool {
        self.descriptor
            .mcp
            .as_ref()
            .is_some_and(|m| m.global_file.is_some() || m.project_file.is_some())
    }

    /// Resolves the target native hooks config file for this agent in the given scope, if any.
    pub fn target_hooks_file(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
    ) -> Option<PathBuf> {
        let hooks = self.descriptor.hooks.as_ref()?;
        match scope {
            LedgerScope::Global => hooks
                .global_file
                .as_deref()
                .map(|raw| resolve_agent_global_file(&self.descriptor, raw)),
            LedgerScope::Project => {
                let ws = workspace_root?;
                hooks.project_file.as_deref().map(|rel| ws.join(rel))
            }
        }
    }

    pub fn hooks_driver(&self) -> Option<&str> {
        self.descriptor.hooks.as_ref()?.driver.as_deref()
    }

    pub fn supports_native_hooks(&self) -> bool {
        matches!(
            self.hooks_driver(),
            Some("claude_settings" | "hooks_json" | "cursor_hooks" | "codex_hooks")
        )
    }
}

/// Loads embedded built-in descriptors merged with user overrides in `<config>/agents/*.toml`.
pub fn load_descriptors(paths: &AppPaths) -> Result<Vec<(AgentDescriptor, bool)>> {
    let mut map: BTreeMap<String, (AgentDescriptor, bool)> = BTreeMap::new();

    for (name, raw) in BUILTIN_DESCRIPTORS {
        let desc: AgentDescriptor = toml::from_str(raw).map_err(|e| SkmError::Manifest {
            path: PathBuf::from(format!("builtin:agents/{name}.toml")),
            message: e.to_string(),
        })?;
        map.insert(desc.id.clone(), (desc, false));
    }

    let user_dir = paths.user_agents_dir();
    if user_dir.is_dir() {
        for entry in std::fs::read_dir(&user_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let raw = std::fs::read_to_string(&path)?;
            let desc: AgentDescriptor = toml::from_str(&raw).map_err(|e| SkmError::Manifest {
                path: path.clone(),
                message: e.to_string(),
            })?;
            crate::store::validate_skill_id(&desc.id)?;
            map.insert(desc.id.clone(), (desc, true));
        }
    }

    Ok(map.into_values().collect())
}

/// Ensures `<config>/agents/<id>.toml` exists (seeding built-in raw TOML on first edit)
/// and returns its path. Existing user overrides are never overwritten.
pub fn ensure_user_descriptor_file(paths: &AppPaths, agent_id: &str) -> Result<PathBuf> {
    let descriptors = load_descriptors(paths)?;
    if !descriptors.iter().any(|(d, _)| d.id == agent_id) {
        return Err(SkmError::UnknownAgent(agent_id.to_string()));
    }
    let path = paths.user_agents_dir().join(format!("{agent_id}.toml"));
    if path.exists() {
        return Ok(path);
    }
    if let Some((_, raw)) = BUILTIN_DESCRIPTORS
        .iter()
        .find(|(name, _)| *name == agent_id)
    {
        crate::config::atomic_write(&path, raw.as_bytes())?;
        return Ok(path);
    }
    // Custom agent descriptors always exist as a file already; reach here only if removed concurrently.
    Err(SkmError::UnknownAgent(agent_id.to_string()))
}

/// Probes all configured agents without spawning any subprocesses (zero-fork startup).
pub fn probe_agents(
    paths: &AppPaths,
    config: &GlobalConfig,
    workspace_root: Option<&Path>,
) -> Result<Vec<ResolvedAgent>> {
    let descriptors = load_descriptors(paths)?;
    let mut resolved = Vec::with_capacity(descriptors.len());

    for (desc, is_custom) in descriptors {
        let global_dir = resolve_agent_global_dir(&desc);
        let project_dir = workspace_root.map(|ws| ws.join(&desc.skills.project_dir));
        let shared_project_dir = workspace_root
            .and_then(|ws| desc.skills.shared_project_dir.as_ref().map(|s| ws.join(s)));

        let (state, matched_probe, checked_locations) = detect_agent_state(
            &desc,
            config,
            project_dir.as_deref(),
            shared_project_dir.as_deref(),
        );

        resolved.push(ResolvedAgent {
            descriptor: desc,
            state,
            matched_probe,
            checked_locations,
            resolved_global_skills_dir: global_dir,
            resolved_project_skills_dir: project_dir,
            resolved_shared_project_skills_dir: shared_project_dir,
            is_custom,
        });
    }

    Ok(resolved)
}

fn env_home_path_for(desc: &AgentDescriptor, env_value: Option<&str>) -> Option<PathBuf> {
    let raw = env_value?.trim();
    if raw.is_empty() {
        return None;
    }
    let mut path = PathBuf::from(raw);
    if let Some(subdir) = desc.detect.env_home_subdir.as_deref()
        && !subdir.is_empty()
    {
        path.push(subdir);
    }
    Some(path)
}

fn current_env_home(desc: &AgentDescriptor) -> Option<(String, PathBuf)> {
    let var = desc.detect.env_home.as_ref()?;
    let raw = std::env::var(var).ok();
    env_home_path_for(desc, raw.as_deref()).map(|path| (var.clone(), path))
}

fn resolve_agent_global_dir(desc: &AgentDescriptor) -> PathBuf {
    let env_value = desc
        .detect
        .env_home
        .as_ref()
        .and_then(|var| std::env::var(var).ok());
    resolve_agent_global_dir_with_env(desc, env_value.as_deref())
}

fn resolve_agent_global_dir_with_env(desc: &AgentDescriptor, env_value: Option<&str>) -> PathBuf {
    if let Some(home) = env_home_path_for(desc, env_value) {
        return home.join("skills");
    }
    expand_path(&desc.skills.global_dir)
}

fn resolve_agent_global_file(desc: &AgentDescriptor, raw_file: &str) -> PathBuf {
    let env_value = desc
        .detect
        .env_home
        .as_ref()
        .and_then(|var| std::env::var(var).ok());
    resolve_agent_global_file_with_env(desc, raw_file, env_value.as_deref())
}

fn resolve_agent_global_file_with_env(
    desc: &AgentDescriptor,
    raw_file: &str,
    env_value: Option<&str>,
) -> PathBuf {
    if let Some(home) = env_home_path_for(desc, env_value) {
        let expanded_file = expand_path(raw_file);
        for cfg_dir in &desc.detect.config_dirs {
            let expanded_cfg = expand_path(cfg_dir);
            if let Ok(rel) = expanded_file.strip_prefix(&expanded_cfg) {
                return home.join(rel);
            }
        }
        if let Some(fname) = expanded_file.file_name() {
            return home.join(fname);
        }
    }
    expand_path(raw_file)
}

fn detect_agent_state(
    desc: &AgentDescriptor,
    config: &GlobalConfig,
    project_dir: Option<&Path>,
    shared_project_dir: Option<&Path>,
) -> (AgentState, Option<String>, Vec<String>) {
    let mut checked = Vec::new();
    for bin in &desc.detect.binaries {
        checked.push(format!("binary `{bin}` on PATH"));
    }
    for raw in current_os_app_paths(&desc.detect.app_paths) {
        checked.push(format!("app path {}", expand_path(raw).display()));
    }
    let env_probe = if let Some(var) = &desc.detect.env_home {
        match current_env_home(desc) {
            Some((_, path)) => {
                checked.push(format!("${var} ({})", path.display()));
                path.exists()
                    .then(|| format!("env_home: ${var} ({})", path.display()))
            }
            None => {
                checked.push(format!("${var} (unset)"));
                None
            }
        }
    } else {
        None
    };
    let mut config_probe = None;
    for cfg_dir in &desc.detect.config_dirs {
        let expanded = expand_path(cfg_dir);
        checked.push(format!("config folder {}", expanded.display()));
        if config_probe.is_none() && expanded.exists() {
            config_probe = Some(format!("config_dir: {}", expanded.display()));
        }
    }
    if let Some(proj) = project_dir {
        checked.push(format!("project skills folder {}", proj.display()));
    }
    if let Some(shared) = shared_project_dir {
        checked.push(format!("shared project skills folder {}", shared.display()));
    }

    if config
        .agents
        .overrides
        .ignored
        .iter()
        .any(|id| id == &desc.id)
    {
        return (
            AgentState::Ignored,
            Some("override: ignored".into()),
            checked,
        );
    }
    if config
        .agents
        .overrides
        .pinned
        .iter()
        .any(|id| id == &desc.id)
    {
        let probe = find_binary_or_app_probe(desc).unwrap_or_else(|| "override: pinned".into());
        return (AgentState::Pinned, Some(probe), checked);
    }

    if let Some(probe) = find_binary_or_app_probe(desc) {
        return (AgentState::Active, Some(probe), checked);
    }

    if let Some(probe) = env_probe {
        return (AgentState::ConfigOnly, Some(probe), checked);
    }
    if let Some(probe) = config_probe {
        return (AgentState::ConfigOnly, Some(probe), checked);
    }

    // Check project dir visibility
    if let Some(proj) = project_dir
        && proj.exists()
    {
        return (
            AgentState::ProjectVisible,
            Some(format!("project_dir: {}", proj.display())),
            checked,
        );
    }
    if let Some(shared) = shared_project_dir
        && shared.exists()
    {
        return (
            AgentState::ProjectVisible,
            Some(format!("shared_project_dir: {}", shared.display())),
            checked,
        );
    }

    (AgentState::NotFound, None, checked)
}

fn find_binary_or_app_probe(desc: &AgentDescriptor) -> Option<String> {
    for bin in &desc.detect.binaries {
        if let Ok(found) = which::which(bin) {
            return Some(format!("binary: {}", found.display()));
        }
    }

    let os_paths = current_os_app_paths(&desc.detect.app_paths);
    for raw in os_paths {
        let expanded = expand_path(raw);
        if expanded.exists() {
            return Some(format!("app_path: {}", expanded.display()));
        }
    }

    None
}

fn current_os_app_paths(app_paths: &AppPathsDetect) -> &[String] {
    #[cfg(target_os = "macos")]
    {
        &app_paths.macos
    }
    #[cfg(target_os = "windows")]
    {
        &app_paths.windows
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        &app_paths.linux
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn loads_all_builtin_descriptors() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let descs = load_descriptors(&paths).unwrap();
        let ids: Vec<&str> = descs.iter().map(|(d, _)| d.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["agy", "claude", "codex", "cursor", "grok", "opencode", "pi"]
        );

        let agy = descs.iter().find(|(d, _)| d.id == "agy").unwrap();
        assert!(agy.0.skills.shared_root_only);
        assert!(!agy.0.skills.supports_symlinks);
        assert_eq!(
            agy.0.skills.shared_project_dir.as_deref(),
            Some(".agents/skills")
        );
    }

    #[test]
    fn grok_descriptor_uses_build_paths_and_keeps_cursor_as_legacy() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let descs = load_descriptors(&paths).unwrap();
        let grok = descs
            .iter()
            .find(|(d, _)| d.id == "grok")
            .unwrap()
            .0
            .clone();
        assert_eq!(grok.name, "Grok Build");
        assert_eq!(grok.detect.binaries, vec!["grok"]);
        assert_eq!(grok.detect.env_home.as_deref(), Some("GROK_HOME"));
        assert_eq!(grok.skills.global_dir, "~/.grok/skills");
        assert_eq!(grok.skills.project_dir, ".grok/skills");
        let mcp = grok.mcp.as_ref().unwrap();
        assert_eq!(mcp.global_file.as_deref(), Some("~/.grok/config.toml"));
        assert_eq!(mcp.project_file.as_deref(), Some(".grok/config.toml"));
        assert_eq!(mcp.format.as_deref(), Some("toml"));
        assert_eq!(mcp.root_key.as_deref(), Some("mcp_servers"));
        assert_eq!(mcp.adapter.as_deref(), Some("grok_toml_mcp"));
        let hooks = grok.hooks.as_ref().unwrap();
        assert_eq!(hooks.driver.as_deref(), Some("hooks_json"));
        assert_eq!(hooks.global_file.as_deref(), Some("~/.grok/hooks/skm.json"));

        let cursor = descs.iter().find(|(d, _)| d.id == "cursor").unwrap();
        assert!(cursor.0.name.contains("legacy"));
    }

    #[test]
    fn relocated_config_homes_redirect_skills_mcp_and_hooks() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let descs = load_descriptors(&paths).unwrap();
        let claude = descs
            .iter()
            .find(|(d, _)| d.id == "claude")
            .unwrap()
            .0
            .clone();
        assert_eq!(
            resolve_agent_global_dir_with_env(&claude, Some("/work/.claude-work")),
            PathBuf::from("/work/.claude-work/skills")
        );
        assert_eq!(
            resolve_agent_global_file_with_env(
                &claude,
                "~/.claude.json",
                Some("/work/.claude-work")
            ),
            PathBuf::from("/work/.claude-work/.claude.json")
        );
        assert_eq!(
            resolve_agent_global_file_with_env(
                &claude,
                "~/.claude/settings.json",
                Some("/work/.claude-work")
            ),
            PathBuf::from("/work/.claude-work/settings.json")
        );
        // An unset/empty override falls back to the default paths.
        assert_eq!(
            resolve_agent_global_dir_with_env(&claude, Some("  ")),
            expand_path("~/.claude/skills")
        );
        assert_eq!(
            resolve_agent_global_file_with_env(&claude, "~/.claude.json", None),
            expand_path("~/.claude.json")
        );

        let grok = descs
            .iter()
            .find(|(d, _)| d.id == "grok")
            .unwrap()
            .0
            .clone();
        assert_eq!(
            resolve_agent_global_file_with_env(
                &grok,
                "~/.grok/hooks/skm.json",
                Some("/work/grok-home")
            ),
            PathBuf::from("/work/grok-home/hooks/skm.json")
        );

        let with_subdir: AgentDescriptor = toml::from_str(
            r#"
schema_version = 1
id = "gemini"
name = "Gemini CLI"
[detect]
env_home = "GEMINI_CLI_HOME"
env_home_subdir = ".gemini"
[skills]
global_dir = "~/.gemini/skills"
project_dir = ".gemini/skills"
"#,
        )
        .unwrap();
        assert_eq!(
            resolve_agent_global_dir_with_env(&with_subdir, Some("/home/u")),
            PathBuf::from("/home/u/.gemini/skills")
        );
        assert_eq!(
            resolve_agent_global_file_with_env(
                &with_subdir,
                "~/.gemini/settings.json",
                Some("/home/u")
            ),
            PathBuf::from("/home/u/.gemini/settings.json")
        );
    }

    #[test]
    fn ensure_user_descriptor_writes_builtin_override_and_rejects_unknown() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let path = ensure_user_descriptor_file(&paths, "claude").unwrap();
        assert_eq!(path, paths.user_agents_dir().join("claude.toml"));
        assert!(path.is_file());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("id = \"claude\""));

        // Existing valid file is preserved verbatim
        let custom = "id = \"claude\"\nname = \"Custom Claude\"\n[skills]\nglobal_dir = \"~/custom/skills\"\nproject_dir = \".claude/skills\"\n";
        std::fs::write(&path, custom).unwrap();
        let path2 = ensure_user_descriptor_file(&paths, "claude").unwrap();
        assert_eq!(path2, path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);

        assert!(matches!(
            ensure_user_descriptor_file(&paths, "nope"),
            Err(SkmError::UnknownAgent(_))
        ));
    }

    #[test]
    fn user_descriptor_overrides_builtin() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        std::fs::create_dir_all(paths.user_agents_dir()).unwrap();
        std::fs::write(
            paths.user_agents_dir().join("claude.toml"),
            r#"
schema_version = 1
id = "claude"
name = "Claude Custom"
[skills]
global_dir = "~/custom-claude/skills"
project_dir = ".custom-claude/skills"
"#,
        )
        .unwrap();

        let descs = load_descriptors(&paths).unwrap();
        let (claude, is_custom) = descs.iter().find(|(d, _)| d.id == "claude").unwrap();
        assert!(is_custom);
        assert_eq!(claude.name, "Claude Custom");
    }
}
