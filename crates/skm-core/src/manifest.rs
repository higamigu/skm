use crate::config::{LinkMode, atomic_write};
use crate::error::{Result, SkmError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GitMode {
    #[default]
    LocalExclude,
    Gitignore,
    Vendored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LocalLinkMode {
    #[default]
    Direct,
    Snapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProjectSection {
    #[serde(default)]
    pub git_mode: GitMode,
    #[serde(default)]
    pub link_mode: Option<LinkMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AgentSelection {
    #[default]
    All,
    Only(Vec<String>),
    Exclude(Vec<String>),
}

impl AgentSelection {
    pub fn matches(&self, agent_id: &str) -> bool {
        match self {
            AgentSelection::All => true,
            AgentSelection::Only(list) => list.iter().any(|a| a == agent_id),
            AgentSelection::Exclude(list) => !list.iter().any(|a| a == agent_id),
        }
    }

    pub fn referenced_agents(&self) -> &[String] {
        match self {
            AgentSelection::All => &[],
            AgentSelection::Only(list) | AgentSelection::Exclude(list) => list.as_slice(),
        }
    }

    /// Returns a new selection with `agents` enabled.
    pub fn enable_agents(&self, agents: &[String]) -> AgentSelection {
        match self {
            AgentSelection::All => AgentSelection::All,
            AgentSelection::Only(list) => {
                let mut next = list.clone();
                for a in agents {
                    if !next.iter().any(|x| x == a) {
                        next.push(a.clone());
                    }
                }
                next.sort();
                AgentSelection::Only(next)
            }
            AgentSelection::Exclude(list) => {
                let mut next: Vec<String> = list
                    .iter()
                    .filter(|x| !agents.iter().any(|a| a == *x))
                    .cloned()
                    .collect();
                next.sort();
                if next.is_empty() {
                    AgentSelection::All
                } else {
                    AgentSelection::Exclude(next)
                }
            }
        }
    }

    /// Returns a new selection with `agents` disabled.
    pub fn disable_agents(&self, agents: &[String]) -> AgentSelection {
        match self {
            AgentSelection::All => {
                let mut next = Vec::new();
                for a in agents {
                    if !next.iter().any(|x| x == a) {
                        next.push(a.clone());
                    }
                }
                next.sort();
                if next.is_empty() {
                    AgentSelection::All
                } else {
                    AgentSelection::Exclude(next)
                }
            }
            AgentSelection::Only(list) => {
                let mut next: Vec<String> = list
                    .iter()
                    .filter(|x| !agents.iter().any(|a| a == *x))
                    .cloned()
                    .collect();
                next.sort();
                AgentSelection::Only(next)
            }
            AgentSelection::Exclude(list) => {
                let mut next = list.clone();
                for a in agents {
                    if !next.iter().any(|x| x == a) {
                        next.push(a.clone());
                    }
                }
                next.sort();
                AgentSelection::Exclude(next)
            }
        }
    }
}

impl Serialize for AgentSelection {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            AgentSelection::All => serializer.serialize_str("all"),
            AgentSelection::Only(list) => list.serialize(serializer),
            AgentSelection::Exclude(list) => {
                #[derive(Serialize)]
                struct Ex<'a> {
                    exclude: &'a [String],
                }
                Ex { exclude: list }.serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for AgentSelection {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Str(String),
            List(Vec<String>),
            Exclude { exclude: Vec<String> },
        }

        match Raw::deserialize(deserializer)? {
            Raw::Str(s) if s == "all" => Ok(AgentSelection::All),
            Raw::Str(other) => Err(serde::de::Error::custom(format!(
                "invalid agents string '{other}', expected \"all\" or array of agent IDs"
            ))),
            Raw::List(v) => Ok(AgentSelection::Only(v)),
            Raw::Exclude { exclude } => Ok(AgentSelection::Exclude(exclude)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresetSpec {
    pub source: String,
    #[serde(rename = "ref", default)]
    pub ref_name: Option<String>,
    #[serde(default = "default_preset_path")]
    pub path: String,
}

fn default_preset_path() -> String {
    "preset.toml".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SkillSpec {
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub subpath: Option<String>,
    #[serde(rename = "ref", default)]
    pub ref_name: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub link_mode: Option<LocalLinkMode>,
    #[serde(default)]
    pub agents: Option<AgentSelection>,
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Registry provider ID when a skill was added from a registry catalog.
    #[serde(default)]
    pub registry: Option<String>,
    /// When true, `skm update` leaves this skill pinned at its locked revision.
    #[serde(default)]
    pub pinned: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SubagentSpec {
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub subpath: Option<String>,
    #[serde(rename = "ref", default)]
    pub ref_name: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub link_mode: Option<LocalLinkMode>,
    #[serde(default)]
    pub agents: Option<AgentSelection>,
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Registry provider ID when a subagent was added from a registry catalog.
    #[serde(default)]
    pub registry: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    #[default]
    Stdio,
    Http,
    Sse,
}

impl McpTransport {
    pub fn as_str(&self) -> &'static str {
        match self {
            McpTransport::Stdio => "stdio",
            McpTransport::Http => "http",
            McpTransport::Sse => "sse",
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct McpServerSpec {
    #[serde(default)]
    pub transport: Option<McpTransport>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    /// Optional project-local dotenv file for stdio servers, loaded at launch by `skm mcp exec`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<String>,
    #[serde(default)]
    pub agents: Option<AgentSelection>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_missing_binary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    Recipe,
    Command,
}

impl HookKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            HookKind::Recipe => "recipe",
            HookKind::Command => "command",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    PreToolUse,
    PostToolUse,
    UserPromptSubmit,
    Stop,
    SessionStart,
}

impl HookEvent {
    pub const ALL: [HookEvent; 5] = [
        HookEvent::PreToolUse,
        HookEvent::PostToolUse,
        HookEvent::UserPromptSubmit,
        HookEvent::Stop,
        HookEvent::SessionStart,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            HookEvent::PreToolUse => "pre_tool_use",
            HookEvent::PostToolUse => "post_tool_use",
            HookEvent::UserPromptSubmit => "user_prompt_submit",
            HookEvent::Stop => "stop",
            HookEvent::SessionStart => "session_start",
        }
    }

    /// Plain-language explanation used by interactive hook creation.
    pub fn description(&self) -> &'static str {
        match self {
            HookEvent::PreToolUse => "Runs before a tool call (can inspect or block it)",
            HookEvent::PostToolUse => "Runs after a tool call completes",
            HookEvent::UserPromptSubmit => "Runs when the user submits a prompt",
            HookEvent::Stop => "Runs when the agent finishes responding",
            HookEvent::SessionStart => "Runs when a new agent session starts",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HookSpec {
    #[serde(default)]
    pub kind: Option<HookKind>,
    #[serde(default)]
    pub recipe: Option<String>,
    #[serde(default)]
    pub binary: Option<String>,
    #[serde(default)]
    pub min_version: Option<String>,
    #[serde(default)]
    pub install_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub uninstall_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub status_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub event: Option<HookEvent>,
    #[serde(default)]
    pub matcher: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub agents: Option<AgentSelection>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

impl HookSpec {
    pub fn resolved_kind(&self) -> Option<HookKind> {
        if let Some(k) = self.kind {
            return Some(k);
        }
        if self.recipe.is_some() || self.binary.is_some() || self.install_cmd.is_some() {
            return Some(HookKind::Recipe);
        }
        if self.event.is_some() || self.command.is_some() {
            return Some(HookKind::Command);
        }
        None
    }
}

/// First-class external recipe/integration entry stored under `[recipes.<id>]`.
///
/// Legacy entries using `[hooks.<id>] kind = "recipe"` remain supported through
/// [`HookSpec`] and keep their historical `hook` ledger kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RecipeSpec {
    #[serde(default)]
    pub recipe: Option<String>,
    #[serde(default)]
    pub binary: Option<String>,
    #[serde(default)]
    pub min_version: Option<String>,
    #[serde(default)]
    pub install_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub uninstall_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub status_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub agents: Option<AgentSelection>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

impl RecipeSpec {
    /// Lossless view used by the shared recipe resolver and planner.
    pub fn to_hook_spec(&self) -> HookSpec {
        HookSpec {
            kind: Some(HookKind::Recipe),
            recipe: self.recipe.clone(),
            binary: self.binary.clone(),
            min_version: self.min_version.clone(),
            install_cmd: self.install_cmd.clone(),
            uninstall_cmd: self.uninstall_cmd.clone(),
            status_cmd: self.status_cmd.clone(),
            agents: self.agents.clone(),
            enabled: self.enabled,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub project: ProjectSection,
    #[serde(default)]
    pub presets: BTreeMap<String, PresetSpec>,
    #[serde(default)]
    pub skills: BTreeMap<String, SkillSpec>,
    #[serde(default)]
    pub subagents: BTreeMap<String, SubagentSpec>,
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServerSpec>,
    #[serde(default)]
    pub hooks: BTreeMap<String, HookSpec>,
    #[serde(default)]
    pub recipes: BTreeMap<String, RecipeSpec>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            schema_version: 1,
            project: ProjectSection::default(),
            presets: BTreeMap::new(),
            skills: BTreeMap::new(),
            subagents: BTreeMap::new(),
            mcp: BTreeMap::new(),
            hooks: BTreeMap::new(),
            recipes: BTreeMap::new(),
        }
    }
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        toml::from_str(&raw).map_err(|e| SkmError::Manifest {
            path: path.to_path_buf(),
            message: e.to_string(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresetManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub skills: BTreeMap<String, SkillSpec>,
    #[serde(default)]
    pub subagents: BTreeMap<String, SubagentSpec>,
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServerSpec>,
    #[serde(default)]
    pub hooks: BTreeMap<String, HookSpec>,
}

#[derive(Debug, Clone)]
pub struct ResolvedSkillEntry {
    pub id: String,
    pub spec: SkillSpec,
    pub agents: AgentSelection,
    pub from_preset: Option<String>,
    pub is_local_override: bool,
    /// True when this skill's source/revision originates from `skm.local.toml` (so its
    /// reviewed commit/hash is tracked in the local lockfile instead of the shared lockfile).
    pub is_local_origin: bool,
    /// True when the skill is also declared in the shared base manifest or a shared preset, so
    /// shared lockfile entries must be preserved even while a local origin override is active.
    pub has_shared_origin: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedSubagentEntry {
    pub id: String,
    pub spec: SubagentSpec,
    pub agents: AgentSelection,
    pub from_preset: Option<String>,
    pub is_local_override: bool,
    /// True when this subagent's source/revision originates from `skm.local.toml`.
    pub is_local_origin: bool,
    /// True when the subagent is also declared in the shared base manifest, so shared
    /// lockfile entries must be preserved while a local-origin override is active.
    pub has_shared_origin: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedMcpEntry {
    pub id: String,
    pub spec: McpServerSpec,
    pub agents: AgentSelection,
    pub from_preset: Option<String>,
    pub is_local_override: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedHookEntry {
    pub id: String,
    pub spec: HookSpec,
    pub agents: AgentSelection,
    pub from_preset: Option<String>,
    pub is_local_override: bool,
    /// Which manifest layer last set each command-bearing recipe field. Used to refuse running
    /// commands that come from manifests the user did not write themselves.
    pub command_origins: HookCommandOrigins,
}

#[derive(Debug, Clone)]
pub struct ResolvedRecipeEntry {
    pub id: String,
    pub spec: RecipeSpec,
    pub agents: AgentSelection,
    pub is_local_override: bool,
    /// Which manifest layer last set each command-bearing recipe field.
    pub command_origins: HookCommandOrigins,
}

/// The manifest layer a resolved value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestLayer {
    /// A remote team preset.
    Preset,
    /// The base `skm.toml` (committed and shared in project scope).
    Base,
    /// The personal `skm.local.toml` overlay.
    Local,
}

/// Per-field provenance for the recipe fields that cause skm to execute something.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookCommandOrigins {
    pub binary: Option<ManifestLayer>,
    pub install_cmd: Option<ManifestLayer>,
    pub uninstall_cmd: Option<ManifestLayer>,
    pub status_cmd: Option<ManifestLayer>,
}

impl HookCommandOrigins {
    fn from_spec(spec: &HookSpec, layer: ManifestLayer) -> Self {
        let mut o = Self::default();
        o.overlay(spec, layer);
        o
    }

    fn overlay(&mut self, spec: &HookSpec, layer: ManifestLayer) {
        if spec.binary.is_some() {
            self.binary = Some(layer);
        }
        if spec.install_cmd.is_some() {
            self.install_cmd = Some(layer);
        }
        if spec.uninstall_cmd.is_some() {
            self.uninstall_cmd = Some(layer);
        }
        if spec.status_cmd.is_some() {
            self.status_cmd = Some(layer);
        }
    }

    fn from_recipe_spec(spec: &RecipeSpec, layer: ManifestLayer) -> Self {
        let mut o = Self::default();
        o.overlay_recipe_spec(spec, layer);
        o
    }

    fn overlay_recipe_spec(&mut self, spec: &RecipeSpec, layer: ManifestLayer) {
        if spec.binary.is_some() {
            self.binary = Some(layer);
        }
        if spec.install_cmd.is_some() {
            self.install_cmd = Some(layer);
        }
        if spec.uninstall_cmd.is_some() {
            self.uninstall_cmd = Some(layer);
        }
        if spec.status_cmd.is_some() {
            self.status_cmd = Some(layer);
        }
    }

    /// All layers that contributed an inline command-bearing field.
    pub fn layers(&self) -> impl Iterator<Item = ManifestLayer> {
        [
            self.binary,
            self.install_cmd,
            self.uninstall_cmd,
            self.status_cmd,
        ]
        .into_iter()
        .flatten()
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedManifest {
    pub project: ProjectSection,
    pub skills: BTreeMap<String, ResolvedSkillEntry>,
    pub subagents: BTreeMap<String, ResolvedSubagentEntry>,
    pub mcp: BTreeMap<String, ResolvedMcpEntry>,
    pub hooks: BTreeMap<String, ResolvedHookEntry>,
    pub recipes: BTreeMap<String, ResolvedRecipeEntry>,
    pub presets: BTreeMap<String, PresetSpec>,
    /// Skill IDs declared and enabled in shared layers (base `skm.toml` or shared presets),
    /// retained even when locally disabled in `skm.local.toml` so shared `skm.lock` entries
    /// are not pruned.
    pub shared_skill_ids: HashSet<String>,
    /// Subagent IDs declared and enabled in shared layers (base `skm.toml` or shared presets),
    /// retained even when locally disabled in `skm.local.toml` so shared `skm.lock` entries
    /// are not pruned.
    pub shared_subagent_ids: HashSet<String>,
}

/// Applies Revision 1 precedence rules:
/// 1. Expand presets in lexical order by preset ID.
/// 2. Duplicate skill ID across two presets without an explicit override in `base` or `local` errors.
/// 3. `base` `[skills.<id>]` overrides preset fields.
/// 4. `local` (`skm.local.toml`) overrides `base` and presets.
/// 5. Skills with `enabled = false` are excluded.
pub fn resolve_manifest(
    base: &Manifest,
    local: Option<&Manifest>,
    expanded_presets: &BTreeMap<String, PresetManifest>,
) -> Result<ResolvedManifest> {
    resolve_manifest_with_disabled(base, local, expanded_presets, false)
}

/// Like [`resolve_manifest`], but retains entries with `enabled = false` so callers can
/// inspect disabled preset-provided skills and preserve their preset metadata/agents.
pub fn resolve_manifest_including_disabled(
    base: &Manifest,
    local: Option<&Manifest>,
    expanded_presets: &BTreeMap<String, PresetManifest>,
) -> Result<ResolvedManifest> {
    resolve_manifest_with_disabled(base, local, expanded_presets, true)
}

fn resolve_manifest_with_disabled(
    base: &Manifest,
    local: Option<&Manifest>,
    expanded_presets: &BTreeMap<String, PresetManifest>,
    include_disabled: bool,
) -> Result<ResolvedManifest> {
    let explicit_override_ids: HashSet<&str> = base
        .skills
        .keys()
        .map(String::as_str)
        .chain(
            local
                .into_iter()
                .flat_map(|l| l.skills.keys().map(String::as_str)),
        )
        .collect();

    let mut merged: BTreeMap<String, ResolvedSkillEntry> = BTreeMap::new();

    // 1. Expand presets in lexical order
    for (preset_id, preset_manifest) in expanded_presets {
        for (skill_id, spec) in &preset_manifest.skills {
            if let Some(existing) = merged.get(skill_id)
                && !explicit_override_ids.contains(skill_id.as_str())
            {
                return Err(SkmError::PresetCollision {
                    skill_id: skill_id.clone(),
                    first: existing.from_preset.clone().unwrap_or_default(),
                    second: preset_id.clone(),
                });
            }
            merged.insert(
                skill_id.clone(),
                ResolvedSkillEntry {
                    id: skill_id.clone(),
                    agents: spec.agents.clone().unwrap_or(AgentSelection::All),
                    spec: spec.clone(),
                    from_preset: Some(preset_id.clone()),
                    is_local_override: false,
                    is_local_origin: false,
                    has_shared_origin: base.presets.contains_key(preset_id),
                },
            );
        }
    }

    // 2. Apply base manifest skills (override or add)
    for (skill_id, spec) in &base.skills {
        apply_skill_overlay(&mut merged, skill_id, spec, false);
    }
    let shared_skill_ids: HashSet<String> = merged
        .iter()
        .filter(|(_, entry)| entry.has_shared_origin && entry.spec.enabled.unwrap_or(true))
        .map(|(id, _)| id.clone())
        .collect();

    // 3. Apply skm.local.toml skills (override or add)
    let mut project = base.project.clone();
    if let Some(local_m) = local {
        if local_m.project.link_mode.is_some() {
            project.link_mode = local_m.project.link_mode;
        }
        for (skill_id, spec) in &local_m.skills {
            apply_skill_overlay(&mut merged, skill_id, spec, true);
        }
    }

    // 4. Filter out explicitly disabled skills
    if !include_disabled {
        merged.retain(|_, entry| entry.spec.enabled.unwrap_or(true));
    }

    // 4b. Resolve subagents (presets -> base -> local, filter enabled=false)
    let explicit_subagent_override_ids: HashSet<&str> = base
        .subagents
        .keys()
        .map(String::as_str)
        .chain(
            local
                .into_iter()
                .flat_map(|l| l.subagents.keys().map(String::as_str)),
        )
        .collect();
    let mut merged_subagents: BTreeMap<String, ResolvedSubagentEntry> = BTreeMap::new();
    for (preset_id, preset_manifest) in expanded_presets {
        for (subagent_id, spec) in &preset_manifest.subagents {
            if let Some(existing) = merged_subagents.get(subagent_id)
                && !explicit_subagent_override_ids.contains(subagent_id.as_str())
            {
                return Err(SkmError::PresetCollision {
                    skill_id: subagent_id.clone(),
                    first: existing.from_preset.clone().unwrap_or_default(),
                    second: preset_id.clone(),
                });
            }
            merged_subagents.insert(
                subagent_id.clone(),
                ResolvedSubagentEntry {
                    id: subagent_id.clone(),
                    agents: spec.agents.clone().unwrap_or(AgentSelection::All),
                    spec: spec.clone(),
                    from_preset: Some(preset_id.clone()),
                    is_local_override: false,
                    is_local_origin: false,
                    has_shared_origin: base.presets.contains_key(preset_id),
                },
            );
        }
    }
    for (subagent_id, spec) in &base.subagents {
        apply_subagent_overlay(&mut merged_subagents, subagent_id, spec, false);
    }
    let shared_subagent_ids: HashSet<String> = merged_subagents
        .iter()
        .filter(|(_, entry)| entry.has_shared_origin && entry.spec.enabled.unwrap_or(true))
        .map(|(id, _)| id.clone())
        .collect();
    if let Some(local_m) = local {
        for (subagent_id, spec) in &local_m.subagents {
            apply_subagent_overlay(&mut merged_subagents, subagent_id, spec, true);
        }
    }
    if !include_disabled {
        merged_subagents.retain(|_, entry| entry.spec.enabled.unwrap_or(true));
    }

    // 5. Resolve MCP servers (presets -> base -> local, filter enabled=false)
    let mut merged_mcp: BTreeMap<String, ResolvedMcpEntry> = BTreeMap::new();
    for (preset_id, preset_manifest) in expanded_presets {
        for (mcp_id, spec) in &preset_manifest.mcp {
            merged_mcp.insert(
                mcp_id.clone(),
                ResolvedMcpEntry {
                    id: mcp_id.clone(),
                    agents: spec.agents.clone().unwrap_or(AgentSelection::All),
                    spec: spec.clone(),
                    from_preset: Some(preset_id.clone()),
                    is_local_override: false,
                },
            );
        }
    }
    for (mcp_id, spec) in &base.mcp {
        apply_mcp_overlay(&mut merged_mcp, mcp_id, spec, false);
    }
    if let Some(local_m) = local {
        for (mcp_id, spec) in &local_m.mcp {
            apply_mcp_overlay(&mut merged_mcp, mcp_id, spec, true);
        }
    }
    if !include_disabled {
        merged_mcp.retain(|_, entry| entry.spec.enabled.unwrap_or(true));
    }

    // 6. Resolve Hooks (presets -> base -> local, filter enabled=false)
    let mut merged_hooks: BTreeMap<String, ResolvedHookEntry> = BTreeMap::new();
    for (preset_id, preset_manifest) in expanded_presets {
        for (hook_id, spec) in &preset_manifest.hooks {
            merged_hooks.insert(
                hook_id.clone(),
                ResolvedHookEntry {
                    id: hook_id.clone(),
                    agents: spec.agents.clone().unwrap_or(AgentSelection::All),
                    spec: spec.clone(),
                    from_preset: Some(preset_id.clone()),
                    is_local_override: false,
                    command_origins: HookCommandOrigins::from_spec(spec, ManifestLayer::Preset),
                },
            );
        }
    }
    for (hook_id, spec) in &base.hooks {
        apply_hook_overlay(&mut merged_hooks, hook_id, spec, false);
    }
    if let Some(local_m) = local {
        for (hook_id, spec) in &local_m.hooks {
            apply_hook_overlay(&mut merged_hooks, hook_id, spec, true);
        }
    }
    // 7. Resolve first-class recipes/integrations (base -> local)
    let mut merged_recipes: BTreeMap<String, ResolvedRecipeEntry> = BTreeMap::new();
    for (recipe_id, spec) in &base.recipes {
        apply_recipe_overlay(&mut merged_recipes, recipe_id, spec, false);
    }
    if let Some(local_m) = local {
        for (recipe_id, spec) in &local_m.recipes {
            apply_recipe_overlay(&mut merged_recipes, recipe_id, spec, true);
        }
    }
    // Reject duplicate IDs even when one side is disabled via an overlay.
    for recipe_id in merged_recipes.keys() {
        if let Some(hook) = merged_hooks.get(recipe_id)
            && matches!(hook.spec.resolved_kind(), Some(HookKind::Recipe))
        {
            return Err(SkmError::InvalidArgument(format!(
                "artifact ID '{recipe_id}' is defined as both [recipes.{recipe_id}] and legacy [hooks.{recipe_id}] kind = \"recipe\"; keep only one entry"
            )));
        }
    }
    if !include_disabled {
        merged_hooks.retain(|_, entry| entry.spec.enabled.unwrap_or(true));
        merged_recipes.retain(|_, entry| entry.spec.enabled.unwrap_or(true));
    }

    Ok(ResolvedManifest {
        project,
        skills: merged,
        subagents: merged_subagents,
        mcp: merged_mcp,
        hooks: merged_hooks,
        recipes: merged_recipes,
        presets: merged_preset_specs(base, local),
        shared_skill_ids,
        shared_subagent_ids,
    })
}

/// Merges base `[presets.*]` with `skm.local.toml` presets (local overrides same preset ID).
pub fn merged_preset_specs(
    base: &Manifest,
    local: Option<&Manifest>,
) -> BTreeMap<String, PresetSpec> {
    let mut presets = base.presets.clone();
    if let Some(local) = local {
        for (id, spec) in &local.presets {
            presets.insert(id.clone(), spec.clone());
        }
    }
    presets
}

/// Derives a safe preset ID from a source URL/path.
pub fn derive_preset_id(source: &str) -> String {
    let tail = std::path::Path::new(source)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("preset")
        .to_string();
    let cleaned: String = tail
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "preset".into()
    } else {
        cleaned
    }
}

fn apply_skill_overlay(
    merged: &mut BTreeMap<String, ResolvedSkillEntry>,
    skill_id: &str,
    overlay: &SkillSpec,
    is_local: bool,
) {
    let overlay_has_origin = overlay.source.is_some()
        || overlay.subpath.is_some()
        || overlay.ref_name.is_some()
        || overlay.path.is_some();
    if let Some(existing) = merged.get_mut(skill_id) {
        if overlay.source.is_some() {
            existing.spec.source = overlay.source.clone();
        }
        if overlay.subpath.is_some() {
            existing.spec.subpath = overlay.subpath.clone();
        }
        if overlay.ref_name.is_some() {
            existing.spec.ref_name = overlay.ref_name.clone();
        }
        if overlay.path.is_some() {
            existing.spec.path = overlay.path.clone();
        }
        if overlay.link_mode.is_some() {
            existing.spec.link_mode = overlay.link_mode;
        }
        if let Some(agents) = &overlay.agents {
            existing.spec.agents = Some(agents.clone());
            existing.agents = agents.clone();
        }
        if overlay.enabled.is_some() {
            existing.spec.enabled = overlay.enabled;
        }
        if overlay.registry.is_some() {
            existing.spec.registry = overlay.registry.clone();
        }
        if overlay.pinned.is_some() {
            existing.spec.pinned = overlay.pinned;
        }
        // `link_mode` only affects local-path skills; overriding it on a shared git
        // skill must not move that skill's lock lookup to skm.local.lock.
        let link_mode_changes_origin = overlay.link_mode.is_some() && existing.spec.path.is_some();
        if overlay_has_origin || link_mode_changes_origin {
            existing.is_local_origin = is_local;
        }
        if !is_local {
            existing.has_shared_origin = true;
        }
        if is_local {
            existing.is_local_override = true;
        }
    } else {
        merged.insert(
            skill_id.to_string(),
            ResolvedSkillEntry {
                id: skill_id.to_string(),
                agents: overlay.agents.clone().unwrap_or(AgentSelection::All),
                spec: overlay.clone(),
                from_preset: None,
                is_local_override: is_local,
                is_local_origin: is_local,
                has_shared_origin: !is_local,
            },
        );
    }
}

fn apply_subagent_overlay(
    merged: &mut BTreeMap<String, ResolvedSubagentEntry>,
    subagent_id: &str,
    overlay: &SubagentSpec,
    is_local: bool,
) {
    let overlay_has_origin = overlay.source.is_some()
        || overlay.subpath.is_some()
        || overlay.ref_name.is_some()
        || overlay.path.is_some();
    if let Some(existing) = merged.get_mut(subagent_id) {
        if overlay.source.is_some() {
            existing.spec.source = overlay.source.clone();
        }
        if overlay.subpath.is_some() {
            existing.spec.subpath = overlay.subpath.clone();
        }
        if overlay.ref_name.is_some() {
            existing.spec.ref_name = overlay.ref_name.clone();
        }
        if overlay.path.is_some() {
            existing.spec.path = overlay.path.clone();
        }
        if overlay.link_mode.is_some() {
            existing.spec.link_mode = overlay.link_mode;
        }
        if let Some(agents) = &overlay.agents {
            existing.spec.agents = Some(agents.clone());
            existing.agents = agents.clone();
        }
        if overlay.enabled.is_some() {
            existing.spec.enabled = overlay.enabled;
        }
        if overlay.registry.is_some() {
            existing.spec.registry = overlay.registry.clone();
        }
        let link_mode_changes_origin = overlay.link_mode.is_some() && existing.spec.path.is_some();
        if overlay_has_origin || link_mode_changes_origin {
            existing.is_local_origin = is_local;
        }
        if !is_local {
            existing.has_shared_origin = true;
        }
        if is_local {
            existing.is_local_override = true;
        }
    } else {
        merged.insert(
            subagent_id.to_string(),
            ResolvedSubagentEntry {
                id: subagent_id.to_string(),
                agents: overlay.agents.clone().unwrap_or(AgentSelection::All),
                spec: overlay.clone(),
                from_preset: None,
                is_local_override: is_local,
                is_local_origin: is_local,
                has_shared_origin: !is_local,
            },
        );
    }
}

fn apply_mcp_overlay(
    merged: &mut BTreeMap<String, ResolvedMcpEntry>,
    mcp_id: &str,
    overlay: &McpServerSpec,
    is_local: bool,
) {
    if let Some(existing) = merged.get_mut(mcp_id) {
        if overlay.transport.is_some() {
            existing.spec.transport = overlay.transport;
        }
        if overlay.command.is_some() {
            existing.spec.command = overlay.command.clone();
        }
        if overlay.args.is_some() {
            existing.spec.args = overlay.args.clone();
        }
        if overlay.url.is_some() {
            existing.spec.url = overlay.url.clone();
        }
        if overlay.headers.is_some() {
            existing.spec.headers = overlay.headers.clone();
        }
        if overlay.env.is_some() {
            existing.spec.env = overlay.env.clone();
        }
        if overlay.env_file.is_some() {
            existing.spec.env_file = overlay.env_file.clone();
        }
        if let Some(agents) = &overlay.agents {
            existing.spec.agents = Some(agents.clone());
            existing.agents = agents.clone();
        }
        if overlay.enabled.is_some() {
            existing.spec.enabled = overlay.enabled;
        }
        if is_local {
            existing.is_local_override = true;
        }
    } else {
        merged.insert(
            mcp_id.to_string(),
            ResolvedMcpEntry {
                id: mcp_id.to_string(),
                agents: overlay.agents.clone().unwrap_or(AgentSelection::All),
                spec: overlay.clone(),
                from_preset: None,
                is_local_override: is_local,
            },
        );
    }
}

fn apply_hook_overlay(
    merged: &mut BTreeMap<String, ResolvedHookEntry>,
    hook_id: &str,
    overlay: &HookSpec,
    is_local: bool,
) {
    let layer = if is_local {
        ManifestLayer::Local
    } else {
        ManifestLayer::Base
    };
    if let Some(existing) = merged.get_mut(hook_id) {
        if overlay.kind.is_some() {
            existing.spec.kind = overlay.kind;
        }
        if overlay.recipe.is_some() {
            existing.spec.recipe = overlay.recipe.clone();
        }
        if overlay.binary.is_some() {
            existing.spec.binary = overlay.binary.clone();
        }
        if overlay.min_version.is_some() {
            existing.spec.min_version = overlay.min_version.clone();
        }
        if overlay.install_cmd.is_some() {
            existing.spec.install_cmd = overlay.install_cmd.clone();
        }
        if overlay.uninstall_cmd.is_some() {
            existing.spec.uninstall_cmd = overlay.uninstall_cmd.clone();
        }
        if overlay.status_cmd.is_some() {
            existing.spec.status_cmd = overlay.status_cmd.clone();
        }
        if overlay.event.is_some() {
            existing.spec.event = overlay.event;
        }
        if overlay.matcher.is_some() {
            existing.spec.matcher = overlay.matcher.clone();
        }
        if overlay.command.is_some() {
            existing.spec.command = overlay.command.clone();
        }
        if overlay.timeout_secs.is_some() {
            existing.spec.timeout_secs = overlay.timeout_secs;
        }
        if let Some(agents) = &overlay.agents {
            existing.spec.agents = Some(agents.clone());
            existing.agents = agents.clone();
        }
        if overlay.enabled.is_some() {
            existing.spec.enabled = overlay.enabled;
        }
        if is_local {
            existing.is_local_override = true;
        }
        existing.command_origins.overlay(overlay, layer);
    } else {
        merged.insert(
            hook_id.to_string(),
            ResolvedHookEntry {
                id: hook_id.to_string(),
                agents: overlay.agents.clone().unwrap_or(AgentSelection::All),
                spec: overlay.clone(),
                from_preset: None,
                is_local_override: is_local,
                command_origins: HookCommandOrigins::from_spec(overlay, layer),
            },
        );
    }
}

fn apply_recipe_overlay(
    merged: &mut BTreeMap<String, ResolvedRecipeEntry>,
    recipe_id: &str,
    overlay: &RecipeSpec,
    is_local: bool,
) {
    let layer = if is_local {
        ManifestLayer::Local
    } else {
        ManifestLayer::Base
    };
    if let Some(existing) = merged.get_mut(recipe_id) {
        if overlay.recipe.is_some() {
            existing.spec.recipe = overlay.recipe.clone();
        }
        if overlay.binary.is_some() {
            existing.spec.binary = overlay.binary.clone();
        }
        if overlay.min_version.is_some() {
            existing.spec.min_version = overlay.min_version.clone();
        }
        if overlay.install_cmd.is_some() {
            existing.spec.install_cmd = overlay.install_cmd.clone();
        }
        if overlay.uninstall_cmd.is_some() {
            existing.spec.uninstall_cmd = overlay.uninstall_cmd.clone();
        }
        if overlay.status_cmd.is_some() {
            existing.spec.status_cmd = overlay.status_cmd.clone();
        }
        if let Some(agents) = &overlay.agents {
            existing.spec.agents = Some(agents.clone());
            existing.agents = agents.clone();
        }
        if overlay.enabled.is_some() {
            existing.spec.enabled = overlay.enabled;
        }
        if is_local {
            existing.is_local_override = true;
        }
        existing.command_origins.overlay_recipe_spec(overlay, layer);
    } else {
        merged.insert(
            recipe_id.to_string(),
            ResolvedRecipeEntry {
                id: recipe_id.to_string(),
                agents: overlay.agents.clone().unwrap_or(AgentSelection::All),
                spec: overlay.clone(),
                is_local_override: is_local,
                command_origins: HookCommandOrigins::from_recipe_spec(overlay, layer),
            },
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockedSourceKind {
    Git,
    LocalSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockedPreset {
    pub id: String,
    pub source: String,
    pub path: String,
    #[serde(rename = "ref", default)]
    pub ref_name: Option<String>,
    pub resolved_commit: String,
    pub content_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockedSkill {
    pub id: String,
    pub source_kind: LockedSourceKind,
    pub source: String,
    #[serde(default)]
    pub subpath: Option<String>,
    #[serde(rename = "ref", default)]
    pub ref_name: Option<String>,
    #[serde(default)]
    pub resolved_commit: Option<String>,
    pub content_hash: String,
    pub skill_name: String,
    #[serde(default)]
    pub from_preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockedSubagent {
    pub id: String,
    pub source_kind: LockedSourceKind,
    pub source: String,
    #[serde(default)]
    pub subpath: Option<String>,
    #[serde(rename = "ref", default)]
    pub ref_name: Option<String>,
    #[serde(default)]
    pub resolved_commit: Option<String>,
    pub content_hash: String,
    pub display_name: String,
    #[serde(default)]
    pub from_preset: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lockfile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default = "default_generated_by")]
    pub generated_by: String,
    #[serde(default)]
    pub presets: Vec<LockedPreset>,
    #[serde(default)]
    pub skills: Vec<LockedSkill>,
    #[serde(default)]
    pub subagents: Vec<LockedSubagent>,
}

impl Default for Lockfile {
    fn default() -> Self {
        Self {
            schema_version: 1,
            generated_by: default_generated_by(),
            presets: Vec::new(),
            skills: Vec::new(),
            subagents: Vec::new(),
        }
    }
}

impl Lockfile {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        toml::from_str(&raw).map_err(|e| SkmError::Manifest {
            path: path.to_path_buf(),
            message: e.to_string(),
        })
    }

    pub fn save_atomic(&mut self, path: &Path) -> Result<()> {
        self.presets.sort_by(|a, b| a.id.cmp(&b.id));
        self.skills.sort_by(|a, b| a.id.cmp(&b.id));
        self.subagents.sort_by(|a, b| a.id.cmp(&b.id));
        let serialized = toml::to_string_pretty(self)
            .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to serialize skm.lock: {e}")))?;
        atomic_write(path, serialized.as_bytes())
    }

    pub fn find_skill(&self, id: &str) -> Option<&LockedSkill> {
        self.skills.iter().find(|s| s.id == id)
    }

    pub fn upsert_skill(&mut self, entry: LockedSkill) {
        if let Some(slot) = self.skills.iter_mut().find(|s| s.id == entry.id) {
            *slot = entry;
        } else {
            self.skills.push(entry);
        }
    }

    pub fn remove_skill(&mut self, id: &str) {
        self.skills.retain(|s| s.id != id);
    }

    pub fn find_subagent(&self, id: &str) -> Option<&LockedSubagent> {
        self.subagents.iter().find(|s| s.id == id)
    }

    pub fn upsert_subagent(&mut self, entry: LockedSubagent) {
        if let Some(slot) = self.subagents.iter_mut().find(|s| s.id == entry.id) {
            *slot = entry;
        } else {
            self.subagents.push(entry);
        }
    }

    pub fn remove_subagent(&mut self, id: &str) {
        self.subagents.retain(|s| s.id != id);
    }

    pub fn find_preset(&self, id: &str) -> Option<&LockedPreset> {
        self.presets.iter().find(|p| p.id == id)
    }

    pub fn upsert_preset(&mut self, entry: LockedPreset) {
        if let Some(slot) = self.presets.iter_mut().find(|p| p.id == entry.id) {
            *slot = entry;
        } else {
            self.presets.push(entry);
        }
    }
}

fn default_schema_version() -> u32 {
    1
}

fn default_generated_by() -> String {
    format!("skm {}", env!("CARGO_PKG_VERSION"))
}

// ---------------------------------------------------------------------------
// Lossless `toml_edit` writers for skm.toml & config.toml (Revision 1 v1 req)
// ---------------------------------------------------------------------------

pub fn init_manifest_file(path: &Path, git_mode: GitMode, is_project: bool) -> Result<()> {
    init_manifest_file_with_link_mode(path, git_mode, LinkMode::Isolated, is_project)
}

pub fn init_manifest_file_with_link_mode(
    path: &Path,
    git_mode: GitMode,
    link_mode: LinkMode,
    is_project: bool,
) -> Result<()> {
    let contents = if is_project {
        let gm = match git_mode {
            GitMode::LocalExclude => "local_exclude",
            GitMode::Gitignore => "gitignore",
            GitMode::Vendored => "vendored",
        };
        let lm = match link_mode {
            LinkMode::Isolated => "isolated",
            LinkMode::SharedRoot => "shared_root",
        };
        format!(
            "schema_version = 1\n\
             \n\
             [project]\n\
             # How deployed skill folders are handled in Git:\n\
             #   local_exclude = hidden only on your machine via .git/info/exclude (default)\n\
             #   gitignore     = added to .gitignore for everyone\n\
             #   vendored      = real copies committed to the repository\n\
             git_mode = \"{gm}\"\n\
             # Where project skills are deployed:\n\
             #   isolated    = each agent's own skills folder (default when .agents/skills is not tracked)\n\
             #   shared_root = shared .agents/skills folder for agents that support it (default when .agents/skills is tracked in Git)\n\
             link_mode = \"{lm}\"\n\
             \n\
             [skills]\n"
        )
    } else {
        "schema_version = 1\n\n[skills]\n".to_string()
    };
    atomic_write(path, contents.as_bytes())
}

pub fn upsert_skill_in_manifest(path: &Path, id: &str, spec: &SkillSpec) -> Result<()> {
    upsert_skills_in_manifest(path, std::slice::from_ref(&(id.to_string(), spec.clone())))
}

/// Inserts or updates several `[skills.<id>]` entries with a single write, so either
/// every entry lands in the manifest or (on error) the file is left untouched.
pub fn upsert_skills_in_manifest(path: &Path, entries: &[(String, SkillSpec)]) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    for (id, spec) in entries {
        apply_skill_spec(&mut doc, path, id, spec)?;
    }
    atomic_write(path, doc.to_string().as_bytes())
}

fn apply_skill_spec(doc: &mut DocumentMut, path: &Path, id: &str, spec: &SkillSpec) -> Result<()> {
    let skills_table = doc
        .entry("skills")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| SkmError::Manifest {
            path: path.to_path_buf(),
            message: "[skills] is not a table".to_string(),
        })?;
    skills_table.set_implicit(true);

    let entry_table = skills_table
        .entry(id)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| SkmError::Manifest {
            path: path.to_path_buf(),
            message: format!("[skills.{id}] is not a table"),
        })?;

    if let Some(src) = &spec.source {
        entry_table["source"] = toml_edit::value(src.as_str());
        entry_table.remove("path");
        entry_table.remove("link_mode");
        match &spec.subpath {
            Some(sub) => {
                entry_table["subpath"] = toml_edit::value(sub.as_str());
            }
            None => {
                entry_table.remove("subpath");
            }
        }
        match &spec.ref_name {
            Some(r) => {
                entry_table["ref"] = toml_edit::value(r.as_str());
            }
            None => {
                entry_table.remove("ref");
            }
        }
        match &spec.registry {
            Some(registry) => {
                entry_table["registry"] = toml_edit::value(registry.as_str());
            }
            None => {
                entry_table.remove("registry");
            }
        }
    } else if let Some(p) = &spec.path {
        entry_table["path"] = toml_edit::value(p.as_str());
        entry_table.remove("source");
        entry_table.remove("subpath");
        entry_table.remove("ref");
        entry_table.remove("registry");
        match spec.link_mode {
            Some(lm) => {
                let s = match lm {
                    LocalLinkMode::Direct => "direct",
                    LocalLinkMode::Snapshot => "snapshot",
                };
                entry_table["link_mode"] = toml_edit::value(s);
            }
            None => {
                entry_table.remove("link_mode");
            }
        }
    } else {
        if let Some(sub) = &spec.subpath {
            entry_table["subpath"] = toml_edit::value(sub.as_str());
        }
        if let Some(r) = &spec.ref_name {
            entry_table["ref"] = toml_edit::value(r.as_str());
        }
        if let Some(lm) = spec.link_mode {
            let s = match lm {
                LocalLinkMode::Direct => "direct",
                LocalLinkMode::Snapshot => "snapshot",
            };
            entry_table["link_mode"] = toml_edit::value(s);
        }
        if let Some(registry) = &spec.registry {
            entry_table["registry"] = toml_edit::value(registry.as_str());
        }
    }
    if let Some(agents) = &spec.agents {
        entry_table["agents"] = agent_selection_to_item(agents);
    }
    if let Some(enabled) = spec.enabled {
        entry_table["enabled"] = toml_edit::value(enabled);
    }
    if let Some(pinned) = spec.pinned {
        entry_table["pinned"] = toml_edit::value(pinned);
    }
    Ok(())
}

pub fn upsert_subagent_in_manifest(path: &Path, id: &str, spec: &SubagentSpec) -> Result<()> {
    upsert_subagents_in_manifest(path, std::slice::from_ref(&(id.to_string(), spec.clone())))
}

/// Inserts or updates several `[subagents.<id>]` entries with a single write.
pub fn upsert_subagents_in_manifest(path: &Path, entries: &[(String, SubagentSpec)]) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    for (id, spec) in entries {
        apply_subagent_spec(&mut doc, path, id, spec)?;
    }
    atomic_write(path, doc.to_string().as_bytes())
}

fn apply_subagent_spec(
    doc: &mut DocumentMut,
    path: &Path,
    id: &str,
    spec: &SubagentSpec,
) -> Result<()> {
    let subagents_table = doc
        .entry("subagents")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| SkmError::Manifest {
            path: path.to_path_buf(),
            message: "[subagents] is not a table".to_string(),
        })?;
    subagents_table.set_implicit(true);

    let entry_table = subagents_table
        .entry(id)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| SkmError::Manifest {
            path: path.to_path_buf(),
            message: format!("[subagents.{id}] is not a table"),
        })?;

    if let Some(src) = &spec.source {
        entry_table["source"] = toml_edit::value(src.as_str());
        entry_table.remove("path");
        entry_table.remove("link_mode");
        match &spec.subpath {
            Some(sub) => {
                entry_table["subpath"] = toml_edit::value(sub.as_str());
            }
            None => {
                entry_table.remove("subpath");
            }
        }
        match &spec.ref_name {
            Some(r) => {
                entry_table["ref"] = toml_edit::value(r.as_str());
            }
            None => {
                entry_table.remove("ref");
            }
        }
        match &spec.registry {
            Some(registry) => {
                entry_table["registry"] = toml_edit::value(registry.as_str());
            }
            None => {
                entry_table.remove("registry");
            }
        }
    } else if let Some(p) = &spec.path {
        entry_table["path"] = toml_edit::value(p.as_str());
        entry_table.remove("source");
        entry_table.remove("subpath");
        entry_table.remove("ref");
        entry_table.remove("registry");
        match spec.link_mode {
            Some(lm) => {
                let s = match lm {
                    LocalLinkMode::Direct => "direct",
                    LocalLinkMode::Snapshot => "snapshot",
                };
                entry_table["link_mode"] = toml_edit::value(s);
            }
            None => {
                entry_table.remove("link_mode");
            }
        }
    } else {
        if let Some(sub) = &spec.subpath {
            entry_table["subpath"] = toml_edit::value(sub.as_str());
        }
        if let Some(r) = &spec.ref_name {
            entry_table["ref"] = toml_edit::value(r.as_str());
        }
        if let Some(lm) = spec.link_mode {
            let s = match lm {
                LocalLinkMode::Direct => "direct",
                LocalLinkMode::Snapshot => "snapshot",
            };
            entry_table["link_mode"] = toml_edit::value(s);
        }
        if let Some(registry) = &spec.registry {
            entry_table["registry"] = toml_edit::value(registry.as_str());
        }
    }
    if let Some(agents) = &spec.agents {
        entry_table["agents"] = agent_selection_to_item(agents);
    }
    if let Some(enabled) = spec.enabled {
        entry_table["enabled"] = toml_edit::value(enabled);
    }
    Ok(())
}

pub fn remove_subagent_from_manifest(path: &Path, id: &str) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = load_or_new_doc(path)?;
    let removed = if let Some(subagents) = doc.get_mut("subagents").and_then(Item::as_table_mut) {
        let removed = subagents.remove(id).is_some();
        if subagents.is_empty() {
            doc.remove("subagents");
        }
        removed
    } else {
        false
    };
    if removed {
        atomic_write(path, doc.to_string().as_bytes())?;
    }
    Ok(removed)
}

pub fn upsert_preset_in_manifest(path: &Path, id: &str, spec: &PresetSpec) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);

    let presets_table = doc
        .entry("presets")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| SkmError::Manifest {
            path: path.to_path_buf(),
            message: "[presets] is not a table".to_string(),
        })?;
    presets_table.set_implicit(true);

    let entry_table = presets_table
        .entry(id)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| SkmError::Manifest {
            path: path.to_path_buf(),
            message: format!("[presets.{id}] is not a table"),
        })?;

    entry_table["source"] = toml_edit::value(spec.source.as_str());
    match &spec.ref_name {
        Some(r) => {
            entry_table["ref"] = toml_edit::value(r.as_str());
        }
        None => {
            entry_table.remove("ref");
        }
    }
    entry_table["path"] = toml_edit::value(spec.path.as_str());

    atomic_write(path, doc.to_string().as_bytes())
}

pub fn remove_preset_from_manifest(path: &Path, id: &str) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = load_or_new_doc(path)?;
    let removed = if let Some(presets) = doc.get_mut("presets").and_then(Item::as_table_mut) {
        presets.remove(id).is_some()
    } else {
        false
    };
    if removed {
        atomic_write(path, doc.to_string().as_bytes())?;
    }
    Ok(removed)
}

pub fn remove_skill_from_manifest(path: &Path, id: &str) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = load_or_new_doc(path)?;
    let removed = if let Some(skills) = doc.get_mut("skills").and_then(Item::as_table_mut) {
        skills.remove(id).is_some()
    } else {
        false
    };
    if removed {
        atomic_write(path, doc.to_string().as_bytes())?;
    }
    Ok(removed)
}

fn ensure_skill_entry_table<'a>(
    doc: &'a mut DocumentMut,
    path: &Path,
    id: &str,
) -> Result<&'a mut toml_edit::Table> {
    let skills_table = doc
        .entry("skills")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| SkmError::Manifest {
            path: path.to_path_buf(),
            message: "[skills] is not a table".to_string(),
        })?;
    skills_table.set_implicit(true);
    skills_table
        .entry(id)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| SkmError::Manifest {
            path: path.to_path_buf(),
            message: format!("[skills.{id}] is not a table"),
        })
}

/// Losslessly updates only `[skills.<id>].agents`, creating a minimal override table when needed.
pub fn set_skill_agents_in_manifest(
    path: &Path,
    id: &str,
    selection: &AgentSelection,
) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry_table = ensure_skill_entry_table(&mut doc, path, id)?;
    entry_table["agents"] = agent_selection_to_item(selection);
    atomic_write(path, doc.to_string().as_bytes())
}

/// Losslessly updates only `[skills.<id>].enabled`, creating a minimal override table when needed.
pub fn set_skill_enabled_in_manifest(path: &Path, id: &str, enabled: bool) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry_table = ensure_skill_entry_table(&mut doc, path, id)?;
    entry_table["enabled"] = toml_edit::value(enabled);
    atomic_write(path, doc.to_string().as_bytes())
}

pub fn set_skill_pinned_in_manifest(path: &Path, id: &str, pinned: bool) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry_table = ensure_skill_entry_table(&mut doc, path, id)?;
    if pinned {
        entry_table["pinned"] = toml_edit::value(true);
    } else {
        entry_table.remove("pinned");
    }
    atomic_write(path, doc.to_string().as_bytes())
}

pub fn set_skill_ref_in_manifest(path: &Path, id: &str, ref_name: &str) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry_table = ensure_skill_entry_table(&mut doc, path, id)?;
    entry_table["ref"] = toml_edit::value(ref_name);
    atomic_write(path, doc.to_string().as_bytes())
}

fn ensure_section_entry_table<'a>(
    doc: &'a mut DocumentMut,
    path: &Path,
    section: &str,
    id: &str,
) -> Result<&'a mut toml_edit::Table> {
    let section_table = doc
        .entry(section)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| SkmError::Manifest {
            path: path.to_path_buf(),
            message: format!("[{section}] is not a table"),
        })?;
    section_table.set_implicit(true);
    section_table
        .entry(id)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| SkmError::Manifest {
            path: path.to_path_buf(),
            message: format!("[{section}.{id}] is not a table"),
        })
}

fn string_vec_to_item(items: &[String]) -> Item {
    let mut arr = Array::new();
    for item in items {
        arr.push(item.as_str());
    }
    toml_edit::value(Value::Array(arr))
}

fn string_map_to_item(map: &BTreeMap<String, String>) -> Item {
    let mut tbl = InlineTable::new();
    for (k, v) in map {
        tbl.insert(k, Value::from(v.as_str()));
    }
    toml_edit::value(Value::InlineTable(tbl))
}

/// Losslessly writes `[mcp.<id>]` into `skm.toml` or `skm.local.toml`.
pub fn upsert_mcp_in_manifest(path: &Path, id: &str, spec: &McpServerSpec) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "mcp", id)?;

    let transport = spec.transport.unwrap_or(McpTransport::Stdio);
    entry["transport"] = toml_edit::value(transport.as_str());
    match transport {
        McpTransport::Stdio => {
            if let Some(cmd) = &spec.command {
                entry["command"] = toml_edit::value(cmd.as_str());
            } else {
                entry.remove("command");
            }
            if let Some(args) = &spec.args
                && !args.is_empty()
            {
                entry["args"] = string_vec_to_item(args);
            } else {
                entry.remove("args");
            }
            entry.remove("url");
            entry.remove("headers");
        }
        McpTransport::Http | McpTransport::Sse => {
            if let Some(url) = &spec.url {
                entry["url"] = toml_edit::value(url.as_str());
            } else {
                entry.remove("url");
            }
            if let Some(headers) = &spec.headers
                && !headers.is_empty()
            {
                entry["headers"] = string_map_to_item(headers);
            } else {
                entry.remove("headers");
            }
            entry.remove("command");
            entry.remove("args");
        }
    }
    if let Some(env) = &spec.env
        && !env.is_empty()
    {
        entry["env"] = string_map_to_item(env);
    } else {
        entry.remove("env");
    }
    if let Some(env_file) = &spec.env_file {
        entry["env_file"] = toml_edit::value(env_file.as_str());
    } else {
        entry.remove("env_file");
    }
    if let Some(agents) = &spec.agents {
        entry["agents"] = agent_selection_to_item(agents);
    }
    if let Some(enabled) = spec.enabled {
        entry["enabled"] = toml_edit::value(enabled);
    }
    if spec.allow_missing_binary {
        entry["allow_missing_binary"] = toml_edit::value(true);
    } else {
        entry.remove("allow_missing_binary");
    }
    atomic_write(path, doc.to_string().as_bytes())
}

pub fn remove_mcp_from_manifest(path: &Path, id: &str) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = load_or_new_doc(path)?;
    let removed = if let Some(mcp) = doc.get_mut("mcp").and_then(Item::as_table_mut) {
        mcp.remove(id).is_some()
    } else {
        false
    };
    if removed {
        atomic_write(path, doc.to_string().as_bytes())?;
    }
    Ok(removed)
}

/// Losslessly updates `[subagents.<id>].agents` in `skm.toml` or `skm.local.toml`.
pub fn set_subagent_agents_in_manifest(
    path: &Path,
    id: &str,
    selection: &AgentSelection,
) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "subagents", id)?;
    entry["agents"] = agent_selection_to_item(selection);
    atomic_write(path, doc.to_string().as_bytes())
}

/// Losslessly updates `[subagents.<id>].enabled` in `skm.toml` or `skm.local.toml`.
pub fn set_subagent_enabled_in_manifest(path: &Path, id: &str, enabled: bool) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "subagents", id)?;
    entry["enabled"] = toml_edit::value(enabled);
    atomic_write(path, doc.to_string().as_bytes())
}

pub fn set_mcp_agents_in_manifest(path: &Path, id: &str, selection: &AgentSelection) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "mcp", id)?;
    entry["agents"] = agent_selection_to_item(selection);
    atomic_write(path, doc.to_string().as_bytes())
}

pub fn set_mcp_enabled_in_manifest(path: &Path, id: &str, enabled: bool) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "mcp", id)?;
    entry["enabled"] = toml_edit::value(enabled);
    atomic_write(path, doc.to_string().as_bytes())
}

/// Losslessly writes `[hooks.<id>]` into `skm.toml` or `skm.local.toml`.
pub fn upsert_hook_in_manifest(path: &Path, id: &str, spec: &HookSpec) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "hooks", id)?;

    if let Some(kind) = spec.resolved_kind() {
        entry["kind"] = toml_edit::value(kind.as_str());
        match kind {
            HookKind::Recipe => {
                if let Some(recipe) = &spec.recipe {
                    entry["recipe"] = toml_edit::value(recipe.as_str());
                } else {
                    entry.remove("recipe");
                }
                if let Some(bin) = &spec.binary {
                    entry["binary"] = toml_edit::value(bin.as_str());
                } else {
                    entry.remove("binary");
                }
                if let Some(mv) = &spec.min_version {
                    entry["min_version"] = toml_edit::value(mv.as_str());
                } else {
                    entry.remove("min_version");
                }
                if let Some(cmd) = &spec.install_cmd {
                    entry["install_cmd"] = string_vec_to_item(cmd);
                } else {
                    entry.remove("install_cmd");
                }
                if let Some(cmd) = &spec.uninstall_cmd {
                    entry["uninstall_cmd"] = string_vec_to_item(cmd);
                } else {
                    entry.remove("uninstall_cmd");
                }
                if let Some(cmd) = &spec.status_cmd {
                    entry["status_cmd"] = string_vec_to_item(cmd);
                } else {
                    entry.remove("status_cmd");
                }
                entry.remove("event");
                entry.remove("matcher");
                entry.remove("command");
                entry.remove("timeout_secs");
            }
            HookKind::Command => {
                if let Some(event) = spec.event {
                    entry["event"] = toml_edit::value(event.as_str());
                }
                if let Some(matcher) = &spec.matcher {
                    entry["matcher"] = toml_edit::value(matcher.as_str());
                } else {
                    entry.remove("matcher");
                }
                if let Some(cmd) = &spec.command {
                    entry["command"] = toml_edit::value(cmd.as_str());
                }
                if let Some(t) = spec.timeout_secs {
                    entry["timeout_secs"] = toml_edit::value(t as i64);
                } else {
                    entry.remove("timeout_secs");
                }
                entry.remove("recipe");
                entry.remove("binary");
                entry.remove("min_version");
                entry.remove("install_cmd");
                entry.remove("uninstall_cmd");
                entry.remove("status_cmd");
            }
        }
    }
    if let Some(agents) = &spec.agents {
        entry["agents"] = agent_selection_to_item(agents);
    }
    if let Some(enabled) = spec.enabled {
        entry["enabled"] = toml_edit::value(enabled);
    }
    atomic_write(path, doc.to_string().as_bytes())
}

pub fn remove_hook_from_manifest(path: &Path, id: &str) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = load_or_new_doc(path)?;
    let removed = if let Some(hooks) = doc.get_mut("hooks").and_then(Item::as_table_mut) {
        hooks.remove(id).is_some()
    } else {
        false
    };
    if removed {
        atomic_write(path, doc.to_string().as_bytes())?;
    }
    Ok(removed)
}

pub fn set_hook_agents_in_manifest(
    path: &Path,
    id: &str,
    selection: &AgentSelection,
) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "hooks", id)?;
    entry["agents"] = agent_selection_to_item(selection);
    atomic_write(path, doc.to_string().as_bytes())
}

pub fn set_hook_enabled_in_manifest(path: &Path, id: &str, enabled: bool) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "hooks", id)?;
    entry["enabled"] = toml_edit::value(enabled);
    atomic_write(path, doc.to_string().as_bytes())
}

/// Losslessly writes `[recipes.<id>]` into `skm.toml` or `skm.local.toml`.
pub fn upsert_recipe_in_manifest(path: &Path, id: &str, spec: &RecipeSpec) -> Result<()> {
    let existing = Manifest::load(path)
        .ok()
        .and_then(|manifest| manifest.recipes.get(id).cloned());
    let merged = merge_recipe_specs(existing.as_ref(), spec);
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "recipes", id)?;
    write_recipe_entry_fields(entry, &merged);
    atomic_write(path, doc.to_string().as_bytes())
}

/// Writes `[recipes.<id>]`, migrating legacy `[hooks.<id>]` recipe entries in both the target
/// manifest and (when present) its sibling manifest (base/local override). Refuses before
/// writing if either manifest declares `[hooks.<id>]` as a native command hook or an override
/// with no recipe evidence. Returns the paths whose legacy hook entry was migrated.
pub fn upsert_recipe_migrating_legacy_hook(
    target_manifest: &Path,
    other_manifest: &Path,
    id: &str,
    spec: &RecipeSpec,
) -> Result<Vec<PathBuf>> {
    let target = Manifest::load(target_manifest)?;
    let target_hook = target.hooks.get(id).cloned();
    if target_hook
        .as_ref()
        .is_some_and(|hook| matches!(hook.resolved_kind(), Some(HookKind::Command)))
    {
        return Err(SkmError::InvalidArgument(format!(
            "cannot add recipe '{id}' because {} declares [hooks.{id}] kind = \"command\"; remove or rename it first",
            target_manifest.display()
        )));
    }
    let other = if other_manifest.is_file() && other_manifest != target_manifest {
        Some(Manifest::load(other_manifest)?)
    } else {
        None
    };
    let other_hook = other
        .as_ref()
        .and_then(|manifest| manifest.hooks.get(id).cloned());
    if other_hook
        .as_ref()
        .is_some_and(|hook| matches!(hook.resolved_kind(), Some(HookKind::Command)))
    {
        return Err(SkmError::InvalidArgument(format!(
            "cannot migrate recipe '{id}' because {} declares [hooks.{id}] kind = \"command\"; remove or rename it first",
            other_manifest.display()
        )));
    }

    let has_recipe_evidence = target_hook.as_ref().is_some_and(hook_is_explicit_recipe)
        || other_hook.as_ref().is_some_and(hook_is_explicit_recipe)
        || target.recipes.contains_key(id)
        || other
            .as_ref()
            .is_some_and(|manifest| manifest.recipes.contains_key(id));
    for (path, hook) in [
        (target_manifest, target_hook.as_ref()),
        (other_manifest, other_hook.as_ref()),
    ] {
        if let Some(hook) = hook {
            if hook.matcher.is_some() || hook.timeout_secs.is_some() {
                return Err(SkmError::InvalidArgument(format!(
                    "cannot migrate [hooks.{id}] in {} because it has command-hook fields (matcher/timeout_secs); remove it or convert it manually",
                    path.display()
                )));
            }
            if hook_is_recipe_override(hook) && !has_recipe_evidence {
                return Err(SkmError::InvalidArgument(format!(
                    "cannot migrate [hooks.{id}] in {} because it has no recipe evidence (kind = \"recipe\", recipe, binary, install_cmd, uninstall_cmd, status_cmd, or min_version) and may override a preset hook; remove it or convert it to [recipes.{id}] manually",
                    path.display()
                )));
            }
        }
    }

    let target_remove_hook = target_hook.is_some();
    let target_doc = build_recipe_doc(target_manifest, &target, id, spec, target_remove_hook)?;
    let other_doc = match (&other, &other_hook) {
        (Some(manifest), Some(hook)) => {
            let other_spec = hook_spec_to_recipe_spec(hook);
            Some(build_recipe_doc(
                other_manifest,
                manifest,
                id,
                &other_spec,
                true,
            )?)
        }
        _ => None,
    };
    let mut writes = vec![PendingManifestWrite {
        path: target_manifest.to_path_buf(),
        original: std::fs::read(target_manifest).ok(),
        contents: target_doc.to_string().into_bytes(),
    }];
    if let Some(doc) = other_doc {
        writes.push(PendingManifestWrite {
            path: other_manifest.to_path_buf(),
            original: std::fs::read(other_manifest).ok(),
            contents: doc.to_string().into_bytes(),
        });
    }
    write_manifest_batch(writes)?;

    let mut migrated = Vec::new();
    if target_hook.is_some() {
        migrated.push(target_manifest.to_path_buf());
    }
    if other_hook.is_some() {
        migrated.push(other_manifest.to_path_buf());
    }
    Ok(migrated)
}

/// Atomically moves a legacy `[hooks.<id>]` recipe/override entry to `[recipes.<id>]` in the
/// same manifest document, preserving legacy fields that the new spec does not override.
pub fn replace_legacy_hook_with_recipe_in_manifest(
    path: &Path,
    id: &str,
    spec: &RecipeSpec,
) -> Result<()> {
    let manifest = Manifest::load(path)?;
    let doc = build_recipe_doc(path, &manifest, id, spec, true)?;
    atomic_write(path, doc.to_string().as_bytes())
}

fn build_recipe_doc(
    path: &Path,
    manifest: &Manifest,
    id: &str,
    spec: &RecipeSpec,
    remove_legacy_hook: bool,
) -> Result<DocumentMut> {
    let existing_recipe = manifest.recipes.get(id).cloned();
    let legacy = manifest
        .hooks
        .get(id)
        .filter(|hook| !matches!(hook.resolved_kind(), Some(HookKind::Command)));
    let existing = if remove_legacy_hook {
        legacy.map(hook_spec_to_recipe_spec).or(existing_recipe)
    } else {
        existing_recipe
    };
    let merged = merge_recipe_specs(existing.as_ref(), spec);
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    if remove_legacy_hook {
        let remove_hooks_table =
            if let Some(hooks) = doc.get_mut("hooks").and_then(Item::as_table_mut) {
                hooks.remove(id);
                hooks.is_empty()
            } else {
                false
            };
        if remove_hooks_table {
            doc.remove("hooks");
        }
    }
    let entry = ensure_section_entry_table(&mut doc, path, "recipes", id)?;
    write_recipe_entry_fields(entry, &merged);
    Ok(doc)
}

struct PendingManifestWrite {
    path: PathBuf,
    original: Option<Vec<u8>>,
    contents: Vec<u8>,
}

fn write_manifest_batch(writes: Vec<PendingManifestWrite>) -> Result<()> {
    let mut written: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    for write in writes {
        if let Err(err) = atomic_write(&write.path, &write.contents) {
            for (path, original) in written.into_iter().rev() {
                match original {
                    Some(bytes) => {
                        let _ = atomic_write(&path, &bytes);
                    }
                    None => {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
            return Err(err);
        }
        written.push((write.path, write.original));
    }
    Ok(())
}

fn hook_is_explicit_recipe(hook: &HookSpec) -> bool {
    matches!(hook.resolved_kind(), Some(HookKind::Recipe))
        || hook.min_version.is_some()
        || hook.uninstall_cmd.is_some()
        || hook.status_cmd.is_some()
}

fn hook_is_recipe_override(hook: &HookSpec) -> bool {
    hook.kind.is_none()
        && hook.event.is_none()
        && hook.command.is_none()
        && hook.matcher.is_none()
        && hook.timeout_secs.is_none()
}

fn hook_spec_to_recipe_spec(hook: &HookSpec) -> RecipeSpec {
    RecipeSpec {
        recipe: hook.recipe.clone(),
        binary: hook.binary.clone(),
        min_version: hook.min_version.clone(),
        install_cmd: hook.install_cmd.clone(),
        uninstall_cmd: hook.uninstall_cmd.clone(),
        status_cmd: hook.status_cmd.clone(),
        agents: hook.agents.clone(),
        enabled: hook.enabled,
    }
}

fn merge_recipe_specs(existing: Option<&RecipeSpec>, incoming: &RecipeSpec) -> RecipeSpec {
    RecipeSpec {
        recipe: incoming
            .recipe
            .clone()
            .or_else(|| existing.and_then(|e| e.recipe.clone())),
        binary: incoming
            .binary
            .clone()
            .or_else(|| existing.and_then(|e| e.binary.clone())),
        min_version: incoming
            .min_version
            .clone()
            .or_else(|| existing.and_then(|e| e.min_version.clone())),
        install_cmd: incoming
            .install_cmd
            .clone()
            .or_else(|| existing.and_then(|e| e.install_cmd.clone())),
        uninstall_cmd: incoming
            .uninstall_cmd
            .clone()
            .or_else(|| existing.and_then(|e| e.uninstall_cmd.clone())),
        status_cmd: incoming
            .status_cmd
            .clone()
            .or_else(|| existing.and_then(|e| e.status_cmd.clone())),
        agents: incoming
            .agents
            .clone()
            .or_else(|| existing.and_then(|e| e.agents.clone())),
        enabled: incoming.enabled,
    }
}

fn write_recipe_entry_fields(entry: &mut toml_edit::Table, spec: &RecipeSpec) {
    if let Some(recipe) = &spec.recipe {
        entry["recipe"] = toml_edit::value(recipe.as_str());
    } else {
        entry.remove("recipe");
    }
    if let Some(bin) = &spec.binary {
        entry["binary"] = toml_edit::value(bin.as_str());
    } else {
        entry.remove("binary");
    }
    if let Some(mv) = &spec.min_version {
        entry["min_version"] = toml_edit::value(mv.as_str());
    } else {
        entry.remove("min_version");
    }
    if let Some(cmd) = &spec.install_cmd {
        entry["install_cmd"] = string_vec_to_item(cmd);
    } else {
        entry.remove("install_cmd");
    }
    if let Some(cmd) = &spec.uninstall_cmd {
        entry["uninstall_cmd"] = string_vec_to_item(cmd);
    } else {
        entry.remove("uninstall_cmd");
    }
    if let Some(cmd) = &spec.status_cmd {
        entry["status_cmd"] = string_vec_to_item(cmd);
    } else {
        entry.remove("status_cmd");
    }
    if let Some(agents) = &spec.agents {
        entry["agents"] = agent_selection_to_item(agents);
    } else {
        entry.remove("agents");
    }
    if let Some(enabled) = spec.enabled {
        entry["enabled"] = toml_edit::value(enabled);
    } else {
        entry.remove("enabled");
    }
}

pub fn remove_recipe_from_manifest(path: &Path, id: &str) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = load_or_new_doc(path)?;
    let removed = if let Some(recipes) = doc.get_mut("recipes").and_then(Item::as_table_mut) {
        recipes.remove(id).is_some()
    } else {
        false
    };
    if removed {
        atomic_write(path, doc.to_string().as_bytes())?;
    }
    Ok(removed)
}

pub fn set_recipe_agents_in_manifest(
    path: &Path,
    id: &str,
    selection: &AgentSelection,
) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "recipes", id)?;
    entry["agents"] = agent_selection_to_item(selection);
    atomic_write(path, doc.to_string().as_bytes())
}

pub fn set_recipe_enabled_in_manifest(path: &Path, id: &str, enabled: bool) -> Result<()> {
    let mut doc = load_or_new_doc(path)?;
    ensure_schema_version(&mut doc);
    let entry = ensure_section_entry_table(&mut doc, path, "recipes", id)?;
    entry["enabled"] = toml_edit::value(enabled);
    atomic_write(path, doc.to_string().as_bytes())
}

fn load_or_new_doc(path: &Path) -> Result<DocumentMut> {
    if !path.exists() {
        return Ok(DocumentMut::new());
    }
    let raw = std::fs::read_to_string(path)?;
    raw.parse::<DocumentMut>().map_err(|e| SkmError::Manifest {
        path: path.to_path_buf(),
        message: e.to_string(),
    })
}

fn ensure_schema_version(doc: &mut DocumentMut) {
    if !doc.contains_key("schema_version") {
        doc["schema_version"] = toml_edit::value(1);
    }
}

fn agent_selection_to_item(sel: &AgentSelection) -> Item {
    match sel {
        AgentSelection::All => toml_edit::value("all"),
        AgentSelection::Only(list) => {
            let mut arr = Array::new();
            for item in list {
                arr.push(item.as_str());
            }
            toml_edit::value(Value::Array(arr))
        }
        AgentSelection::Exclude(list) => {
            let mut tbl = InlineTable::new();
            let mut arr = Array::new();
            for item in list {
                arr.push(item.as_str());
            }
            tbl.insert("exclude", Value::Array(arr));
            toml_edit::value(Value::InlineTable(tbl))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn subagent_manifest_round_trip_preserves_comments_and_formatting() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("skm.toml");
        let original = r#"# Team manifest
schema_version = 1

# Keep this comment
[skills.alpha]
source = "github:org/repo"
"#;
        std::fs::write(&path, original).unwrap();

        let spec = SubagentSpec {
            source: Some("msitarzewski/agency-agents".into()),
            subpath: Some("marketing/marketing-growth-hacker.md".into()),
            ref_name: Some("main".into()),
            agents: Some(AgentSelection::Only(vec!["claude".into()])),
            enabled: Some(true),
            registry: Some("community".into()),
            ..Default::default()
        };
        upsert_subagent_in_manifest(&path, "marketing-growth-hacker", &spec).unwrap();
        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# Team manifest"));
        assert!(updated.contains("# Keep this comment"));
        assert!(updated.contains("[subagents.marketing-growth-hacker]"));
        assert!(updated.contains("subpath = \"marketing/marketing-growth-hacker.md\""));

        let parsed = Manifest::load(&path).unwrap();
        assert_eq!(parsed.subagents["marketing-growth-hacker"], spec);

        let local = SubagentSpec {
            path: Some("./subagents/my-reviewer.md".into()),
            link_mode: Some(LocalLinkMode::Direct),
            ..Default::default()
        };
        upsert_subagent_in_manifest(&path, "my-reviewer", &local).unwrap();
        let parsed = Manifest::load(&path).unwrap();
        assert_eq!(parsed.subagents["my-reviewer"], local);

        assert!(remove_subagent_from_manifest(&path, "my-reviewer").unwrap());
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("# Team manifest"));
        assert!(!after.contains("[subagents.my-reviewer]"));
        assert!(after.contains("[subagents.marketing-growth-hacker]"));
        let parsed = Manifest::load(&path).unwrap();
        assert!(!parsed.subagents.contains_key("my-reviewer"));
    }

    #[test]
    fn subagent_layers_merge_with_local_override_winning() {
        let mut base = Manifest::default();
        base.subagents.insert(
            "reviewer".into(),
            SubagentSpec {
                source: Some("github:org/repo".into()),
                subpath: Some("team/reviewer.md".into()),
                agents: Some(AgentSelection::Only(vec!["claude".into()])),
                ..Default::default()
            },
        );
        base.subagents.insert(
            "disabled".into(),
            SubagentSpec {
                source: Some("github:org/repo".into()),
                subpath: Some("team/disabled.md".into()),
                enabled: Some(false),
                ..Default::default()
            },
        );
        let mut local = Manifest::default();
        local.subagents.insert(
            "reviewer".into(),
            SubagentSpec {
                agents: Some(AgentSelection::Exclude(vec!["pi".into()])),
                ..Default::default()
            },
        );

        let resolved = resolve_manifest(&base, Some(&local), &BTreeMap::new()).unwrap();
        let reviewer = &resolved.subagents["reviewer"];
        assert_eq!(reviewer.spec.subpath.as_deref(), Some("team/reviewer.md"));
        assert_eq!(reviewer.agents, AgentSelection::Exclude(vec!["pi".into()]));
        assert!(reviewer.is_local_override);
        assert!(!reviewer.is_local_origin);
        assert!(reviewer.has_shared_origin);
        assert!(!resolved.subagents.contains_key("disabled"));
    }

    #[test]
    fn lockfile_subagent_round_trip_and_legacy_load() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("skm.lock");
        let legacy = r#"schema_version = 1
generated_by = "skm 0.6.1"
"#;
        std::fs::write(&path, legacy).unwrap();
        let loaded = Lockfile::load(&path).unwrap();
        assert!(loaded.subagents.is_empty());

        let mut lockfile = Lockfile::default();
        let entry = LockedSubagent {
            id: "growth-hacker".into(),
            source_kind: LockedSourceKind::Git,
            source: "https://github.com/msitarzewski/agency-agents".into(),
            subpath: Some("marketing/marketing-growth-hacker.md".into()),
            ref_name: Some("main".into()),
            resolved_commit: Some("abc123".into()),
            content_hash: "blake3:deadbeef".into(),
            display_name: "Growth Hacker".into(),
            from_preset: Some("team".into()),
        };
        lockfile.upsert_subagent(entry.clone());
        lockfile.save_atomic(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("[[subagents]]"));
        assert!(raw.contains("display_name = \"Growth Hacker\""));

        let mut loaded = Lockfile::load(&path).unwrap();
        assert_eq!(loaded.find_subagent("growth-hacker"), Some(&entry));
        loaded.remove_subagent("growth-hacker");
        assert!(loaded.subagents.is_empty());
    }

    #[test]
    fn lossless_toml_edit_preserves_comments_and_reserved_sections() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("skm.toml");
        let original = r#"# Team skills manifest
schema_version = 1

[project]
git_mode = "local_exclude"

# Reserved MCP section
[mcp.postgres]
transport = "stdio"
"#;
        std::fs::write(&path, original).unwrap();

        upsert_skill_in_manifest(
            &path,
            "my-skill",
            &SkillSpec {
                source: Some("github:org/repo".into()),
                subpath: Some("skills/my-skill".into()),
                ref_name: Some("main".into()),
                agents: Some(AgentSelection::All),
                ..Default::default()
            },
        )
        .unwrap();

        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# Team skills manifest"));
        assert!(updated.contains("# Reserved MCP section"));
        assert!(updated.contains("[mcp.postgres]"));
        assert!(updated.contains("[skills.my-skill]"));

        let parsed = Manifest::load(&path).unwrap();
        assert!(parsed.skills.contains_key("my-skill"));
        assert!(parsed.mcp.contains_key("postgres"));
    }

    #[test]
    fn minimal_skill_agents_override_preserves_comments_and_other_fields() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("skm.toml");
        let original = r#"# Team manifest
schema_version = 1

[project]
git_mode = "local_exclude"

# keep this comment
[skills.alpha]
source = "github:org/repo"
subpath = "skills/alpha"
agents = "all"
"#;
        std::fs::write(&path, original).unwrap();

        set_skill_agents_in_manifest(&path, "alpha", &AgentSelection::Only(vec!["claude".into()]))
            .unwrap();
        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# Team manifest"));
        assert!(updated.contains("# keep this comment"));
        assert!(updated.contains("source = \"github:org/repo\""));
        assert!(updated.contains("subpath = \"skills/alpha\""));

        let parsed = Manifest::load(&path).unwrap();
        assert_eq!(
            parsed.skills["alpha"].agents,
            Some(AgentSelection::Only(vec!["claude".into()]))
        );
        assert_eq!(
            parsed.skills["alpha"].subpath.as_deref(),
            Some("skills/alpha")
        );

        // Creating a minimal override for a preset-provided skill adds ONLY `agents`
        set_skill_agents_in_manifest(
            &path,
            "from-preset",
            &AgentSelection::Exclude(vec!["pi".into()]),
        )
        .unwrap();
        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(updated.contains("[skills.from-preset]"));
        let parsed = Manifest::load(&path).unwrap();
        assert_eq!(
            parsed.skills["from-preset"].agents,
            Some(AgentSelection::Exclude(vec!["pi".into()]))
        );
        assert!(parsed.skills["from-preset"].source.is_none());
        assert!(parsed.skills["from-preset"].path.is_none());
    }

    #[test]
    fn minimal_enabled_override_disables_preset_skill_without_touching_others() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("skm.toml");
        std::fs::write(&path, "# header\nschema_version = 1\n").unwrap();

        set_skill_enabled_in_manifest(&path, "alpha", false).unwrap();
        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# header"));
        assert!(updated.contains("[skills.alpha]"));
        let parsed = Manifest::load(&path).unwrap();
        assert_eq!(parsed.skills["alpha"].enabled, Some(false));
        assert!(parsed.skills["alpha"].agents.is_none());

        // A preset skill with enabled=false in base is filtered out after resolution
        let mut preset_skills = BTreeMap::new();
        preset_skills.insert(
            "alpha".into(),
            SkillSpec {
                source: Some("github:org/repo".into()),
                ..Default::default()
            },
        );
        let mut presets = BTreeMap::new();
        presets.insert(
            "team".into(),
            PresetManifest {
                schema_version: 1,
                name: None,
                skills: preset_skills,
                subagents: BTreeMap::new(),
                mcp: BTreeMap::new(),
                hooks: BTreeMap::new(),
            },
        );
        let resolved = resolve_manifest(&parsed, None, &presets).unwrap();
        assert!(!resolved.skills.contains_key("alpha"));
    }

    #[test]
    fn preset_subagents_merge_with_from_preset_and_collisions() {
        let preset: PresetManifest = toml::from_str(
            r#"
schema_version = 1
name = "Team"

[subagents.reviewer]
source = "github:org/agents"
subpath = "agents/reviewer.md"
ref = "main"
agents = ["claude"]
"#,
        )
        .unwrap();
        assert!(preset.subagents.contains_key("reviewer"));
        let mut presets = BTreeMap::new();
        presets.insert("team".into(), preset);
        let resolved = resolve_manifest(&Manifest::default(), None, &presets).unwrap();
        let entry = &resolved.subagents["reviewer"];
        assert_eq!(entry.from_preset.as_deref(), Some("team"));
        assert_eq!(entry.spec.subpath.as_deref(), Some("agents/reviewer.md"));
        assert_eq!(entry.agents, AgentSelection::Only(vec!["claude".into()]));

        // Field-only base overlay keeps preset provenance and overrides agents.
        let mut base = Manifest::default();
        base.subagents.insert(
            "reviewer".into(),
            SubagentSpec {
                enabled: Some(false),
                ..Default::default()
            },
        );
        let resolved = resolve_manifest(&base, None, &presets).unwrap();
        assert!(!resolved.subagents.contains_key("reviewer"));

        // Two presets defining the same subagent collide unless base/local overrides it.
        let mut second: PresetManifest = toml::from_str(
            r#"
schema_version = 1
[subagents.reviewer]
source = "github:org/other"
subpath = "agents/reviewer.md"
"#,
        )
        .unwrap();
        second.name = None;
        let mut colliding = presets.clone();
        colliding.insert("other".into(), second);
        let err = resolve_manifest(&Manifest::default(), None, &colliding).unwrap_err();
        assert!(matches!(err, SkmError::PresetCollision { .. }));

        let mut override_base = Manifest::default();
        override_base.subagents.insert(
            "reviewer".into(),
            SubagentSpec {
                agents: Some(AgentSelection::Only(vec!["codex".into()])),
                ..Default::default()
            },
        );
        let resolved = resolve_manifest(&override_base, None, &colliding).unwrap();
        assert_eq!(
            resolved.subagents["reviewer"].agents,
            AgentSelection::Only(vec!["codex".into()])
        );
    }

    #[test]
    fn subagent_agent_and_enabled_setters_preserve_entry() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("skm.toml");
        std::fs::write(
            &path,
            "# keep me\nschema_version = 1\n[subagents.reviewer]\npath = \"./agents/reviewer.md\"\n",
        )
        .unwrap();
        set_subagent_agents_in_manifest(
            &path,
            "reviewer",
            &AgentSelection::Only(vec!["claude".into()]),
        )
        .unwrap();
        set_subagent_enabled_in_manifest(&path, "reviewer", false).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# keep me"), "{raw}");
        let parsed = Manifest::load(&path).unwrap();
        let spec = &parsed.subagents["reviewer"];
        assert_eq!(spec.path.as_deref(), Some("./agents/reviewer.md"));
        assert_eq!(
            spec.agents,
            Some(AgentSelection::Only(vec!["claude".into()]))
        );
        assert_eq!(spec.enabled, Some(false));
    }

    #[test]
    fn registry_origin_field_roundtrips_in_manifest() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("skm.toml");
        upsert_skill_in_manifest(
            &path,
            "remote-skill",
            &SkillSpec {
                source: Some("https://example.com/repo.git".into()),
                subpath: Some("skills/remote".into()),
                ref_name: Some("main".into()),
                registry: Some("community".into()),
                agents: Some(AgentSelection::All),
                ..Default::default()
            },
        )
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("registry = \"community\""));
        let parsed = Manifest::load(&path).unwrap();
        assert_eq!(
            parsed.skills["remote-skill"].registry.as_deref(),
            Some("community")
        );
    }

    #[test]
    fn upsert_skill_clears_stale_fields_when_switching_source_kind() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("skm.toml");
        upsert_skill_in_manifest(
            &path,
            "my-skill",
            &SkillSpec {
                path: Some("./local-skill".into()),
                link_mode: Some(LocalLinkMode::Direct),
                agents: Some(AgentSelection::All),
                ..Default::default()
            },
        )
        .unwrap();

        // Overwrite with Git source -> old `path` and `link_mode` must be removed
        upsert_skill_in_manifest(
            &path,
            "my-skill",
            &SkillSpec {
                source: Some("github:org/repo".into()),
                subpath: Some("skills/my-skill".into()),
                ref_name: Some("main".into()),
                agents: Some(AgentSelection::All),
                ..Default::default()
            },
        )
        .unwrap();
        let parsed = Manifest::load(&path).unwrap();
        assert!(parsed.skills["my-skill"].path.is_none());
        assert!(parsed.skills["my-skill"].link_mode.is_none());
        assert_eq!(
            parsed.skills["my-skill"].source.as_deref(),
            Some("github:org/repo")
        );

        // Overwrite again without subpath/ref -> old subpath/ref must be cleared
        upsert_skill_in_manifest(
            &path,
            "my-skill",
            &SkillSpec {
                source: Some("github:org/other".into()),
                agents: Some(AgentSelection::All),
                ..Default::default()
            },
        )
        .unwrap();
        let parsed = Manifest::load(&path).unwrap();
        assert!(parsed.skills["my-skill"].subpath.is_none());
        assert!(parsed.skills["my-skill"].ref_name.is_none());
    }

    #[test]
    fn preset_collision_errors_without_explicit_override() {
        let mut p1_skills = BTreeMap::new();
        p1_skills.insert(
            "deploy".into(),
            SkillSpec {
                source: Some("github:a/b".into()),
                ..Default::default()
            },
        );
        let mut p2_skills = BTreeMap::new();
        p2_skills.insert(
            "deploy".into(),
            SkillSpec {
                source: Some("github:c/d".into()),
                ..Default::default()
            },
        );

        let mut presets = BTreeMap::new();
        presets.insert(
            "alpha".into(),
            PresetManifest {
                schema_version: 1,
                name: None,
                skills: p1_skills,
                subagents: BTreeMap::new(),
                mcp: BTreeMap::new(),
                hooks: BTreeMap::new(),
            },
        );
        presets.insert(
            "beta".into(),
            PresetManifest {
                schema_version: 1,
                name: None,
                skills: p2_skills,
                subagents: BTreeMap::new(),
                mcp: BTreeMap::new(),
                hooks: BTreeMap::new(),
            },
        );

        let base = Manifest::default();
        let err = resolve_manifest(&base, None, &presets).unwrap_err();
        assert!(matches!(err, SkmError::PresetCollision { .. }));

        // Adding explicit override resolves the collision
        let mut base_with_override = Manifest::default();
        base_with_override.skills.insert(
            "deploy".into(),
            SkillSpec {
                agents: Some(AgentSelection::Only(vec!["claude".into()])),
                ..Default::default()
            },
        );
        let resolved = resolve_manifest(&base_with_override, None, &presets).unwrap();
        assert_eq!(
            resolved.skills["deploy"].agents,
            AgentSelection::Only(vec!["claude".into()])
        );
    }

    #[test]
    fn init_manifest_file_writes_explanatory_comments_and_survives_edits() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("skm.toml");
        init_manifest_file(&path, GitMode::LocalExclude, true).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# How deployed skill folders are handled in Git:"));
        assert!(raw.contains("local_exclude = hidden only on your machine"));
        assert!(raw.contains("# Where project skills are deployed:"));
        assert!(raw.contains("git_mode = \"local_exclude\""));
        assert!(raw.contains("link_mode = \"isolated\""));

        let parsed = Manifest::load(&path).unwrap();
        assert_eq!(parsed.project.git_mode, GitMode::LocalExclude);
        assert_eq!(parsed.project.link_mode, Some(LinkMode::Isolated));

        upsert_skill_in_manifest(
            &path,
            "demo",
            &SkillSpec {
                path: Some("./demo".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("# How deployed skill folders are handled in Git:"));
        assert!(after.contains("[skills.demo]"));
    }

    #[test]
    fn batch_skill_upsert_writes_nothing_when_any_entry_fails() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("skm.toml");
        let original = "schema_version = 1\n\n[skills]\nbroken = \"not a table\"\n";
        std::fs::write(&path, original).unwrap();
        let spec = |p: &str| SkillSpec {
            path: Some(p.to_string()),
            ..Default::default()
        };
        let err = upsert_skills_in_manifest(
            &path,
            &[
                ("one".to_string(), spec("./one")),
                ("two".to_string(), spec("./two")),
                ("broken".to_string(), spec("./broken")),
            ],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("[skills.broken] is not a table"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn agent_selection_enable_and_disable_transitions() {
        let all = AgentSelection::All;
        assert_eq!(all.enable_agents(&["claude".into()]), AgentSelection::All);
        assert_eq!(
            all.disable_agents(&["codex".into(), "codex".into()]),
            AgentSelection::Exclude(vec!["codex".into()])
        );

        let excluded = AgentSelection::Exclude(vec!["codex".into(), "pi".into()]);
        assert_eq!(
            excluded.enable_agents(&["codex".into()]),
            AgentSelection::Exclude(vec!["pi".into()])
        );
        assert_eq!(
            excluded.enable_agents(&["codex".into(), "pi".into()]),
            AgentSelection::All
        );
        assert_eq!(
            excluded.disable_agents(&["agy".into()]),
            AgentSelection::Exclude(vec!["agy".into(), "codex".into(), "pi".into()])
        );

        let only = AgentSelection::Only(vec!["claude".into()]);
        assert_eq!(
            only.enable_agents(&["opencode".into(), "claude".into()]),
            AgentSelection::Only(vec!["claude".into(), "opencode".into()])
        );
        assert_eq!(
            only.disable_agents(&["claude".into()]),
            AgentSelection::Only(vec![])
        );
    }

    #[test]
    fn write_manifest_batch_rolls_back_on_later_write_failure() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("skm.toml");
        std::fs::write(&target, "original-target").unwrap();
        let bad = tmp.path().join("not-a-file");
        std::fs::create_dir(&bad).unwrap();
        let err = write_manifest_batch(vec![
            PendingManifestWrite {
                path: target.clone(),
                original: Some(b"original-target".to_vec()),
                contents: b"new-target".to_vec(),
            },
            PendingManifestWrite {
                path: bad,
                original: None,
                contents: b"new-sibling".to_vec(),
            },
        ]);
        assert!(err.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"original-target");

        let new_target = tmp.path().join("new.toml");
        let bad = tmp.path().join("not-a-file-2");
        std::fs::create_dir(&bad).unwrap();
        let err = write_manifest_batch(vec![
            PendingManifestWrite {
                path: new_target.clone(),
                original: None,
                contents: b"new-target".to_vec(),
            },
            PendingManifestWrite {
                path: bad,
                original: None,
                contents: b"new-sibling".to_vec(),
            },
        ]);
        assert!(err.is_err());
        assert!(!new_target.exists());
    }

    #[test]
    fn link_mode_only_local_overlay_keeps_git_skill_shared_origin() {
        let mut base = Manifest::default();
        base.skills.insert(
            "shared-git".into(),
            SkillSpec {
                source: Some("github:org/repo".into()),
                ref_name: Some("main".into()),
                ..Default::default()
            },
        );
        base.skills.insert(
            "shared-path".into(),
            SkillSpec {
                path: Some("./local".into()),
                ..Default::default()
            },
        );
        let mut local = Manifest::default();
        local.skills.insert(
            "shared-git".into(),
            SkillSpec {
                link_mode: Some(LocalLinkMode::Snapshot),
                ..Default::default()
            },
        );
        local.skills.insert(
            "shared-path".into(),
            SkillSpec {
                link_mode: Some(LocalLinkMode::Snapshot),
                ..Default::default()
            },
        );
        let resolved = resolve_manifest(&base, Some(&local), &BTreeMap::new()).unwrap();
        assert!(!resolved.skills["shared-git"].is_local_origin);
        assert!(resolved.skills["shared-path"].is_local_origin);
    }
}
