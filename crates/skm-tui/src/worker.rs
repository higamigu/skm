use skm_core::adapters::mcp::collect_mcp_env_refs;
use skm_core::agents::{ResolvedAgent, ensure_user_descriptor_file, probe_agents};
use skm_core::config::{AppPaths, GlobalConfig, expand_path};
use skm_core::discovery::{parse_skill_md_str, parse_subagent_md_str};
use skm_core::engine::plan::SyncPlan;
use skm_core::engine::{
    ConflictKey, ConflictResolution, DoctorReport, Engine, InitProjectPreview, PresetAddPlan,
    SkillAddPlan, SourceSkillCandidate, SourceSubagentCandidate, StatusReport, SubagentAddPlan,
    SyncExecutionReport, SyncOptions, UpdateCheckItem,
};
use skm_core::error::{SkillSourceConflict, SkmError};
use skm_core::import::{
    ImportPreview, ImportReport, ImportSelection, apply_import, import_sync_resolutions,
    preview_import,
};
use skm_core::ledger::LedgerScope;
use skm_core::manifest::{
    AgentSelection, GitMode, HookEvent, HookKind, Lockfile, McpTransport, PresetSpec,
    derive_preset_id,
};
pub use skm_core::registry::RegistrySearchHit;
use skm_core::registry::{RegistryEntry, RegistryManager};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub struct SkillDetail {
    pub id: String,
    /// One of: git, reg, preset, local
    pub source_badge: String,
    pub registry_id: Option<String>,
    pub agent_selection: AgentSelection,
    pub from_preset: Option<String>,
    pub is_local_override: bool,
    pub locked_commit: Option<String>,
    pub content_hash: Option<String>,
    pub store_path: Option<PathBuf>,
    pub source_hint: Option<String>,
    pub skill_md_raw: Option<String>,
    pub frontmatter_name: Option<String>,
    pub frontmatter_description: Option<String>,
    pub body: Option<String>,
    pub parse_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct McpDetail {
    pub id: String,
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
    pub env: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub env_vars: Vec<String>,
    pub agent_selection: AgentSelection,
    pub from_preset: Option<String>,
    pub is_local_override: bool,
}

#[derive(Debug, Clone)]
pub struct HookDetail {
    pub id: String,
    pub kind: HookKind,
    pub recipe_id: Option<String>,
    pub binary: Option<String>,
    pub event: Option<HookEvent>,
    pub matcher: Option<String>,
    pub command: Option<String>,
    pub timeout_secs: Option<u64>,
    pub agent_selection: AgentSelection,
    pub from_preset: Option<String>,
    pub is_local_override: bool,
}

#[derive(Debug, Clone)]
pub struct SubagentRenderedDetail {
    pub format: skm_core::agents::SubagentFormat,
    pub contents: String,
    pub notices: Vec<skm_core::subagents::RenderNotice>,
}

#[derive(Debug, Clone)]
pub struct SubagentDetail {
    pub id: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub source_badge: String,
    pub source_hint: Option<String>,
    pub agent_selection: AgentSelection,
    pub from_preset: Option<String>,
    pub is_local_override: bool,
    pub locked_commit: Option<String>,
    pub source_raw: Option<String>,
    pub source_body: Option<String>,
    pub parse_error: Option<String>,
    /// Rendered output and notices keyed by agent ID for every agent that supports subagents.
    pub rendered: BTreeMap<String, SubagentRenderedDetail>,
    /// Render failures keyed by agent ID.
    pub render_errors: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct DiscoveredSource {
    pub skills: Vec<SourceSkillCandidate>,
    pub subagents: Vec<SourceSubagentCandidate>,
    pub warning: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RefreshPayload {
    pub scope: LedgerScope,
    pub status: StatusReport,
    pub all_agents: Vec<ResolvedAgent>,
    pub plan: SyncPlan,
    pub plan_error: Option<String>,
    pub details: BTreeMap<String, SkillDetail>,
    pub subagent_details: BTreeMap<String, SubagentDetail>,
    pub mcp_details: BTreeMap<String, McpDetail>,
    pub hook_details: BTreeMap<String, HookDetail>,
    pub detail_error: Option<String>,
    pub doctor: Result<DoctorReport, String>,
}

#[derive(Debug, Clone)]
pub struct ApplyOutcome {
    pub report: SyncExecutionReport,
    pub refresh: RefreshPayload,
}

#[derive(Debug, Clone)]
pub struct DoctorFixOutcome {
    pub report: DoctorReport,
    pub refresh: RefreshPayload,
}

#[derive(Debug, Clone)]
pub struct AddOutcome {
    pub added: Vec<String>,
    pub report: SyncExecutionReport,
    pub refresh: RefreshPayload,
}

/// Why a skill add did not complete.
#[derive(Debug)]
pub enum AddError {
    /// Planned IDs already exist from a different source; nothing was written.
    /// Carries the plan so the user can confirm and write exactly these entries.
    Conflict {
        conflicts: Vec<SkillSourceConflict>,
        plan: Box<SkillAddPlan>,
    },
    /// Planned subagent IDs already exist from a different source; nothing was written.
    SubagentConflict {
        conflicts: Vec<SkillSourceConflict>,
        plan: Box<SubagentAddPlan>,
    },
    /// Planned skill(s) require explicit user review before installing (public registry or
    /// security risk warnings). Carries the request scope, origin kind, preview, and plan so
    /// confirmation writes exact entries to the intended scope.
    ConfirmInstall {
        scope: LedgerScope,
        from_registry: bool,
        previews: Vec<skm_core::security::SkillInstallPreview>,
        plan: Box<SkillAddPlan>,
    },
    /// A remote preset add requires explicit confirmation after previewing its provenance,
    /// expanded skills, hooks, and MCP servers.
    ConfirmPreset {
        scope: LedgerScope,
        plan: Box<PresetAddPlan>,
    },
    Failed(String),
}

impl std::fmt::Display for AddError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AddError::Conflict { conflicts, .. } => {
                let ids: Vec<&str> = conflicts.iter().map(|c| c.skill_id.as_str()).collect();
                write!(
                    f,
                    "skill ID(s) already defined from a different source: {}",
                    ids.join(", ")
                )
            }
            AddError::SubagentConflict { conflicts, .. } => {
                let ids: Vec<&str> = conflicts.iter().map(|c| c.skill_id.as_str()).collect();
                write!(
                    f,
                    "subagent ID(s) already defined from a different source: {}",
                    ids.join(", ")
                )
            }
            AddError::ConfirmInstall { previews, .. } => {
                write!(f, "confirmation required for {} skill(s)", previews.len())
            }
            AddError::ConfirmPreset { plan, .. } => {
                write!(
                    f,
                    "confirmation required for preset with {} skill(s), {} subagent(s), {} hook(s), and {} MCP server(s)",
                    plan.preview().skills.len(),
                    plan.preview().subagents.len(),
                    plan.preview().hooks.len(),
                    plan.preview().mcp.len()
                )
            }
            AddError::Failed(msg) => f.write_str(msg),
        }
    }
}

impl From<String> for AddError {
    fn from(msg: String) -> Self {
        AddError::Failed(msg)
    }
}

#[derive(Debug, Clone)]
pub struct PresetAddOutcome {
    pub preset_id: String,
    pub report: SyncExecutionReport,
    pub refresh: RefreshPayload,
}

#[derive(Debug, Clone)]
pub struct InitOutcome {
    pub workspace_root: PathBuf,
    pub adopted: Vec<String>,
    pub refresh: RefreshPayload,
}

#[derive(Debug, Clone)]
pub struct ImportOutcome {
    pub report: ImportReport,
    pub skipped_conflicts: usize,
    pub sync_error: Option<String>,
    pub refresh: RefreshPayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideAction {
    Pin,
    Unpin,
    Ignore,
    Unignore,
}

#[derive(Debug, Clone)]
pub enum Command {
    Refresh {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
    },
    ApplyPlan {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        resolutions: BTreeMap<ConflictKey, ConflictResolution>,
        approved_recipe_installs: BTreeSet<(String, String)>,
        approved_recipe_uninstalls: BTreeSet<(String, String, Vec<String>)>,
    },
    CheckUpdates {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
    },
    PreviewUpdates {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
    },
    PreviewRecipeAction {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        manifest_path: PathBuf,
        hook_id: String,
        recipe_id: String,
        action: skm_core::engine::plan::RecipeAction,
        remove_via_disable: bool,
        use_recipes_section: bool,
    },
    ApplyUpdates {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
    },
    PreviewInitProject {
        request_id: u64,
        dir: PathBuf,
    },
    InitProject {
        request_id: u64,
        dir: PathBuf,
        selected_skills: Option<Vec<String>>,
    },
    PreviewImport {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
    },
    ApplyImport {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        preview: Box<ImportPreview>,
    },
    DoctorFix {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
    },
    SetAgentOverride {
        request_id: u64,
        agent_id: String,
        action: OverrideAction,
    },
    OpenAgentToml {
        request_id: u64,
        agent_id: String,
    },
    OpenSkillFile {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        skill_id: String,
    },
    SearchRegistries {
        request_id: u64,
        query: String,
    },
    SetPublicIndex {
        request_id: u64,
        enabled: bool,
    },
    PreviewRegistrySkill {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        provider_id: String,
        entry: RegistryEntry,
    },
    DiscoverSource {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        source: String,
        ref_name: Option<String>,
    },
    AddSourceSkills {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        source: String,
        ref_name: Option<String>,
        skills: Vec<SourceSkillCandidate>,
    },
    AddSourceSubagents {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        source: String,
        ref_name: Option<String>,
        subagents: Vec<SourceSubagentCandidate>,
    },
    ReplaceSubagents {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        plan: Box<SubagentAddPlan>,
    },
    AddRegistrySkill {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        provider_id: String,
        entry: RegistryEntry,
    },
    /// Writes a previously planned add after the user confirmed the provenance/risk preview.
    ConfirmInstallSkills {
        request_id: u64,
        scope: LedgerScope,
        from_registry: bool,
        workspace_root: Option<PathBuf>,
        plan: Box<SkillAddPlan>,
    },
    /// Writes a previously planned add, replacing conflicting IDs the user confirmed.
    ReplaceSkills {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        plan: Box<SkillAddPlan>,
    },
    AddPreset {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        source: String,
    },
    /// Writes a preset after the user confirmed its multi-skill/risky expansion preview.
    ConfirmAddPreset {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        plan: Box<PresetAddPlan>,
    },
}

#[derive(Debug)]
pub struct ImportFailure {
    pub message: String,
    pub refresh: Option<Box<RefreshPayload>>,
}

impl From<String> for ImportFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            refresh: None,
        }
    }
}

#[derive(Debug)]
pub enum Event {
    Refreshed {
        request_id: u64,
        result: Result<RefreshPayload, String>,
    },
    PlanApplied {
        request_id: u64,
        result: Result<ApplyOutcome, String>,
    },
    UpdatesChecked {
        request_id: u64,
        result: Result<Vec<UpdateCheckItem>, String>,
    },
    UpdatesPreviewed {
        request_id: u64,
        scope: LedgerScope,
        result: Result<Vec<skm_core::engine::SkillUpdateDiff>, String>,
    },
    RecipeActionPreviewed {
        request_id: u64,
        manifest_path: PathBuf,
        hook_id: String,
        remove_via_disable: bool,
        use_recipes_section: bool,
        result: Result<skm_core::engine::RecipeActionPreview, String>,
    },
    UpdatesApplied {
        request_id: u64,
        result: Result<ApplyOutcome, String>,
    },
    InitProjectPreviewed {
        request_id: u64,
        result: Result<InitProjectPreview, String>,
    },
    ProjectInitialized {
        request_id: u64,
        result: Result<InitOutcome, String>,
    },
    ImportPreviewed {
        request_id: u64,
        result: Result<ImportPreview, String>,
    },
    ImportApplied {
        request_id: u64,
        result: Result<ImportOutcome, ImportFailure>,
    },
    DoctorFixed {
        request_id: u64,
        result: Result<DoctorFixOutcome, String>,
    },
    AgentOverrideSet {
        request_id: u64,
        result: Result<(), String>,
    },
    AgentTomlOpened {
        request_id: u64,
        result: Result<PathBuf, String>,
    },
    SkillFileOpened {
        request_id: u64,
        result: Result<PathBuf, String>,
    },
    RegistrySearched {
        request_id: u64,
        query: String,
        result: Result<Vec<RegistrySearchHit>, String>,
    },
    PublicIndexSet {
        request_id: u64,
        enabled: bool,
        result: Result<bool, String>,
    },
    RegistrySkillPreviewed {
        request_id: u64,
        result: Result<skm_core::security::SkillInstallPreview, String>,
    },
    SourceDiscovered {
        request_id: u64,
        source: String,
        result: Result<DiscoveredSource, String>,
    },
    SourceSkillsAdded {
        request_id: u64,
        result: Result<AddOutcome, AddError>,
    },
    SourceSubagentsAdded {
        request_id: u64,
        result: Result<AddOutcome, AddError>,
    },
    SubagentsReplaced {
        request_id: u64,
        result: Result<AddOutcome, AddError>,
    },
    RegistrySkillAdded {
        request_id: u64,
        result: Result<AddOutcome, AddError>,
    },
    SkillsReplaced {
        request_id: u64,
        result: Result<AddOutcome, AddError>,
    },
    PresetAdded {
        request_id: u64,
        result: Result<PresetAddOutcome, AddError>,
    },
}

pub struct Worker {
    cmd_tx: mpsc::Sender<Command>,
    evt_rx: mpsc::Receiver<Event>,
}

impl Worker {
    /// Spawns the background worker with bounded command/event channels.
    pub fn spawn(paths: AppPaths) -> Self {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<Command>(64);
        let (evt_tx, evt_rx) = mpsc::channel::<Event>(64);
        tokio::spawn(async move {
            #[derive(Clone, Copy)]
            enum ConcurrentKind {
                Search,
                Source,
                Preview,
                Other,
            }
            let mut search_task: Option<tokio::task::JoinHandle<()>> = None;
            let mut source_task: Option<tokio::task::JoinHandle<()>> = None;
            let mut preview_task: Option<tokio::task::JoinHandle<()>> = None;
            while let Some(cmd) = cmd_rx.recv().await {
                if is_concurrent_read_command(&cmd) {
                    let kind = match &cmd {
                        Command::SearchRegistries { .. } => ConcurrentKind::Search,
                        Command::DiscoverSource { .. } => ConcurrentKind::Source,
                        Command::PreviewRegistrySkill { .. } => ConcurrentKind::Preview,
                        _ => ConcurrentKind::Other,
                    };
                    match kind {
                        ConcurrentKind::Search => {
                            if let Some(prev) = search_task.take() {
                                prev.abort();
                            }
                        }
                        ConcurrentKind::Source => {
                            if let Some(prev) = source_task.take() {
                                prev.abort();
                            }
                        }
                        ConcurrentKind::Preview => {
                            if let Some(prev) = preview_task.take() {
                                prev.abort();
                            }
                        }
                        ConcurrentKind::Other => {}
                    }
                    let paths = paths.clone();
                    let evt_tx = evt_tx.clone();
                    let handle = tokio::spawn(async move {
                        let events = process_command(&paths, cmd).await;
                        for event in events {
                            if evt_tx.send(event).await.is_err() {
                                return;
                            }
                        }
                    });
                    match kind {
                        ConcurrentKind::Search => search_task = Some(handle),
                        ConcurrentKind::Source => source_task = Some(handle),
                        ConcurrentKind::Preview => preview_task = Some(handle),
                        ConcurrentKind::Other => {}
                    }
                } else {
                    let events = process_command(&paths, cmd).await;
                    for event in events {
                        if evt_tx.send(event).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Self { cmd_tx, evt_rx }
    }

    pub async fn send(&self, cmd: Command) {
        let _ = self.cmd_tx.send(cmd).await;
    }

    pub fn try_send(&self, cmd: Command) -> Result<(), String> {
        self.cmd_tx.try_send(cmd).map_err(|e| e.to_string())
    }

    pub async fn recv(&mut self) -> Option<Event> {
        self.evt_rx.recv().await
    }
}

fn is_concurrent_read_command(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::SearchRegistries { .. }
            | Command::PreviewRegistrySkill { .. }
            | Command::DiscoverSource { .. }
            | Command::CheckUpdates { .. }
            | Command::PreviewUpdates { .. }
            | Command::PreviewRecipeAction { .. }
            | Command::OpenAgentToml { .. }
            | Command::OpenSkillFile { .. }
    )
}

async fn run_blocking<T, E, F>(f: F) -> Result<T, E>
where
    T: Send + 'static,
    E: From<String> + Send + 'static,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(res) => res,
        Err(e) => Err(E::from(format!("background task failed: {e}"))),
    }
}

fn sync_error_hint(message: String, manifest_saved: bool) -> String {
    if !message.contains("unconfirmed recipe install")
        && !message.contains("unconfirmed recipe uninstall")
    {
        return message;
    }
    if manifest_saved {
        format!(
            "{message}. The manifest change was saved, but sync was not run; run `skm sync --yes` when ready."
        )
    } else {
        format!("{message}. Run `skm sync --yes` after reviewing pending recipe actions.")
    }
}

/// Writes `plan`, then syncs and refreshes. A skill ID conflict (only possible when
/// `replace` is false) comes back with the plan so the UI can offer to replace.
fn apply_add_plan_and_sync(
    engine: &Engine,
    paths: &AppPaths,
    scope: LedgerScope,
    workspace_root: Option<PathBuf>,
    plan: SkillAddPlan,
    replace: bool,
) -> Result<AddOutcome, AddError> {
    let added = match engine.apply_skill_add_plan(&plan, replace) {
        Ok(ids) => ids,
        Err(SkmError::SkillIdConflict { conflicts }) => {
            return Err(AddError::Conflict {
                conflicts,
                plan: Box::new(plan),
            });
        }
        Err(e) => return Err(AddError::Failed(e.to_string())),
    };
    let report = engine
        .sync(scope, workspace_root.as_deref(), &SyncOptions::default())
        .map_err(|e| sync_error_hint(e.to_string(), true))?;
    let refresh = build_refresh(paths, scope, workspace_root).map_err(|e| e.to_string())?;
    Ok(AddOutcome {
        added,
        report,
        refresh,
    })
}

fn apply_subagent_add_plan_and_sync(
    engine: &Engine,
    paths: &AppPaths,
    scope: LedgerScope,
    workspace_root: Option<PathBuf>,
    plan: SubagentAddPlan,
    replace: bool,
) -> Result<AddOutcome, AddError> {
    let added = match engine.apply_subagent_add_plan(&plan, replace) {
        Ok(ids) => ids,
        Err(SkmError::SubagentIdConflict { conflicts }) => {
            return Err(AddError::SubagentConflict {
                conflicts,
                plan: Box::new(plan),
            });
        }
        Err(e) => return Err(AddError::Failed(e.to_string())),
    };
    let report = engine
        .sync(scope, workspace_root.as_deref(), &SyncOptions::default())
        .map_err(|e| sync_error_hint(e.to_string(), true))?;
    let refresh = build_refresh(paths, scope, workspace_root).map_err(|e| e.to_string())?;
    Ok(AddOutcome {
        added,
        report,
        refresh,
    })
}

async fn process_command(paths: &AppPaths, cmd: Command) -> Vec<Event> {
    match cmd {
        Command::Refresh {
            request_id,
            scope,
            workspace_root,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                build_refresh(&paths, scope, workspace_root).map_err(|e| e.to_string())
            })
            .await;
            vec![Event::Refreshed { request_id, result }]
        }
        Command::ApplyPlan {
            request_id,
            scope,
            workspace_root,
            resolutions,
            approved_recipe_installs,
            approved_recipe_uninstalls,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let opts = SyncOptions {
                    conflict_resolutions: resolutions,
                    approved_recipe_installs,
                    approved_recipe_uninstalls,
                    ..Default::default()
                };
                let report = engine
                    .sync(scope, workspace_root.as_deref(), &opts)
                    .map_err(|e| sync_error_hint(e.to_string(), false))?;
                let refresh =
                    build_refresh(&paths, scope, workspace_root).map_err(|e| e.to_string())?;
                Ok(ApplyOutcome { report, refresh })
            })
            .await;
            vec![Event::PlanApplied { request_id, result }]
        }
        Command::CheckUpdates {
            request_id,
            scope,
            workspace_root,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths).map_err(|e| e.to_string())?;
                engine
                    .check_updates(scope, workspace_root.as_deref(), None)
                    .map_err(|e| e.to_string())
            })
            .await;
            vec![Event::UpdatesChecked { request_id, result }]
        }
        Command::PreviewUpdates {
            request_id,
            scope,
            workspace_root,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths).map_err(|e| e.to_string())?;
                engine
                    .preview_updates(scope, workspace_root.as_deref(), None)
                    .map_err(|e| e.to_string())
            })
            .await;
            vec![Event::UpdatesPreviewed {
                request_id,
                scope,
                result,
            }]
        }
        Command::PreviewRecipeAction {
            request_id,
            scope,
            workspace_root,
            manifest_path,
            hook_id,
            recipe_id,
            action,
            remove_via_disable,
            use_recipes_section,
        } => {
            let paths = paths.clone();
            let hook_id_inner = hook_id.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths).map_err(|e| e.to_string())?;
                match action {
                    skm_core::engine::plan::RecipeAction::Install => engine
                        .preview_recipe_action(scope, workspace_root.as_deref(), &recipe_id, action)
                        .map_err(|e| e.to_string()),
                    skm_core::engine::plan::RecipeAction::Uninstall => engine
                        .preview_recipe_removal(scope, workspace_root.as_deref(), &hook_id_inner)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("'{hook_id_inner}' is not a recipe")),
                }
            })
            .await;
            vec![Event::RecipeActionPreviewed {
                request_id,
                manifest_path,
                hook_id,
                remove_via_disable,
                use_recipes_section,
                result,
            }]
        }
        Command::ApplyUpdates {
            request_id,
            scope,
            workspace_root,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let opts = SyncOptions {
                    force_fetch: true,
                    ..Default::default()
                };
                let report = engine
                    .sync(scope, workspace_root.as_deref(), &opts)
                    .map_err(|e| sync_error_hint(e.to_string(), false))?;
                let refresh =
                    build_refresh(&paths, scope, workspace_root).map_err(|e| e.to_string())?;
                Ok(ApplyOutcome { report, refresh })
            })
            .await;
            vec![Event::UpdatesApplied { request_id, result }]
        }
        Command::PreviewInitProject { request_id, dir } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths).map_err(|e| e.to_string())?;
                engine.preview_init_project(&dir).map_err(|e| e.to_string())
            })
            .await;
            vec![Event::InitProjectPreviewed { request_id, result }]
        }
        Command::InitProject {
            request_id,
            dir,
            selected_skills,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let adopted = match &selected_skills {
                    Some(ids) => engine.init_project_with_selection(
                        &dir,
                        GitMode::LocalExclude,
                        Some("adopt"),
                        Some(ids.as_slice()),
                    ),
                    None => engine.init_project(&dir, GitMode::LocalExclude, None),
                }
                .map_err(|e| e.to_string())?;
                if !adopted.is_empty() {
                    let _ = engine
                        .sync(
                            LedgerScope::Project,
                            Some(&dir),
                            &SyncOptions {
                                adopt: true,
                                ..Default::default()
                            },
                        )
                        .map_err(|e| sync_error_hint(e.to_string(), true))?;
                }
                let refresh = build_refresh(&paths, LedgerScope::Project, Some(dir.clone()))
                    .map_err(|e| e.to_string())?;
                Ok(InitOutcome {
                    workspace_root: dir,
                    adopted,
                    refresh,
                })
            })
            .await;
            vec![Event::ProjectInitialized { request_id, result }]
        }
        Command::PreviewImport {
            request_id,
            scope,
            workspace_root,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths).map_err(|e| e.to_string())?;
                preview_import(&engine, scope, workspace_root.as_deref()).map_err(|e| e.to_string())
            })
            .await;
            vec![Event::ImportPreviewed { request_id, result }]
        }
        Command::ApplyImport {
            request_id,
            scope,
            workspace_root,
            preview,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let failure = |message: String| ImportFailure {
                    message,
                    refresh: build_refresh(&paths, scope, workspace_root.clone())
                        .ok()
                        .map(Box::new),
                };
                let engine = match Engine::open(paths.clone()) {
                    Ok(engine) => engine,
                    Err(err) => return Err(failure(err.to_string())),
                };
                let report = match apply_import(
                    &engine,
                    scope,
                    workspace_root.as_deref(),
                    &preview,
                    &ImportSelection::all(),
                ) {
                    Ok(report) => report,
                    Err(err) => return Err(failure(err.to_string())),
                };
                let mut skipped_conflicts = 0;
                let mut sync_error = None;
                if report.total() > 0 {
                    match import_sync_resolutions(
                        &engine,
                        scope,
                        workspace_root.as_deref(),
                        &preview,
                    ) {
                        Ok(conflict_resolutions) => match engine.sync(
                            scope,
                            workspace_root.as_deref(),
                            &SyncOptions {
                                conflict_resolutions,
                                ..Default::default()
                            },
                        ) {
                            Ok(sync_report) => skipped_conflicts = sync_report.skipped_conflicts,
                            Err(err) => sync_error = Some(sync_error_hint(err.to_string(), true)),
                        },
                        Err(err) => sync_error = Some(err.to_string()),
                    }
                }
                let refresh =
                    build_refresh(&paths, scope, workspace_root).map_err(|err| ImportFailure {
                        message: err.to_string(),
                        refresh: None,
                    })?;
                Ok(ImportOutcome {
                    report,
                    skipped_conflicts,
                    sync_error,
                    refresh,
                })
            })
            .await;
            vec![Event::ImportApplied { request_id, result }]
        }
        Command::DoctorFix {
            request_id,
            scope,
            workspace_root,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let report = engine
                    .doctor(workspace_root.as_deref(), true)
                    .map_err(|e| e.to_string())?;
                let refresh =
                    build_refresh(&paths, scope, workspace_root).map_err(|e| e.to_string())?;
                Ok(DoctorFixOutcome { report, refresh })
            })
            .await;
            vec![Event::DoctorFixed { request_id, result }]
        }
        Command::SetAgentOverride {
            request_id,
            agent_id,
            action,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let mut config = GlobalConfig::load(&paths).map_err(|e| e.to_string())?;
                let known = probe_agents(&paths, &config, None).map_err(|e| e.to_string())?;
                if !known.iter().any(|a| a.id() == agent_id) {
                    return Err(format!("unknown agent id: {agent_id}"));
                }
                match action {
                    OverrideAction::Pin => {
                        config.agents.overrides.ignored.retain(|a| a != &agent_id);
                        if !config.agents.overrides.pinned.contains(&agent_id) {
                            config.agents.overrides.pinned.push(agent_id);
                        }
                    }
                    OverrideAction::Unpin => {
                        config.agents.overrides.pinned.retain(|a| a != &agent_id);
                    }
                    OverrideAction::Ignore => {
                        config.agents.overrides.pinned.retain(|a| a != &agent_id);
                        if !config.agents.overrides.ignored.contains(&agent_id) {
                            config.agents.overrides.ignored.push(agent_id);
                        }
                    }
                    OverrideAction::Unignore => {
                        config.agents.overrides.ignored.retain(|a| a != &agent_id);
                    }
                }
                config.save(&paths).map_err(|e| e.to_string())
            })
            .await;
            vec![Event::AgentOverrideSet { request_id, result }]
        }
        Command::OpenAgentToml {
            request_id,
            agent_id,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let path =
                    ensure_user_descriptor_file(&paths, &agent_id).map_err(|e| e.to_string())?;
                if let Err(e) = open_with_os(&path) {
                    return Err(format!(
                        "descriptor available at {} (could not launch opener: {e})",
                        path.display()
                    ));
                }
                Ok(path)
            })
            .await;
            vec![Event::AgentTomlOpened { request_id, result }]
        }
        Command::OpenSkillFile {
            request_id,
            scope,
            workspace_root,
            skill_id,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths).map_err(|e| e.to_string())?;
                let inspected = engine
                    .inspect_skill(scope, workspace_root.as_deref(), &skill_id)
                    .map_err(|e| e.to_string())?;
                if inspected.is_store_copy {
                    return Err(format!(
                        "skill '{skill_id}' lives in skm's shared content cache; run `skm fork {skill_id}` and edit the local copy instead"
                    ));
                }
                let dir = inspected.materialized_dir.ok_or_else(|| {
                    format!(
                        "skill '{skill_id}' is not materialized on disk yet — run `skm sync` first"
                    )
                })?;
                let skill_md = dir.join("SKILL.md");
                if !skill_md.is_file() {
                    return Err(format!("SKILL.md not found at {}", skill_md.display()));
                }
                if let Err(e) = open_with_os(&skill_md) {
                    return Err(format!(
                        "SKILL.md available at {} (could not launch opener: {e})",
                        skill_md.display()
                    ));
                }
                Ok(skill_md)
            })
            .await;
            vec![Event::SkillFileOpened { request_id, result }]
        }
        Command::SearchRegistries { request_id, query } => {
            let paths = paths.clone();
            let query_copy = query.clone();
            let result = search_registries(&paths, &query).await;
            vec![Event::RegistrySearched {
                request_id,
                query: query_copy,
                result,
            }]
        }
        Command::SetPublicIndex {
            request_id,
            enabled,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let mut config = GlobalConfig::load(&paths).map_err(|e| e.to_string())?;
                config.registries.enable_public = enabled;
                config.save(&paths).map_err(|e| e.to_string())?;
                Ok(skm_core::registry::public_index_effective(
                    &config.registries,
                ))
            })
            .await;
            vec![Event::PublicIndexSet {
                request_id,
                enabled,
                result,
            }]
        }
        Command::PreviewRegistrySkill {
            request_id,
            scope,
            workspace_root,
            provider_id,
            entry,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths).map_err(|e| e.to_string())?;
                let is_public = engine
                    .config
                    .registries
                    .sources
                    .iter()
                    .find(|s| s.id == provider_id)
                    .is_some_and(|s| {
                        skm_core::registry::classify_provider_kind(s)
                            == skm_core::registry::RegistryProviderKind::Community
                    });
                let mut plan = engine
                    .plan_add_registry_skill(
                        scope,
                        workspace_root.as_deref(),
                        &provider_id,
                        &entry,
                        false,
                    )
                    .map_err(|e| e.to_string())?;
                let previews = engine
                    .preview_skill_add_plan(&mut plan, Some(&entry), is_public)
                    .map_err(|e| e.to_string())?;
                previews
                    .into_iter()
                    .next()
                    .ok_or_else(|| "no preview available".to_string())
            })
            .await;
            vec![Event::RegistrySkillPreviewed { request_id, result }]
        }
        Command::DiscoverSource {
            request_id,
            scope,
            workspace_root,
            source,
            ref_name,
        } => {
            let paths = paths.clone();
            let source_copy = source.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let base_dir = scope_base_dir(&paths, scope, workspace_root.as_deref());
                let skills = engine.discover_source(&base_dir, &source, ref_name.as_deref());
                let subagents =
                    engine.discover_subagent_source(&base_dir, &source, ref_name.as_deref(), &[]);
                match (skills, subagents) {
                    (Ok(skills), Ok(subagents)) => Ok(DiscoveredSource {
                        skills,
                        subagents,
                        warning: None,
                    }),
                    (Ok(skills), Err(subagent_error)) => Ok(DiscoveredSource {
                        skills,
                        subagents: Vec::new(),
                        warning: Some(format!("Subagent scan failed: {subagent_error}")),
                    }),
                    (Err(skill_error), Ok(subagents)) => Ok(DiscoveredSource {
                        skills: Vec::new(),
                        subagents,
                        warning: Some(format!("Skill scan failed: {skill_error}")),
                    }),
                    (Err(skill_error), Err(subagent_error)) => Err(format!(
                        "{skill_error}; subagent scan failed: {subagent_error}"
                    )),
                }
            })
            .await;
            vec![Event::SourceDiscovered {
                request_id,
                source: source_copy,
                result,
            }]
        }
        Command::AddSourceSubagents {
            request_id,
            scope,
            workspace_root,
            source,
            ref_name,
            subagents,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let filters: Vec<String> = subagents.iter().map(|c| c.id.clone()).collect();
                let opts = skm_core::engine::AddSubagentOptions {
                    source: &source,
                    subagent_filters: &filters,
                    subdirs: &[],
                    all: false,
                    rename_as: None,
                    ref_name: ref_name.as_deref(),
                    local_override_file: false,
                    replace: false,
                };
                let plan = engine
                    .plan_add_subagents(scope, workspace_root.as_deref(), &opts)
                    .map_err(|e| e.to_string())?;
                apply_subagent_add_plan_and_sync(
                    &engine,
                    &paths,
                    scope,
                    workspace_root,
                    plan,
                    false,
                )
            })
            .await;
            vec![Event::SourceSubagentsAdded { request_id, result }]
        }
        Command::ReplaceSubagents {
            request_id,
            scope,
            workspace_root,
            plan,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                apply_subagent_add_plan_and_sync(
                    &engine,
                    &paths,
                    scope,
                    workspace_root,
                    *plan,
                    true,
                )
            })
            .await;
            vec![Event::SubagentsReplaced { request_id, result }]
        }
        Command::AddSourceSkills {
            request_id,
            scope,
            workspace_root,
            source,
            ref_name,
            skills,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let mut plan = engine
                    .plan_add_source_candidates(
                        scope,
                        workspace_root.as_deref(),
                        &source,
                        ref_name.as_deref(),
                        &skills,
                        false,
                    )
                    .map_err(|e| e.to_string())?;
                let previews = engine
                    .preview_skill_add_plan(&mut plan, None, false)
                    .map_err(|e| e.to_string())?;
                if previews.iter().any(|p| p.has_blocking_risks()) {
                    return Err(AddError::ConfirmInstall {
                        scope,
                        from_registry: false,
                        previews,
                        plan: Box::new(plan),
                    });
                }
                apply_add_plan_and_sync(&engine, &paths, scope, workspace_root, plan, false)
            })
            .await;
            vec![Event::SourceSkillsAdded { request_id, result }]
        }
        Command::AddRegistrySkill {
            request_id,
            scope,
            workspace_root,
            provider_id,
            entry,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let is_public = engine
                    .config
                    .registries
                    .sources
                    .iter()
                    .find(|s| s.id == provider_id)
                    .is_some_and(|s| {
                        skm_core::registry::classify_provider_kind(s)
                            == skm_core::registry::RegistryProviderKind::Community
                    });
                let mut plan = engine
                    .plan_add_registry_skill(
                        scope,
                        workspace_root.as_deref(),
                        &provider_id,
                        &entry,
                        false,
                    )
                    .map_err(|e| e.to_string())?;
                let previews = engine
                    .preview_skill_add_plan(&mut plan, Some(&entry), is_public)
                    .map_err(|e| e.to_string())?;
                if is_public || previews.iter().any(|p| p.has_blocking_risks()) {
                    return Err(AddError::ConfirmInstall {
                        scope,
                        from_registry: true,
                        previews,
                        plan: Box::new(plan),
                    });
                }
                apply_add_plan_and_sync(&engine, &paths, scope, workspace_root, plan, false)
            })
            .await;
            vec![Event::RegistrySkillAdded { request_id, result }]
        }
        Command::ConfirmInstallSkills {
            request_id,
            scope,
            from_registry,
            workspace_root,
            plan,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                apply_add_plan_and_sync(&engine, &paths, scope, workspace_root, *plan, false)
            })
            .await;
            if from_registry {
                vec![Event::RegistrySkillAdded { request_id, result }]
            } else {
                vec![Event::SourceSkillsAdded { request_id, result }]
            }
        }
        Command::ReplaceSkills {
            request_id,
            scope,
            workspace_root,
            plan,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                apply_add_plan_and_sync(&engine, &paths, scope, workspace_root, *plan, true)
            })
            .await;
            vec![Event::SkillsReplaced { request_id, result }]
        }
        Command::AddPreset {
            request_id,
            scope,
            workspace_root,
            source,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let parsed = skm_core::git::parse_source_shorthand(&source);
                let preset_id = derive_preset_id(&parsed.source);
                let spec = PresetSpec {
                    source: parsed.source,
                    ref_name: parsed.ref_name,
                    path: "preset.toml".to_string(),
                };
                let plan = engine
                    .plan_preset_add(scope, workspace_root.as_deref(), &preset_id, &spec, false)
                    .map_err(|e| e.to_string())?;
                Err(AddError::ConfirmPreset {
                    scope,
                    plan: Box::new(plan),
                })
            })
            .await;
            vec![Event::PresetAdded { request_id, result }]
        }
        Command::ConfirmAddPreset {
            request_id,
            scope,
            workspace_root,
            plan,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                apply_preset_add_and_sync(&engine, &paths, scope, workspace_root, *plan)
            })
            .await;
            vec![Event::PresetAdded { request_id, result }]
        }
    }
}

fn apply_preset_add_and_sync(
    engine: &Engine,
    paths: &AppPaths,
    scope: LedgerScope,
    workspace_root: Option<PathBuf>,
    plan: PresetAddPlan,
) -> Result<PresetAddOutcome, AddError> {
    let preset_id = plan.preset_id().to_string();
    engine
        .apply_preset_add_plan(&plan)
        .map_err(|e| e.to_string())?;
    let report = engine
        .sync(scope, workspace_root.as_deref(), &SyncOptions::default())
        .map_err(|e| sync_error_hint(e.to_string(), true))?;
    let refresh = build_refresh(paths, scope, workspace_root).map_err(|e| e.to_string())?;
    Ok(PresetAddOutcome {
        preset_id,
        report,
        refresh,
    })
}

fn scope_base_dir(paths: &AppPaths, scope: LedgerScope, workspace_root: Option<&Path>) -> PathBuf {
    match scope {
        LedgerScope::Global => paths.config_dir.clone(),
        LedgerScope::Project => workspace_root
            .map(Path::to_path_buf)
            .unwrap_or_else(|| paths.config_dir.clone()),
    }
}

fn resolve_local_from_base(base_dir: &Path, raw: &str) -> PathBuf {
    let expanded = expand_path(raw);
    if expanded.is_absolute() {
        expanded
    } else {
        base_dir.join(expanded)
    }
}

/// Builds a full TUI snapshot: detection, status matrix, dry-run plan, previews, and doctor.
pub fn build_refresh(
    paths: &AppPaths,
    scope: LedgerScope,
    workspace_root: Option<PathBuf>,
) -> skm_core::error::Result<RefreshPayload> {
    let engine = Engine::open(paths.clone())?;
    let status = engine.status(scope, workspace_root.as_deref())?;
    let all_agents = status.agents.clone();
    let (_, _, lock_path) = engine.manifest_paths(scope, workspace_root.as_deref())?;
    let lockfile = Lockfile::load(&lock_path)?;
    let local_lockfile = engine.load_local_lockfile(scope, workspace_root.as_deref())?;

    let mut plan = SyncPlan::default();
    let mut plan_error = None;
    match engine.sync(
        scope,
        workspace_root.as_deref(),
        &SyncOptions {
            dry_run: true,
            ..Default::default()
        },
    ) {
        Ok(report) => plan = report.plan,
        Err(e) => plan_error = Some(e.to_string()),
    }

    let doctor = engine
        .doctor(workspace_root.as_deref(), false)
        .map_err(|e| e.to_string());

    let mut details = BTreeMap::new();
    let mut subagent_details = BTreeMap::new();
    let mut mcp_details = BTreeMap::new();
    let mut hook_details = BTreeMap::new();
    let mut detail_error = None;
    match engine.load_and_resolve_manifest(scope, workspace_root.as_deref(), false) {
        Ok((resolved, _, _)) => {
            let base_dir = scope_base_dir(paths, scope, workspace_root.as_deref());
            for (id, entry) in &resolved.mcp {
                mcp_details.insert(
                    id.clone(),
                    McpDetail {
                        id: id.clone(),
                        transport: entry.spec.transport.unwrap_or(McpTransport::Stdio),
                        command: entry.spec.command.clone(),
                        args: entry.spec.args.clone().unwrap_or_default(),
                        url: entry.spec.url.clone(),
                        env: entry.spec.env.clone().unwrap_or_default(),
                        headers: entry.spec.headers.clone().unwrap_or_default(),
                        env_vars: collect_mcp_env_refs(&entry.spec),
                        agent_selection: entry.agents.clone(),
                        from_preset: entry.from_preset.clone(),
                        is_local_override: entry.is_local_override,
                    },
                );
            }
            for (id, entry) in &resolved.hooks {
                if let Some(kind) = entry.spec.resolved_kind() {
                    hook_details.insert(
                        id.clone(),
                        HookDetail {
                            id: id.clone(),
                            kind,
                            recipe_id: entry.spec.recipe.clone(),
                            binary: entry.spec.binary.clone(),
                            event: entry.spec.event,
                            matcher: entry.spec.matcher.clone(),
                            command: entry.spec.command.clone(),
                            timeout_secs: entry.spec.timeout_secs,
                            agent_selection: entry.agents.clone(),
                            from_preset: entry.from_preset.clone(),
                            is_local_override: entry.is_local_override,
                        },
                    );
                }
            }
            for (id, entry) in &resolved.recipes {
                hook_details.insert(
                    id.clone(),
                    HookDetail {
                        id: id.clone(),
                        kind: HookKind::Recipe,
                        recipe_id: entry.spec.recipe.clone().or_else(|| Some(id.clone())),
                        binary: entry.spec.binary.clone(),
                        event: None,
                        matcher: None,
                        command: None,
                        timeout_secs: None,
                        agent_selection: entry.agents.clone(),
                        from_preset: None,
                        is_local_override: entry.is_local_override,
                    },
                );
            }
            for (id, entry) in &resolved.skills {
                let locked = if entry.is_local_origin {
                    local_lockfile.find_skill(id)
                } else {
                    lockfile.find_skill(id)
                };
                let locked_commit = locked.and_then(|l| l.resolved_commit.clone());
                let content_hash = locked.map(|l| l.content_hash.clone());
                let store_path = locked
                    .map(|l| engine.store.blob_path_for_hash(&l.content_hash))
                    .filter(|p| p.is_dir());

                let source_badge = if entry.spec.path.is_some() {
                    "local"
                } else if entry.from_preset.is_some() {
                    "preset"
                } else if entry.spec.registry.is_some() {
                    "reg"
                } else {
                    "git"
                }
                .to_string();

                let source_hint = entry
                    .spec
                    .path
                    .clone()
                    .or_else(|| entry.spec.source.clone());

                let local_dir = entry
                    .spec
                    .path
                    .as_deref()
                    .map(|raw| resolve_local_from_base(&base_dir, raw));
                let read_dir = store_path.clone().or(local_dir);
                let skill_md_path = read_dir.as_ref().map(|d| d.join("SKILL.md"));

                let mut skill_md_raw = None;
                let mut frontmatter_name = None;
                let mut frontmatter_description = None;
                let mut body = None;
                let mut parse_error = None;

                if let Some(md_path) = skill_md_path
                    && md_path.is_file()
                {
                    match std::fs::read_to_string(&md_path) {
                        Ok(raw) => {
                            match parse_skill_md_str(&raw, &md_path) {
                                Ok(parsed) => {
                                    frontmatter_name = Some(parsed.frontmatter.name);
                                    frontmatter_description = parsed.frontmatter.description;
                                    body = Some(parsed.body);
                                }
                                Err(e) => parse_error = Some(e.to_string()),
                            }
                            skill_md_raw = Some(raw);
                        }
                        Err(e) => parse_error = Some(e.to_string()),
                    }
                }

                details.insert(
                    id.clone(),
                    SkillDetail {
                        id: id.clone(),
                        source_badge,
                        registry_id: entry.spec.registry.clone(),
                        agent_selection: entry.agents.clone(),
                        from_preset: entry.from_preset.clone(),
                        is_local_override: entry.is_local_override,
                        locked_commit,
                        content_hash,
                        store_path,
                        source_hint,
                        skill_md_raw,
                        frontmatter_name,
                        frontmatter_description,
                        body,
                        parse_error,
                    },
                );
            }
            for (id, entry) in &resolved.subagents {
                let locked = if entry.is_local_origin {
                    local_lockfile.find_subagent(id)
                } else {
                    lockfile.find_subagent(id)
                };
                let locked_commit = locked.and_then(|l| l.resolved_commit.clone());
                let source_badge = if entry.spec.path.is_some() {
                    "local"
                } else if entry.from_preset.is_some() {
                    "preset"
                } else if entry.spec.registry.is_some() {
                    "reg"
                } else {
                    "git"
                }
                .to_string();
                let source_hint = entry
                    .spec
                    .path
                    .clone()
                    .or_else(|| entry.spec.source.clone());
                let source_file = if let Some(raw_path) = &entry.spec.path {
                    let local_path = resolve_local_from_base(&base_dir, raw_path);
                    match entry
                        .spec
                        .link_mode
                        .unwrap_or(skm_core::manifest::LocalLinkMode::Direct)
                    {
                        skm_core::manifest::LocalLinkMode::Direct => Some(local_path),
                        skm_core::manifest::LocalLinkMode::Snapshot => {
                            let blob = locked
                                .map(|l| {
                                    engine
                                        .store
                                        .blob_path_for_hash(&l.content_hash)
                                        .join("source.md")
                                })
                                .filter(|path| path.is_file());
                            Some(blob.unwrap_or(local_path))
                        }
                    }
                } else {
                    locked.map(|l| {
                        engine
                            .store
                            .blob_path_for_hash(&l.content_hash)
                            .join("source.md")
                    })
                };

                let mut source_raw = None;
                let mut source_body = None;
                let mut name = locked.map(|l| l.display_name.clone());
                let mut description = None;
                let mut parse_error = None;
                let mut rendered = BTreeMap::new();
                let mut render_errors = BTreeMap::new();
                if let Some(path) = source_file
                    && path.is_file()
                {
                    match std::fs::read_to_string(&path) {
                        Ok(raw) => {
                            match parse_subagent_md_str(&raw, &path) {
                                Ok(parsed) => {
                                    name = Some(parsed.frontmatter.name.clone());
                                    description = Some(parsed.frontmatter.description.clone());
                                    source_body = Some(parsed.body.clone());
                                    for agent in &all_agents {
                                        let Some(format) = agent.subagent_format() else {
                                            continue;
                                        };
                                        match skm_core::subagents::render(&parsed, id, format) {
                                            Ok(out) => {
                                                if let Some(file) = out.files.into_iter().next() {
                                                    rendered.insert(
                                                        agent.id().to_string(),
                                                        SubagentRenderedDetail {
                                                            format,
                                                            contents: file.contents,
                                                            notices: out.notices,
                                                        },
                                                    );
                                                }
                                            }
                                            Err(e) => {
                                                render_errors
                                                    .insert(agent.id().to_string(), e.to_string());
                                            }
                                        }
                                    }
                                }
                                Err(e) => parse_error = Some(e.to_string()),
                            }
                            source_raw = Some(raw);
                        }
                        Err(e) => parse_error = Some(e.to_string()),
                    }
                }
                subagent_details.insert(
                    id.clone(),
                    SubagentDetail {
                        id: id.clone(),
                        name,
                        description,
                        source_badge,
                        source_hint,
                        agent_selection: entry.agents.clone(),
                        from_preset: entry.from_preset.clone(),
                        is_local_override: entry.is_local_override,
                        locked_commit,
                        source_raw,
                        source_body,
                        parse_error,
                        rendered,
                        render_errors,
                    },
                );
            }
        }
        Err(e) => detail_error = Some(e.to_string()),
    }

    Ok(RefreshPayload {
        scope,
        status,
        all_agents,
        plan,
        plan_error,
        details,
        subagent_details,
        mcp_details,
        hook_details,
        detail_error,
        doctor,
    })
}

async fn search_registries(
    paths: &AppPaths,
    query: &str,
) -> Result<Vec<RegistrySearchHit>, String> {
    let config = GlobalConfig::load(paths).map_err(|e| e.to_string())?;
    let manager = RegistryManager::new(paths.clone(), &config);
    manager.search(query, 20).await.map_err(|e| e.to_string())
}

fn open_with_os(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(windows)]
    {
        std::process::Command::new("rundll32")
            .arg("url.dll,FileProtocolHandler")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
}
