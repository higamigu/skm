use crate::worker::{
    ApplyOutcome, Command, DoctorFixOutcome, Event, HookDetail, McpDetail, OverrideAction,
    RefreshPayload, SkillDetail, SubagentDetail,
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use skm_core::agents::{AgentState, ResolvedAgent};
use skm_core::config::{AppPaths, GlobalConfig, atomic_write};
use skm_core::engine::plan::{ConflictKey, ConflictReason, RecipeAction, SyncOp, SyncPlan};
use skm_core::engine::{
    CellStatus, ConflictResolution, HookCellStatus, HookStatusRow, InitProjectPreview,
    McpCellStatus, SourceSubagentCandidate, SubagentAddPlan, SubagentCellStatus,
};
use skm_core::import::ImportPreview;
use skm_core::ledger::{ArtifactKind, LedgerScope, StateLock};
use skm_core::manifest::{
    AgentSelection, HookEvent, HookKind, HookSpec, Manifest, McpServerSpec, McpTransport,
    RecipeSpec, remove_hook_from_manifest, remove_mcp_from_manifest, remove_recipe_from_manifest,
    remove_skill_from_manifest, remove_subagent_from_manifest, set_hook_agents_in_manifest,
    set_hook_enabled_in_manifest, set_mcp_agents_in_manifest, set_mcp_enabled_in_manifest,
    set_recipe_enabled_in_manifest, set_skill_agents_in_manifest, set_skill_enabled_in_manifest,
    set_subagent_agents_in_manifest, set_subagent_enabled_in_manifest, upsert_hook_in_manifest,
    upsert_mcp_in_manifest, upsert_recipe_migrating_legacy_hook,
};
use skm_core::recipes::ResolvedRecipe;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Matrix,
    Discover,
    Agents,
    Doctor,
    Mcp,
    Hooks,
    Subagents,
    Recipes,
}

impl Tab {
    pub const ALL: [Tab; 8] = [
        Tab::Matrix,
        Tab::Discover,
        Tab::Agents,
        Tab::Doctor,
        Tab::Mcp,
        Tab::Hooks,
        Tab::Subagents,
        Tab::Recipes,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalState {
    DiffApply,
    Help,
    QuitConfirm,
    SourcePicker,
    SubagentPicker,
    SourceKindPicker,
    InitProject,
    ReplaceConfirm,
    InstallConfirm,
    UpdateReview,
    RecipeConfirm,
    ImportPreview,
    McpAdd,
    HookAdd,
}

#[derive(Debug, Clone)]
pub struct McpAddForm {
    pub id: String,
    pub id_cursor: usize,
    pub transport: McpTransport,
    pub target: String,
    pub target_cursor: usize,
    pub key_values: String,
    pub key_values_cursor: usize,
    pub agents: String,
    pub agents_cursor: usize,
    pub allow_missing_binary: bool,
    pub focus: usize,
    pub error: Option<String>,
}

impl Default for McpAddForm {
    fn default() -> Self {
        Self {
            id: String::new(),
            id_cursor: 0,
            transport: McpTransport::Stdio,
            target: String::new(),
            target_cursor: 0,
            key_values: String::new(),
            key_values_cursor: 0,
            agents: String::new(),
            agents_cursor: 0,
            allow_missing_binary: false,
            focus: 0,
            error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HookAddForm {
    pub id: String,
    pub id_cursor: usize,
    pub event: HookEvent,
    pub matcher: String,
    pub matcher_cursor: usize,
    pub command: String,
    pub command_cursor: usize,
    pub agents: String,
    pub agents_cursor: usize,
    pub focus: usize,
    pub error: Option<String>,
}

impl Default for HookAddForm {
    fn default() -> Self {
        Self {
            id: String::new(),
            id_cursor: 0,
            event: HookEvent::PreToolUse,
            matcher: String::new(),
            matcher_cursor: 0,
            command: String::new(),
            command_cursor: 0,
            agents: String::new(),
            agents_cursor: 0,
            focus: 0,
            error: None,
        }
    }
}

/// Readable upstream skill update diffs awaiting confirmation before applying.
#[derive(Debug, Clone)]
pub struct PendingUpdateReview {
    pub scope: LedgerScope,
    pub diffs: Vec<skm_core::engine::SkillUpdateDiff>,
    /// Subagent IDs with upstream updates applied alongside the previewed skill diffs.
    pub subagent_updates: Vec<String>,
    pub scroll: u16,
    pub max_scroll: Cell<Option<u16>>,
    pub page_height: Cell<u16>,
}

/// An external hook recipe enable/disable action awaiting explicit confirmation.
#[derive(Debug, Clone)]
pub struct PendingRecipeAction {
    pub scope: LedgerScope,
    pub manifest_path: PathBuf,
    pub hook_id: String,
    pub recipe_id: String,
    pub display_name: String,
    pub binary: String,
    pub action: skm_core::engine::plan::RecipeAction,
    pub steps: Vec<skm_core::engine::RecipeStepPreview>,
    pub touches: Vec<String>,
    pub category: Option<String>,
    pub provides: Vec<String>,
    pub dry_run_output: Option<String>,
    pub is_instant: bool,
    pub remove_via_disable: bool,
    pub use_recipes_section: bool,
    pub scroll: u16,
    pub max_scroll: Cell<Option<u16>>,
    pub page_height: Cell<u16>,
}

/// The write action awaiting install-confirmation.
#[derive(Debug, Clone)]
pub enum PendingInstallAction {
    Skill {
        from_registry: bool,
        plan: Box<skm_core::engine::SkillAddPlan>,
    },
    Preset {
        plan: Box<skm_core::engine::PresetAddPlan>,
    },
}

/// A skill or preset add awaiting explicit user confirmation after previewing provenance/risks.
#[derive(Debug, Clone)]
pub struct PendingInstall {
    pub scope: LedgerScope,
    pub action: PendingInstallAction,
    pub previews: Vec<skm_core::security::SkillInstallPreview>,
    /// Preset provenance plus hook/MCP previews when confirming a preset add.
    pub preset_preview: Option<skm_core::engine::PresetAddPreview>,
    pub scroll: u16,
    pub max_scroll: Cell<Option<u16>>,
    pub page_height: Cell<u16>,
}

/// A skill add that was refused because its IDs already exist from another source,
/// waiting for the user to confirm replacing them.
#[derive(Debug, Clone)]
pub struct PendingReplace {
    pub conflicts: Vec<skm_core::error::SkillSourceConflict>,
    pub plan: Box<skm_core::engine::SkillAddPlan>,
}

#[derive(Debug, Clone, Default)]
pub struct DiffModal {
    pub selected_op: usize,
    pub resolutions: BTreeMap<ConflictKey, ConflictResolution>,
}

#[derive(Debug, Clone)]
pub struct SourcePicker {
    pub source: String,
    pub candidates: Vec<skm_core::engine::SourceSkillCandidate>,
    pub selected: usize,
    pub chosen: BTreeSet<usize>,
}
#[derive(Debug, Clone)]
pub struct SubagentPicker {
    pub source: String,
    pub ref_name: Option<String>,
    pub candidates: Vec<SourceSubagentCandidate>,
    pub selected: usize,
    pub chosen: BTreeSet<usize>,
}

#[derive(Debug, Clone)]
pub struct SourceKindChoice {
    pub source: String,
    pub ref_name: Option<String>,
    pub skills: Vec<skm_core::engine::SourceSkillCandidate>,
    pub subagents: Vec<SourceSubagentCandidate>,
    pub selected: usize,
}

#[derive(Debug, Clone)]
pub struct PendingReplaceSubagent {
    pub conflicts: Vec<skm_core::error::SkillSourceConflict>,
    pub plan: Box<SubagentAddPlan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoverFocus {
    Search,
    Source,
}

#[derive(Debug, Clone)]
pub struct DiscoverState {
    pub query: String,
    pub query_cursor: usize,
    pub source_input: String,
    pub source_cursor: usize,
    pub focus: DiscoverFocus,
    pub results: Vec<crate::worker::RegistrySearchHit>,
    pub selected_result: usize,
    pub search_error: Option<String>,
    pub source_error: Option<String>,
    pub search_loading: bool,
    pub source_loading: bool,
    pub add_loading: bool,
    pub last_edit: Option<Instant>,
    pub last_sent_query: String,
    pub search_request: Option<u64>,
    pub discover_request: Option<u64>,
    pub add_request: Option<u64>,
    pub preview: Option<skm_core::security::SkillInstallPreview>,
    pub preview_error: Option<String>,
    pub preview_loading: bool,
    pub preview_request: Option<u64>,
    pub preview_last_move: Option<Instant>,
    pub public_index_enabled: bool,
    pub public_index_configured: bool,
    pub public_index_request: Option<u64>,
    pub team_catalogs: Vec<String>,
    pub presets: Vec<String>,
}

impl Default for DiscoverState {
    fn default() -> Self {
        Self {
            query: String::new(),
            query_cursor: 0,
            source_input: String::new(),
            source_cursor: 0,
            focus: DiscoverFocus::Search,
            results: Vec::new(),
            selected_result: 0,
            search_error: None,
            source_error: None,
            search_loading: false,
            source_loading: false,
            add_loading: false,
            last_edit: None,
            last_sent_query: String::new(),
            search_request: None,
            discover_request: None,
            add_request: None,
            preview: None,
            preview_error: None,
            preview_loading: false,
            preview_request: None,
            preview_last_move: None,
            public_index_enabled: false,
            public_index_configured: false,
            public_index_request: None,
            team_catalogs: Vec::new(),
            presets: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MatrixSkillRow {
    pub skill_id: String,
    pub badge: String,
    pub locked_commit: Option<String>,
    pub cells: BTreeMap<String, CellStatus>,
    pub is_removed: bool,
    pub update_available: bool,
    pub from_preset: Option<String>,
    pub agent_selection: Option<AgentSelection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellGlyph {
    Linked,
    Copied,
    InheritedShared,
    StagedAdd,
    StagedRemove,
    Conflict,
    Off,
}

impl CellGlyph {
    pub fn symbol(self) -> &'static str {
        match self {
            CellGlyph::Linked => "●",
            CellGlyph::Copied => "◐",
            CellGlyph::InheritedShared => "⫘",
            CellGlyph::StagedAdd => "◇",
            CellGlyph::StagedRemove => "×",
            CellGlyph::Conflict => "⚠",
            CellGlyph::Off => "○",
        }
    }

    pub fn ascii_symbol(self) -> &'static str {
        match self {
            CellGlyph::Linked => "*",
            CellGlyph::Copied => "~",
            CellGlyph::InheritedShared => "+",
            CellGlyph::StagedAdd => ">",
            CellGlyph::StagedRemove => "x",
            CellGlyph::Conflict => "!",
            CellGlyph::Off => "-",
        }
    }

    pub fn symbol_for(self, ascii: bool) -> &'static str {
        if ascii {
            self.ascii_symbol()
        } else {
            self.symbol()
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CellGlyph::Linked => "linked",
            CellGlyph::Copied => "copied",
            CellGlyph::InheritedShared => "inherited shared-root",
            CellGlyph::StagedAdd => "staged add",
            CellGlyph::StagedRemove => "staged remove",
            CellGlyph::Conflict => "conflict",
            CellGlyph::Off => "off",
        }
    }
}

#[derive(Debug, Clone)]
pub struct McpListRow {
    pub mcp_id: String,
    pub transport: McpTransport,
    pub summary: String,
    pub env_vars: Vec<String>,
    pub cells: BTreeMap<String, McpCellStatus>,
    pub is_removed: bool,
    pub from_preset: Option<String>,
    pub agent_selection: Option<AgentSelection>,
    pub last_test: Option<skm_core::mcp_health::McpHealthReport>,
    pub last_tested_at: Option<String>,
    pub last_test_stale: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpCellGlyph {
    Synced,
    StagedAdd,
    StagedRemove,
    Conflict,
    Unsupported,
    Off,
}

impl McpCellGlyph {
    pub fn symbol(self) -> &'static str {
        match self {
            McpCellGlyph::Synced => "●",
            McpCellGlyph::StagedAdd => "◇",
            McpCellGlyph::StagedRemove => "×",
            McpCellGlyph::Conflict => "⚠",
            McpCellGlyph::Unsupported => "—",
            McpCellGlyph::Off => "○",
        }
    }

    pub fn ascii_symbol(self) -> &'static str {
        match self {
            McpCellGlyph::Synced => "*",
            McpCellGlyph::StagedAdd => ">",
            McpCellGlyph::StagedRemove => "x",
            McpCellGlyph::Conflict => "!",
            McpCellGlyph::Unsupported => "?",
            McpCellGlyph::Off => "-",
        }
    }

    pub fn symbol_for(self, ascii: bool) -> &'static str {
        if ascii {
            self.ascii_symbol()
        } else {
            self.symbol()
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            McpCellGlyph::Synced => "synced (config only)",
            McpCellGlyph::StagedAdd => "staged add",
            McpCellGlyph::StagedRemove => "staged remove",
            McpCellGlyph::Conflict => "conflict",
            McpCellGlyph::Unsupported => "unsupported by agent",
            McpCellGlyph::Off => "off",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SubagentListRow {
    pub subagent_id: String,
    pub source_badge: String,
    pub source: Option<String>,
    pub cells: BTreeMap<String, SubagentCellStatus>,
    pub is_removed: bool,
    pub from_preset: Option<String>,
    pub agent_selection: Option<AgentSelection>,
    pub locked_commit: Option<String>,
    pub update_available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentCellGlyph {
    Linked,
    Copied,
    StagedAdd,
    StagedRemove,
    Conflict,
    Unsupported,
    Off,
}

impl SubagentCellGlyph {
    pub fn symbol(self) -> &'static str {
        match self {
            SubagentCellGlyph::Linked => "●",
            SubagentCellGlyph::Copied => "◐",
            SubagentCellGlyph::StagedAdd => "◇",
            SubagentCellGlyph::StagedRemove => "×",
            SubagentCellGlyph::Conflict => "⚠",
            SubagentCellGlyph::Unsupported => "—",
            SubagentCellGlyph::Off => "○",
        }
    }

    pub fn ascii_symbol(self) -> &'static str {
        match self {
            SubagentCellGlyph::Linked => "*",
            SubagentCellGlyph::Copied => "~",
            SubagentCellGlyph::StagedAdd => ">",
            SubagentCellGlyph::StagedRemove => "x",
            SubagentCellGlyph::Conflict => "!",
            SubagentCellGlyph::Unsupported => "?",
            SubagentCellGlyph::Off => "-",
        }
    }

    pub fn symbol_for(self, ascii: bool) -> &'static str {
        if ascii {
            self.ascii_symbol()
        } else {
            self.symbol()
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SubagentCellGlyph::Linked => "linked",
            SubagentCellGlyph::Copied => "copied",
            SubagentCellGlyph::StagedAdd => "staged add",
            SubagentCellGlyph::StagedRemove => "staged remove",
            SubagentCellGlyph::Conflict => "conflict",
            SubagentCellGlyph::Unsupported => "unsupported by agent",
            SubagentCellGlyph::Off => "off",
        }
    }
}

#[derive(Debug, Clone)]
pub enum HookListItem {
    Configured {
        row: Box<HookStatusRow>,
        is_removed: bool,
        agent_selection: Option<AgentSelection>,
    },
    AvailableRecipe {
        recipe: Box<ResolvedRecipe>,
        staged_uninstall: bool,
    },
}

impl HookListItem {
    pub fn id(&self) -> &str {
        match self {
            HookListItem::Configured { row, .. } => &row.hook_id,
            HookListItem::AvailableRecipe { recipe, .. } => &recipe.descriptor.id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookCellGlyph {
    Synced,
    StagedAdd,
    StagedRemove,
    Conflict,
    UnsupportedDriver,
    Off,
}

impl HookCellGlyph {
    pub fn symbol(self) -> &'static str {
        match self {
            HookCellGlyph::Synced => "●",
            HookCellGlyph::StagedAdd => "◇",
            HookCellGlyph::StagedRemove => "×",
            HookCellGlyph::Conflict => "⚠",
            HookCellGlyph::UnsupportedDriver => "⊘",
            HookCellGlyph::Off => "○",
        }
    }

    pub fn ascii_symbol(self) -> &'static str {
        match self {
            HookCellGlyph::Synced => "*",
            HookCellGlyph::StagedAdd => ">",
            HookCellGlyph::StagedRemove => "x",
            HookCellGlyph::Conflict => "!",
            HookCellGlyph::UnsupportedDriver => "?",
            HookCellGlyph::Off => "-",
        }
    }

    pub fn symbol_for(self, ascii: bool) -> &'static str {
        if ascii {
            self.ascii_symbol()
        } else {
            self.symbol()
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            HookCellGlyph::Synced => "synced",
            HookCellGlyph::StagedAdd => "staged add",
            HookCellGlyph::StagedRemove => "staged remove",
            HookCellGlyph::Conflict => "conflict",
            HookCellGlyph::UnsupportedDriver => "unsupported by agent",
            HookCellGlyph::Off => "off",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub message: String,
    pub is_error: bool,
}

#[derive(Debug, Clone)]
pub struct UndoEntry {
    pub scope: LedgerScope,
    pub path: PathBuf,
    pub previous: Option<Vec<u8>>,
    pub extra_paths: Vec<(PathBuf, Option<Vec<u8>>)>,
    pub from_add: bool,
}

pub struct App {
    pub paths: AppPaths,
    pub cwd: PathBuf,
    pub workspace_root: Option<PathBuf>,
    pub scope: LedgerScope,
    pub tab: Tab,
    pub tick: u64,
    pub status: Option<skm_core::engine::StatusReport>,
    pub all_agents: Vec<ResolvedAgent>,
    pub plan: SyncPlan,
    pub plan_error: Option<String>,
    pub details: BTreeMap<String, SkillDetail>,
    pub mcp_details: BTreeMap<String, McpDetail>,
    pub hook_details: BTreeMap<String, HookDetail>,
    pub subagent_details: BTreeMap<String, SubagentDetail>,
    pub last_recipe_outputs: BTreeMap<String, String>,
    pub detail_error: Option<String>,
    pub doctor: Option<skm_core::engine::DoctorReport>,
    pub doctor_error: Option<String>,
    pub refreshing: bool,
    pub applying: bool,
    pub checking_updates: bool,
    pub updating: bool,
    pub initializing: bool,
    pub fixing_doctor: bool,
    pub toast: Option<Toast>,
    pub modal: Option<ModalState>,
    pub help_scroll: u16,
    pub(crate) help_max_scroll: Cell<Option<u16>>,
    pub(crate) help_page_height: Cell<u16>,
    pub diff_modal: DiffModal,
    pub source_picker: Option<SourcePicker>,
    pub subagent_picker: Option<SubagentPicker>,
    pub source_kind_choice: Option<SourceKindChoice>,
    pub pending_replace: Option<PendingReplace>,
    pub pending_replace_subagent: Option<PendingReplaceSubagent>,
    pub pending_install: Option<PendingInstall>,
    pub pending_update_review: Option<PendingUpdateReview>,
    pub pending_recipe_action: Option<PendingRecipeAction>,
    /// `(hook_id, recipe_id)` pairs explicitly confirmed in the RecipeConfirm modal and
    /// awaiting the matching sync apply. Core sync only accepts a pair when the fresh plan
    /// still contains that exact recipe install op.
    confirmed_recipe_installs: BTreeSet<(String, String)>,
    confirmed_recipe_uninstalls: BTreeSet<(String, String, Vec<String>)>,
    pub mcp_add: Option<McpAddForm>,
    pub hook_add: Option<HookAddForm>,
    pub init_preview: Option<InitProjectPreview>,
    pub init_preview_error: Option<String>,
    pub import_preview: Option<ImportPreview>,
    pub import_preview_error: Option<String>,
    pub import_selected: BTreeSet<String>,
    pub import_cursor: usize,
    pub filter: String,
    pub filter_cursor: usize,
    pub filter_editing: bool,
    pub selected_skill: usize,
    pub selected_agent: usize,
    pub selected_mcp: usize,
    pub selected_mcp_agent: usize,
    pub selected_hook: usize,
    pub selected_hook_agent: usize,
    pub selected_subagent: usize,
    pub selected_subagent_agent: usize,
    pub selected_recipe: usize,
    pub selected_recipe_agent: usize,
    local_recipe_ids: HashSet<String>,
    pub preview_visible: bool,
    pub preview_scroll: u16,
    pub(crate) preview_max_scroll: Cell<u16>,
    pub hit_map: std::cell::RefCell<crate::ui::HitMap>,
    pub ascii_glyphs: bool,
    pub monochrome: bool,
    pub undo_stack: Vec<UndoEntry>,
    pending_add_undo: Option<UndoEntry>,
    pub update_available: HashSet<String>,
    pub update_available_subagents: HashSet<String>,
    pub updates_checked: bool,
    pub mouse_enabled: bool,
    pub updates_last_checked: Option<Instant>,
    pub update_check_error: Option<String>,
    pub auto_check_updates: bool,
    pending_auto_update_check: bool,
    last_update_check_attempt: Option<Instant>,
    update_check_auto: bool,
    apply_can_undo: bool,
    pub agents_selected: usize,
    pub agents_show_undetected: bool,
    pub doctor_selected: usize,
    pub discover: DiscoverState,
    pub instant_apply: bool,
    pub should_quit: bool,
    /// Set by the event loop after each draw: true when the last frame was
    /// below the minimum size and only the "too small" notice was shown.
    pub terminal_too_small: bool,
    commands: VecDeque<Command>,
    next_id: u64,
    refresh_request: Option<u64>,
    apply_request: Option<u64>,
    updates_request: Option<u64>,
    preview_updates_request: Option<u64>,
    preview_recipe_request: Option<u64>,
    apply_updates_request: Option<u64>,
    init_preview_request: Option<u64>,
    init_request: Option<u64>,
    import_preview_request: Option<u64>,
    import_apply_request: Option<u64>,
    doctor_fix_request: Option<u64>,
    override_request: Option<u64>,
}

impl App {
    pub fn new(
        paths: AppPaths,
        workspace_root: Option<PathBuf>,
        initial_scope: Option<LedgerScope>,
    ) -> Self {
        let cwd = workspace_root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        Self::with_cwd(paths, cwd, workspace_root, initial_scope)
    }

    pub fn with_cwd(
        paths: AppPaths,
        cwd: PathBuf,
        workspace_root: Option<PathBuf>,
        initial_scope: Option<LedgerScope>,
    ) -> Self {
        let config = GlobalConfig::load(&paths).unwrap_or_default();
        let scope = match initial_scope {
            Some(LedgerScope::Project) if workspace_root.is_some() => LedgerScope::Project,
            Some(LedgerScope::Global) => LedgerScope::Global,
            _ => {
                if workspace_root.is_some() {
                    LedgerScope::Project
                } else {
                    LedgerScope::Global
                }
            }
        };
        let mut app = Self {
            paths,
            cwd,
            workspace_root,
            scope,
            tab: Tab::Matrix,
            tick: 0,
            status: None,
            all_agents: Vec::new(),
            plan: SyncPlan::default(),
            plan_error: None,
            details: BTreeMap::new(),
            mcp_details: BTreeMap::new(),
            hook_details: BTreeMap::new(),
            subagent_details: BTreeMap::new(),
            last_recipe_outputs: BTreeMap::new(),
            detail_error: None,
            doctor: None,
            doctor_error: None,
            refreshing: false,
            applying: false,
            checking_updates: false,
            updating: false,
            initializing: false,
            fixing_doctor: false,
            toast: None,
            modal: None,
            help_scroll: 0,
            help_max_scroll: Cell::new(None),
            help_page_height: Cell::new(10),
            diff_modal: DiffModal::default(),
            source_picker: None,
            subagent_picker: None,
            source_kind_choice: None,
            pending_replace: None,
            pending_replace_subagent: None,
            pending_install: None,
            pending_update_review: None,
            pending_recipe_action: None,
            confirmed_recipe_installs: BTreeSet::new(),
            confirmed_recipe_uninstalls: BTreeSet::new(),
            mcp_add: None,
            hook_add: None,
            init_preview: None,
            init_preview_error: None,
            import_preview: None,
            import_preview_error: None,
            import_selected: BTreeSet::new(),
            import_cursor: 0,
            filter: String::new(),
            filter_cursor: 0,
            filter_editing: false,
            selected_skill: 0,
            selected_agent: 0,
            selected_mcp: 0,
            selected_mcp_agent: 0,
            selected_hook: 0,
            selected_hook_agent: 0,
            selected_subagent: 0,
            selected_subagent_agent: 0,
            selected_recipe: 0,
            selected_recipe_agent: 0,
            local_recipe_ids: HashSet::new(),
            preview_visible: config.tui.preview_pane,
            preview_scroll: 0,
            preview_max_scroll: Cell::new(0),
            hit_map: std::cell::RefCell::new(crate::ui::HitMap::default()),
            ascii_glyphs: config.tui.ascii_glyphs,
            monochrome: config.tui.monochrome,
            undo_stack: Vec::new(),
            pending_add_undo: None,
            update_available: HashSet::new(),
            update_available_subagents: HashSet::new(),
            updates_checked: false,
            mouse_enabled: config.tui.mouse,
            updates_last_checked: None,
            update_check_error: None,
            auto_check_updates: config.tui.auto_check_updates,
            pending_auto_update_check: config.tui.auto_check_updates,
            last_update_check_attempt: None,
            update_check_auto: false,
            apply_can_undo: false,
            agents_selected: 0,
            agents_show_undetected: true,
            doctor_selected: 0,
            discover: DiscoverState::default(),
            instant_apply: config.tui.instant_apply,
            should_quit: false,
            terminal_too_small: false,
            commands: VecDeque::new(),
            next_id: 1,
            refresh_request: None,
            apply_request: None,
            updates_request: None,
            preview_updates_request: None,
            preview_recipe_request: None,
            apply_updates_request: None,
            init_preview_request: None,
            init_request: None,
            import_preview_request: None,
            import_apply_request: None,
            doctor_fix_request: None,
            override_request: None,
        };
        app.refresh_discover_presets();
        app.request_refresh();
        app
    }

    fn refresh_discover_presets(&mut self) {
        if let Ok(config) = GlobalConfig::load(&self.paths) {
            self.discover.public_index_configured = config.registries.enable_public;
            self.discover.public_index_enabled =
                skm_core::registry::public_index_effective(&config.registries);
            self.discover.team_catalogs = config
                .registries
                .sources
                .iter()
                .filter(|source| {
                    source.enabled
                        && skm_core::registry::classify_provider_kind(source)
                            == skm_core::registry::RegistryProviderKind::Static
                })
                .map(|source| source.id.clone())
                .collect();
        }
        let mut preset_ids = std::collections::BTreeSet::new();
        if let Some(ws) = &self.workspace_root {
            if let Ok(manifest) = skm_core::manifest::Manifest::load(&ws.join("skm.toml")) {
                preset_ids.extend(manifest.presets.into_keys());
            }
            if let Ok(manifest) = skm_core::manifest::Manifest::load(&ws.join("skm.local.toml")) {
                preset_ids.extend(manifest.presets.into_keys());
            }
        }
        if let Ok(manifest) = skm_core::manifest::Manifest::load(&self.paths.global_manifest_file())
        {
            preset_ids.extend(manifest.presets.into_keys());
        }
        if let Ok(manifest) =
            skm_core::manifest::Manifest::load(&self.paths.global_local_manifest_file())
        {
            preset_ids.extend(manifest.presets.into_keys());
        }
        self.discover.presets = preset_ids.into_iter().collect();
    }

    pub fn take_commands(&mut self) -> Vec<Command> {
        self.commands.drain(..).collect()
    }

    pub fn prepend_commands(&mut self, mut cmds: Vec<Command>) {
        while let Some(cmd) = cmds.pop() {
            self.commands.push_front(cmd);
        }
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn toast_info(&mut self, message: impl Into<String>) {
        self.toast = Some(Toast {
            message: message.into(),
            is_error: false,
        });
    }

    pub fn toast_error(&mut self, message: impl Into<String>) {
        self.toast = Some(Toast {
            message: message.into(),
            is_error: true,
        });
    }

    // ---------------------------------------------------------------------
    // Commands
    // ---------------------------------------------------------------------

    pub fn request_refresh(&mut self) {
        let id = self.next_id();
        self.refresh_request = Some(id);
        self.refreshing = true;
        self.commands.push_back(Command::Refresh {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
        });
    }

    fn request_apply(&mut self, resolutions: BTreeMap<ConflictKey, ConflictResolution>) {
        let id = self.next_id();
        self.apply_request = Some(id);
        self.applying = true;
        self.commands.push_back(Command::ApplyPlan {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            resolutions,
            approved_recipe_installs: std::mem::take(&mut self.confirmed_recipe_installs),
            approved_recipe_uninstalls: std::mem::take(&mut self.confirmed_recipe_uninstalls),
        });
    }

    fn request_check_updates(&mut self) {
        if self.updating {
            return;
        }
        if self.checking_updates {
            // An explicit U press during an automatic check should still surface its result.
            self.update_check_auto = false;
            return;
        }
        self.last_update_check_attempt = Some(Instant::now());
        self.update_check_auto = false;
        let id = self.next_id();
        self.updates_request = Some(id);
        self.checking_updates = true;
        self.commands.push_back(Command::CheckUpdates {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
        });
    }

    pub fn update_status_short(&self) -> Option<String> {
        if self.checking_updates {
            return None;
        }
        if self.update_check_error.is_some() {
            return Some("updates: check failed".to_string());
        }
        let checked = self.updates_last_checked?;
        let age = Instant::now().saturating_duration_since(checked);
        if age.as_secs() < 60 {
            Some("updates: just now".to_string())
        } else if age.as_secs() < 3600 {
            Some(format!("updates: {}m ago", age.as_secs() / 60))
        } else {
            Some(format!("updates: {}h ago", age.as_secs() / 3600))
        }
    }

    pub fn update_status_compact(&self) -> Option<String> {
        if self.checking_updates {
            return None;
        }
        if self.update_check_error.is_some() {
            return Some("upd!".to_string());
        }
        let checked = self.updates_last_checked?;
        let age = Instant::now().saturating_duration_since(checked);
        if age.as_secs() < 60 {
            Some("upd ok".to_string())
        } else if age.as_secs() < 3600 {
            Some(format!("upd {}m", age.as_secs() / 60))
        } else {
            Some(format!("upd {}h", age.as_secs() / 3600))
        }
    }

    fn request_automatic_update_check(&mut self) {
        if !self.auto_check_updates || self.checking_updates || self.updating {
            return;
        }
        self.last_update_check_attempt = Some(Instant::now());
        self.update_check_auto = true;
        let id = self.next_id();
        self.updates_request = Some(id);
        self.checking_updates = true;
        self.commands.push_back(Command::CheckUpdates {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
        });
    }

    fn request_preview_updates(&mut self) {
        if self.checking_updates || self.updating || self.applying {
            return;
        }
        let id = self.next_id();
        self.preview_updates_request = Some(id);
        self.checking_updates = true;
        self.toast_info("Loading update diff preview…");
        self.commands.push_back(Command::PreviewUpdates {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
        });
    }

    fn request_apply_updates_for_scope(&mut self, scope: LedgerScope) -> bool {
        if self.updating || self.applying {
            return false;
        }
        let id = self.next_id();
        self.apply_updates_request = Some(id);
        self.updating = true;
        self.commands.push_back(Command::ApplyUpdates {
            request_id: id,
            scope,
            workspace_root: self.workspace_root.clone(),
        });
        true
    }

    fn request_init_preview(&mut self) {
        if self.init_preview_request.is_some() {
            return;
        }
        let id = self.next_id();
        self.init_preview_request = Some(id);
        self.init_preview = None;
        self.init_preview_error = None;
        self.commands.push_back(Command::PreviewInitProject {
            request_id: id,
            dir: self.cwd.clone(),
        });
    }

    pub fn init_preview_loading(&self) -> bool {
        self.init_preview_request.is_some()
    }

    fn request_import_preview(&mut self) {
        if self.import_preview_request.is_some() {
            return;
        }
        let id = self.next_id();
        self.import_preview_request = Some(id);
        self.import_preview = None;
        self.import_preview_error = None;
        self.commands.push_back(Command::PreviewImport {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
        });
    }

    pub fn import_preview_loading(&self) -> bool {
        self.import_preview_request.is_some()
    }

    pub fn selected_import_count(&self) -> usize {
        self.import_item_keys()
            .iter()
            .filter(|k| self.import_selected.contains(*k))
            .count()
    }

    pub fn import_item_keys(&self) -> Vec<String> {
        let Some(preview) = &self.import_preview else {
            return Vec::new();
        };
        preview
            .skills
            .iter()
            .map(|s| format!("skill:{}", s.id))
            .chain(preview.mcp.iter().map(|m| format!("mcp:{}", m.id)))
            .chain(preview.hooks.iter().map(|h| format!("hook:{}", h.id)))
            .collect()
    }

    fn reset_import_selection(&mut self) {
        self.import_selected = self.import_item_keys().into_iter().collect();
        self.import_cursor = 0;
    }

    fn request_apply_import(&mut self) {
        if self.import_apply_request.is_some() {
            return;
        }
        let Some(preview) = self.import_preview.clone() else {
            return;
        };
        let mut filtered = preview;
        let selected = &self.import_selected;
        filtered
            .skills
            .retain(|s| selected.contains(&format!("skill:{}", s.id)));
        filtered
            .mcp
            .retain(|m| selected.contains(&format!("mcp:{}", m.id)));
        filtered
            .hooks
            .retain(|h| selected.contains(&format!("hook:{}", h.id)));
        if filtered.total_items() == 0 {
            self.toast_error("Select at least one item to import");
            return;
        }
        let id = self.next_id();
        self.import_apply_request = Some(id);
        self.commands.push_back(Command::ApplyImport {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            preview: Box::new(filtered),
        });
    }

    fn request_init_project(&mut self, selected_skills: Option<Vec<String>>) {
        if self.initializing {
            return;
        }
        let id = self.next_id();
        self.init_request = Some(id);
        self.initializing = true;
        self.commands.push_back(Command::InitProject {
            request_id: id,
            dir: self.cwd.clone(),
            selected_skills,
        });
    }

    fn handle_update_action(&mut self) {
        if self.updates_checked && !self.update_available.is_empty() {
            self.request_preview_updates();
        } else if self.updates_checked && !self.update_available_subagents.is_empty() {
            if self.request_apply_updates_for_scope(self.scope) {
                self.toast_info("Applying subagent updates…");
            }
        } else {
            self.request_check_updates();
        }
    }

    fn request_doctor_fix(&mut self) {
        if self.fixing_doctor {
            return;
        }
        if self
            .doctor
            .as_ref()
            .is_some_and(|report| !report.has_fixable_issues())
        {
            self.toast_info(
                "No auto-fixable diagnostics — follow the selected finding's next step.",
            );
            return;
        }
        let id = self.next_id();
        self.doctor_fix_request = Some(id);
        self.fixing_doctor = true;
        self.commands.push_back(Command::DoctorFix {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
        });
    }

    fn request_override(&mut self, agent_id: String, action: OverrideAction) {
        let id = self.next_id();
        self.override_request = Some(id);
        self.commands.push_back(Command::SetAgentOverride {
            request_id: id,
            agent_id,
            action,
        });
    }

    fn request_open_toml(&mut self, agent_id: String) {
        let id = self.next_id();
        self.commands.push_back(Command::OpenAgentToml {
            request_id: id,
            agent_id,
        });
    }

    fn request_open_skill(&mut self, skill_id: String) {
        let id = self.next_id();
        self.commands.push_back(Command::OpenSkillFile {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            skill_id,
        });
    }

    fn request_search(&mut self) {
        let query = self.discover.query.clone();
        if query.trim().is_empty() {
            return;
        }
        let id = self.next_id();
        self.discover.search_request = Some(id);
        self.discover.search_loading = true;
        self.discover.last_sent_query = query.clone();
        self.discover.last_edit = None;
        self.discover.preview = None;
        self.discover.preview_error = None;
        self.discover.preview_loading = false;
        self.discover.preview_request = None;
        self.discover.preview_last_move = None;
        self.commands.push_back(Command::SearchRegistries {
            request_id: id,
            query,
        });
    }

    fn request_discover_preview(&mut self) {
        self.discover.preview_last_move = None;
        if !self.preview_visible || self.discover.results.is_empty() {
            self.discover.preview = None;
            self.discover.preview_error = None;
            self.discover.preview_loading = false;
            self.discover.preview_request = None;
            return;
        }
        let idx = self
            .discover
            .selected_result
            .min(self.discover.results.len() - 1);
        let hit = self.discover.results[idx].clone();
        let id = self.next_id();
        self.discover.preview_request = Some(id);
        self.discover.preview_loading = true;
        self.discover.preview = None;
        self.discover.preview_error = None;
        self.commands.push_back(Command::PreviewRegistrySkill {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            provider_id: hit.provider_id,
            entry: hit.entry,
        });
    }

    fn schedule_discover_preview(&mut self) {
        self.discover.preview = None;
        self.discover.preview_error = None;
        self.discover.preview_loading = false;
        self.discover.preview_request = None;
        self.discover.preview_last_move = Some(Instant::now());
    }

    fn invalidate_discover_query_change(&mut self) {
        self.discover.search_request = None;
        self.discover.search_loading = false;
        self.discover.results.clear();
        self.discover.search_error = None;
        self.discover.selected_result = 0;
        self.discover.preview = None;
        self.discover.preview_error = None;
        self.discover.preview_loading = false;
        self.discover.preview_request = None;
        self.discover.preview_last_move = None;
    }

    fn capture_add_undo(&mut self) {
        let Some(path) = self.base_manifest_path() else {
            return;
        };
        self.pending_add_undo = Some(UndoEntry {
            scope: self.scope,
            previous: std::fs::read(&path).ok(),
            path,
            extra_paths: Vec::new(),
            from_add: true,
        });
    }

    fn request_discover_source(&mut self) {
        let source = self.discover.source_input.trim().to_string();
        self.request_discover_source_raw(source);
    }

    fn request_discover_source_raw(&mut self, source: String) {
        let source = source.trim().to_string();
        if source.is_empty() {
            self.toast_error("Enter a Git URL, owner/repo, or local path first");
            return;
        }
        let id = self.next_id();
        self.discover.discover_request = Some(id);
        if let Some(preset_source) = source.strip_prefix("preset:") {
            let preset_source = preset_source.trim().to_string();
            if preset_source.is_empty() {
                self.discover.source_loading = false;
                self.toast_error("Enter a Git URL or owner/repo after preset:");
                return;
            }
            self.discover.discover_request = None;
            self.discover.add_request = Some(id);
            self.discover.add_loading = true;
            self.discover.source_error = None;
            self.capture_add_undo();
            self.commands.push_back(Command::AddPreset {
                request_id: id,
                scope: self.scope,
                workspace_root: self.workspace_root.clone(),
                source: preset_source,
            });
            return;
        }
        self.discover.source_loading = true;
        self.discover.source_error = None;
        self.commands.push_back(Command::DiscoverSource {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            source,
            ref_name: None,
        });
    }

    fn request_add_source_skills(
        &mut self,
        source: String,
        ref_name: Option<String>,
        skills: Vec<skm_core::engine::SourceSkillCandidate>,
    ) {
        let id = self.next_id();
        self.discover.add_request = Some(id);
        self.discover.add_loading = true;
        self.capture_add_undo();
        self.commands.push_back(Command::AddSourceSkills {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            source,
            ref_name,
            skills,
        });
    }

    fn request_add_source_subagents(
        &mut self,
        source: String,
        ref_name: Option<String>,
        subagents: Vec<SourceSubagentCandidate>,
    ) {
        let id = self.next_id();
        self.discover.add_request = Some(id);
        self.discover.add_loading = true;
        self.capture_add_undo();
        self.commands.push_back(Command::AddSourceSubagents {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            source,
            ref_name,
            subagents,
        });
    }

    fn request_add_registry_skill(
        &mut self,
        provider_id: String,
        entry: skm_core::registry::RegistryEntry,
    ) {
        let id = self.next_id();
        self.discover.add_request = Some(id);
        self.discover.add_loading = true;
        self.capture_add_undo();
        self.commands.push_back(Command::AddRegistrySkill {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            provider_id,
            entry,
        });
    }

    // ---------------------------------------------------------------------
    // Worker events
    // ---------------------------------------------------------------------

    pub fn apply_refresh(&mut self, payload: RefreshPayload) {
        if self.scope != payload.scope {
            self.confirmed_recipe_installs.clear();
            self.confirmed_recipe_uninstalls.clear();
            self.details.clear();
            self.mcp_details.clear();
            self.hook_details.clear();
            self.subagent_details.clear();
            self.last_recipe_outputs.clear();
        }
        self.scope = payload.scope;
        self.refresh_local_recipe_ids();
        self.status = Some(payload.status);
        self.all_agents = payload.all_agents;
        self.refresh_discover_presets();
        let previously_selected = self.plan.ops.get(self.diff_modal.selected_op).cloned();
        self.plan = payload.plan;
        self.reconcile_diff_modal(previously_selected.as_ref());
        self.plan_error = payload.plan_error;
        self.detail_error = payload.detail_error;
        self.mcp_details = payload.mcp_details;
        self.hook_details = payload.hook_details;
        self.subagent_details = payload.subagent_details;

        // Retain only active skills from the payload and ghost rows still staged for removal
        let ghost_ids: HashSet<&str> = self
            .plan
            .ops
            .iter()
            .filter_map(|op| match op {
                SyncOp::Remove {
                    artifact_id,
                    target,
                    ..
                } if !target_is_subagent_target(artifact_id, target) => Some(artifact_id.as_str()),
                _ => None,
            })
            .collect();
        self.details
            .retain(|id, _| payload.details.contains_key(id) || ghost_ids.contains(id.as_str()));
        for (id, detail) in payload.details {
            self.details.insert(id, detail);
        }
        match payload.doctor {
            Ok(report) => {
                self.doctor = Some(report);
                self.doctor_error = None;
            }
            Err(e) => {
                self.doctor = None;
                self.doctor_error = Some(e);
            }
        }
        self.clamp_selection();
    }

    pub fn handle_event(&mut self, event: Event) {
        match event {
            Event::Refreshed { request_id, result } => {
                if self.refresh_request != Some(request_id) {
                    return;
                }
                self.refreshing = false;
                match result {
                    Ok(payload) => self.apply_refresh(payload),
                    Err(e) => self.toast_error(format!("Refresh failed: {e}")),
                }
                if self.pending_auto_update_check {
                    self.pending_auto_update_check = false;
                    self.request_automatic_update_check();
                }
            }
            Event::PlanApplied { request_id, result } => {
                if self.apply_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.applying = false;
                match result {
                    Ok(outcome) => self.finish_apply(outcome),
                    Err(e) => {
                        self.apply_can_undo = false;
                        self.toast_error(format!("Apply failed: {e}"));
                        self.request_refresh();
                    }
                }
            }
            Event::UpdatesChecked { request_id, result } => {
                if self.updates_request != Some(request_id) {
                    return;
                }
                self.checking_updates = false;
                let was_auto = self.update_check_auto;
                self.update_check_auto = false;
                self.updates_last_checked = Some(Instant::now());
                match result {
                    Ok(items) => {
                        self.update_check_error = None;
                        let mut available: HashSet<String> = HashSet::new();
                        let mut available_subagents: HashSet<String> = HashSet::new();
                        let mut preset_updates: HashSet<String> = HashSet::new();
                        for item in items.iter().filter(|i| i.has_update) {
                            if let Some(preset_id) = item.skill_id.strip_prefix("preset:") {
                                preset_updates.insert(preset_id.to_string());
                            } else if item.kind == ArtifactKind::Subagent {
                                available_subagents.insert(item.skill_id.clone());
                            } else {
                                available.insert(item.skill_id.clone());
                            }
                        }
                        if !preset_updates.is_empty() {
                            for (skill_id, detail) in &self.details {
                                if detail
                                    .from_preset
                                    .as_ref()
                                    .is_some_and(|p| preset_updates.contains(p))
                                {
                                    available.insert(skill_id.clone());
                                }
                            }
                            for (subagent_id, detail) in &self.subagent_details {
                                if detail
                                    .from_preset
                                    .as_ref()
                                    .is_some_and(|p| preset_updates.contains(p))
                                {
                                    available_subagents.insert(subagent_id.clone());
                                }
                            }
                        }
                        self.update_available = available;
                        self.update_available_subagents = available_subagents;
                        self.updates_checked = true;
                        let count =
                            self.update_available.len() + self.update_available_subagents.len();
                        if !was_auto {
                            if count == 0 {
                                self.toast_info(
                                    "All Git-sourced skills and subagents are up to date",
                                );
                            } else if self.update_available.is_empty() {
                                self.toast_info(format!(
                                    "{count} subagent(s) have upstream updates — press U again to apply"
                                ));
                            } else if !self.update_available_subagents.is_empty() {
                                self.toast_info(format!(
                                    "{} skill update(s) and {} subagent update(s) available — press U again to review & apply",
                                    self.update_available.len(),
                                    self.update_available_subagents.len()
                                ));
                            } else {
                                self.toast_info(format!(
                                    "{count} item(s) have upstream updates — press U again to review & apply"
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        self.update_check_error = Some(e.clone());
                        if !was_auto {
                            self.toast_error(format!("Update check failed: {e}"));
                        }
                    }
                }
            }
            Event::UpdatesPreviewed {
                request_id,
                scope,
                result,
            } => {
                if self
                    .preview_updates_request
                    .is_some_and(|id| id != request_id)
                {
                    return;
                }
                self.checking_updates = false;
                match result {
                    Ok(diffs) if diffs.is_empty() => {
                        let had_subagents = !self.update_available_subagents.is_empty();
                        self.update_available.clear();
                        self.updates_checked = true;
                        self.updates_last_checked = Some(Instant::now());
                        self.update_check_error = None;
                        if had_subagents {
                            if self.request_apply_updates_for_scope(scope) {
                                self.toast_info("Applying subagent updates…");
                            }
                        } else {
                            self.update_available_subagents.clear();
                            self.toast_info("All Git-sourced skills are already up to date");
                        }
                    }
                    Ok(diffs) => {
                        let mut subagent_updates: Vec<String> =
                            self.update_available_subagents.iter().cloned().collect();
                        subagent_updates.sort();
                        self.pending_update_review = Some(PendingUpdateReview {
                            scope,
                            diffs,
                            subagent_updates,
                            scroll: 0,
                            max_scroll: Cell::new(None),
                            page_height: Cell::new(10),
                        });
                        self.modal = Some(ModalState::UpdateReview);
                    }
                    Err(e) => self.toast_error(format!("Update preview failed: {e}")),
                }
            }
            Event::RecipeActionPreviewed {
                request_id,
                manifest_path,
                hook_id,
                remove_via_disable,
                use_recipes_section,
                result,
            } => {
                if self
                    .preview_recipe_request
                    .is_some_and(|id| id != request_id)
                {
                    return;
                }
                if self.modal.is_some() {
                    return;
                }
                match result {
                    Ok(preview) => {
                        self.pending_recipe_action = Some(PendingRecipeAction {
                            scope: preview.scope,
                            manifest_path,
                            hook_id,
                            recipe_id: preview.recipe_id,
                            display_name: preview.display_name,
                            binary: preview.binary,
                            action: preview.action,
                            steps: preview.steps,
                            touches: preview.touches,
                            category: preview.category,
                            provides: preview.provides,
                            dry_run_output: preview.dry_run_output,
                            is_instant: self.instant_apply,
                            remove_via_disable,
                            use_recipes_section,
                            scroll: 0,
                            max_scroll: Cell::new(None),
                            page_height: Cell::new(10),
                        });
                        self.modal = Some(ModalState::RecipeConfirm);
                    }
                    Err(e) => self.toast_error(format!("Recipe preview failed: {e}")),
                }
            }
            Event::UpdatesApplied { request_id, result } => {
                if self
                    .apply_updates_request
                    .is_some_and(|id| id != request_id)
                {
                    return;
                }
                self.updating = false;
                match result {
                    Ok(outcome) => {
                        let applied = outcome.report.applied_ops;
                        let skipped = outcome.report.skipped_conflicts;
                        let had_subagent_updates = !self.update_available_subagents.is_empty();
                        self.apply_refresh(outcome.refresh);
                        self.update_available.clear();
                        self.update_available_subagents.clear();
                        self.updates_checked = true;
                        self.updates_last_checked = Some(Instant::now());
                        self.update_check_error = None;
                        if skipped > 0 {
                            self.toast_error(format!(
                                "Updated ({applied} op(s)); {skipped} conflict(s) need review"
                            ));
                            if self.modal.is_none() {
                                self.open_diff_modal();
                            }
                        } else if had_subagent_updates {
                            self.toast_info(format!("Updated ({applied} op(s) applied)"));
                        } else {
                            self.toast_info(format!("Updated skills ({applied} op(s) applied)"));
                        }
                    }
                    Err(e) => {
                        self.toast_error(format!("Update failed: {e}"));
                        self.request_refresh();
                    }
                }
            }
            Event::InitProjectPreviewed { request_id, result } => {
                if self.init_preview_request != Some(request_id) {
                    return;
                }
                self.init_preview_request = None;
                match result {
                    Ok(preview) => {
                        self.init_preview = Some(preview);
                        self.init_preview_error = None;
                    }
                    Err(err) => {
                        self.init_preview = None;
                        self.init_preview_error = Some(err);
                    }
                }
            }
            Event::ImportPreviewed { request_id, result } => {
                if self.import_preview_request != Some(request_id) {
                    return;
                }
                self.import_preview_request = None;
                match result {
                    Ok(preview) => {
                        self.import_preview = Some(preview);
                        self.import_preview_error = None;
                        self.reset_import_selection();
                    }
                    Err(err) => {
                        self.import_preview = None;
                        self.import_preview_error = Some(err);
                    }
                }
            }
            Event::ImportApplied { request_id, result } => {
                if self.import_apply_request != Some(request_id) {
                    return;
                }
                self.import_apply_request = None;
                match result {
                    Ok(outcome) => {
                        self.import_selected.clear();
                        self.import_cursor = 0;
                        let report = outcome.report;
                        let conflicts = outcome.skipped_conflicts;
                        let sync_error = outcome.sync_error;
                        self.apply_refresh(outcome.refresh);
                        if report.total() == 0 {
                            self.toast_info("Nothing to import");
                        } else if let Some(err) = sync_error {
                            self.toast_error(format!(
                                "Imported {} item(s) into skm.toml, but sync failed: {err}",
                                report.total()
                            ));
                        } else if conflicts > 0 {
                            self.toast_error(format!(
                                "Imported {} item(s); {conflicts} conflict(s) need review",
                                report.total()
                            ));
                            if self.modal.is_none() {
                                self.open_diff_modal();
                            }
                        } else {
                            self.toast_info(format!(
                                "Imported {} skill(s), {} MCP server(s), {} hook(s)",
                                report.skills.len(),
                                report.mcp.len(),
                                report.hooks.len()
                            ));
                        }
                    }
                    Err(failure) => {
                        if let Some(refresh) = failure.refresh {
                            self.apply_refresh(*refresh);
                        }
                        self.toast_error(format!("Import failed: {}", failure.message));
                    }
                }
            }
            Event::ProjectInitialized { request_id, result } => {
                if self.init_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.initializing = false;
                match result {
                    Ok(outcome) => {
                        self.init_preview = None;
                        self.init_preview_error = None;
                        self.workspace_root = Some(outcome.workspace_root);
                        self.confirmed_recipe_installs.clear();
                        self.confirmed_recipe_uninstalls.clear();
                        self.apply_refresh(outcome.refresh);
                        self.tab = Tab::Matrix;
                        if outcome.adopted.is_empty() {
                            self.toast_info("Initialized project skm.toml");
                        } else {
                            self.toast_info(format!(
                                "Initialized project & adopted {} skill(s): {}",
                                outcome.adopted.len(),
                                outcome.adopted.join(", ")
                            ));
                        }
                    }
                    Err(e) => self.toast_error(format!("Project init failed: {e}")),
                }
            }
            Event::DoctorFixed { request_id, result } => {
                if self.doctor_fix_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.fixing_doctor = false;
                match result {
                    Ok(outcome) => self.finish_doctor_fix(outcome),
                    Err(e) => {
                        self.toast_error(format!("Doctor fix failed: {e}"));
                        self.request_refresh();
                    }
                }
            }
            Event::AgentOverrideSet { result, .. } => match result {
                Ok(()) => {
                    self.toast_info("Agent override updated");
                    self.request_refresh();
                }
                Err(e) => self.toast_error(format!("Agent override failed: {e}")),
            },
            Event::AgentTomlOpened { result, .. } => match result {
                Ok(path) => self.toast_info(format!("Opened {}", path.display())),
                Err(e) => self.toast_error(e),
            },
            Event::SkillFileOpened { result, .. } => match result {
                Ok(path) => self.toast_info(format!("Opened {}", path.display())),
                Err(e) => self.toast_error(e),
            },
            Event::PublicIndexSet {
                request_id,
                enabled,
                result,
            } => {
                if self.discover.public_index_request != Some(request_id) {
                    return;
                }
                match result {
                    Ok(effective) => {
                        self.discover.public_index_configured = enabled;
                        self.discover.public_index_enabled = effective;
                        if enabled && !effective {
                            self.toast_error(
                                "Public index enabled, but no community source is enabled — run `skm registry enable community`".to_string(),
                            );
                        } else {
                            self.toast_info(format!(
                                "Public community index {}.",
                                if effective { "enabled" } else { "disabled" }
                            ));
                        }
                    }
                    Err(e) => {
                        self.toast_error(format!("Registry update failed: {e}"));
                        self.refresh_discover_presets();
                    }
                }
            }
            Event::RegistrySearched {
                request_id,
                query,
                result,
            } => {
                if self.discover.search_request != Some(request_id) {
                    return;
                }
                self.discover.search_loading = false;
                if query != self.discover.query {
                    return;
                }
                match result {
                    Ok(hits) => {
                        self.discover.results = hits;
                        self.discover.selected_result = 0;
                        self.discover.search_error = None;
                        self.request_discover_preview();
                    }
                    Err(e) => {
                        self.discover.results.clear();
                        self.discover.search_error = Some(e);
                        self.discover.preview = None;
                        self.discover.preview_error = None;
                        self.discover.preview_loading = false;
                        self.discover.preview_request = None;
                    }
                }
            }
            Event::RegistrySkillPreviewed { request_id, result } => {
                if self.discover.preview_request != Some(request_id) {
                    return;
                }
                self.discover.preview_loading = false;
                match result {
                    Ok(preview) => {
                        self.discover.preview = Some(preview);
                        self.discover.preview_error = None;
                    }
                    Err(e) => {
                        self.discover.preview = None;
                        self.discover.preview_error = Some(e);
                    }
                }
            }
            Event::SourceDiscovered {
                request_id,
                source,
                result,
            } => {
                if self.discover.discover_request != Some(request_id) {
                    return;
                }
                self.discover.source_loading = false;
                match result {
                    Ok(discovered) => {
                        self.discover.source_error = discovered.warning.clone();
                        if let Some(warning) = &discovered.warning {
                            self.toast_error(format!("Discover warning: {warning}"));
                        }
                        let has_skills = !discovered.skills.is_empty();
                        let has_subagents = !discovered.subagents.is_empty();
                        if !has_skills && !has_subagents {
                            self.toast_error(format!("No skills or subagents found in {source}"));
                        } else if has_skills && has_subagents {
                            self.source_kind_choice = Some(SourceKindChoice {
                                source,
                                ref_name: None,
                                skills: discovered.skills,
                                subagents: discovered.subagents,
                                selected: 0,
                            });
                            self.modal = Some(ModalState::SourceKindPicker);
                        } else if has_subagents {
                            if discovered.subagents.len() == 1 {
                                let candidate = discovered.subagents[0].clone();
                                self.toast_info(format!("Adding subagent '{}'", candidate.id));
                                self.request_add_source_subagents(source, None, vec![candidate]);
                            } else {
                                let chosen: BTreeSet<usize> =
                                    (0..discovered.subagents.len()).collect();
                                self.subagent_picker = Some(SubagentPicker {
                                    source,
                                    ref_name: None,
                                    candidates: discovered.subagents,
                                    selected: 0,
                                    chosen,
                                });
                                self.modal = Some(ModalState::SubagentPicker);
                            }
                        } else if discovered.skills.len() == 1 {
                            let candidate = discovered.skills[0].clone();
                            self.toast_info(format!("Adding skill '{}'", candidate.name));
                            self.request_add_source_skills(source, None, vec![candidate]);
                        } else {
                            let chosen: BTreeSet<usize> = (0..discovered.skills.len()).collect();
                            self.source_picker = Some(SourcePicker {
                                source,
                                candidates: discovered.skills,
                                selected: 0,
                                chosen,
                            });
                            self.modal = Some(ModalState::SourcePicker);
                        }
                    }
                    Err(e) => {
                        self.discover.source_error = Some(e.clone());
                        self.toast_error(format!("Discover failed: {e}"));
                    }
                }
            }
            Event::SourceSkillsAdded { request_id, result } => {
                if self.discover.add_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.discover.add_loading = false;
                match result {
                    Ok(outcome) => {
                        self.source_picker = None;
                        if self.modal == Some(ModalState::SourcePicker) {
                            self.modal = None;
                        }
                        self.finish_add(outcome, "Added");
                    }
                    Err(e) => self.handle_add_error(e),
                }
            }
            Event::SourceSubagentsAdded { request_id, result } => {
                if self.discover.add_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.discover.add_loading = false;
                match result {
                    Ok(outcome) => {
                        self.subagent_picker = None;
                        self.source_kind_choice = None;
                        if matches!(
                            self.modal,
                            Some(ModalState::SubagentPicker | ModalState::SourceKindPicker)
                        ) {
                            self.modal = None;
                        }
                        self.finish_subagent_add(outcome, "Added");
                    }
                    Err(e) => self.handle_add_error(e),
                }
            }
            Event::SubagentsReplaced { request_id, result } => {
                if self.discover.add_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.discover.add_loading = false;
                match result {
                    Ok(outcome) => self.finish_subagent_add(outcome, "Replaced"),
                    Err(e) => self.handle_add_error(e),
                }
            }
            Event::RegistrySkillAdded { request_id, result } => {
                if self.discover.add_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.discover.add_loading = false;
                match result {
                    Ok(outcome) => self.finish_add(outcome, "Added"),
                    Err(e) => self.handle_add_error(e),
                }
            }
            Event::SkillsReplaced { request_id, result } => {
                if self.discover.add_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.discover.add_loading = false;
                match result {
                    Ok(outcome) => self.finish_add(outcome, "Replaced"),
                    Err(e) => self.handle_add_error(e),
                }
            }
            Event::PresetAdded { request_id, result } => {
                if self.discover.add_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.discover.add_loading = false;
                match result {
                    Ok(outcome) => {
                        let preset_id = outcome.preset_id.clone();
                        let applied = outcome.report.applied_ops;
                        let skipped = outcome.report.skipped_conflicts;
                        self.apply_refresh(outcome.refresh);
                        if let Some(undo) = self.pending_add_undo.take() {
                            self.undo_stack.push(undo);
                        }
                        self.update_available.clear();
                        self.update_available_subagents.clear();
                        self.discover.query.clear();
                        self.discover.query_cursor = 0;
                        self.discover.source_input.clear();
                        self.discover.source_cursor = 0;
                        self.discover.results.clear();
                        self.discover.preview = None;
                        self.discover.preview_error = None;
                        self.discover.preview_loading = false;
                        self.discover.preview_request = None;
                        self.tab = Tab::Matrix;
                        if skipped > 0 {
                            self.toast_error(format!(
                                "Added preset '{preset_id}' ({applied} op(s)); {skipped} conflict(s) need review"
                            ));
                            if self.modal.is_none() {
                                self.open_diff_modal();
                            }
                        } else {
                            self.toast_info(format!(
                                "Added preset '{preset_id}' ({applied} op(s) applied)"
                            ));
                        }
                    }
                    Err(e) => self.handle_add_error(e),
                }
            }
        }
    }

    fn finish_apply(&mut self, outcome: ApplyOutcome) {
        let applied_ops = outcome.report.applied_ops;
        let skipped = outcome.report.skipped_conflicts;
        let apply_can_undo = std::mem::take(&mut self.apply_can_undo);
        let applied_summary = summarize_applied_ops(&outcome.report.plan)
            .unwrap_or_else(|| format!("Applied {applied_ops} operation(s)"));
        let has_scope_undo = self.undo_stack.iter().any(|e| e.scope == self.scope);
        let undo_hint = if self.instant_apply && applied_ops > 0 && apply_can_undo && has_scope_undo
        {
            " · u to undo"
        } else {
            ""
        };
        let mut recipe_warning: Option<String> = None;
        let mut recipe_summary: Option<String> = None;
        // Outputs from this apply replace any earlier run's output for the same hook; several
        // per-agent runs of one hook within this apply are concatenated.
        let mut fresh_outputs: BTreeMap<String, String> = BTreeMap::new();
        for rec in &outcome.report.recipe_outputs {
            let clean_out = skm_core::registry::sanitize_terminal_multiline(&rec.output);
            let header = if rec.agent_ids.is_empty() {
                clean_out.clone()
            } else {
                format!("[{}]\n{clean_out}", rec.agent_ids.join(","))
            };
            fresh_outputs
                .entry(rec.hook_id.clone())
                .and_modify(|existing| {
                    existing.push('\n');
                    existing.push_str(&header);
                })
                .or_insert(header);
            let first_line = clean_out
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_string);
            if recipe_summary.is_none()
                && let Some(line) = &first_line
            {
                recipe_summary = Some(format!("{}: {line}", rec.hook_id));
            }
            let lower = clean_out.to_ascii_lowercase();
            if recipe_warning.is_none()
                && [
                    "not found",
                    "warning",
                    "warn:",
                    "skipped",
                    "no hook",
                    "failed",
                ]
                .iter()
                .any(|w| lower.contains(w))
            {
                let first = first_line.unwrap_or(clean_out);
                recipe_warning = Some(format!("{}: {first}", rec.hook_id));
            }
        }
        self.apply_refresh(outcome.refresh);
        // Insert after the refresh so a scope change clears the other scope's output first.
        self.last_recipe_outputs.extend(fresh_outputs);
        let scope = self.scope;
        if !self.instant_apply {
            self.undo_stack.retain(|e| e.scope != scope);
        }
        self.update_available.clear();
        self.update_available_subagents.clear();
        if skipped > 0 {
            self.toast_error(format!(
                "{applied_summary}; {skipped} conflict(s) need review"
            ));
            if self.modal.is_none() {
                self.open_diff_modal();
            }
        } else if let Some(warn) = recipe_warning {
            self.toast_error(format!(
                "{applied_summary} — recipe note: {warn}{undo_hint}"
            ));
        } else if let Some(summary) = recipe_summary {
            self.toast_info(format!("{applied_summary} — {summary}{undo_hint}"));
        } else {
            self.toast_info(format!("{applied_summary}{undo_hint}"));
        }
    }

    fn finish_doctor_fix(&mut self, outcome: DoctorFixOutcome) {
        let fixed = outcome
            .report
            .diagnostics
            .iter()
            .filter(|d| d.fixed)
            .count();
        self.apply_refresh(outcome.refresh);
        self.toast_info(format!("Doctor repaired {fixed} diagnostic(s)"));
    }

    fn handle_add_error(&mut self, err: crate::worker::AddError) {
        match err {
            crate::worker::AddError::Conflict { conflicts, plan } => {
                self.source_picker = None;
                self.subagent_picker = None;
                self.source_kind_choice = None;
                self.pending_replace = Some(PendingReplace { conflicts, plan });
                self.modal = Some(ModalState::ReplaceConfirm);
            }
            crate::worker::AddError::SubagentConflict { conflicts, plan } => {
                self.source_picker = None;
                self.subagent_picker = None;
                self.source_kind_choice = None;
                self.pending_replace_subagent = Some(PendingReplaceSubagent { conflicts, plan });
                self.modal = Some(ModalState::ReplaceConfirm);
            }
            crate::worker::AddError::ConfirmInstall {
                scope,
                from_registry,
                previews,
                plan,
            } => {
                self.source_picker = None;
                self.pending_install = Some(PendingInstall {
                    scope,
                    action: PendingInstallAction::Skill {
                        from_registry,
                        plan,
                    },
                    previews,
                    preset_preview: None,
                    scroll: 0,
                    max_scroll: Cell::new(None),
                    page_height: Cell::new(10),
                });
                self.modal = Some(ModalState::InstallConfirm);
            }
            crate::worker::AddError::ConfirmPreset { scope, plan } => {
                let preview = plan.preview().clone();
                self.source_picker = None;
                self.pending_install = Some(PendingInstall {
                    scope,
                    action: PendingInstallAction::Preset { plan },
                    previews: preview.skills.clone(),
                    preset_preview: Some(preview),
                    scroll: 0,
                    max_scroll: Cell::new(None),
                    page_height: Cell::new(10),
                });
                self.modal = Some(ModalState::InstallConfirm);
            }
            crate::worker::AddError::Failed(e) => {
                self.pending_add_undo = None;
                self.toast_error(format!("Add failed: {e}"));
                self.request_refresh();
            }
        }
    }

    fn confirm_pending_install(&mut self) {
        self.modal = None;
        let Some(pending) = self.pending_install.take() else {
            return;
        };
        let id = self.next_id();
        self.discover.add_request = Some(id);
        self.discover.add_loading = true;
        match pending.action {
            PendingInstallAction::Skill {
                from_registry,
                plan,
            } => self.commands.push_back(Command::ConfirmInstallSkills {
                request_id: id,
                scope: pending.scope,
                from_registry,
                workspace_root: self.workspace_root.clone(),
                plan,
            }),
            PendingInstallAction::Preset { plan } => {
                self.commands.push_back(Command::ConfirmAddPreset {
                    request_id: id,
                    scope: pending.scope,
                    workspace_root: self.workspace_root.clone(),
                    plan,
                });
            }
        }
    }

    fn cancel_pending_install(&mut self) {
        self.modal = None;
        if self.pending_install.take().is_some() {
            self.pending_add_undo = None;
            self.toast_info("Install cancelled");
        }
    }

    fn confirm_pending_replace(&mut self) {
        self.modal = None;
        let id = self.next_id();
        if let Some(pending) = self.pending_replace.take() {
            self.discover.add_request = Some(id);
            self.discover.add_loading = true;
            self.commands.push_back(Command::ReplaceSkills {
                request_id: id,
                scope: self.scope,
                workspace_root: self.workspace_root.clone(),
                plan: pending.plan,
            });
        } else if let Some(pending) = self.pending_replace_subagent.take() {
            self.discover.add_request = Some(id);
            self.discover.add_loading = true;
            self.commands.push_back(Command::ReplaceSubagents {
                request_id: id,
                scope: self.scope,
                workspace_root: self.workspace_root.clone(),
                plan: pending.plan,
            });
        }
    }

    fn cancel_pending_replace(&mut self) {
        self.modal = None;
        if self.pending_replace.take().is_some() || self.pending_replace_subagent.take().is_some() {
            self.pending_add_undo = None;
            self.toast_info("Add cancelled; existing entries kept");
        }
    }

    fn finish_add(&mut self, outcome: crate::worker::AddOutcome, verb: &str) {
        let added = outcome.added.clone();
        let skipped = outcome.report.skipped_conflicts;
        self.apply_refresh(outcome.refresh);
        if let Some(undo) = self.pending_add_undo.take() {
            self.undo_stack.push(undo);
        }
        self.update_available.clear();
        self.update_available_subagents.clear();
        self.discover.query.clear();
        self.discover.query_cursor = 0;
        self.discover.source_input.clear();
        self.discover.source_cursor = 0;
        self.discover.results.clear();
        self.discover.preview = None;
        self.discover.preview_error = None;
        self.discover.preview_loading = false;
        self.discover.preview_request = None;
        self.tab = Tab::Matrix;
        if skipped > 0 {
            self.toast_error(format!(
                "{verb} {} skill(s): {}; {skipped} conflict(s) need review",
                added.len(),
                added.join(", ")
            ));
            if self.modal.is_none() {
                self.open_diff_modal();
            }
        } else {
            self.toast_info(format!(
                "{verb} {} skill(s): {}",
                added.len(),
                added.join(", ")
            ));
        }
    }

    fn finish_subagent_add(&mut self, outcome: crate::worker::AddOutcome, verb: &str) {
        let added = outcome.added.clone();
        let skipped = outcome.report.skipped_conflicts;
        self.apply_refresh(outcome.refresh);
        if let Some(undo) = self.pending_add_undo.take() {
            self.undo_stack.push(undo);
        }
        self.update_available.clear();
        self.update_available_subagents.clear();
        self.discover.query.clear();
        self.discover.query_cursor = 0;
        self.discover.source_input.clear();
        self.discover.source_cursor = 0;
        self.discover.results.clear();
        self.discover.preview = None;
        self.discover.preview_error = None;
        self.discover.preview_loading = false;
        self.discover.preview_request = None;
        self.tab = Tab::Subagents;
        if skipped > 0 {
            self.toast_error(format!(
                "{verb} {} subagent(s): {}; {skipped} conflict(s) need review",
                added.len(),
                added.join(", ")
            ));
            if self.modal.is_none() {
                self.open_diff_modal();
            }
        } else {
            self.toast_info(format!(
                "{verb} {} subagent(s): {}",
                added.len(),
                added.join(", ")
            ));
        }
    }

    // ---------------------------------------------------------------------
    // Derived matrix/preview state
    // ---------------------------------------------------------------------

    pub fn visible_agents(&self) -> Vec<&ResolvedAgent> {
        self.status
            .as_ref()
            .map(|s| {
                s.agents
                    .iter()
                    .filter(|a| a.state.visible_in_matrix())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn agent_rows(&self) -> Vec<&ResolvedAgent> {
        if self.agents_show_undetected {
            self.all_agents.iter().collect()
        } else {
            self.all_agents
                .iter()
                .filter(|a| a.state.included_in_sync())
                .collect()
        }
    }

    pub fn matrix_skill_rows(&self) -> Vec<MatrixSkillRow> {
        let mut map: BTreeMap<String, MatrixSkillRow> = BTreeMap::new();
        let detail_for = |id: &str| self.details.get(id);
        if let Some(status) = &self.status {
            for row in &status.rows {
                let detail = detail_for(&row.skill_id);
                let badge = detail.map(|d| d.source_badge.clone()).unwrap_or_else(|| {
                    if row.from_preset.is_some() {
                        "preset".to_string()
                    } else {
                        "git".to_string()
                    }
                });
                map.insert(
                    row.skill_id.clone(),
                    MatrixSkillRow {
                        skill_id: row.skill_id.clone(),
                        badge,
                        locked_commit: detail
                            .and_then(|d| d.locked_commit.clone())
                            .or_else(|| row.locked_commit.clone()),
                        cells: row.cells.clone(),
                        is_removed: false,
                        update_available: self.update_available.contains(&row.skill_id),
                        from_preset: row.from_preset.clone(),
                        agent_selection: detail.map(|d| d.agent_selection.clone()),
                    },
                );
            }
        }
        // Ghost rows for skills staged for removal whose manifest entry is already gone
        for op in &self.plan.ops {
            if let SyncOp::Remove {
                artifact_id,
                target,
                ..
            } = op
                && !map.contains_key(artifact_id)
                && !target_is_subagent_target(artifact_id, target)
            {
                let detail = detail_for(artifact_id);
                let badge = detail
                    .map(|d| d.source_badge.clone())
                    .unwrap_or_else(|| "git".to_string());
                map.insert(
                    artifact_id.clone(),
                    MatrixSkillRow {
                        skill_id: artifact_id.clone(),
                        badge,
                        locked_commit: detail.and_then(|d| d.locked_commit.clone()),
                        cells: BTreeMap::new(),
                        is_removed: true,
                        update_available: self.update_available.contains(artifact_id),
                        from_preset: detail.and_then(|d| d.from_preset.clone()),
                        agent_selection: detail.map(|d| d.agent_selection.clone()),
                    },
                );
            }
        }
        map.into_values().collect()
    }

    pub fn filtered_skill_indices(&self) -> Vec<usize> {
        let rows = self.matrix_skill_rows();
        rows.iter()
            .enumerate()
            .filter(|(_, row)| fuzzy_match(&row.skill_id, &self.filter))
            .map(|(i, _)| i)
            .collect()
    }

    pub fn filtered_skill_rows(&self) -> Vec<MatrixSkillRow> {
        let rows = self.matrix_skill_rows();
        self.filtered_skill_indices()
            .into_iter()
            .filter_map(|i| rows.get(i).cloned())
            .collect()
    }

    pub fn selected_skill_row(&self) -> Option<MatrixSkillRow> {
        self.filtered_skill_rows().get(self.selected_skill).cloned()
    }

    pub fn selected_agent_id(&self) -> Option<String> {
        let agents = self.visible_agents();
        agents.get(self.selected_agent).map(|a| a.id().to_string())
    }

    pub fn display_cell(&self, skill_id: &str, agent_id: &str) -> CellGlyph {
        let base = self
            .matrix_skill_rows()
            .into_iter()
            .find(|r| r.skill_id == skill_id)
            .and_then(|r| r.cells.get(agent_id).copied())
            .unwrap_or(CellStatus::Off);
        self.cell_glyph_with_base(skill_id, agent_id, base)
    }

    pub fn cell_glyph_with_base(
        &self,
        skill_id: &str,
        agent_id: &str,
        base: CellStatus,
    ) -> CellGlyph {
        let mut staged: Option<CellGlyph> = None;
        for op in &self.plan.ops {
            let (id, agent_ids, target, glyph) = match op {
                SyncOp::Install {
                    artifact_id,
                    agent_ids,
                    target,
                    ..
                }
                | SyncOp::Update {
                    artifact_id,
                    agent_ids,
                    target,
                    ..
                }
                | SyncOp::Adopt {
                    artifact_id,
                    agent_ids,
                    target,
                    ..
                } => (artifact_id, agent_ids, target, CellGlyph::StagedAdd),
                SyncOp::Remove {
                    artifact_id,
                    agent_ids,
                    target,
                    ..
                } => (artifact_id, agent_ids, target, CellGlyph::StagedRemove),
                SyncOp::SkipConflict {
                    artifact_id,
                    agent_ids,
                    target,
                    ..
                } => (artifact_id, agent_ids, target, CellGlyph::Conflict),
                SyncOp::UpdateGitExclude { .. }
                | SyncOp::PatchConfig { .. }
                | SyncOp::RunHookRecipe { .. }
                | SyncOp::Notice { .. } => continue,
            };
            if target_is_subagent_target(id, target) {
                continue;
            }
            if id == skill_id && agent_ids.iter().any(|a| a == agent_id) {
                let replace = match staged {
                    None => true,
                    Some(CellGlyph::Conflict) => false,
                    _ => glyph == CellGlyph::Conflict,
                };
                if replace {
                    staged = Some(glyph);
                }
            }
        }
        if let Some(glyph) = staged {
            return glyph;
        }
        match base {
            CellStatus::Linked => CellGlyph::Linked,
            CellStatus::Copied => CellGlyph::Copied,
            CellStatus::InheritedShared => CellGlyph::InheritedShared,
            CellStatus::Conflict => CellGlyph::Conflict,
            CellStatus::Missing => CellGlyph::StagedAdd,
            CellStatus::Off => CellGlyph::Off,
        }
    }

    pub fn cell_conflict(
        &self,
        skill_id: &str,
        agent_id: &str,
    ) -> Option<(String, PathBuf, ConflictKey)> {
        for op in &self.plan.ops {
            if let SyncOp::SkipConflict {
                artifact_id,
                agent_ids,
                target,
                reason,
            } = op
                && artifact_id == skill_id
                && !target_is_subagent_target(artifact_id, target)
                && agent_ids.iter().any(|a| a == agent_id)
            {
                return Some((
                    conflict_reason_plain(reason),
                    target.clone(),
                    ConflictKey::for_conflict(target, reason),
                ));
            }
        }
        None
    }

    pub fn resolution_for(&self, key: &ConflictKey) -> ConflictResolution {
        self.diff_modal
            .resolutions
            .get(key)
            .copied()
            .unwrap_or(ConflictResolution::Skip)
    }

    pub fn mcp_rows(&self) -> Vec<McpListRow> {
        let mut map: BTreeMap<String, McpListRow> = BTreeMap::new();
        if let Some(status) = &self.status {
            for row in &status.mcp_rows {
                let detail = self.mcp_details.get(&row.mcp_id);
                map.insert(
                    row.mcp_id.clone(),
                    McpListRow {
                        mcp_id: row.mcp_id.clone(),
                        transport: row.transport,
                        summary: row.summary.clone(),
                        env_vars: row.env_vars.clone(),
                        cells: row.cells.clone(),
                        is_removed: false,
                        from_preset: row.from_preset.clone(),
                        agent_selection: detail.map(|d| d.agent_selection.clone()),
                        last_test: row.last_test.clone(),
                        last_tested_at: row.last_tested_at.map(|t| t.to_rfc3339()),
                        last_test_stale: row.last_test_stale,
                    },
                );
            }
        }
        for op in &self.plan.ops {
            if let SyncOp::PatchConfig {
                artifact_kind: ArtifactKind::Mcp,
                managed_entries,
                ..
            } = op
            {
                for rec in managed_entries {
                    if rec.remove && !map.contains_key(&rec.artifact_id) {
                        map.insert(
                            rec.artifact_id.clone(),
                            McpListRow {
                                mcp_id: rec.artifact_id.clone(),
                                transport: McpTransport::Stdio,
                                summary: "(staged removal)".into(),
                                env_vars: Vec::new(),
                                cells: BTreeMap::new(),
                                is_removed: true,
                                from_preset: None,
                                agent_selection: None,
                                last_test: None,
                                last_tested_at: None,
                                last_test_stale: false,
                            },
                        );
                    }
                }
            }
        }
        map.into_values().collect()
    }

    pub fn selected_mcp_row(&self) -> Option<McpListRow> {
        self.mcp_rows().get(self.selected_mcp).cloned()
    }

    pub fn mcp_cell_glyph(
        &self,
        mcp_id: &str,
        agent_id: &str,
        base: McpCellStatus,
    ) -> McpCellGlyph {
        if base == McpCellStatus::Unsupported {
            return McpCellGlyph::Unsupported;
        }
        let mut staged: Option<McpCellGlyph> = None;
        for op in &self.plan.ops {
            match op {
                SyncOp::PatchConfig {
                    artifact_kind: ArtifactKind::Mcp,
                    managed_entries,
                    ..
                } => {
                    for rec in managed_entries {
                        if rec.artifact_id == mcp_id && rec.agent_ids.iter().any(|a| a == agent_id)
                        {
                            let g = if rec.remove {
                                McpCellGlyph::StagedRemove
                            } else {
                                McpCellGlyph::StagedAdd
                            };
                            if staged != Some(McpCellGlyph::Conflict) {
                                staged = Some(g);
                            }
                        }
                    }
                }
                SyncOp::SkipConflict {
                    artifact_id,
                    agent_ids,
                    ..
                } if artifact_id == mcp_id && agent_ids.iter().any(|a| a == agent_id) => {
                    staged = Some(McpCellGlyph::Conflict);
                }
                _ => {}
            }
        }
        if let Some(g) = staged {
            return g;
        }
        match base {
            McpCellStatus::Synced => McpCellGlyph::Synced,
            McpCellStatus::Pending => McpCellGlyph::StagedAdd,
            McpCellStatus::Conflict => McpCellGlyph::Conflict,
            McpCellStatus::Unsupported => McpCellGlyph::Unsupported,
            McpCellStatus::Off => McpCellGlyph::Off,
        }
    }

    pub fn subagent_rows(&self) -> Vec<SubagentListRow> {
        let mut map: BTreeMap<String, SubagentListRow> = BTreeMap::new();
        if let Some(status) = &self.status {
            for row in &status.subagents {
                let detail = self.subagent_details.get(&row.subagent_id);
                let source_badge = detail.map(|d| d.source_badge.clone()).unwrap_or_else(|| {
                    if row.from_preset.is_some() {
                        "preset".to_string()
                    } else if row.source.as_deref().is_some_and(|s| {
                        s.starts_with("./")
                            || s.starts_with("../")
                            || s.starts_with('/')
                            || s.starts_with("~/")
                    }) {
                        "local".to_string()
                    } else {
                        "git".to_string()
                    }
                });
                map.insert(
                    row.subagent_id.clone(),
                    SubagentListRow {
                        subagent_id: row.subagent_id.clone(),
                        source_badge,
                        source: row.source.clone(),
                        cells: row.cells.clone(),
                        is_removed: false,
                        from_preset: row.from_preset.clone(),
                        agent_selection: detail.map(|d| d.agent_selection.clone()),
                        locked_commit: detail
                            .and_then(|d| d.locked_commit.clone())
                            .or_else(|| row.locked_commit.clone()),
                        update_available: self
                            .update_available_subagents
                            .contains(&row.subagent_id),
                    },
                );
            }
        }
        // Ghost rows for subagents staged for removal, identified by their single-file target.
        for op in &self.plan.ops {
            if let SyncOp::Remove {
                artifact_id,
                target,
                ..
            } = op
                && !map.contains_key(artifact_id)
                && target_is_subagent_target(artifact_id, target)
            {
                let detail = self.subagent_details.get(artifact_id);
                map.insert(
                    artifact_id.clone(),
                    SubagentListRow {
                        subagent_id: artifact_id.clone(),
                        source_badge: detail
                            .map(|d| d.source_badge.clone())
                            .unwrap_or_else(|| "git".to_string()),
                        source: detail.and_then(|d| d.source_hint.clone()),
                        cells: BTreeMap::new(),
                        is_removed: true,
                        from_preset: detail.and_then(|d| d.from_preset.clone()),
                        agent_selection: detail.map(|d| d.agent_selection.clone()),
                        locked_commit: detail.and_then(|d| d.locked_commit.clone()),
                        update_available: self.update_available_subagents.contains(artifact_id),
                    },
                );
            }
        }
        map.into_values().collect()
    }

    pub fn filtered_subagent_rows(&self) -> Vec<SubagentListRow> {
        self.subagent_rows()
            .into_iter()
            .filter(|row| fuzzy_match(&row.subagent_id, &self.filter))
            .collect()
    }

    pub fn selected_subagent_row(&self) -> Option<SubagentListRow> {
        self.filtered_subagent_rows()
            .get(self.selected_subagent)
            .cloned()
    }

    pub fn subagent_cell_glyph(
        &self,
        subagent_id: &str,
        agent_id: &str,
        base: SubagentCellStatus,
    ) -> SubagentCellGlyph {
        if base == SubagentCellStatus::Unsupported {
            return SubagentCellGlyph::Unsupported;
        }
        let mut staged: Option<SubagentCellGlyph> = None;
        for op in &self.plan.ops {
            let (id, agent_ids, target, glyph) = match op {
                SyncOp::Install {
                    artifact_id,
                    agent_ids,
                    target,
                    ..
                }
                | SyncOp::Update {
                    artifact_id,
                    agent_ids,
                    target,
                    ..
                }
                | SyncOp::Adopt {
                    artifact_id,
                    agent_ids,
                    target,
                    ..
                } => (artifact_id, agent_ids, target, SubagentCellGlyph::StagedAdd),
                SyncOp::Remove {
                    artifact_id,
                    agent_ids,
                    target,
                    ..
                } => (
                    artifact_id,
                    agent_ids,
                    target,
                    SubagentCellGlyph::StagedRemove,
                ),
                SyncOp::SkipConflict {
                    artifact_id,
                    agent_ids,
                    target,
                    ..
                } => (artifact_id, agent_ids, target, SubagentCellGlyph::Conflict),
                SyncOp::UpdateGitExclude { .. }
                | SyncOp::PatchConfig { .. }
                | SyncOp::RunHookRecipe { .. }
                | SyncOp::Notice { .. } => continue,
            };
            if !target_is_subagent_target(id, target) {
                continue;
            }
            if id == subagent_id && agent_ids.iter().any(|a| a == agent_id) {
                let replace = match staged {
                    None => true,
                    Some(SubagentCellGlyph::Conflict) => false,
                    _ => glyph == SubagentCellGlyph::Conflict,
                };
                if replace {
                    staged = Some(glyph);
                }
            }
        }
        if let Some(glyph) = staged {
            return glyph;
        }
        match base {
            SubagentCellStatus::Linked => SubagentCellGlyph::Linked,
            SubagentCellStatus::Copied => SubagentCellGlyph::Copied,
            SubagentCellStatus::Pending => SubagentCellGlyph::StagedAdd,
            SubagentCellStatus::Conflict => SubagentCellGlyph::Conflict,
            SubagentCellStatus::Unsupported => SubagentCellGlyph::Unsupported,
            SubagentCellStatus::Off => SubagentCellGlyph::Off,
        }
    }

    pub fn hook_items(&self) -> Vec<HookListItem> {
        let mut items = Vec::new();
        let mut configured_ids: HashSet<String> = HashSet::new();

        if let Some(status) = &self.status {
            for row in &status.hook_rows {
                if row.kind != HookKind::Command {
                    continue;
                }
                configured_ids.insert(row.hook_id.clone());
                let detail = self.hook_details.get(&row.hook_id);
                items.push(HookListItem::Configured {
                    row: Box::new(row.clone()),
                    is_removed: false,
                    agent_selection: detail.map(|d| d.agent_selection.clone()),
                });
            }

            // Ghost rows for configured native hooks staged for removal
            let mut ghost_native: BTreeSet<String> = BTreeSet::new();
            for op in &self.plan.ops {
                if let SyncOp::PatchConfig {
                    artifact_kind: ArtifactKind::Hook,
                    managed_entries,
                    ..
                } = op
                {
                    for rec in managed_entries {
                        if rec.remove && !configured_ids.contains(&rec.artifact_id) {
                            ghost_native.insert(rec.artifact_id.clone());
                        }
                    }
                }
            }
            for gid in ghost_native {
                items.push(HookListItem::Configured {
                    row: Box::new(HookStatusRow {
                        hook_id: gid,
                        kind: HookKind::Command,
                        artifact_kind: ArtifactKind::Hook,
                        recipe_id: None,
                        binary: None,
                        binary_found: false,
                        recipe_installed: false,
                        event: None,
                        matcher: None,
                        command: Some("(staged removal)".into()),
                        recipe_category: None,
                        recipe_provides: Vec::new(),
                        from_preset: None,
                        is_local_override: false,
                        cells: BTreeMap::new(),
                    }),
                    is_removed: true,
                    agent_selection: None,
                });
            }
        }
        items
    }

    fn refresh_local_recipe_ids(&mut self) {
        self.local_recipe_ids.clear();
        let Some(path) = self.local_manifest_path() else {
            return;
        };
        let Ok(manifest) = Manifest::load(&path) else {
            return;
        };
        for (id, spec) in &manifest.recipes {
            self.local_recipe_ids.insert(id.clone());
            if let Some(recipe) = &spec.recipe {
                self.local_recipe_ids.insert(recipe.clone());
            }
        }
        for (id, spec) in &manifest.hooks {
            if !matches!(spec.resolved_kind(), Some(HookKind::Command)) {
                self.local_recipe_ids.insert(id.clone());
                if let Some(recipe) = &spec.recipe {
                    self.local_recipe_ids.insert(recipe.clone());
                }
            }
        }
    }

    pub fn recipe_items(&self) -> Vec<HookListItem> {
        let mut items = Vec::new();
        let mut configured_recipe_ids: HashSet<String> = HashSet::new();
        let mut configured_ids: HashSet<String> = HashSet::new();
        if let Some(status) = &self.status {
            for row in status.recipe_rows.iter().chain(
                status
                    .hook_rows
                    .iter()
                    .filter(|r| r.kind == HookKind::Recipe),
            ) {
                configured_ids.insert(row.hook_id.clone());
                if let Some(rid) = &row.recipe_id {
                    configured_recipe_ids.insert(rid.clone());
                }
                let detail = self.hook_details.get(&row.hook_id);
                items.push(HookListItem::Configured {
                    row: Box::new(row.clone()),
                    is_removed: false,
                    agent_selection: detail.map(|d| d.agent_selection.clone()),
                });
            }

            let mut ghost_recipes: BTreeSet<(ArtifactKind, String, String)> = BTreeSet::new();
            let mut uninstalling_recipes: HashSet<String> = HashSet::new();
            for op in &self.plan.ops {
                if let SyncOp::RunHookRecipe {
                    artifact_kind,
                    hook_id,
                    recipe_id,
                    action: RecipeAction::Uninstall,
                    ..
                } = op
                {
                    uninstalling_recipes.insert(recipe_id.clone());
                    if !configured_ids.contains(hook_id)
                        && !configured_recipe_ids.contains(recipe_id)
                    {
                        ghost_recipes.insert((*artifact_kind, hook_id.clone(), recipe_id.clone()));
                    }
                }
            }
            for (artifact_kind, hid, rid) in ghost_recipes {
                items.push(HookListItem::Configured {
                    row: Box::new(HookStatusRow {
                        hook_id: hid,
                        kind: HookKind::Recipe,
                        artifact_kind,
                        recipe_id: Some(rid),
                        binary: None,
                        binary_found: false,
                        recipe_installed: false,
                        event: None,
                        matcher: None,
                        command: None,
                        recipe_category: None,
                        recipe_provides: Vec::new(),
                        from_preset: None,
                        is_local_override: false,
                        cells: BTreeMap::new(),
                    }),
                    is_removed: true,
                    agent_selection: None,
                });
            }

            for recipe in &status.recipes {
                if !configured_recipe_ids.contains(&recipe.descriptor.id)
                    && !configured_ids.contains(&recipe.descriptor.id)
                    && !self.local_recipe_ids.contains(&recipe.descriptor.id)
                {
                    let staged_uninstall = uninstalling_recipes.contains(&recipe.descriptor.id);
                    items.push(HookListItem::AvailableRecipe {
                        recipe: Box::new(recipe.clone()),
                        staged_uninstall,
                    });
                }
            }
        }
        items
    }

    pub fn selected_hook_item(&self) -> Option<HookListItem> {
        self.hook_items().get(self.selected_hook).cloned()
    }

    pub fn selected_recipe_item(&self) -> Option<HookListItem> {
        self.recipe_items().get(self.selected_recipe).cloned()
    }

    pub fn hook_cell_glyph(
        &self,
        hook_id: &str,
        agent_id: &str,
        base: HookCellStatus,
    ) -> HookCellGlyph {
        if base == HookCellStatus::UnsupportedDriver {
            return HookCellGlyph::UnsupportedDriver;
        }
        let mut staged: Option<HookCellGlyph> = None;
        for op in &self.plan.ops {
            match op {
                SyncOp::PatchConfig {
                    artifact_kind: ArtifactKind::Hook,
                    managed_entries,
                    ..
                } => {
                    for rec in managed_entries {
                        if rec.artifact_id == hook_id && rec.agent_ids.iter().any(|a| a == agent_id)
                        {
                            let g = if rec.remove {
                                HookCellGlyph::StagedRemove
                            } else {
                                HookCellGlyph::StagedAdd
                            };
                            if staged != Some(HookCellGlyph::Conflict) {
                                staged = Some(g);
                            }
                        }
                    }
                }
                SyncOp::RunHookRecipe {
                    hook_id: hid,
                    action,
                    agent_ids,
                    ..
                } if hid == hook_id && agent_ids.iter().any(|a| a == agent_id) => {
                    let g = match action {
                        RecipeAction::Install => HookCellGlyph::StagedAdd,
                        RecipeAction::Uninstall => HookCellGlyph::StagedRemove,
                    };
                    if staged != Some(HookCellGlyph::Conflict) {
                        staged = Some(g);
                    }
                }
                SyncOp::SkipConflict {
                    artifact_id,
                    agent_ids,
                    ..
                } if artifact_id == hook_id && agent_ids.iter().any(|a| a == agent_id) => {
                    staged = Some(HookCellGlyph::Conflict);
                }
                _ => {}
            }
        }
        if let Some(g) = staged {
            return g;
        }
        match base {
            HookCellStatus::Synced => HookCellGlyph::Synced,
            HookCellStatus::Pending => HookCellGlyph::StagedAdd,
            HookCellStatus::Conflict => HookCellGlyph::Conflict,
            HookCellStatus::UnsupportedDriver => HookCellGlyph::UnsupportedDriver,
            HookCellStatus::Off => HookCellGlyph::Off,
        }
    }

    pub fn staged_counts(&self) -> (usize, usize, usize, usize) {
        let mut adds = 0;
        let mut updates = 0;
        let mut removes = 0;
        let mut conflicts = 0;
        for op in &self.plan.ops {
            match op {
                SyncOp::Install { .. } | SyncOp::Adopt { .. } => adds += 1,
                SyncOp::Update { .. }
                | SyncOp::UpdateGitExclude { .. }
                | SyncOp::PatchConfig { .. } => updates += 1,
                SyncOp::Remove { .. } => removes += 1,
                SyncOp::RunHookRecipe {
                    action: RecipeAction::Install,
                    command,
                    ..
                } if command.is_empty() => updates += 1,
                SyncOp::RunHookRecipe {
                    action: RecipeAction::Install,
                    ..
                } => adds += 1,
                SyncOp::RunHookRecipe {
                    action: RecipeAction::Uninstall,
                    ..
                } => removes += 1,
                SyncOp::SkipConflict { .. } => conflicts += 1,
                SyncOp::Notice { .. } => {}
            }
        }
        (adds, updates, removes, conflicts)
    }

    pub fn staged_badge_text(&self) -> String {
        if self.applying {
            return "Applying…".into();
        }
        if self.refreshing && self.status.is_none() {
            return "Loading…".into();
        }
        if let Some(err) = &self.plan_error {
            let short: String = err.chars().take(28).collect();
            return format!("⚠ plan error: {short}");
        }
        let (adds, updates, removes, conflicts) = self.staged_counts();
        if adds + updates + removes + conflicts == 0 {
            return "Synced".into();
        }
        let mut parts = Vec::new();
        if adds > 0 {
            parts.push(format!("+{adds}"));
        }
        if updates > 0 {
            parts.push(format!("~{updates}"));
        }
        if removes > 0 {
            parts.push(format!("-{removes}"));
        }
        if conflicts > 0 {
            parts.push(format!("⚠{conflicts}"));
        }
        format!("{} staged", parts.join(" "))
    }

    /// Shorter form of [`Self::staged_badge_text`] for narrow top bars: drops
    /// the plan-error detail, which otherwise needs ~42 columns on its own.
    pub fn staged_badge_text_compact(&self) -> String {
        if self.plan_error.is_some()
            && !self.applying
            && !(self.refreshing && self.status.is_none())
        {
            return "⚠ plan error".into();
        }
        self.staged_badge_text()
    }

    pub fn has_pending_changes(&self) -> bool {
        self.plan
            .ops
            .iter()
            .any(|op| !matches!(op, SyncOp::Notice { .. }))
    }

    fn clamp_selection(&mut self) {
        let skill_len = self.filtered_skill_indices().len();
        if skill_len == 0 {
            self.selected_skill = 0;
        } else if self.selected_skill >= skill_len {
            self.selected_skill = skill_len - 1;
        }
        let agent_len = self.visible_agents().len();
        if agent_len == 0 {
            self.selected_agent = 0;
        } else if self.selected_agent >= agent_len {
            self.selected_agent = agent_len - 1;
        }
        let agents_len = self.agent_rows().len();
        if agents_len == 0 {
            self.agents_selected = 0;
        } else if self.agents_selected >= agents_len {
            self.agents_selected = agents_len - 1;
        }
        let diag_len = self
            .doctor
            .as_ref()
            .map(|d| d.diagnostics.len())
            .unwrap_or(0);
        if diag_len == 0 {
            self.doctor_selected = 0;
        } else if self.doctor_selected >= diag_len {
            self.doctor_selected = diag_len - 1;
        }
        let results_len = self.discover.results.len();
        if results_len == 0 {
            self.discover.selected_result = 0;
        } else if self.discover.selected_result >= results_len {
            self.discover.selected_result = results_len - 1;
        }
        let mcp_len = self.mcp_rows().len();
        if mcp_len == 0 {
            self.selected_mcp = 0;
        } else if self.selected_mcp >= mcp_len {
            self.selected_mcp = mcp_len - 1;
        }
        if agent_len == 0 {
            self.selected_mcp_agent = 0;
            self.selected_hook_agent = 0;
            self.selected_recipe_agent = 0;
        } else {
            if self.selected_mcp_agent >= agent_len {
                self.selected_mcp_agent = agent_len - 1;
            }
            if self.selected_hook_agent >= agent_len {
                self.selected_hook_agent = agent_len - 1;
            }
            if self.selected_recipe_agent >= agent_len {
                self.selected_recipe_agent = agent_len - 1;
            }
        }
        let hook_len = self.hook_items().len();
        if hook_len == 0 {
            self.selected_hook = 0;
        } else if self.selected_hook >= hook_len {
            self.selected_hook = hook_len - 1;
        }
        let recipe_len = self.recipe_items().len();
        if recipe_len == 0 {
            self.selected_recipe = 0;
        } else if self.selected_recipe >= recipe_len {
            self.selected_recipe = recipe_len - 1;
        }
        let subagent_len = self.filtered_subagent_rows().len();
        if subagent_len == 0 {
            self.selected_subagent = 0;
        } else if self.selected_subagent >= subagent_len {
            self.selected_subagent = subagent_len - 1;
        }
        if agent_len == 0 {
            self.selected_subagent_agent = 0;
        } else if self.selected_subagent_agent >= agent_len {
            self.selected_subagent_agent = agent_len - 1;
        }
    }

    // ---------------------------------------------------------------------
    // Staging mutations
    // ---------------------------------------------------------------------

    fn base_manifest_path(&self) -> Option<PathBuf> {
        match self.scope {
            LedgerScope::Global => Some(self.paths.global_manifest_file()),
            LedgerScope::Project => self.workspace_root.as_ref().map(|ws| ws.join("skm.toml")),
        }
    }

    fn local_manifest_path(&self) -> Option<PathBuf> {
        match self.scope {
            LedgerScope::Global => Some(self.paths.global_local_manifest_file()),
            LedgerScope::Project => self
                .workspace_root
                .as_ref()
                .map(|ws| ws.join("skm.local.toml")),
        }
    }

    /// Picks the manifest an edit to an existing `[mcp.<id>]` / `[hooks.<id>]` entry belongs in.
    ///
    /// Entries defined only in `skm.local.toml` must be edited there: writing a stub table
    /// (just `agents = [...]`) into the shared `skm.toml` would give teammates, who don't
    /// have the local file, an incomplete entry that fails their sync. Entries in the base
    /// manifest, or coming from a preset (which teammates share), are edited in the base.
    fn manifest_path_for_entry(&self, in_manifest: impl Fn(&Manifest) -> bool) -> Option<PathBuf> {
        let base = self.base_manifest_path()?;
        let in_base = Manifest::load(&base)
            .map(|m| in_manifest(&m))
            .unwrap_or(false);
        if in_base {
            return Some(base);
        }
        if let Some(local) = self.local_manifest_path()
            && local.is_file()
            && Manifest::load(&local)
                .map(|m| in_manifest(&m))
                .unwrap_or(false)
        {
            return Some(local);
        }
        Some(base)
    }

    fn mcp_manifest_path(&self, mcp_id: &str) -> Option<PathBuf> {
        self.manifest_path_for_entry(|m| m.mcp.contains_key(mcp_id))
    }

    fn hook_manifest_path(&self, hook_id: &str) -> Option<PathBuf> {
        self.manifest_path_for_entry(|m| m.hooks.contains_key(hook_id))
    }

    fn subagent_manifest_path(&self, subagent_id: &str) -> Option<PathBuf> {
        self.manifest_path_for_entry(|m| m.subagents.contains_key(subagent_id))
    }

    /// Resolves `(manifest_path, remove_via_disable)` for the TUI `d` remove action.
    ///
    /// - Entries defined only in `skm.local.toml` (not in `skm.toml` and not from a preset) are
    ///   removed directly from `skm.local.toml` so the shared `skm.toml` stays untouched.
    /// - Entries originating only from a preset defined in `skm.local.toml` are disabled in
    ///   `skm.local.toml`.
    /// - Entries in `skm.toml` (or from a shared preset) continue to edit `skm.toml`.
    fn resolve_remove_target(
        &self,
        base_path: &Path,
        base_manifest: &Manifest,
        in_base: bool,
        from_preset: Option<&str>,
        local_override: bool,
        in_local_manifest: impl Fn(&Manifest) -> bool,
    ) -> Result<(PathBuf, bool), String> {
        let local_path = self.local_manifest_path();
        let local_manifest = match local_path.as_ref().filter(|p| p.is_file()) {
            Some(path) => Some(Manifest::load(path).map_err(|e| {
                format!("Failed to read {}: {e}", Self::manifest_display_name(path))
            })?),
            None => None,
        };
        let in_local = local_manifest.as_ref().is_some_and(&in_local_manifest);

        if !in_base
            && from_preset.is_none()
            && in_local
            && let Some(local) = local_path
        {
            return Ok((local, false));
        }
        if !in_base
            && let Some(preset_id) = from_preset
            && !base_manifest.presets.contains_key(preset_id)
            && local_manifest
                .as_ref()
                .is_some_and(|m| m.presets.contains_key(preset_id))
            && let Some(local) = local_path
        {
            return Ok((local, true));
        }
        let remove_via_disable = !(in_base && from_preset.is_none() && !local_override);
        Ok((base_path.to_path_buf(), remove_via_disable))
    }

    fn manifest_display_name(path: &Path) -> &str {
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("skm.toml")
    }

    fn manifest_lock(&self, path: &Path) -> skm_core::error::Result<StateLock> {
        let engine = skm_core::engine::Engine::open(self.paths.clone())?;
        engine.acquire_operation_lock_for_manifest(path)
    }

    fn push_undo_snapshot(&mut self, path: &Path) {
        let previous = std::fs::read(path).ok();
        self.undo_stack.push(UndoEntry {
            scope: self.scope,
            path: path.to_path_buf(),
            previous,
            extra_paths: Vec::new(),
            from_add: false,
        });
    }

    fn push_undo_snapshot_paths(&mut self, paths: &[PathBuf]) {
        let mut unique: Vec<&PathBuf> = Vec::new();
        for path in paths {
            if !unique.contains(&path) {
                unique.push(path);
            }
        }
        let Some((first, rest)) = unique.split_first() else {
            return;
        };
        self.undo_stack.push(UndoEntry {
            scope: self.scope,
            path: (*first).clone(),
            previous: std::fs::read(first).ok(),
            extra_paths: rest
                .iter()
                .map(|path| ((*path).clone(), std::fs::read(path).ok()))
                .collect(),
            from_add: false,
        });
    }

    fn after_manifest_edit(&mut self) {
        if self.instant_apply {
            self.apply_can_undo = true;
            self.request_apply(BTreeMap::new());
        } else {
            self.apply_can_undo = false;
            self.request_refresh();
        }
    }

    fn stage_agent_selection(&mut self, skill_id: &str, selection: &AgentSelection) {
        let Some(path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        self.push_undo_snapshot(&path);
        if let Err(e) = set_skill_agents_in_manifest(&path, skill_id, selection) {
            self.undo_stack.pop();
            self.toast_error(format!("Failed to update skm.toml: {e}"));
            return;
        }
        if let Some(detail) = self.details.get_mut(skill_id) {
            detail.agent_selection = selection.clone();
        }
        self.after_manifest_edit();
    }

    fn toggle_focused_agent(&mut self) {
        let Some(row) = self.selected_skill_row() else {
            return;
        };
        if row.is_removed {
            self.toast_error("Skill is staged for removal; press u to undo");
            return;
        }
        let agents = self.visible_agents();
        let Some(agent) = agents.get(self.selected_agent).copied() else {
            self.toast_error("No visible agent selected");
            return;
        };
        let agent_id = agent.id().to_string();
        if !agent.state.included_in_sync() {
            self.toast_error(format!(
                "Agent '{agent_id}' is passive in this scope; pin it in Agents (3) first"
            ));
            return;
        }
        let current = row.agent_selection.clone().unwrap_or(AgentSelection::All);
        let next = toggle_agent_in_selection(&current, &agent_id);
        if next == current {
            return;
        }
        self.stage_agent_selection(&row.skill_id, &next);
    }

    fn toggle_all_agents_focused(&mut self) {
        let Some(row) = self.selected_skill_row() else {
            return;
        };
        if row.is_removed {
            self.toast_error("Skill is staged for removal; press u to undo");
            return;
        }
        let active_ids: Vec<String> = self
            .visible_agents()
            .into_iter()
            .filter(|a| a.state.included_in_sync())
            .map(|a| a.id().to_string())
            .collect();
        if active_ids.is_empty() {
            self.toast_error("No active agents available");
            return;
        }
        let current = row.agent_selection.clone().unwrap_or(AgentSelection::All);
        let next = toggle_all_agents_selection(&current, &active_ids);
        if next == current {
            return;
        }
        self.stage_agent_selection(&row.skill_id, &next);
    }

    fn stage_remove_focused_skill(&mut self) {
        let Some(row) = self.selected_skill_row() else {
            return;
        };
        if row.is_removed {
            self.toast_info("Skill is already staged for removal");
            return;
        }
        let Some(path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let detail = self.details.get(&row.skill_id).cloned();
        let base_manifest = match Manifest::load(&path) {
            Ok(m) => m,
            Err(e) => {
                self.toast_error(format!("Failed to read manifest: {e}"));
                return;
            }
        };
        let in_base = base_manifest.skills.contains_key(&row.skill_id);
        let from_preset = detail.as_ref().and_then(|d| d.from_preset.as_deref());
        let local_override = detail.as_ref().is_some_and(|d| d.is_local_override);
        let (target_path, remove_via_disable) = match self.resolve_remove_target(
            &path,
            &base_manifest,
            in_base,
            from_preset,
            local_override,
            |m| m.skills.contains_key(&row.skill_id),
        ) {
            Ok(target) => target,
            Err(e) => {
                self.toast_error(e);
                return;
            }
        };

        self.push_undo_snapshot(&target_path);
        let result = if !remove_via_disable {
            remove_skill_from_manifest(&target_path, &row.skill_id).map(|_| ())
        } else {
            set_skill_enabled_in_manifest(&target_path, &row.skill_id, false)
        };
        if let Err(e) = result {
            self.undo_stack.pop();
            self.toast_error(format!(
                "Failed to update {}: {e}",
                Self::manifest_display_name(&target_path)
            ));
            return;
        }
        if self.selected_skill > 0 && self.filtered_skill_rows().len() <= self.selected_skill {
            self.selected_skill -= 1;
        }
        self.after_manifest_edit();
    }

    fn undo_last(&mut self) {
        let Some(pos) = self.undo_stack.iter().rposition(|e| e.scope == self.scope) else {
            self.toast_info("Nothing to undo in current scope");
            return;
        };
        self.confirmed_recipe_installs.clear();
        self.confirmed_recipe_uninstalls.clear();
        let entry = self.undo_stack.remove(pos);
        let _lock = match self.manifest_lock(&entry.path) {
            Ok(lock) => lock,
            Err(e) => {
                self.undo_stack.insert(pos, entry);
                self.toast_error(format!("Undo failed: {e}"));
                return;
            }
        };
        let restore_path =
            |path: &Path, previous: Option<&Vec<u8>>| -> std::result::Result<(), String> {
                match previous {
                    Some(bytes) => atomic_write(path, bytes).map_err(|e| e.to_string()),
                    None => {
                        if path.exists() {
                            std::fs::remove_file(path).map_err(|e| e.to_string())
                        } else {
                            Ok(())
                        }
                    }
                }
            };
        let mut restore = restore_path(&entry.path, entry.previous.as_ref());
        if restore.is_ok() {
            for (path, previous) in &entry.extra_paths {
                if let Err(e) = restore_path(path, previous.as_ref()) {
                    restore = Err(e);
                    break;
                }
            }
        }
        match restore {
            Ok(()) => {
                if self.instant_apply {
                    self.toast_info("Undid last change — syncing…");
                    self.apply_can_undo = false;
                    self.request_apply(BTreeMap::new());
                } else if entry.from_add {
                    self.toast_info("Reverted add in skm.toml — press s to apply removal");
                    self.request_refresh();
                } else {
                    self.toast_info("Undid last staged change");
                    self.request_refresh();
                }
            }
            Err(e) => {
                self.undo_stack.insert(pos, entry);
                self.toast_error(format!("Undo failed: {e}"));
            }
        }
    }

    fn toggle_instant_apply(&mut self) {
        self.instant_apply = !self.instant_apply;
        if self.instant_apply {
            self.toast_info("Instant apply mode enabled (edits sync immediately)");
        } else {
            self.toast_info("Staged mode enabled (press s to review & apply)");
        }
    }

    // ---------------------------------------------------------------------
    // Modal / navigation
    // ---------------------------------------------------------------------

    /// Plan op indices change on every refresh. Keep the Diff & Apply modal pointing at the
    /// same op where it still exists, and drop choices for conflicts that are gone.
    fn reconcile_diff_modal(&mut self, previously_selected: Option<&SyncOp>) {
        let conflict_keys: BTreeSet<ConflictKey> = self
            .plan
            .ops
            .iter()
            .filter_map(|op| match op {
                SyncOp::SkipConflict { target, reason, .. } => {
                    Some(ConflictKey::for_conflict(target, reason))
                }
                _ => None,
            })
            .collect();
        self.diff_modal
            .resolutions
            .retain(|key, _| conflict_keys.contains(key));

        let same_op = previously_selected.and_then(|prev| {
            self.plan.ops.iter().position(|op| match (prev, op) {
                (
                    SyncOp::SkipConflict {
                        artifact_id: a,
                        target: t,
                        reason: r1,
                        ..
                    },
                    SyncOp::SkipConflict {
                        artifact_id: b,
                        target: u,
                        reason: r2,
                        ..
                    },
                ) => a == b && ConflictKey::for_conflict(t, r1) == ConflictKey::for_conflict(u, r2),
                // SyncOp has no PartialEq; its Debug form is a faithful identity for this.
                _ => format!("{op:?}") == format!("{prev:?}"),
            })
        });
        self.diff_modal.selected_op = same_op.unwrap_or_else(|| self.default_diff_selection());
    }

    fn default_diff_selection(&self) -> usize {
        let ordered = ordered_plan_ops(&self.plan);
        ordered
            .iter()
            .copied()
            .find(|idx| matches!(self.plan.ops.get(*idx), Some(SyncOp::SkipConflict { .. })))
            .or_else(|| ordered.first().copied())
            .unwrap_or(0)
    }

    pub fn open_diff_modal(&mut self) {
        let selected_op = self.default_diff_selection();
        self.diff_modal = DiffModal {
            selected_op,
            resolutions: BTreeMap::new(),
        };
        self.modal = Some(ModalState::DiffApply);
    }

    pub fn set_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.reset_preview_scroll();
        if !matches!(tab, Tab::Matrix | Tab::Subagents) {
            self.filter_editing = false;
        }
        if tab == Tab::Discover {
            self.discover.focus = DiscoverFocus::Search;
        }
    }

    pub fn cycle_tab(&mut self) {
        let next = match self.tab {
            Tab::Matrix => Tab::Discover,
            Tab::Discover => Tab::Agents,
            Tab::Agents => Tab::Doctor,
            Tab::Doctor => Tab::Mcp,
            Tab::Mcp => Tab::Hooks,
            Tab::Hooks => Tab::Subagents,
            Tab::Subagents => Tab::Recipes,
            Tab::Recipes => Tab::Matrix,
        };
        self.set_tab(next);
    }

    pub fn cycle_tab_back(&mut self) {
        let prev = match self.tab {
            Tab::Matrix => Tab::Recipes,
            Tab::Discover => Tab::Matrix,
            Tab::Agents => Tab::Discover,
            Tab::Doctor => Tab::Agents,
            Tab::Mcp => Tab::Doctor,
            Tab::Hooks => Tab::Mcp,
            Tab::Subagents => Tab::Hooks,
            Tab::Recipes => Tab::Subagents,
        };
        self.set_tab(prev);
    }

    fn toggle_scope(&mut self) {
        if self.workspace_root.is_none() {
            self.modal = Some(ModalState::InitProject);
            self.init_preview = None;
            self.init_preview_error = None;
            self.init_preview_request = None;
            self.request_init_preview();
            return;
        }
        self.scope = match self.scope {
            LedgerScope::Global => LedgerScope::Project,
            LedgerScope::Project => LedgerScope::Global,
        };
        self.confirmed_recipe_installs.clear();
        self.confirmed_recipe_uninstalls.clear();
        self.selected_skill = 0;
        self.selected_agent = 0;
        self.selected_mcp = 0;
        self.selected_mcp_agent = 0;
        self.selected_hook = 0;
        self.selected_hook_agent = 0;
        self.selected_subagent = 0;
        self.selected_subagent_agent = 0;
        self.selected_recipe = 0;
        self.selected_recipe_agent = 0;
        self.details.clear();
        self.mcp_details.clear();
        self.hook_details.clear();
        self.subagent_details.clear();
        self.last_recipe_outputs.clear();
        self.update_available.clear();
        self.update_available_subagents.clear();
        self.updates_checked = false;
        self.updates_request = None;
        self.checking_updates = false;
        self.update_check_auto = false;
        self.updates_last_checked = None;
        self.update_check_error = None;
        self.last_update_check_attempt = None;
        self.pending_auto_update_check = self.auto_check_updates;
        self.diff_modal.resolutions.clear();
        self.request_refresh();
        let label = match self.scope {
            LedgerScope::Global => "Global",
            LedgerScope::Project => "Project",
        };
        self.toast_info(format!("Switched to {label} scope"));
    }

    pub fn handle_paste(&mut self, raw: &str) {
        if self.terminal_too_small {
            return;
        }
        let paste = sanitize_pasted_input(raw);
        if paste.is_empty() {
            return;
        }
        if self.modal.is_some() {
            match self.modal {
                Some(ModalState::McpAdd) => {
                    if let Some(form) = self.mcp_add.as_mut() {
                        match form.focus {
                            0 => insert_text_at_cursor(&mut form.id, &mut form.id_cursor, &paste),
                            2 => insert_text_at_cursor(
                                &mut form.target,
                                &mut form.target_cursor,
                                &paste,
                            ),
                            3 => insert_text_at_cursor(
                                &mut form.key_values,
                                &mut form.key_values_cursor,
                                &paste,
                            ),
                            4 => insert_text_at_cursor(
                                &mut form.agents,
                                &mut form.agents_cursor,
                                &paste,
                            ),
                            _ => return,
                        }
                        form.error = None;
                    }
                }
                Some(ModalState::HookAdd) => {
                    if let Some(form) = self.hook_add.as_mut() {
                        match form.focus {
                            0 => insert_text_at_cursor(&mut form.id, &mut form.id_cursor, &paste),
                            2 => insert_text_at_cursor(
                                &mut form.matcher,
                                &mut form.matcher_cursor,
                                &paste,
                            ),
                            3 => insert_text_at_cursor(
                                &mut form.command,
                                &mut form.command_cursor,
                                &paste,
                            ),
                            4 => insert_text_at_cursor(
                                &mut form.agents,
                                &mut form.agents_cursor,
                                &paste,
                            ),
                            _ => return,
                        }
                        form.error = None;
                    }
                }
                _ => {}
            }
            return;
        }
        if matches!(self.tab, Tab::Matrix | Tab::Subagents) && self.filter_editing {
            insert_text_at_cursor(&mut self.filter, &mut self.filter_cursor, &paste);
            self.selected_skill = 0;
            self.selected_subagent = 0;
            self.clamp_selection();
        } else if self.tab == Tab::Discover {
            match self.discover.focus {
                DiscoverFocus::Search => {
                    insert_text_at_cursor(
                        &mut self.discover.query,
                        &mut self.discover.query_cursor,
                        &paste,
                    );
                    self.discover.last_edit = Some(Instant::now());
                    self.invalidate_discover_query_change();
                }
                DiscoverFocus::Source => {
                    insert_text_at_cursor(
                        &mut self.discover.source_input,
                        &mut self.discover.source_cursor,
                        &paste,
                    );
                    self.discover.source_error = None;
                }
            }
        }
    }

    fn reset_preview_scroll(&mut self) {
        self.preview_scroll = 0;
        self.preview_max_scroll.set(0);
    }

    fn scroll_preview(&mut self, delta: isize) {
        let max = self.preview_max_scroll.get() as isize;
        self.preview_scroll = (self.preview_scroll as isize + delta).clamp(0, max) as u16;
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.terminal_too_small {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.handle_mouse_scroll(mouse.column, mouse.row, -3),
            MouseEventKind::ScrollDown => self.handle_mouse_scroll(mouse.column, mouse.row, 3),
            MouseEventKind::Down(MouseButton::Left) => {
                self.handle_mouse_click(mouse.column, mouse.row);
            }
            _ => {}
        }
    }

    fn handle_mouse_scroll(&mut self, column: u16, row: u16, delta: isize) {
        if self.modal.is_some() {
            let steps = if matches!(self.modal, Some(ModalState::McpAdd | ModalState::HookAdd)) {
                1
            } else {
                delta.unsigned_abs().max(1)
            };
            let code = if delta < 0 {
                KeyCode::Up
            } else {
                KeyCode::Down
            };
            for _ in 0..steps {
                self.handle_modal_key(KeyEvent::new(code, KeyModifiers::NONE));
            }
            return;
        }
        let preview_rect = self.hit_map.borrow().preview;
        if preview_rect.is_some_and(|r| {
            column >= r.x
                && column < r.x.saturating_add(r.width)
                && row >= r.y
                && row < r.y + r.height
        }) {
            self.scroll_preview(delta);
            return;
        }
        match self.tab {
            Tab::Matrix => {
                let len = self.filtered_skill_indices().len();
                if len > 0 {
                    if delta < 0 {
                        self.selected_skill = self.selected_skill.saturating_sub(1);
                    } else {
                        self.selected_skill = (self.selected_skill + 1).min(len - 1);
                    }
                    self.reset_preview_scroll();
                }
            }
            Tab::Discover => {
                let len = self.discover.results.len();
                if len > 0 {
                    if delta < 0 {
                        self.discover.selected_result =
                            self.discover.selected_result.saturating_sub(1);
                    } else {
                        self.discover.selected_result =
                            (self.discover.selected_result + 1).min(len - 1);
                    }
                    self.schedule_discover_preview();
                }
            }
            Tab::Agents => {
                let len = self.agent_rows().len();
                if len > 0 {
                    if delta < 0 {
                        self.agents_selected = self.agents_selected.saturating_sub(1);
                    } else {
                        self.agents_selected = (self.agents_selected + 1).min(len - 1);
                    }
                }
            }
            Tab::Doctor => {
                let len = self
                    .doctor
                    .as_ref()
                    .map(|d| d.diagnostics.len())
                    .unwrap_or(0);
                if len > 0 {
                    if delta < 0 {
                        self.doctor_selected = self.doctor_selected.saturating_sub(1);
                    } else {
                        self.doctor_selected = (self.doctor_selected + 1).min(len - 1);
                    }
                }
            }
            Tab::Mcp => {
                let len = self.mcp_rows().len();
                if len > 0 {
                    if delta < 0 {
                        self.selected_mcp = self.selected_mcp.saturating_sub(1);
                    } else {
                        self.selected_mcp = (self.selected_mcp + 1).min(len - 1);
                    }
                    self.reset_preview_scroll();
                }
            }
            Tab::Hooks => {
                let len = self.hook_items().len();
                if len > 0 {
                    if delta < 0 {
                        self.selected_hook = self.selected_hook.saturating_sub(1);
                    } else {
                        self.selected_hook = (self.selected_hook + 1).min(len - 1);
                    }
                    self.reset_preview_scroll();
                }
            }
            Tab::Subagents => {
                let len = self.filtered_subagent_rows().len();
                if len > 0 {
                    if delta < 0 {
                        self.selected_subagent = self.selected_subagent.saturating_sub(1);
                    } else {
                        self.selected_subagent = (self.selected_subagent + 1).min(len - 1);
                    }
                    self.reset_preview_scroll();
                }
            }
            Tab::Recipes => {
                let len = self.recipe_items().len();
                if len > 0 {
                    if delta < 0 {
                        self.selected_recipe = self.selected_recipe.saturating_sub(1);
                    } else {
                        self.selected_recipe = (self.selected_recipe + 1).min(len - 1);
                    }
                    self.reset_preview_scroll();
                }
            }
        }
    }

    fn handle_mouse_click(&mut self, column: u16, row: u16) {
        if self.modal.is_some() {
            return;
        }
        let action = {
            let map = self.hit_map.borrow();
            map.regions
                .iter()
                .rev()
                .find(|region| {
                    let r = region.rect;
                    column >= r.x
                        && column < r.x.saturating_add(r.width)
                        && row >= r.y
                        && row < r.y.saturating_add(r.height)
                })
                .map(|region| region.action)
        };
        let Some(action) = action else {
            return;
        };
        match action {
            crate::ui::HitAction::Tab(tab) => self.set_tab(tab),
            crate::ui::HitAction::MatrixRow(idx) => {
                self.selected_skill = idx;
                self.reset_preview_scroll();
            }
            crate::ui::HitAction::MatrixCell(idx, col_idx) => {
                if self.selected_skill == idx && self.selected_agent == col_idx {
                    self.toggle_focused_agent();
                } else {
                    self.selected_skill = idx;
                    self.selected_agent = col_idx;
                    self.reset_preview_scroll();
                }
            }
            crate::ui::HitAction::DiscoverResult(idx) => {
                if idx < self.discover.results.len() {
                    self.discover.selected_result = idx;
                    self.request_discover_preview();
                }
            }
            crate::ui::HitAction::AgentRow(idx) => {
                if idx < self.agent_rows().len() {
                    self.agents_selected = idx;
                }
            }
            crate::ui::HitAction::DoctorRow(idx) => {
                let len = self
                    .doctor
                    .as_ref()
                    .map(|d| d.diagnostics.len())
                    .unwrap_or(0);
                if idx < len {
                    self.doctor_selected = idx;
                }
            }
            crate::ui::HitAction::McpRow(idx) => {
                if idx < self.mcp_rows().len() {
                    self.selected_mcp = idx;
                    self.reset_preview_scroll();
                }
            }
            crate::ui::HitAction::McpCell(idx, col_idx) => {
                if self.selected_mcp == idx && self.selected_mcp_agent == col_idx {
                    self.toggle_focused_mcp_agent();
                } else if idx < self.mcp_rows().len() {
                    self.selected_mcp = idx;
                    self.selected_mcp_agent = col_idx;
                    self.reset_preview_scroll();
                }
            }
            crate::ui::HitAction::HookRow(idx) => {
                if idx < self.hook_items().len() {
                    self.selected_hook = idx;
                    self.reset_preview_scroll();
                }
            }
            crate::ui::HitAction::HookCell(idx, col_idx) => {
                if self.selected_hook == idx && self.selected_hook_agent == col_idx {
                    self.toggle_focused_hook();
                } else if idx < self.hook_items().len() {
                    self.selected_hook = idx;
                    self.selected_hook_agent = col_idx;
                    self.reset_preview_scroll();
                }
            }
            crate::ui::HitAction::SubagentRow(idx) => {
                if idx < self.filtered_subagent_rows().len() {
                    self.selected_subagent = idx;
                    self.reset_preview_scroll();
                }
            }
            crate::ui::HitAction::SubagentCell(idx, col_idx) => {
                if self.selected_subagent == idx && self.selected_subagent_agent == col_idx {
                    self.toggle_focused_subagent_agent();
                } else if idx < self.filtered_subagent_rows().len() {
                    self.selected_subagent = idx;
                    self.selected_subagent_agent = col_idx;
                    self.reset_preview_scroll();
                }
            }
            crate::ui::HitAction::RecipeRow(idx) => {
                if idx < self.recipe_items().len() {
                    self.selected_recipe = idx;
                    self.reset_preview_scroll();
                }
            }
            crate::ui::HitAction::RecipeCell(idx, col_idx) => {
                if self.selected_recipe == idx && self.selected_recipe_agent == col_idx {
                    self.toggle_focused_recipe();
                } else if idx < self.recipe_items().len() {
                    self.selected_recipe = idx;
                    self.selected_recipe_agent = col_idx;
                    self.reset_preview_scroll();
                }
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::Char('c') && ctrl {
            self.should_quit = true;
            return;
        }
        if self.terminal_too_small {
            // Nothing but the "too small" notice is visible, so ignore every
            // key except the quit key it advertises. With unapplied changes the
            // notice asks for Ctrl+C instead, so q cannot silently discard them.
            if key.code == KeyCode::Char('q') && !ctrl && !alt && !self.has_pending_changes() {
                self.should_quit = true;
            }
            return;
        }
        if self.modal.is_some() {
            self.handle_modal_key(key);
            return;
        }
        // Alt+1..8 switches tabs globally, even while a text input has focus.
        if alt
            && !ctrl
            && let KeyCode::Char(c) = key.code
            && let Some(tab) = tab_for_digit(c)
        {
            self.filter_editing = false;
            self.set_tab(tab);
            return;
        }
        if matches!(self.tab, Tab::Matrix | Tab::Subagents) && self.filter_editing {
            match key.code {
                KeyCode::Enter => {
                    self.filter_editing = false;
                }
                KeyCode::Esc => {
                    self.filter.clear();
                    self.filter_cursor = 0;
                    self.filter_editing = false;
                    self.selected_skill = 0;
                    self.selected_subagent = 0;
                    self.clamp_selection();
                }
                _ => {
                    if let Some(changed) =
                        edit_text_input(&mut self.filter, &mut self.filter_cursor, &key, true)
                        && changed
                    {
                        self.selected_skill = 0;
                        self.selected_subagent = 0;
                        self.clamp_selection();
                    }
                }
            }
            return;
        }
        if key.code == KeyCode::Tab {
            self.cycle_tab();
            return;
        }
        if key.code == KeyCode::BackTab {
            self.cycle_tab_back();
            return;
        }
        if self.tab == Tab::Discover {
            if ctrl && matches!(key.code, KeyCode::Char('u') | KeyCode::Char('U')) {
                self.discover.focus = match self.discover.focus {
                    DiscoverFocus::Search => DiscoverFocus::Source,
                    DiscoverFocus::Source => DiscoverFocus::Search,
                };
                return;
            }
            self.handle_discover_key(key);
            return;
        }

        // Global keys (non text-input tabs)
        if !ctrl
            && !alt
            && let KeyCode::Char(c) = key.code
        {
            if let Some(tab) = tab_for_digit(c) {
                self.set_tab(tab);
                return;
            }
            match c {
                '?' => {
                    self.help_scroll = 0;
                    self.help_max_scroll.set(None);
                    self.modal = Some(ModalState::Help);
                    return;
                }
                'q' => {
                    self.request_quit();
                    return;
                }
                'g' => {
                    self.toggle_scope();
                    return;
                }
                'r' => {
                    self.request_refresh();
                    return;
                }
                's' => {
                    self.open_diff_modal();
                    return;
                }
                'm' => {
                    self.toggle_instant_apply();
                    return;
                }
                'U' => {
                    self.handle_update_action();
                    return;
                }
                'u' if key.modifiers.contains(KeyModifiers::SHIFT) => {
                    self.handle_update_action();
                    return;
                }
                'u' => {
                    self.undo_last();
                    return;
                }
                _ => {}
            }
        }
        if key.code == KeyCode::Esc {
            if !self.filter.is_empty() {
                self.filter.clear();
                self.filter_cursor = 0;
                self.selected_skill = 0;
                self.selected_subagent = 0;
                self.clamp_selection();
            }
            return;
        }
        match self.tab {
            Tab::Matrix => self.handle_matrix_key(key),
            Tab::Agents => self.handle_agents_key(key),
            Tab::Doctor => self.handle_doctor_key(key),
            Tab::Mcp => self.handle_mcp_key(key),
            Tab::Hooks => self.handle_hooks_key(key),
            Tab::Subagents => self.handle_subagents_key(key),
            Tab::Recipes => self.handle_recipes_key(key),
            Tab::Discover => {}
        }
    }

    fn request_quit(&mut self) {
        if self.has_pending_changes() {
            self.modal = Some(ModalState::QuitConfirm);
        } else {
            self.should_quit = true;
        }
    }

    fn handle_modal_key(&mut self, key: KeyEvent) {
        let Some(modal) = self.modal else {
            return;
        };
        match modal {
            ModalState::Help => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?') | KeyCode::Char('q') => {
                    self.modal = None;
                    self.help_scroll = 0;
                    self.help_max_scroll.set(None);
                }
                KeyCode::Char('j') | KeyCode::Down => self.scroll_help(1),
                KeyCode::Char('k') | KeyCode::Up => self.scroll_help(-1),
                KeyCode::PageDown => {
                    let step = self.help_page_height.get().saturating_sub(1).max(1) as isize;
                    self.scroll_help(step);
                }
                KeyCode::PageUp => {
                    let step = self.help_page_height.get().saturating_sub(1).max(1) as isize;
                    self.scroll_help(-step);
                }
                KeyCode::Home | KeyCode::Char('g') => {
                    self.help_scroll = 0;
                }
                KeyCode::End | KeyCode::Char('G') => {
                    if let Some(max) = self.help_max_scroll.get() {
                        self.help_scroll = max;
                    }
                }
                _ => {}
            },
            ModalState::QuitConfirm => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter | KeyCode::Char('q') => {
                    self.modal = None;
                    self.should_quit = true;
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.modal = None;
                }
                _ => {}
            },
            ModalState::DiffApply => self.handle_diff_modal_key(key),
            ModalState::SourcePicker => self.handle_source_picker_key(key),
            ModalState::SubagentPicker => self.handle_subagent_picker_key(key),
            ModalState::SourceKindPicker => self.handle_source_kind_picker_key(key),
            ModalState::ReplaceConfirm => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.confirm_pending_replace(),
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.cancel_pending_replace();
                }
                _ => {}
            },
            ModalState::InstallConfirm => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.confirm_pending_install(),
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.cancel_pending_install();
                }
                KeyCode::Char('j') | KeyCode::Down => self.scroll_install_confirm(1),
                KeyCode::Char('k') | KeyCode::Up => self.scroll_install_confirm(-1),
                KeyCode::PageDown => {
                    let step = self
                        .pending_install
                        .as_ref()
                        .map(|p| p.page_height.get().saturating_sub(1).max(1))
                        .unwrap_or(5) as isize;
                    self.scroll_install_confirm(step);
                }
                KeyCode::PageUp => {
                    let step = self
                        .pending_install
                        .as_ref()
                        .map(|p| p.page_height.get().saturating_sub(1).max(1))
                        .unwrap_or(5) as isize;
                    self.scroll_install_confirm(-step);
                }
                KeyCode::Home | KeyCode::Char('g') => {
                    if let Some(p) = &mut self.pending_install {
                        p.scroll = 0;
                    }
                }
                KeyCode::End | KeyCode::Char('G') => {
                    if let Some(p) = &mut self.pending_install
                        && let Some(max) = p.max_scroll.get()
                    {
                        p.scroll = max;
                    }
                }
                _ => {}
            },
            ModalState::UpdateReview => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.confirm_pending_update_review();
                }
                KeyCode::Enter => {
                    let has_warnings = self
                        .pending_update_review
                        .as_ref()
                        .is_some_and(|p| p.diffs.iter().any(|d| d.has_blocking_risks()));
                    if has_warnings {
                        self.cancel_pending_update_review();
                    } else {
                        self.confirm_pending_update_review();
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.cancel_pending_update_review();
                }
                KeyCode::Char('j') | KeyCode::Down => self.scroll_update_review(1),
                KeyCode::Char('k') | KeyCode::Up => self.scroll_update_review(-1),
                KeyCode::PageDown => {
                    let step = self
                        .pending_update_review
                        .as_ref()
                        .map(|p| p.page_height.get().saturating_sub(1).max(1))
                        .unwrap_or(5) as isize;
                    self.scroll_update_review(step);
                }
                KeyCode::PageUp => {
                    let step = self
                        .pending_update_review
                        .as_ref()
                        .map(|p| p.page_height.get().saturating_sub(1).max(1))
                        .unwrap_or(5) as isize;
                    self.scroll_update_review(-step);
                }
                KeyCode::Home | KeyCode::Char('g') => {
                    if let Some(p) = &mut self.pending_update_review {
                        p.scroll = 0;
                    }
                }
                KeyCode::End | KeyCode::Char('G') => {
                    if let Some(p) = &mut self.pending_update_review
                        && let Some(max) = p.max_scroll.get()
                    {
                        p.scroll = max;
                    }
                }
                _ => {}
            },
            ModalState::RecipeConfirm => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.confirm_pending_recipe_action(),
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.cancel_pending_recipe_action();
                }
                KeyCode::Char('j') | KeyCode::Down => self.scroll_recipe_confirm(1),
                KeyCode::Char('k') | KeyCode::Up => self.scroll_recipe_confirm(-1),
                KeyCode::PageDown => {
                    let step = self
                        .pending_recipe_action
                        .as_ref()
                        .map(|p| p.page_height.get().saturating_sub(1).max(1))
                        .unwrap_or(5) as isize;
                    self.scroll_recipe_confirm(step);
                }
                KeyCode::PageUp => {
                    let step = self
                        .pending_recipe_action
                        .as_ref()
                        .map(|p| p.page_height.get().saturating_sub(1).max(1))
                        .unwrap_or(5) as isize;
                    self.scroll_recipe_confirm(-step);
                }
                KeyCode::Home | KeyCode::Char('g') => {
                    if let Some(p) = &mut self.pending_recipe_action {
                        p.scroll = 0;
                    }
                }
                KeyCode::End | KeyCode::Char('G') => {
                    if let Some(p) = &mut self.pending_recipe_action
                        && let Some(max) = p.max_scroll.get()
                    {
                        p.scroll = max;
                    }
                }
                _ => {}
            },
            ModalState::InitProject => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter
                    if !self.init_preview_loading() && self.init_preview.is_some() =>
                {
                    let ids: Vec<String> = self
                        .init_preview
                        .as_ref()
                        .map(|p| {
                            p.discovered_skills
                                .iter()
                                .map(|s| s.skill_id.clone())
                                .collect()
                        })
                        .unwrap_or_default();
                    self.modal = None;
                    self.request_init_project(Some(ids));
                }
                KeyCode::Char('e') | KeyCode::Char('E') if !self.init_preview_loading() => {
                    self.modal = None;
                    self.request_init_project(None);
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.modal = None;
                    self.init_preview = None;
                    self.init_preview_error = None;
                }
                _ => {}
            },
            ModalState::McpAdd => self.handle_mcp_add_key(key),
            ModalState::HookAdd => self.handle_hook_add_key(key),
            ModalState::ImportPreview => match key.code {
                KeyCode::Char('j') | KeyCode::Down => {
                    let len = self.import_item_keys().len();
                    if len > 0 {
                        self.import_cursor = (self.import_cursor + 1).min(len - 1);
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.import_cursor = self.import_cursor.saturating_sub(1);
                }
                KeyCode::Char(' ') => {
                    if let Some(key) = self.import_item_keys().get(self.import_cursor).cloned()
                        && !self.import_selected.remove(&key)
                    {
                        self.import_selected.insert(key);
                    }
                }
                KeyCode::Char('a') => {
                    let keys = self.import_item_keys();
                    if keys.iter().all(|k| self.import_selected.contains(k)) {
                        self.import_selected.clear();
                    } else {
                        self.import_selected.extend(keys);
                    }
                }
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter
                    if !self.import_preview_loading() =>
                {
                    if let Some(preview) = &self.import_preview {
                        if preview.total_items() == 0 {
                            self.modal = None;
                            self.toast_info("Nothing to import");
                        } else if self.selected_import_count() == 0 {
                            self.toast_error("Select at least one item to import");
                        } else if self.import_apply_request.is_none() {
                            self.modal = None;
                            self.request_apply_import();
                        }
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.modal = None;
                    self.import_preview = None;
                    self.import_preview_error = None;
                    self.import_preview_request = None;
                    self.import_selected.clear();
                    self.import_cursor = 0;
                }
                _ => {}
            },
        }
    }

    fn confirm_pending_update_review(&mut self) {
        self.modal = None;
        let Some(pending) = self.pending_update_review.take() else {
            return;
        };
        if !self.request_apply_updates_for_scope(pending.scope) {
            self.toast_error("An update or apply is already in progress");
        }
    }

    fn cancel_pending_update_review(&mut self) {
        self.modal = None;
        if self.pending_update_review.take().is_some() {
            self.toast_info("Update cancelled");
        }
    }

    fn scroll_update_review(&mut self, delta: isize) {
        let Some(pending) = &mut self.pending_update_review else {
            return;
        };
        let next = if delta >= 0 {
            pending.scroll.saturating_add(delta as u16)
        } else {
            pending.scroll.saturating_sub(delta.unsigned_abs() as u16)
        };
        pending.scroll = match pending.max_scroll.get() {
            Some(max) => next.min(max),
            None => next,
        };
    }

    fn scroll_recipe_confirm(&mut self, delta: isize) {
        let Some(pending) = &mut self.pending_recipe_action else {
            return;
        };
        let next = if delta >= 0 {
            pending.scroll.saturating_add(delta as u16)
        } else {
            pending.scroll.saturating_sub(delta.unsigned_abs() as u16)
        };
        pending.scroll = match pending.max_scroll.get() {
            Some(max) => next.min(max),
            None => next,
        };
    }

    fn request_preview_recipe_action(
        &mut self,
        manifest_path: PathBuf,
        hook_id: String,
        recipe_id: String,
        action: skm_core::engine::plan::RecipeAction,
        remove_via_disable: bool,
        use_recipes_section: bool,
    ) {
        let id = self.next_id();
        self.preview_recipe_request = Some(id);
        self.commands.push_back(Command::PreviewRecipeAction {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            manifest_path,
            hook_id,
            recipe_id,
            action,
            remove_via_disable,
            use_recipes_section,
        });
    }

    fn confirm_pending_recipe_action(&mut self) {
        use skm_core::engine::plan::RecipeAction;
        self.modal = None;
        let Some(pending) = self.pending_recipe_action.take() else {
            return;
        };
        let _lock = match self.manifest_lock(&pending.manifest_path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let sibling_manifest =
            if pending.action == RecipeAction::Install && pending.use_recipes_section {
                Some(
                if self.base_manifest_path().as_deref() == Some(pending.manifest_path.as_path()) {
                    self.local_manifest_path()
                } else {
                    self.base_manifest_path()
                }
                .unwrap_or_else(|| pending.manifest_path.clone()),
            )
            } else {
                None
            };
        if let Some(other) = &sibling_manifest {
            self.push_undo_snapshot_paths(&[pending.manifest_path.clone(), other.clone()]);
        } else {
            self.push_undo_snapshot(&pending.manifest_path);
        }
        match pending.action {
            RecipeAction::Install => {
                let mut migrated_paths = Vec::new();
                let res = if pending.use_recipes_section {
                    let spec = RecipeSpec {
                        recipe: Some(pending.recipe_id.clone()),
                        ..Default::default()
                    };
                    let other_manifest = sibling_manifest
                        .clone()
                        .unwrap_or_else(|| pending.manifest_path.clone());
                    match upsert_recipe_migrating_legacy_hook(
                        &pending.manifest_path,
                        &other_manifest,
                        &pending.hook_id,
                        &spec,
                    ) {
                        Ok(paths) => {
                            migrated_paths = paths;
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    let spec = HookSpec {
                        kind: Some(HookKind::Recipe),
                        recipe: Some(pending.recipe_id.clone()),
                        agents: Some(AgentSelection::All),
                        ..Default::default()
                    };
                    upsert_hook_in_manifest(&pending.manifest_path, &pending.hook_id, &spec)
                };
                if let Err(e) = res {
                    self.undo_stack.pop();
                    self.toast_error(format!(
                        "Failed to enable recipe '{}': {e}",
                        pending.hook_id
                    ));
                    return;
                }
                self.confirmed_recipe_installs
                    .insert((pending.hook_id.clone(), pending.recipe_id.clone()));
                let migration_note = if migrated_paths.is_empty() {
                    String::new()
                } else {
                    format!(
                        " (migrated legacy hooks in {})",
                        migrated_paths
                            .iter()
                            .map(|path| path.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                if self.instant_apply {
                    self.toast_info(format!(
                        "Enabling recipe '{}'…{migration_note}",
                        pending.hook_id
                    ));
                } else {
                    self.toast_info(format!(
                        "Staged recipe '{}' (press s to apply){migration_note}",
                        pending.hook_id
                    ));
                }
            }
            RecipeAction::Uninstall => {
                let res = if pending.use_recipes_section {
                    if pending.remove_via_disable {
                        set_recipe_enabled_in_manifest(
                            &pending.manifest_path,
                            &pending.hook_id,
                            false,
                        )
                    } else {
                        remove_recipe_from_manifest(&pending.manifest_path, &pending.hook_id)
                            .map(|_| ())
                    }
                } else if pending.remove_via_disable {
                    set_hook_enabled_in_manifest(&pending.manifest_path, &pending.hook_id, false)
                } else {
                    remove_hook_from_manifest(&pending.manifest_path, &pending.hook_id).map(|_| ())
                };
                if let Err(e) = res {
                    self.undo_stack.pop();
                    self.toast_error(format!(
                        "Failed to update {}: {e}",
                        Self::manifest_display_name(&pending.manifest_path)
                    ));
                    return;
                }
                for step in &pending.steps {
                    if !step.command.is_empty() {
                        self.confirmed_recipe_uninstalls.insert((
                            pending.hook_id.clone(),
                            pending.recipe_id.clone(),
                            step.command.clone(),
                        ));
                    }
                }
                if self.instant_apply {
                    self.toast_info(format!("Disabling recipe '{}'…", pending.hook_id));
                } else {
                    self.toast_info(format!(
                        "Staged uninstall for recipe '{}' (press s to apply)",
                        pending.hook_id
                    ));
                }
            }
        }
        self.after_manifest_edit();
    }

    fn cancel_pending_recipe_action(&mut self) {
        self.modal = None;
        if self.pending_recipe_action.take().is_some() {
            self.toast_info("Hook recipe action cancelled");
        }
    }

    fn scroll_install_confirm(&mut self, delta: isize) {
        let Some(pending) = &mut self.pending_install else {
            return;
        };
        let next = if delta >= 0 {
            pending.scroll.saturating_add(delta as u16)
        } else {
            pending.scroll.saturating_sub(delta.unsigned_abs() as u16)
        };
        pending.scroll = match pending.max_scroll.get() {
            Some(max) => next.min(max),
            None => next,
        };
    }

    fn scroll_help(&mut self, delta: isize) {
        let next = if delta >= 0 {
            self.help_scroll.saturating_add(delta as u16)
        } else {
            self.help_scroll.saturating_sub(delta.unsigned_abs() as u16)
        };
        self.help_scroll = match self.help_max_scroll.get() {
            Some(max) => next.min(max),
            None => next,
        };
    }

    fn handle_diff_modal_key(&mut self, key: KeyEvent) {
        // Ctrl+R re-scans without closing the modal, keeping the choices made so far.
        // Checked first: plain `r` below is Replace.
        if key.code == KeyCode::Char('r') && key.modifiers.contains(KeyModifiers::CONTROL) {
            if !self.refreshing {
                self.request_refresh();
                self.toast_info("Re-scanning…");
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.diff_modal.resolutions.clear();
                self.modal = None;
            }
            KeyCode::Enter => {
                let resolutions = self.diff_modal.resolutions.clone();
                self.modal = None;
                if self.plan.ops.is_empty() {
                    self.toast_info("No pending operations to apply");
                } else {
                    self.apply_can_undo = false;
                    self.request_apply(resolutions);
                }
            }
            KeyCode::Char('j') | KeyCode::Down => self.move_diff_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_diff_selection(-1),
            KeyCode::Char('a') => self.set_conflict_resolution(ConflictResolution::Adopt),
            KeyCode::Char('r') => self.set_conflict_resolution(ConflictResolution::Replace),
            KeyCode::Char('s') => self.set_conflict_resolution(ConflictResolution::Skip),
            _ => {}
        }
    }

    fn move_diff_selection(&mut self, delta: isize) {
        let ordered = ordered_plan_ops(&self.plan);
        if ordered.is_empty() {
            return;
        }
        let pos = ordered
            .iter()
            .position(|idx| *idx == self.diff_modal.selected_op)
            .unwrap_or(0);
        let next = (pos as isize + delta).clamp(0, ordered.len() as isize - 1) as usize;
        self.diff_modal.selected_op = ordered[next];
    }

    fn set_conflict_resolution(&mut self, resolution: ConflictResolution) {
        let selected_op = self.diff_modal.selected_op;
        match self.plan.ops.get(selected_op) {
            Some(SyncOp::SkipConflict { target, reason, .. }) => {
                if !conflict_is_resolvable(reason) && resolution != ConflictResolution::Skip {
                    self.toast_info(
                        "This conflict cannot be resolved with Adopt/Replace — fix the underlying issue, then press Ctrl+R to re-scan",
                    );
                    return;
                }
                let key = ConflictKey::for_conflict(target.clone(), reason);
                self.diff_modal.resolutions.insert(key, resolution);
            }
            _ => {
                self.toast_info("Select a ⚠ conflict row to change its resolution");
            }
        }
    }

    fn handle_source_picker_key(&mut self, key: KeyEvent) {
        let Some(picker) = self.source_picker.as_mut() else {
            self.modal = None;
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.source_picker = None;
                self.modal = None;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !picker.candidates.is_empty() {
                    picker.selected = (picker.selected + 1).min(picker.candidates.len() - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Char(' ') => {
                if picker.chosen.contains(&picker.selected) {
                    picker.chosen.remove(&picker.selected);
                } else {
                    picker.chosen.insert(picker.selected);
                }
            }
            KeyCode::Char('a') => {
                if picker.chosen.len() == picker.candidates.len() {
                    picker.chosen.clear();
                } else {
                    picker.chosen = (0..picker.candidates.len()).collect();
                }
            }
            KeyCode::Enter => {
                if picker.chosen.is_empty() {
                    self.toast_error("Select at least one skill with Space");
                    return;
                }
                let source = picker.source.clone();
                let selected: Vec<skm_core::engine::SourceSkillCandidate> = picker
                    .candidates
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| picker.chosen.contains(idx))
                    .map(|(_, c)| c.clone())
                    .collect();
                self.source_picker = None;
                self.modal = None;
                self.request_add_source_skills(source, None, selected);
            }
            _ => {}
        }
    }

    fn handle_subagent_picker_key(&mut self, key: KeyEvent) {
        let Some(picker) = self.subagent_picker.as_mut() else {
            self.modal = None;
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.subagent_picker = None;
                self.modal = None;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !picker.candidates.is_empty() {
                    picker.selected = (picker.selected + 1).min(picker.candidates.len() - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Char(' ') => {
                if picker.chosen.contains(&picker.selected) {
                    picker.chosen.remove(&picker.selected);
                } else {
                    picker.chosen.insert(picker.selected);
                }
            }
            KeyCode::Char('a') => {
                if picker.chosen.len() == picker.candidates.len() {
                    picker.chosen.clear();
                } else {
                    picker.chosen = (0..picker.candidates.len()).collect();
                }
            }
            KeyCode::Enter => {
                if picker.chosen.is_empty() {
                    self.toast_error("Select at least one subagent with Space");
                    return;
                }
                let source = picker.source.clone();
                let ref_name = picker.ref_name.clone();
                let selected: Vec<SourceSubagentCandidate> = picker
                    .candidates
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| picker.chosen.contains(idx))
                    .map(|(_, c)| c.clone())
                    .collect();
                self.subagent_picker = None;
                self.modal = None;
                self.request_add_source_subagents(source, ref_name, selected);
            }
            _ => {}
        }
    }

    fn choose_source_kind(&mut self, subagents: bool) {
        let Some(choice) = self.source_kind_choice.take() else {
            self.modal = None;
            return;
        };
        self.modal = None;
        if subagents {
            if choice.subagents.len() == 1 {
                let candidate = choice.subagents[0].clone();
                self.toast_info(format!("Adding subagent '{}'", candidate.id));
                self.request_add_source_subagents(choice.source, choice.ref_name, vec![candidate]);
            } else {
                let chosen: BTreeSet<usize> = (0..choice.subagents.len()).collect();
                self.subagent_picker = Some(SubagentPicker {
                    source: choice.source,
                    ref_name: choice.ref_name,
                    candidates: choice.subagents,
                    selected: 0,
                    chosen,
                });
                self.modal = Some(ModalState::SubagentPicker);
            }
        } else if choice.skills.len() == 1 {
            let candidate = choice.skills[0].clone();
            self.toast_info(format!("Adding skill '{}'", candidate.name));
            self.request_add_source_skills(choice.source, choice.ref_name, vec![candidate]);
        } else {
            let chosen: BTreeSet<usize> = (0..choice.skills.len()).collect();
            self.source_picker = Some(SourcePicker {
                source: choice.source,
                candidates: choice.skills,
                selected: 0,
                chosen,
            });
            self.modal = Some(ModalState::SourcePicker);
        }
    }

    fn handle_source_kind_picker_key(&mut self, key: KeyEvent) {
        let Some(choice) = self.source_kind_choice.as_mut() else {
            self.modal = None;
            return;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.source_kind_choice = None;
                self.modal = None;
            }
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                choice.selected = (choice.selected + 1).min(1);
            }
            KeyCode::Char('k') | KeyCode::Up | KeyCode::Left => {
                choice.selected = 0;
            }
            KeyCode::Char('s') | KeyCode::Char('S') | KeyCode::Char('1') => {
                self.choose_source_kind(false);
            }
            KeyCode::Char('u') | KeyCode::Char('U') | KeyCode::Char('2') => {
                self.choose_source_kind(true);
            }
            KeyCode::Enter => {
                let subagents = self
                    .source_kind_choice
                    .as_ref()
                    .is_some_and(|choice| choice.selected == 1);
                self.choose_source_kind(subagents);
            }
            _ => {}
        }
    }

    fn open_mcp_add_form(&mut self) {
        self.mcp_add = Some(McpAddForm::default());
        self.modal = Some(ModalState::McpAdd);
    }

    fn open_hook_add_form(&mut self) {
        self.hook_add = Some(HookAddForm::default());
        self.modal = Some(ModalState::HookAdd);
    }

    fn handle_mcp_add_key(&mut self, key: KeyEvent) {
        let Some(mut form) = self.mcp_add.take() else {
            self.modal = None;
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.modal = None;
                return;
            }
            KeyCode::Enter => {
                self.mcp_add = Some(form);
                self.submit_mcp_add();
                return;
            }
            KeyCode::Down | KeyCode::Tab => {
                form.focus = (form.focus + 1) % 6;
                form.error = None;
            }
            KeyCode::Up | KeyCode::BackTab => {
                form.focus = (form.focus + 5) % 6;
                form.error = None;
            }
            _ if form.focus == 5 => match key.code {
                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => {
                    form.allow_missing_binary = !form.allow_missing_binary;
                    form.error = None;
                }
                _ => {}
            },
            _ if form.focus == 1 => match key.code {
                KeyCode::Left => {
                    form.transport = cycle_mcp_transport(form.transport, false);
                    form.error = None;
                }
                KeyCode::Right | KeyCode::Char(' ') => {
                    form.transport = cycle_mcp_transport(form.transport, true);
                    form.error = None;
                }
                _ => {}
            },
            _ => {
                let changed = match form.focus {
                    0 => edit_text_input(&mut form.id, &mut form.id_cursor, &key, true),
                    2 => edit_text_input(&mut form.target, &mut form.target_cursor, &key, true),
                    3 => edit_text_input(
                        &mut form.key_values,
                        &mut form.key_values_cursor,
                        &key,
                        true,
                    ),
                    4 => edit_text_input(&mut form.agents, &mut form.agents_cursor, &key, true),
                    _ => None,
                };
                if let Some(true) = changed {
                    form.error = None;
                }
            }
        }
        self.mcp_add = Some(form);
    }

    fn handle_hook_add_key(&mut self, key: KeyEvent) {
        let Some(mut form) = self.hook_add.take() else {
            self.modal = None;
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.modal = None;
                return;
            }
            KeyCode::Enter => {
                self.hook_add = Some(form);
                self.submit_hook_add();
                return;
            }
            KeyCode::Down | KeyCode::Tab => {
                form.focus = (form.focus + 1) % 5;
                form.error = None;
            }
            KeyCode::Up | KeyCode::BackTab => {
                form.focus = (form.focus + 4) % 5;
                form.error = None;
            }
            _ if form.focus == 1 => match key.code {
                KeyCode::Left => {
                    let idx = HookEvent::ALL
                        .iter()
                        .position(|e| *e == form.event)
                        .unwrap_or(0);
                    form.event =
                        HookEvent::ALL[(idx + HookEvent::ALL.len() - 1) % HookEvent::ALL.len()];
                    form.error = None;
                }
                KeyCode::Right | KeyCode::Char(' ') => {
                    let idx = HookEvent::ALL
                        .iter()
                        .position(|e| *e == form.event)
                        .unwrap_or(0);
                    form.event = HookEvent::ALL[(idx + 1) % HookEvent::ALL.len()];
                    form.error = None;
                }
                _ => {}
            },
            _ => {
                let changed = match form.focus {
                    0 => edit_text_input(&mut form.id, &mut form.id_cursor, &key, true),
                    2 => edit_text_input(&mut form.matcher, &mut form.matcher_cursor, &key, true),
                    3 => edit_text_input(&mut form.command, &mut form.command_cursor, &key, true),
                    4 => edit_text_input(&mut form.agents, &mut form.agents_cursor, &key, true),
                    _ => None,
                };
                if let Some(true) = changed {
                    form.error = None;
                }
            }
        }
        self.hook_add = Some(form);
    }

    fn submit_mcp_add(&mut self) {
        let Some(form) = self.mcp_add.clone() else {
            return;
        };
        let Some(path) = self.base_manifest_path() else {
            if let Some(form) = self.mcp_add.as_mut() {
                form.error = Some("No manifest available for the current scope".into());
            }
            return;
        };
        let _lock = match self.manifest_lock(&path) {
            Ok(lock) => lock,
            Err(e) => {
                if let Some(form) = self.mcp_add.as_mut() {
                    form.error = Some(format!("Failed to lock skm.toml: {e}"));
                }
                return;
            }
        };
        let parsed = (|| -> Result<(String, McpServerSpec), String> {
            let id = form.id.trim().to_string();
            let exists = self
                .status
                .as_ref()
                .is_some_and(|status| status.mcp_rows.iter().any(|row| row.mcp_id == id))
                || Manifest::load(&path)
                    .map(|manifest| manifest.mcp.contains_key(&id))
                    .unwrap_or(false);
            if exists {
                return Err(format!(
                    "MCP server '{id}' already exists; choose a different ID or remove it first"
                ));
            }
            let kv = parse_kv_pairs_input(&form.key_values)?;
            let selection = parse_agent_selection_input(&form.agents, &self.all_agents)?;
            let (command, args, url, env, headers) = match form.transport {
                McpTransport::Stdio => {
                    let mut parts = parse_command_line(&form.target)?;
                    if parts.is_empty() {
                        return Err("command is required for a stdio MCP server".to_string());
                    }
                    let command = parts.remove(0);
                    let env = if kv.is_empty() { None } else { Some(kv) };
                    (
                        Some(command),
                        if parts.is_empty() { None } else { Some(parts) },
                        None,
                        env,
                        None,
                    )
                }
                McpTransport::Http | McpTransport::Sse => {
                    let url = form.target.trim().to_string();
                    if url.is_empty() {
                        return Err("URL is required for an HTTP/SSE MCP server".to_string());
                    }
                    let headers = if kv.is_empty() { None } else { Some(kv) };
                    (None, None, Some(url), None, headers)
                }
            };
            let spec = McpServerSpec {
                transport: Some(form.transport),
                command,
                args,
                url,
                headers,
                env,
                env_file: None,
                agents: Some(selection),
                enabled: None,
                allow_missing_binary: form.allow_missing_binary,
            };
            skm_core::adapters::mcp::validate_mcp_spec(&id, &spec).map_err(|e| e.to_string())?;
            if form.transport == McpTransport::Stdio
                && !form.allow_missing_binary
                && let Some(command) = spec.command.as_deref()
                && !command.contains("${")
                && skm_core::adapters::mcp::mcp_command_on_path_in(
                    &spec,
                    self.workspace_root.as_deref().or(Some(self.cwd.as_path())),
                ) == Some(false)
            {
                return Err(format!(
                    "command '{command}' was not found on PATH; install it first or use a command available to agents"
                ));
            }
            Ok((id, spec))
        })();
        match parsed {
            Ok((id, spec)) => {
                self.push_undo_snapshot(&path);
                if let Err(e) = upsert_mcp_in_manifest(&path, &id, &spec) {
                    self.undo_stack.pop();
                    if let Some(form) = self.mcp_add.as_mut() {
                        form.error = Some(e.to_string());
                    }
                    return;
                }
                let _ = skm_core::mcp_health::clear_cached_mcp_health(
                    &self.paths,
                    self.scope,
                    self.workspace_root.as_deref(),
                    &id,
                );
                self.modal = None;
                self.mcp_add = None;
                self.after_manifest_edit();
                self.toast_info(format!("Added MCP server '{id}'"));
            }
            Err(e) => {
                if let Some(form) = self.mcp_add.as_mut() {
                    form.error = Some(e);
                }
            }
        }
    }

    fn submit_hook_add(&mut self) {
        let Some(form) = self.hook_add.clone() else {
            return;
        };
        let Some(path) = self.base_manifest_path() else {
            if let Some(form) = self.hook_add.as_mut() {
                form.error = Some("No manifest available for the current scope".into());
            }
            return;
        };
        let _lock = match self.manifest_lock(&path) {
            Ok(lock) => lock,
            Err(e) => {
                if let Some(form) = self.hook_add.as_mut() {
                    form.error = Some(format!("Failed to lock skm.toml: {e}"));
                }
                return;
            }
        };
        let parsed = (|| -> Result<(String, HookSpec), String> {
            let id = form.id.trim().to_string();
            skm_core::store::validate_skill_id(&id).map_err(|e| e.to_string())?;
            let exists = self
                .status
                .as_ref()
                .is_some_and(|status| status.hook_rows.iter().any(|row| row.hook_id == id))
                || Manifest::load(&path)
                    .map(|manifest| manifest.hooks.contains_key(&id))
                    .unwrap_or(false);
            if exists {
                return Err(format!(
                    "hook '{id}' already exists; choose a different ID or remove it first"
                ));
            }
            let command = form.command.trim().to_string();
            if command.is_empty() {
                return Err("command is required for a native hook".to_string());
            }
            if skm_core::adapters::mcp::detect_raw_secret_in_value(&command).is_some() {
                return Err(
                    "command appears to contain a raw secret token; use an ${ENV_VAR} environment reference instead"
                        .to_string(),
                );
            }
            let selection = parse_agent_selection_input(&form.agents, &self.all_agents)?;
            let matcher = form.matcher.trim();
            let spec = HookSpec {
                kind: Some(HookKind::Command),
                event: Some(form.event),
                matcher: (!matcher.is_empty()).then(|| matcher.to_string()),
                command: Some(command),
                agents: Some(selection),
                ..Default::default()
            };
            Ok((id, spec))
        })();
        match parsed {
            Ok((id, spec)) => {
                self.push_undo_snapshot(&path);
                if let Err(e) = upsert_hook_in_manifest(&path, &id, &spec) {
                    self.undo_stack.pop();
                    if let Some(form) = self.hook_add.as_mut() {
                        form.error = Some(e.to_string());
                    }
                    return;
                }
                self.modal = None;
                self.hook_add = None;
                self.after_manifest_edit();
                self.toast_info(format!("Added native hook '{id}'"));
            }
            Err(e) => {
                if let Some(form) = self.hook_add.as_mut() {
                    form.error = Some(e);
                }
            }
        }
    }

    fn handle_matrix_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('d') {
            self.scroll_preview(10);
            return;
        }
        if ctrl && key.code == KeyCode::Char('u') {
            self.scroll_preview(-10);
            return;
        }
        match key.code {
            KeyCode::PageDown => self.scroll_preview(10),
            KeyCode::PageUp => self.scroll_preview(-10),
            KeyCode::Char('J') => self.scroll_preview(2),
            KeyCode::Char('K') => self.scroll_preview(-2),
            KeyCode::Char('/') => {
                self.filter_editing = true;
                self.filter_cursor = self.filter.graphemes(true).count();
            }
            KeyCode::Char('+') | KeyCode::Char('n') => {
                self.set_tab(Tab::Discover);
            }
            KeyCode::Char('p') => {
                self.preview_visible = !self.preview_visible;
                self.reset_preview_scroll();
            }
            KeyCode::Char(' ') => self.toggle_focused_agent(),
            KeyCode::Char('a') => self.toggle_all_agents_focused(),
            KeyCode::Char('d') => self.stage_remove_focused_skill(),
            KeyCode::Char('e') => {
                if let Some(row) = self.selected_skill_row() {
                    self.request_open_skill(row.skill_id);
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                let len = self.filtered_skill_indices().len();
                if len > 0 {
                    self.selected_skill = (self.selected_skill + 1).min(len - 1);
                    self.reset_preview_scroll();
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected_skill = self.selected_skill.saturating_sub(1);
                self.reset_preview_scroll();
            }
            KeyCode::Char('l') | KeyCode::Right => {
                let len = self.visible_agents().len();
                if len > 0 {
                    self.selected_agent = (self.selected_agent + 1).min(len - 1);
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                self.selected_agent = self.selected_agent.saturating_sub(1);
            }
            KeyCode::Enter => {
                self.preview_visible = true;
            }
            _ => {}
        }
    }

    fn handle_discover_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Up => {
                if !self.discover.results.is_empty() {
                    let next = self.discover.selected_result.saturating_sub(1);
                    if next != self.discover.selected_result {
                        self.discover.selected_result = next;
                        self.schedule_discover_preview();
                    }
                }
            }
            KeyCode::Down => {
                if !self.discover.results.is_empty() {
                    let next =
                        (self.discover.selected_result + 1).min(self.discover.results.len() - 1);
                    if next != self.discover.selected_result {
                        self.discover.selected_result = next;
                        self.schedule_discover_preview();
                    }
                }
            }
            KeyCode::Enter => match self.discover.focus {
                DiscoverFocus::Source => self.request_discover_source(),
                DiscoverFocus::Search => {
                    let q = self.discover.query.trim().to_string();
                    if q.starts_with("preset:") || skm_core::registry::looks_like_git_or_local(&q) {
                        self.request_discover_source_raw(q);
                    } else if self.discover.results.is_empty()
                        || self.discover.last_sent_query != self.discover.query
                    {
                        self.request_search();
                    } else if let Some(hit) = self
                        .discover
                        .results
                        .get(self.discover.selected_result)
                        .cloned()
                    {
                        self.request_add_registry_skill(hit.provider_id, hit.entry);
                    }
                }
            },
            KeyCode::Esc => match self.discover.focus {
                DiscoverFocus::Source => self.discover.focus = DiscoverFocus::Search,
                DiscoverFocus::Search => {
                    if !self.discover.query.is_empty() {
                        self.discover.query.clear();
                        self.discover.query_cursor = 0;
                        self.discover.last_sent_query.clear();
                        self.discover.last_edit = None;
                        self.invalidate_discover_query_change();
                    } else {
                        self.set_tab(Tab::Matrix);
                    }
                }
            },
            KeyCode::Char('p') if ctrl && !alt && self.discover.focus == DiscoverFocus::Search => {
                self.preview_visible = !self.preview_visible;
                if self.preview_visible {
                    if !self.discover.results.is_empty()
                        && self.discover.preview.is_none()
                        && !self.discover.preview_loading
                    {
                        self.request_discover_preview();
                    }
                } else {
                    self.discover.preview_loading = false;
                    self.discover.preview_request = None;
                    self.discover.preview_last_move = None;
                }
            }
            KeyCode::Char('g') if ctrl && !alt => {
                let id = self.next_id();
                self.discover.public_index_request = Some(id);
                self.commands.push_back(Command::SetPublicIndex {
                    request_id: id,
                    enabled: !self.discover.public_index_configured,
                });
            }
            _ => {
                let changed = match self.discover.focus {
                    DiscoverFocus::Search => edit_text_input(
                        &mut self.discover.query,
                        &mut self.discover.query_cursor,
                        &key,
                        false,
                    ),
                    DiscoverFocus::Source => edit_text_input(
                        &mut self.discover.source_input,
                        &mut self.discover.source_cursor,
                        &key,
                        false,
                    ),
                };
                if let Some(true) = changed {
                    match self.discover.focus {
                        DiscoverFocus::Search => {
                            self.discover.last_edit = Some(Instant::now());
                            self.invalidate_discover_query_change();
                        }
                        DiscoverFocus::Source => {
                            self.discover.source_error = None;
                        }
                    }
                }
            }
        }
    }

    fn handle_agents_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                let len = self.agent_rows().len();
                if len > 0 {
                    self.agents_selected = (self.agents_selected + 1).min(len - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.agents_selected = self.agents_selected.saturating_sub(1);
            }
            KeyCode::Char('a') => {
                self.agents_show_undetected = !self.agents_show_undetected;
                self.clamp_selection();
            }
            KeyCode::Char('p') => {
                let agents = self.agent_rows();
                if let Some(agent) = agents.get(self.agents_selected) {
                    let id = agent.id().to_string();
                    let action = if agent.state == AgentState::Pinned {
                        OverrideAction::Unpin
                    } else {
                        OverrideAction::Pin
                    };
                    self.request_override(id, action);
                }
            }
            KeyCode::Char('i') => {
                let agents = self.agent_rows();
                if let Some(agent) = agents.get(self.agents_selected) {
                    let id = agent.id().to_string();
                    let action = if agent.state == AgentState::Ignored {
                        OverrideAction::Unignore
                    } else {
                        OverrideAction::Ignore
                    };
                    self.request_override(id, action);
                }
            }
            KeyCode::Char('o') => {
                let agents = self.agent_rows();
                if let Some(agent) = agents.get(self.agents_selected) {
                    let id = agent.id().to_string();
                    self.request_open_toml(id);
                }
            }
            _ => {}
        }
    }

    fn handle_doctor_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                let len = self
                    .doctor
                    .as_ref()
                    .map(|d| d.diagnostics.len())
                    .unwrap_or(0);
                if len > 0 {
                    self.doctor_selected = (self.doctor_selected + 1).min(len - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.doctor_selected = self.doctor_selected.saturating_sub(1);
            }
            KeyCode::Char('f') => self.request_doctor_fix(),
            KeyCode::Char('i') => {
                self.modal = Some(ModalState::ImportPreview);
                self.import_preview_request = None;
                self.import_selected.clear();
                self.import_cursor = 0;
                self.request_import_preview();
            }
            _ => {}
        }
    }

    fn handle_mcp_key(&mut self, key: KeyEvent) {
        if !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('+') | KeyCode::Char('n'))
        {
            self.open_mcp_add_form();
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('d') {
            self.scroll_preview(10);
            return;
        }
        if ctrl && key.code == KeyCode::Char('u') {
            self.scroll_preview(-10);
            return;
        }
        match key.code {
            KeyCode::PageDown => self.scroll_preview(10),
            KeyCode::PageUp => self.scroll_preview(-10),
            KeyCode::Char('J') => self.scroll_preview(2),
            KeyCode::Char('K') => self.scroll_preview(-2),
            KeyCode::Char('p') => {
                self.preview_visible = !self.preview_visible;
                self.reset_preview_scroll();
            }
            KeyCode::Enter => {
                self.preview_visible = true;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                let len = self.mcp_rows().len();
                if len > 0 {
                    self.selected_mcp = (self.selected_mcp + 1).min(len - 1);
                    self.reset_preview_scroll();
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected_mcp = self.selected_mcp.saturating_sub(1);
                self.reset_preview_scroll();
            }
            KeyCode::Char('l') | KeyCode::Right => {
                let len = self.visible_agents().len();
                if len > 0 {
                    self.selected_mcp_agent = (self.selected_mcp_agent + 1).min(len - 1);
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                self.selected_mcp_agent = self.selected_mcp_agent.saturating_sub(1);
            }
            KeyCode::Char(' ') => self.toggle_focused_mcp_agent(),
            KeyCode::Char('a') => self.toggle_all_mcp_agents(),
            KeyCode::Char('d') => self.stage_remove_focused_mcp(),
            _ => {}
        }
    }

    fn toggle_focused_mcp_agent(&mut self) {
        let Some(row) = self.selected_mcp_row() else {
            return;
        };
        if row.is_removed {
            self.toast_error("MCP server is staged for removal; press u to undo");
            return;
        }
        let agents = self.visible_agents();
        let Some(agent) = agents.get(self.selected_mcp_agent).copied() else {
            self.toast_error("No visible agent selected");
            return;
        };
        let agent_id = agent.id().to_string();
        if !agent.supports_mcp() {
            self.toast_error(format!("Agent '{agent_id}' does not support MCP configs"));
            return;
        }
        if !agent.state.included_in_sync() {
            self.toast_error(format!(
                "Agent '{agent_id}' is passive in this scope; pin it in Agents (3) first"
            ));
            return;
        }
        let current = row.agent_selection.unwrap_or(AgentSelection::All);
        let next = toggle_agent_in_selection(&current, &agent_id);
        if next == current {
            return;
        }
        let Some(base_path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&base_path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let Some(path) = self.mcp_manifest_path(&row.mcp_id) else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        self.push_undo_snapshot(&path);
        if let Err(e) = set_mcp_agents_in_manifest(&path, &row.mcp_id, &next) {
            self.undo_stack.pop();
            self.toast_error(format!("Failed to update skm.toml: {e}"));
            return;
        }
        if let Some(detail) = self.mcp_details.get_mut(&row.mcp_id) {
            detail.agent_selection = next;
        }
        self.after_manifest_edit();
    }

    fn toggle_all_mcp_agents(&mut self) {
        let Some(row) = self.selected_mcp_row() else {
            return;
        };
        if row.is_removed {
            self.toast_error("MCP server is staged for removal; press u to undo");
            return;
        }
        let active_ids: Vec<String> = self
            .visible_agents()
            .into_iter()
            .filter(|a| a.state.included_in_sync() && a.supports_mcp())
            .map(|a| a.id().to_string())
            .collect();
        if active_ids.is_empty() {
            self.toast_error("No active MCP-capable agents available");
            return;
        }
        let current = row.agent_selection.unwrap_or(AgentSelection::All);
        let next = toggle_all_agents_selection(&current, &active_ids);
        if next == current {
            return;
        }
        let Some(base_path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&base_path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let Some(path) = self.mcp_manifest_path(&row.mcp_id) else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        self.push_undo_snapshot(&path);
        if let Err(e) = set_mcp_agents_in_manifest(&path, &row.mcp_id, &next) {
            self.undo_stack.pop();
            self.toast_error(format!("Failed to update skm.toml: {e}"));
            return;
        }
        self.after_manifest_edit();
    }

    fn stage_remove_focused_mcp(&mut self) {
        let Some(row) = self.selected_mcp_row() else {
            return;
        };
        if row.is_removed {
            self.toast_info("MCP server is already staged for removal");
            return;
        }
        let Some(path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let detail = self.mcp_details.get(&row.mcp_id).cloned();
        let base_manifest = match Manifest::load(&path) {
            Ok(m) => m,
            Err(e) => {
                self.toast_error(format!("Failed to read manifest: {e}"));
                return;
            }
        };
        let in_base = base_manifest.mcp.contains_key(&row.mcp_id);
        let from_preset = detail.as_ref().and_then(|d| d.from_preset.as_deref());
        let local_override = detail.as_ref().is_some_and(|d| d.is_local_override);
        let (target_path, remove_via_disable) = match self.resolve_remove_target(
            &path,
            &base_manifest,
            in_base,
            from_preset,
            local_override,
            |m| m.mcp.contains_key(&row.mcp_id),
        ) {
            Ok(target) => target,
            Err(e) => {
                self.toast_error(e);
                return;
            }
        };
        self.push_undo_snapshot(&target_path);
        let result = if !remove_via_disable {
            remove_mcp_from_manifest(&target_path, &row.mcp_id).map(|_| ())
        } else {
            set_mcp_enabled_in_manifest(&target_path, &row.mcp_id, false)
        };
        if let Err(e) = result {
            self.undo_stack.pop();
            self.toast_error(format!(
                "Failed to update {}: {e}",
                Self::manifest_display_name(&target_path)
            ));
            return;
        }
        self.after_manifest_edit();
    }

    fn handle_hooks_key(&mut self, key: KeyEvent) {
        if !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('+') | KeyCode::Char('n'))
        {
            self.open_hook_add_form();
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('d') {
            self.scroll_preview(10);
            return;
        }
        if ctrl && key.code == KeyCode::Char('u') {
            self.scroll_preview(-10);
            return;
        }
        match key.code {
            KeyCode::PageDown => self.scroll_preview(10),
            KeyCode::PageUp => self.scroll_preview(-10),
            KeyCode::Char('J') => self.scroll_preview(2),
            KeyCode::Char('K') => self.scroll_preview(-2),
            KeyCode::Char('p') => {
                self.preview_visible = !self.preview_visible;
                self.reset_preview_scroll();
            }
            KeyCode::Enter => {
                self.preview_visible = true;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                let len = self.hook_items().len();
                if len > 0 {
                    self.selected_hook = (self.selected_hook + 1).min(len - 1);
                    self.reset_preview_scroll();
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected_hook = self.selected_hook.saturating_sub(1);
                self.reset_preview_scroll();
            }
            KeyCode::Char('l') | KeyCode::Right => {
                let len = self.visible_agents().len();
                if len > 0 {
                    self.selected_hook_agent = (self.selected_hook_agent + 1).min(len - 1);
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                self.selected_hook_agent = self.selected_hook_agent.saturating_sub(1);
            }
            KeyCode::Char(' ') => self.toggle_focused_hook(),
            KeyCode::Char('a') => self.toggle_all_hook_agents(),
            KeyCode::Char('d') => self.stage_remove_focused_hook(),
            _ => {}
        }
    }

    fn handle_recipes_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('d') {
            self.scroll_preview(10);
            return;
        }
        if ctrl && key.code == KeyCode::Char('u') {
            self.scroll_preview(-10);
            return;
        }
        match key.code {
            KeyCode::PageDown => self.scroll_preview(10),
            KeyCode::PageUp => self.scroll_preview(-10),
            KeyCode::Char('J') => self.scroll_preview(2),
            KeyCode::Char('K') => self.scroll_preview(-2),
            KeyCode::Char('p') => {
                self.preview_visible = !self.preview_visible;
                self.reset_preview_scroll();
            }
            KeyCode::Enter => {
                self.preview_visible = true;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                let len = self.recipe_items().len();
                if len > 0 {
                    self.selected_recipe = (self.selected_recipe + 1).min(len - 1);
                    self.reset_preview_scroll();
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected_recipe = self.selected_recipe.saturating_sub(1);
                self.reset_preview_scroll();
            }
            KeyCode::Char('l') | KeyCode::Right => {
                let len = self.visible_agents().len();
                if len > 0 {
                    self.selected_recipe_agent = (self.selected_recipe_agent + 1).min(len - 1);
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                self.selected_recipe_agent = self.selected_recipe_agent.saturating_sub(1);
            }
            KeyCode::Char(' ') => self.toggle_focused_recipe(),
            KeyCode::Char('d') => self.stage_remove_focused_recipe(),
            _ => {}
        }
    }

    fn handle_subagents_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('d') {
            self.scroll_preview(10);
            return;
        }
        if ctrl && key.code == KeyCode::Char('u') {
            self.scroll_preview(-10);
            return;
        }
        match key.code {
            KeyCode::PageDown => self.scroll_preview(10),
            KeyCode::PageUp => self.scroll_preview(-10),
            KeyCode::Char('J') => self.scroll_preview(2),
            KeyCode::Char('K') => self.scroll_preview(-2),
            KeyCode::Char('/') => {
                self.filter_editing = true;
                self.filter_cursor = self.filter.graphemes(true).count();
            }
            KeyCode::Char('p') => {
                self.preview_visible = !self.preview_visible;
                self.reset_preview_scroll();
            }
            KeyCode::Enter => {
                self.preview_visible = true;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                let len = self.filtered_subagent_rows().len();
                if len > 0 {
                    self.selected_subagent = (self.selected_subagent + 1).min(len - 1);
                    self.reset_preview_scroll();
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected_subagent = self.selected_subagent.saturating_sub(1);
                self.reset_preview_scroll();
            }
            KeyCode::Char('l') | KeyCode::Right => {
                let len = self.visible_agents().len();
                if len > 0 {
                    self.selected_subagent_agent = (self.selected_subagent_agent + 1).min(len - 1);
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                self.selected_subagent_agent = self.selected_subagent_agent.saturating_sub(1);
            }
            KeyCode::Char(' ') => self.toggle_focused_subagent_agent(),
            KeyCode::Char('a') => self.toggle_all_subagent_agents(),
            KeyCode::Char('d') => self.stage_remove_focused_subagent(),
            _ => {}
        }
    }

    fn toggle_focused_subagent_agent(&mut self) {
        let Some(row) = self.selected_subagent_row() else {
            return;
        };
        if row.is_removed {
            self.toast_error("Subagent is staged for removal; press u to undo");
            return;
        }
        let agents = self.visible_agents();
        let Some(agent) = agents.get(self.selected_subagent_agent).copied() else {
            self.toast_error("No visible agent selected");
            return;
        };
        let agent_id = agent.id().to_string();
        if !agent.supports_subagents() {
            self.toast_error(format!("Agent '{agent_id}' does not support subagents"));
            return;
        }
        if !agent.state.included_in_sync() {
            self.toast_error(format!(
                "Agent '{agent_id}' is passive in this scope; pin it in Agents (3) first"
            ));
            return;
        }
        let current = row.agent_selection.clone().unwrap_or(AgentSelection::All);
        let next = toggle_agent_in_selection(&current, &agent_id);
        if next == current {
            return;
        }
        let Some(base_path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&base_path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let Some(path) = self.subagent_manifest_path(&row.subagent_id) else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        self.push_undo_snapshot(&path);
        if let Err(e) = set_subagent_agents_in_manifest(&path, &row.subagent_id, &next) {
            self.undo_stack.pop();
            self.toast_error(format!("Failed to update skm.toml: {e}"));
            return;
        }
        if let Some(detail) = self.subagent_details.get_mut(&row.subagent_id) {
            detail.agent_selection = next;
        }
        self.after_manifest_edit();
    }

    fn toggle_all_subagent_agents(&mut self) {
        let Some(row) = self.selected_subagent_row() else {
            return;
        };
        if row.is_removed {
            self.toast_error("Subagent is staged for removal; press u to undo");
            return;
        }
        let active_ids: Vec<String> = self
            .visible_agents()
            .into_iter()
            .filter(|a| a.state.included_in_sync() && a.supports_subagents())
            .map(|a| a.id().to_string())
            .collect();
        if active_ids.is_empty() {
            self.toast_error("No active subagent-capable agents available");
            return;
        }
        let current = row.agent_selection.clone().unwrap_or(AgentSelection::All);
        let next = toggle_all_agents_selection(&current, &active_ids);
        if next == current {
            return;
        }
        let Some(base_path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&base_path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let Some(path) = self.subagent_manifest_path(&row.subagent_id) else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        self.push_undo_snapshot(&path);
        if let Err(e) = set_subagent_agents_in_manifest(&path, &row.subagent_id, &next) {
            self.undo_stack.pop();
            self.toast_error(format!("Failed to update skm.toml: {e}"));
            return;
        }
        if let Some(detail) = self.subagent_details.get_mut(&row.subagent_id) {
            detail.agent_selection = next;
        }
        self.after_manifest_edit();
    }

    fn stage_remove_focused_subagent(&mut self) {
        let Some(row) = self.selected_subagent_row() else {
            return;
        };
        if row.is_removed {
            self.toast_info("Subagent is already staged for removal");
            return;
        }
        let Some(path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let detail = self.subagent_details.get(&row.subagent_id).cloned();
        let base_manifest = match Manifest::load(&path) {
            Ok(m) => m,
            Err(e) => {
                self.toast_error(format!("Failed to read manifest: {e}"));
                return;
            }
        };
        let in_base = base_manifest.subagents.contains_key(&row.subagent_id);
        let from_preset = detail.as_ref().and_then(|d| d.from_preset.as_deref());
        let local_override = detail.as_ref().is_some_and(|d| d.is_local_override);
        let (target_path, remove_via_disable) = match self.resolve_remove_target(
            &path,
            &base_manifest,
            in_base,
            from_preset,
            local_override,
            |m| m.subagents.contains_key(&row.subagent_id),
        ) {
            Ok(target) => target,
            Err(e) => {
                self.toast_error(e);
                return;
            }
        };
        self.push_undo_snapshot(&target_path);
        let result = if !remove_via_disable {
            remove_subagent_from_manifest(&target_path, &row.subagent_id).map(|_| ())
        } else {
            set_subagent_enabled_in_manifest(&target_path, &row.subagent_id, false)
        };
        if let Err(e) = result {
            self.undo_stack.pop();
            self.toast_error(format!(
                "Failed to update {}: {e}",
                Self::manifest_display_name(&target_path)
            ));
            return;
        }
        if self.selected_subagent > 0
            && self.filtered_subagent_rows().len() <= self.selected_subagent
        {
            self.selected_subagent -= 1;
        }
        self.after_manifest_edit();
    }

    fn toggle_focused_recipe(&mut self) {
        let Some(item) = self.selected_recipe_item() else {
            return;
        };
        let Some(path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        match item {
            HookListItem::AvailableRecipe { recipe, .. } => {
                let id = recipe.descriptor.id.clone();
                self.request_preview_recipe_action(
                    path,
                    id.clone(),
                    id,
                    skm_core::engine::plan::RecipeAction::Install,
                    false,
                    true,
                );
            }
            HookListItem::Configured { is_removed, .. } => {
                if is_removed {
                    self.toast_error("Recipe is staged for removal; press u to undo");
                    return;
                }
                self.stage_remove_focused_recipe();
            }
        }
    }

    fn stage_remove_focused_recipe(&mut self) {
        let Some(HookListItem::Configured {
            row, is_removed, ..
        }) = self.selected_recipe_item()
        else {
            return;
        };
        if is_removed {
            self.toast_info("Recipe is already staged for removal");
            return;
        }
        let Some(path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let detail = self.hook_details.get(&row.hook_id).cloned();
        let base_manifest = match Manifest::load(&path) {
            Ok(m) => m,
            Err(e) => {
                self.toast_error(format!("Failed to read manifest: {e}"));
                return;
            }
        };
        let from_preset = detail.as_ref().and_then(|d| d.from_preset.as_deref());
        let local_override = detail.as_ref().is_some_and(|d| d.is_local_override);
        let use_recipes_section = row.artifact_kind == ArtifactKind::Recipe;
        let in_base = if use_recipes_section {
            base_manifest.recipes.contains_key(&row.hook_id)
        } else {
            base_manifest.hooks.contains_key(&row.hook_id)
        };
        let (target_path, remove_via_disable) = match self.resolve_remove_target(
            &path,
            &base_manifest,
            in_base,
            from_preset,
            local_override,
            |m| {
                if use_recipes_section {
                    m.recipes.contains_key(&row.hook_id)
                } else {
                    m.hooks.contains_key(&row.hook_id)
                }
            },
        ) {
            Ok(target) => target,
            Err(e) => {
                self.toast_error(e);
                return;
            }
        };
        let recipe_id = row.recipe_id.clone().unwrap_or_else(|| row.hook_id.clone());
        self.request_preview_recipe_action(
            target_path,
            row.hook_id.clone(),
            recipe_id,
            skm_core::engine::plan::RecipeAction::Uninstall,
            remove_via_disable,
            use_recipes_section,
        );
    }

    fn toggle_focused_hook(&mut self) {
        let Some(item) = self.selected_hook_item() else {
            return;
        };
        let Some(path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        match item {
            HookListItem::AvailableRecipe { recipe, .. } => {
                let id = recipe.descriptor.id.clone();
                self.request_preview_recipe_action(
                    path,
                    id.clone(),
                    id,
                    skm_core::engine::plan::RecipeAction::Install,
                    false,
                    true,
                );
            }
            HookListItem::Configured {
                row,
                is_removed,
                agent_selection,
            } => {
                if is_removed {
                    self.toast_error("Hook is staged for removal; press u to undo");
                    return;
                }
                if row.kind == HookKind::Recipe {
                    // Toggle recipe off by removing/disabling from manifest
                    self.stage_remove_focused_hook();
                    return;
                }
                let agents = self.visible_agents();
                let Some(agent) = agents.get(self.selected_hook_agent).copied() else {
                    self.toast_error("No visible agent selected");
                    return;
                };
                let agent_id = agent.id().to_string();
                if !agent.supports_native_hooks() {
                    self.toast_error(format!(
                        "Agent '{agent_id}' uses plugin-only hook driver ({}); native command hooks are unsupported",
                        agent.hooks_driver().unwrap_or("none")
                    ));
                    return;
                }
                if !agent.state.included_in_sync() {
                    self.toast_error(format!(
                        "Agent '{agent_id}' is passive in this scope; pin it in Agents (3) first"
                    ));
                    return;
                }
                let current = agent_selection.unwrap_or(AgentSelection::All);
                let next = toggle_agent_in_selection(&current, &agent_id);
                if next == current {
                    return;
                }
                let _lock = match self.manifest_lock(&path) {
                    Ok(lock) => lock,
                    Err(e) => {
                        self.toast_error(format!("Failed to lock skm.toml: {e}"));
                        return;
                    }
                };
                let path = self.hook_manifest_path(&row.hook_id).unwrap_or(path);
                self.push_undo_snapshot(&path);
                if let Err(e) = set_hook_agents_in_manifest(&path, &row.hook_id, &next) {
                    self.undo_stack.pop();
                    self.toast_error(format!("Failed to update skm.toml: {e}"));
                    return;
                }
                self.after_manifest_edit();
            }
        }
    }

    fn toggle_all_hook_agents(&mut self) {
        let Some(HookListItem::Configured {
            row,
            is_removed,
            agent_selection,
        }) = self.selected_hook_item()
        else {
            return;
        };
        if is_removed || row.kind != HookKind::Command {
            return;
        }
        let active_ids: Vec<String> = self
            .visible_agents()
            .into_iter()
            .filter(|a| a.state.included_in_sync() && a.supports_native_hooks())
            .map(|a| a.id().to_string())
            .collect();
        if active_ids.is_empty() {
            self.toast_error("No active agents with native hook driver support");
            return;
        }
        let current = agent_selection.unwrap_or(AgentSelection::All);
        let next = toggle_all_agents_selection(&current, &active_ids);
        if next == current {
            return;
        }
        let Some(base_path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&base_path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let Some(path) = self.hook_manifest_path(&row.hook_id) else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        self.push_undo_snapshot(&path);
        if let Err(e) = set_hook_agents_in_manifest(&path, &row.hook_id, &next) {
            self.undo_stack.pop();
            self.toast_error(format!("Failed to update skm.toml: {e}"));
            return;
        }
        self.after_manifest_edit();
    }

    fn stage_remove_focused_hook(&mut self) {
        let Some(HookListItem::Configured {
            row, is_removed, ..
        }) = self.selected_hook_item()
        else {
            return;
        };
        if is_removed {
            self.toast_info("Hook is already staged for removal");
            return;
        }
        let Some(path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
        };
        let _lock = match self.manifest_lock(&path) {
            Ok(lock) => lock,
            Err(e) => {
                self.toast_error(format!("Failed to lock skm.toml: {e}"));
                return;
            }
        };
        let detail = self.hook_details.get(&row.hook_id).cloned();
        let base_manifest = match Manifest::load(&path) {
            Ok(m) => m,
            Err(e) => {
                self.toast_error(format!("Failed to read manifest: {e}"));
                return;
            }
        };
        let in_base = base_manifest.hooks.contains_key(&row.hook_id);
        let from_preset = detail.as_ref().and_then(|d| d.from_preset.as_deref());
        let local_override = detail.as_ref().is_some_and(|d| d.is_local_override);
        let (target_path, remove_via_disable) = match self.resolve_remove_target(
            &path,
            &base_manifest,
            in_base,
            from_preset,
            local_override,
            |m| m.hooks.contains_key(&row.hook_id),
        ) {
            Ok(target) => target,
            Err(e) => {
                self.toast_error(e);
                return;
            }
        };
        if row.kind == HookKind::Recipe {
            let recipe_id = row.recipe_id.clone().unwrap_or_else(|| row.hook_id.clone());
            self.request_preview_recipe_action(
                target_path,
                row.hook_id.clone(),
                recipe_id,
                skm_core::engine::plan::RecipeAction::Uninstall,
                remove_via_disable,
                false,
            );
            return;
        }
        self.push_undo_snapshot(&target_path);
        let result = if !remove_via_disable {
            remove_hook_from_manifest(&target_path, &row.hook_id).map(|_| ())
        } else {
            set_hook_enabled_in_manifest(&target_path, &row.hook_id, false)
        };
        if let Err(e) = result {
            self.undo_stack.pop();
            self.toast_error(format!(
                "Failed to update {}: {e}",
                Self::manifest_display_name(&target_path)
            ));
            return;
        }
        self.after_manifest_edit();
    }

    pub fn on_tick_at(&mut self, now: Instant) {
        self.tick = self.tick.wrapping_add(1);
        if self.auto_check_updates
            && !self.pending_auto_update_check
            && !self.refreshing
            && !self.applying
            && self.modal.is_none()
            && !self.checking_updates
            && !self.updating
            && self
                .last_update_check_attempt
                .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(15 * 60))
        {
            self.request_automatic_update_check();
        }
        let q = self.discover.query.trim();
        let is_direct_source =
            q.starts_with("preset:") || skm_core::registry::looks_like_git_or_local(q);
        if self.tab == Tab::Discover
            && self.discover.focus == DiscoverFocus::Search
            && !q.is_empty()
            && !is_direct_source
            && self.discover.last_sent_query != self.discover.query
            && self
                .discover
                .last_edit
                .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(200))
        {
            self.request_search();
        }
        if self.tab == Tab::Discover
            && !self.discover.results.is_empty()
            && self
                .discover
                .preview_last_move
                .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(200))
        {
            self.request_discover_preview();
        }
    }
}

fn cursor_byte_index(text: &str, grapheme_cursor: usize) -> usize {
    text.grapheme_indices(true)
        .nth(grapheme_cursor)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len())
}

fn clamp_input_cursor(text: &str, cursor: &mut usize) {
    *cursor = (*cursor).min(text.graphemes(true).count());
}

fn insert_text_at_cursor(text: &mut String, cursor: &mut usize, insert: &str) {
    clamp_input_cursor(text, cursor);
    let byte = cursor_byte_index(text, *cursor);
    text.insert_str(byte, insert);
    *cursor += insert.graphemes(true).count();
}

fn delete_prev_char(text: &mut String, cursor: &mut usize) -> bool {
    clamp_input_cursor(text, cursor);
    if *cursor == 0 {
        return false;
    }
    let start = cursor_byte_index(text, *cursor - 1);
    let end = cursor_byte_index(text, *cursor);
    text.replace_range(start..end, "");
    *cursor -= 1;
    true
}

fn delete_next_char(text: &mut String, cursor: &mut usize) -> bool {
    clamp_input_cursor(text, cursor);
    let len = text.graphemes(true).count();
    if *cursor >= len {
        return false;
    }
    let start = cursor_byte_index(text, *cursor);
    let end = cursor_byte_index(text, *cursor + 1);
    text.replace_range(start..end, "");
    true
}

fn delete_prev_word(text: &mut String, cursor: &mut usize) -> bool {
    clamp_input_cursor(text, cursor);
    let mut boundaries: Vec<usize> = text.grapheme_indices(true).map(|(idx, _)| idx).collect();
    boundaries.push(text.len());
    let end = *cursor;
    let is_ws = |idx: usize| {
        text[boundaries[idx]..boundaries[idx + 1]]
            .chars()
            .all(char::is_whitespace)
    };
    let mut idx = end;
    while idx > 0 && is_ws(idx - 1) {
        idx -= 1;
    }
    while idx > 0 && !is_ws(idx - 1) {
        idx -= 1;
    }
    if idx == end {
        return false;
    }
    text.replace_range(boundaries[idx]..boundaries[end], "");
    *cursor = idx;
    true
}

fn sanitize_pasted_input(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' | '\t' | '\u{2028}' | '\u{2029}' => out.push(' '),
            c if c.is_control()
                || matches!(
                    c,
                    '\u{061C}'
                        | '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{FEFF}'
                ) => {}
            c => out.push(c),
        }
    }
    out
}

/// Applies one editing key to a single-line text input. Returns `Some(changed)` when the key
/// was consumed (`changed` indicates whether the text changed), or `None` if the caller should
/// handle the key.
fn edit_text_input(
    text: &mut String,
    cursor: &mut usize,
    key: &KeyEvent,
    allow_ctrl_u_clear: bool,
) -> Option<bool> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Left => {
            clamp_input_cursor(text, cursor);
            *cursor = cursor.saturating_sub(1);
            Some(false)
        }
        KeyCode::Right => {
            clamp_input_cursor(text, cursor);
            *cursor = (*cursor + 1).min(text.graphemes(true).count());
            Some(false)
        }
        KeyCode::Home => {
            *cursor = 0;
            Some(false)
        }
        KeyCode::End => {
            *cursor = text.graphemes(true).count();
            Some(false)
        }
        KeyCode::Delete => Some(delete_next_char(text, cursor)),
        KeyCode::Backspace => Some(delete_prev_char(text, cursor)),
        KeyCode::Char(c) if ctrl && alt && !c.is_control() => {
            // AltGr on Windows layouts arrives as Ctrl+Alt plus a printable character.
            insert_text_at_cursor(text, cursor, &c.to_string());
            Some(true)
        }
        KeyCode::Char(c) if ctrl && !alt => match c.to_ascii_lowercase() {
            'a' => {
                *cursor = 0;
                Some(false)
            }
            'e' => {
                *cursor = text.graphemes(true).count();
                Some(false)
            }
            'w' => Some(delete_prev_word(text, cursor)),
            'k' => {
                clamp_input_cursor(text, cursor);
                let byte = cursor_byte_index(text, *cursor);
                if byte < text.len() {
                    text.truncate(byte);
                    Some(true)
                } else {
                    Some(false)
                }
            }
            'u' if allow_ctrl_u_clear => {
                if text.is_empty() {
                    Some(false)
                } else {
                    text.clear();
                    *cursor = 0;
                    Some(true)
                }
            }
            _ => None,
        },
        KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
            insert_text_at_cursor(text, cursor, &c.to_string());
            Some(true)
        }
        _ => None,
    }
}

fn summarize_agent_op(verb: &str, preposition: &str, id: &str, agents: &[String]) -> String {
    if agents.is_empty() {
        format!("{verb} '{id}'")
    } else {
        format!("{verb} '{id}' {preposition} {}", agents.join(", "))
    }
}

fn summarize_applied_ops(plan: &SyncPlan) -> Option<String> {
    enum Item {
        Agent {
            verb: &'static str,
            preposition: &'static str,
            id: String,
            agents: Vec<String>,
        },
        Text(String),
    }
    let mut merged: Vec<Item> = Vec::new();
    let push_agent = |merged: &mut Vec<Item>,
                      verb: &'static str,
                      preposition: &'static str,
                      id: &str,
                      agents: &[String]| {
        if let Some(Item::Agent {
            agents: existing_agents,
            ..
        }) = merged.iter_mut().find(|item| {
            matches!(
                item,
                Item::Agent { verb: v, preposition: p, id: existing, .. }
                    if *v == verb && *p == preposition && existing == id
            )
        }) {
            for agent in agents {
                if !existing_agents.contains(agent) {
                    existing_agents.push(agent.clone());
                }
            }
        } else {
            merged.push(Item::Agent {
                verb,
                preposition,
                id: id.to_string(),
                agents: agents.to_vec(),
            });
        }
    };
    for op in &plan.ops {
        match op {
            SyncOp::Install {
                artifact_id,
                agent_ids,
                ..
            } => push_agent(&mut merged, "Installed", "for", artifact_id, agent_ids),
            SyncOp::Update {
                artifact_id,
                agent_ids,
                ..
            } => push_agent(&mut merged, "Updated", "for", artifact_id, agent_ids),
            SyncOp::Remove {
                artifact_id,
                agent_ids,
                ..
            } => push_agent(&mut merged, "Removed", "from", artifact_id, agent_ids),
            SyncOp::Adopt {
                artifact_id,
                agent_ids,
                ..
            } => push_agent(&mut merged, "Adopted", "for", artifact_id, agent_ids),
            SyncOp::UpdateGitExclude { .. } => {
                merged.push(Item::Text("Updated Git exclude entries".to_string()));
            }
            SyncOp::PatchConfig {
                artifact_kind,
                artifact_ids,
                agent_ids,
                ..
            } => {
                let kind = match artifact_kind {
                    ArtifactKind::Skill => "skill config",
                    ArtifactKind::Subagent => "subagent config",
                    ArtifactKind::Mcp => "MCP config",
                    ArtifactKind::Hook => "hook config",
                    ArtifactKind::Recipe => "recipe config",
                };
                let mut line = artifact_ids
                    .first()
                    .map(|id| format!("Updated {kind} for '{id}'"))
                    .unwrap_or_else(|| format!("Updated {kind}"));
                if !agent_ids.is_empty() {
                    line.push_str(&format!(" ({})", agent_ids.join(", ")));
                }
                merged.push(Item::Text(line));
            }
            SyncOp::RunHookRecipe {
                hook_id,
                action,
                agent_ids,
                command,
                ..
            } => {
                let verb = match action {
                    RecipeAction::Install if command.is_empty() => "Re-tagged recipe",
                    RecipeAction::Install => "Installed recipe",
                    RecipeAction::Uninstall => "Uninstalled recipe",
                };
                push_agent(&mut merged, verb, "for", hook_id, agent_ids);
            }
            SyncOp::SkipConflict { .. } | SyncOp::Notice { .. } => {}
        }
    }
    if merged.is_empty() {
        return None;
    }
    let total = merged.len();
    let summaries: Vec<String> = merged
        .into_iter()
        .take(2)
        .map(|item| match item {
            Item::Agent {
                verb,
                preposition,
                id,
                agents,
            } => summarize_agent_op(verb, preposition, &id, &agents),
            Item::Text(text) => text,
        })
        .collect();
    let extra = total.saturating_sub(summaries.len());
    let mut out = summaries.join("; ");
    if extra > 0 {
        out.push_str(&format!(" (+{extra} more)"));
    }
    Some(out)
}

fn cycle_mcp_transport(current: McpTransport, forward: bool) -> McpTransport {
    const ORDER: [McpTransport; 3] = [McpTransport::Stdio, McpTransport::Http, McpTransport::Sse];
    let idx = ORDER.iter().position(|t| *t == current).unwrap_or(0);
    if forward {
        ORDER[(idx + 1) % ORDER.len()]
    } else {
        ORDER[(idx + ORDER.len() - 1) % ORDER.len()]
    }
}

fn parse_kv_pairs_input(raw: &str) -> Result<BTreeMap<String, String>, String> {
    let chars: Vec<(usize, char)> = raw.char_indices().collect();
    let mut starts = Vec::new();
    for i in 0..chars.len() {
        let prev = i
            .checked_sub(1)
            .and_then(|idx| chars.get(idx))
            .map(|(_, c)| *c);
        let boundary = i == 0 || prev.is_some_and(|c| matches!(c, ',' | ';') || c.is_whitespace());
        if !boundary {
            continue;
        }
        // A new pair starts only when a key-like token is followed by '='; values may then
        // contain commas, semicolons, and spaces (e.g. PATH lists or Accept headers).
        let mut j = i;
        while j < chars.len() {
            let c = chars[j].1;
            if matches!(c, '=' | ',' | ';') || c.is_whitespace() {
                break;
            }
            j += 1;
        }
        if j == i {
            continue;
        }
        let mut k = j;
        while k < chars.len() && chars[k].1 == ' ' {
            k += 1;
        }
        if k < chars.len() && chars[k].1 == '=' {
            starts.push(chars[i].0);
        }
    }
    if starts.is_empty() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(BTreeMap::new());
        }
        return Err(format!(
            "expected KEY=value pairs separated by commas, semicolons, or spaces (got '{trimmed}')"
        ));
    }
    let mut map = BTreeMap::new();
    for (idx, start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(raw.len());
        let segment = raw[*start..end]
            .trim()
            .trim_end_matches([',', ';'])
            .trim_end();
        let Some((key, value)) = segment.split_once('=') else {
            return Err(format!("expected KEY=value pair (got '{segment}')"));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err("environment/header name cannot be empty".to_string());
        }
        map.insert(key.to_string(), value.trim().to_string());
    }
    Ok(map)
}

fn parse_command_line(raw: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '\\' => match chars.peek().copied() {
                Some(next)
                    if next == '\\' || next == '\'' || next == '"' || next.is_whitespace() =>
                {
                    chars.next();
                    current.push(next);
                }
                _ => current.push('\\'),
            },
            None if c.is_whitespace() => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            None => current.push(c),
        }
    }
    if quote.is_some() {
        return Err("unclosed quote in command".to_string());
    }
    if !current.is_empty() {
        args.push(current);
    }
    Ok(args)
}

fn parse_agent_selection_input(
    raw: &str,
    all_agents: &[ResolvedAgent],
) -> Result<AgentSelection, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return Ok(AgentSelection::All);
    }
    let mut ids = Vec::new();
    for part in trimmed.split(',') {
        let id = part.trim();
        if id.is_empty() {
            continue;
        }
        if id.eq_ignore_ascii_case("all") {
            return Ok(AgentSelection::All);
        }
        if !all_agents.iter().any(|a| a.id() == id) {
            let known = all_agents
                .iter()
                .map(|a| a.id())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!("unknown agent '{id}'; known agents: {known}"));
        }
        if !ids.iter().any(|existing| existing == id) {
            ids.push(id.to_string());
        }
    }
    if ids.is_empty() {
        Ok(AgentSelection::All)
    } else {
        Ok(AgentSelection::Only(ids))
    }
}

pub fn toggle_agent_in_selection(selection: &AgentSelection, agent_id: &str) -> AgentSelection {
    match selection {
        AgentSelection::All => AgentSelection::Exclude(vec![agent_id.to_string()]),
        AgentSelection::Only(list) => {
            let mut next = list.clone();
            if let Some(pos) = next.iter().position(|a| a == agent_id) {
                next.remove(pos);
            } else {
                next.push(agent_id.to_string());
            }
            next.sort();
            AgentSelection::Only(next)
        }
        AgentSelection::Exclude(list) => {
            let mut next = list.clone();
            if let Some(pos) = next.iter().position(|a| a == agent_id) {
                next.remove(pos);
            } else {
                next.push(agent_id.to_string());
            }
            next.sort();
            if next.is_empty() {
                AgentSelection::All
            } else {
                AgentSelection::Exclude(next)
            }
        }
    }
}

pub fn toggle_all_agents_selection(
    selection: &AgentSelection,
    active_agent_ids: &[String],
) -> AgentSelection {
    let all_on = active_agent_ids.iter().all(|id| selection.matches(id));
    if all_on {
        AgentSelection::Only(Vec::new())
    } else {
        AgentSelection::All
    }
}

/// True when a sync op target is the single-file deploy target for a subagent
/// (`<artifact_id>.md` or `<artifact_id>.toml`), distinguishing subagent ops from skill
/// directory targets that may share the same artifact ID.
pub fn target_is_subagent_target(artifact_id: &str, target: &Path) -> bool {
    let Some(name) = target.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name.strip_suffix(".md") == Some(artifact_id) || name.strip_suffix(".toml") == Some(artifact_id)
}

pub fn fuzzy_match(haystack: &str, needle: &str) -> bool {
    if needle.trim().is_empty() {
        return true;
    }
    let hay = haystack.to_ascii_lowercase();
    let mut chars = hay.chars();
    needle
        .trim()
        .to_ascii_lowercase()
        .chars()
        .all(|n| chars.any(|h| h == n))
}

/// Group headers + op indices in display order for the Diff & Apply modal.
pub fn plan_groups(plan: &SyncPlan) -> Vec<(&'static str, Vec<usize>)> {
    let mut installs = Vec::new();
    let mut updates = Vec::new();
    let mut removals = Vec::new();
    let mut adoptions = Vec::new();
    let mut config_patches = Vec::new();
    let mut hook_recipes = Vec::new();
    let mut conflicts = Vec::new();
    let mut notices = Vec::new();
    let mut excludes = Vec::new();
    for (idx, op) in plan.ops.iter().enumerate() {
        match op {
            SyncOp::Install { .. } => installs.push(idx),
            SyncOp::Update { .. } => updates.push(idx),
            SyncOp::Remove { .. } => removals.push(idx),
            SyncOp::Adopt { .. } => adoptions.push(idx),
            SyncOp::PatchConfig { .. } => config_patches.push(idx),
            SyncOp::RunHookRecipe { .. } => hook_recipes.push(idx),
            SyncOp::SkipConflict { .. } => conflicts.push(idx),
            SyncOp::Notice { .. } => notices.push(idx),
            SyncOp::UpdateGitExclude { .. } => excludes.push(idx),
        }
    }
    let mut groups = Vec::new();
    for (title, items) in [
        ("Installs", installs),
        ("Updates", updates),
        ("Removals", removals),
        ("Adoptions", adoptions),
        ("Config Patches", config_patches),
        ("Hook Recipes", hook_recipes),
        ("Conflicts", conflicts),
        ("Notices", notices),
        ("Git Exclude", excludes),
    ] {
        if !items.is_empty() {
            groups.push((title, items));
        }
    }
    groups
}

pub fn tab_for_digit(c: char) -> Option<Tab> {
    match c {
        '1' => Some(Tab::Matrix),
        '2' => Some(Tab::Discover),
        '3' => Some(Tab::Agents),
        '4' => Some(Tab::Doctor),
        '5' => Some(Tab::Mcp),
        '6' => Some(Tab::Hooks),
        '7' => Some(Tab::Subagents),
        '8' => Some(Tab::Recipes),
        _ => None,
    }
}

pub(crate) fn conflict_is_resolvable(reason: &ConflictReason) -> bool {
    matches!(
        reason,
        ConflictReason::UnmanagedExisting
            | ConflictReason::LocalEditsDetected
            | ConflictReason::UnreadableManagedCopy
            | ConflictReason::BrokenLink
            | ConflictReason::UnmanagedConfigKey { .. }
            | ConflictReason::ConfigKeyDrift { .. }
    )
}

pub(crate) fn conflict_reason_plain(reason: &ConflictReason) -> String {
    match reason {
        ConflictReason::UnmanagedExisting => {
            "existing files at this path are not managed by skm".to_string()
        }
        ConflictReason::LocalEditsDetected => {
            "copied target has local edits since the last skm sync".to_string()
        }
        ConflictReason::UnreadableManagedCopy => {
            "copied target could not be read or hashed (unreadable or replaced)".to_string()
        }
        ConflictReason::BrokenLink => "broken symlink at this target path".to_string(),
        ConflictReason::UnmanagedConfigKey { key } => {
            format!("config entry '{key}' already exists and is not managed by skm")
        }
        ConflictReason::ConfigKeyDrift { key } => {
            format!("managed config entry '{key}' was edited outside skm")
        }
        ConflictReason::MissingRecipeBinary { binary } => {
            format!("required command '{binary}' was not found on PATH")
        }
        ConflictReason::RecipeVersionTooLow {
            binary,
            found,
            required,
        } => {
            format!("'{binary}' version {found} is older than required {required}")
        }
        ConflictReason::InvalidMcpServer { message } => {
            format!("invalid MCP server config: {message}")
        }
        ConflictReason::UntrustedRecipeCommand { source, .. } => {
            format!("untrusted recipe command from {source}")
        }
    }
}

fn ordered_plan_ops(plan: &SyncPlan) -> Vec<usize> {
    plan_groups(plan)
        .into_iter()
        .flat_map(|(_, items)| items)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use skm_core::config::DeployStrategy;

    #[test]
    fn toggle_agent_selection_transitions_are_minimal() {
        assert_eq!(
            toggle_agent_in_selection(&AgentSelection::All, "codex"),
            AgentSelection::Exclude(vec!["codex".into()])
        );
        assert_eq!(
            toggle_agent_in_selection(
                &AgentSelection::Exclude(vec!["codex".into(), "pi".into()]),
                "codex"
            ),
            AgentSelection::Exclude(vec!["pi".into()])
        );
        assert_eq!(
            toggle_agent_in_selection(&AgentSelection::Exclude(vec!["codex".into()]), "codex"),
            AgentSelection::All
        );
        assert_eq!(
            toggle_agent_in_selection(&AgentSelection::Only(vec!["claude".into()]), "codex"),
            AgentSelection::Only(vec!["claude".into(), "codex".into()])
        );
        assert_eq!(
            toggle_agent_in_selection(&AgentSelection::Only(vec!["claude".into()]), "claude"),
            AgentSelection::Only(vec![])
        );
    }

    #[test]
    fn toggle_all_agents_selection_toggles_between_all_and_none() {
        let active = vec!["claude".to_string(), "codex".to_string()];
        assert_eq!(
            toggle_all_agents_selection(&AgentSelection::Only(vec!["claude".into()]), &active),
            AgentSelection::All
        );
        assert_eq!(
            toggle_all_agents_selection(&AgentSelection::All, &active),
            AgentSelection::Only(vec![])
        );
    }

    #[test]
    fn fuzzy_match_is_case_insensitive_subsequence() {
        assert!(fuzzy_match("spec-driven-development", ""));
        assert!(fuzzy_match("spec-driven-development", "sdd"));
        assert!(fuzzy_match("Spec-Driven", "drv"));
        assert!(!fuzzy_match("alpha", "zz"));
        assert!(!fuzzy_match("alpha", "a l"));
    }

    #[test]
    fn plan_groups_order_ops_and_skip_empty_groups() {
        let target = PathBuf::from("/tmp/x");
        let plan = SyncPlan {
            scope: Some(LedgerScope::Project),
            workspace_root: None,
            ops: vec![
                SyncOp::Remove {
                    artifact_id: "old".into(),
                    agent_ids: vec!["claude".into()],
                    target: target.clone(),
                    previous_strategy: skm_core::ledger::DeployedStrategy::Symlink,
                },
                SyncOp::UpdateGitExclude {
                    exclude_file: PathBuf::from("/tmp/exclude"),
                    workspace_key: "ws".into(),
                    entries: vec!["a".into()],
                },
                SyncOp::Install {
                    artifact_id: "demo".into(),
                    agent_ids: vec!["claude".into()],
                    target: target.clone(),
                    source_dir: target.clone(),
                    store_path: None,
                    content_hash: "blake3:abc".into(),
                    strategy: DeployStrategy::Auto,
                    supports_symlinks: true,
                    force_copy: false,
                },
                SyncOp::SkipConflict {
                    artifact_id: "c".into(),
                    agent_ids: vec!["codex".into()],
                    target,
                    reason: skm_core::engine::ConflictReason::UnmanagedExisting,
                },
            ],
        };
        let groups = plan_groups(&plan);
        let titles: Vec<&str> = groups.iter().map(|(t, _)| *t).collect();
        assert_eq!(
            titles,
            vec!["Installs", "Removals", "Conflicts", "Git Exclude"]
        );
        assert_eq!(ordered_plan_ops(&plan), vec![2, 0, 3, 1]);
    }

    #[test]
    fn updates_previewed_empty_with_pending_subagents_queues_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = test_app(&tmp);
        app.updates_checked = true;
        app.checking_updates = true;
        app.preview_updates_request = Some(7);
        app.update_available.insert("skill-a".into());
        app.update_available_subagents.insert("reviewer".into());
        app.handle_event(Event::UpdatesPreviewed {
            request_id: 7,
            scope: LedgerScope::Global,
            result: Ok(Vec::new()),
        });
        assert!(app.update_available.is_empty());
        assert!(
            app.update_available_subagents.contains("reviewer"),
            "pending subagent updates must survive until ApplyUpdates finishes"
        );
        assert!(app.updating);
        let toast = app.toast.as_ref().map(|t| t.message.as_str()).unwrap_or("");
        assert!(toast.contains("Applying subagent updates"), "{toast}");
        assert!(app.take_commands().iter().any(|cmd| matches!(
            cmd,
            Command::ApplyUpdates { scope, .. } if *scope == LedgerScope::Global
        )));
    }

    #[test]
    fn updates_checked_subagent_only_toast_promises_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = test_app(&tmp);
        app.updates_request = Some(3);
        app.checking_updates = true;
        app.handle_event(Event::UpdatesChecked {
            request_id: 3,
            result: Ok(vec![skm_core::engine::UpdateCheckItem {
                skill_id: "reviewer".into(),
                kind: ArtifactKind::Subagent,
                current_commit: Some("1111111".into()),
                latest_commit: "2222222".into(),
                has_update: true,
                pinned: false,
            }]),
        });
        assert!(app.update_available.is_empty());
        assert!(app.update_available_subagents.contains("reviewer"));
        let toast = app.toast.as_ref().map(|t| t.message.as_str()).unwrap_or("");
        assert!(
            toast.contains("subagent(s) have upstream updates")
                && toast.contains("press U again to apply"),
            "{toast}"
        );
    }

    fn test_app(tmp: &tempfile::TempDir) -> App {
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        App::with_cwd(paths, tmp.path().to_path_buf(), None, None)
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn stage_one_change(app: &mut App) {
        let target = PathBuf::from("/tmp/x");
        app.plan.ops.push(SyncOp::SkipConflict {
            artifact_id: "c".into(),
            agent_ids: vec!["codex".into()],
            target,
            reason: skm_core::engine::ConflictReason::UnmanagedExisting,
        });
        assert!(app.has_pending_changes());
    }

    #[test]
    fn too_small_terminal_q_quits_and_other_keys_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = test_app(&tmp);
        app.terminal_too_small = true;
        app.tab = Tab::Discover;
        let query_before = app.discover.query.clone();

        app.handle_key(press(KeyCode::Char('x')));
        app.handle_key(press(KeyCode::Char('2')));
        assert_eq!(app.tab, Tab::Discover);
        assert_eq!(app.discover.query, query_before);
        assert!(app.modal.is_none());
        assert!(!app.should_quit);

        app.handle_key(press(KeyCode::Char('q')));
        assert!(app.should_quit);
    }

    #[test]
    fn too_small_terminal_q_keeps_unapplied_changes_but_ctrl_c_quits() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = test_app(&tmp);
        stage_one_change(&mut app);
        app.terminal_too_small = true;

        app.handle_key(press(KeyCode::Char('q')));
        assert!(!app.should_quit);
        assert!(app.modal.is_none(), "no invisible quit-confirm modal");

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    #[test]
    fn parse_command_line_preserves_windows_paths() {
        assert_eq!(
            parse_command_line("npx -y pkg C:\\Users\\me\\proj").unwrap(),
            vec!["npx", "-y", "pkg", "C:\\Users\\me\\proj"]
        );
        assert_eq!(
            parse_command_line("\"C:\\Program Files\\tool.exe\" --flag").unwrap(),
            vec!["C:\\Program Files\\tool.exe", "--flag"]
        );
        assert_eq!(
            parse_command_line("cmd arg\\ with\\ spaces").unwrap(),
            vec!["cmd", "arg with spaces"]
        );
    }

    #[test]
    fn parse_kv_pairs_preserves_values_with_punctuation_and_handles_pasted_lines() {
        let pairs = parse_kv_pairs_input(
            "PATH=/usr/bin;/usr/local/bin, Accept=application/json, text/event-stream",
        )
        .unwrap();
        assert_eq!(pairs["PATH"], "/usr/bin;/usr/local/bin");
        assert_eq!(pairs["Accept"], "application/json, text/event-stream");
        let pasted = parse_kv_pairs_input("TOKEN=a, OTHER=b C=d").unwrap();
        assert_eq!(pasted["TOKEN"], "a");
        assert_eq!(pasted["OTHER"], "b");
        assert_eq!(pasted["C"], "d");
    }

    #[test]
    fn failed_recipe_manifest_write_does_not_keep_install_approval() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = test_app(&tmp);
        let manifest_path = tmp.path().join("skm.toml");
        std::fs::write(&manifest_path, "schema_version = [invalid").unwrap();
        app.pending_recipe_action = Some(PendingRecipeAction {
            scope: LedgerScope::Project,
            manifest_path,
            hook_id: "pending-tool".into(),
            recipe_id: "pending-tool".into(),
            display_name: "Pending Tool".into(),
            binary: "pending-tool".into(),
            action: skm_core::engine::plan::RecipeAction::Install,
            steps: Vec::new(),
            touches: Vec::new(),
            category: None,
            provides: Vec::new(),
            dry_run_output: None,
            is_instant: false,
            remove_via_disable: false,
            use_recipes_section: false,
            scroll: 0,
            max_scroll: Cell::new(None),
            page_height: Cell::new(10),
        });
        app.modal = Some(ModalState::RecipeConfirm);

        app.confirm_pending_recipe_action();

        assert!(
            app.confirmed_recipe_installs.is_empty(),
            "failed manifest write must not leave recipe install approval behind"
        );
    }

    #[test]
    fn compact_badge_drops_plan_error_detail() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = test_app(&tmp);
        app.refreshing = false;
        app.plan_error = Some("manifest parse failed at line 12: unexpected key".into());
        assert!(app.staged_badge_text().starts_with("⚠ plan error: "));
        assert_eq!(app.staged_badge_text_compact(), "⚠ plan error");
    }
}
