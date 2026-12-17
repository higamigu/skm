use crate::worker::{
    ApplyOutcome, Command, DoctorFixOutcome, Event, OverrideAction, RefreshPayload, SkillDetail,
};
use skm_core::agents::{AgentState, ResolvedAgent};
use skm_core::config::{atomic_write, AppPaths, GlobalConfig};
use skm_core::engine::plan::{SyncOp, SyncPlan};
use skm_core::engine::{CellStatus, ConflictResolution};
use skm_core::ledger::LedgerScope;
use skm_core::manifest::{
    remove_skill_from_manifest, set_skill_agents_in_manifest, set_skill_enabled_in_manifest,
    AgentSelection, Manifest,
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Matrix,
    Discover,
    Agents,
    Doctor,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Matrix, Tab::Discover, Tab::Agents, Tab::Doctor];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalState {
    DiffApply,
    Help,
    QuitConfirm,
    SourcePicker,
}

#[derive(Debug, Clone, Default)]
pub struct DiffModal {
    pub selected_op: usize,
    pub resolutions: BTreeMap<PathBuf, ConflictResolution>,
}

#[derive(Debug, Clone)]
pub struct SourcePicker {
    pub source: String,
    pub candidates: Vec<skm_core::engine::SourceSkillCandidate>,
    pub selected: usize,
    pub chosen: BTreeSet<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoverFocus {
    Search,
    Source,
}

#[derive(Debug, Clone)]
pub struct DiscoverState {
    pub query: String,
    pub source_input: String,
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
}

impl Default for DiscoverState {
    fn default() -> Self {
        Self {
            query: String::new(),
            source_input: String::new(),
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
pub struct Toast {
    pub message: String,
    pub is_error: bool,
}

#[derive(Debug, Clone)]
pub struct UndoEntry {
    pub scope: LedgerScope,
    pub path: PathBuf,
    pub previous: Option<Vec<u8>>,
}

pub struct App {
    pub paths: AppPaths,
    pub workspace_root: Option<PathBuf>,
    pub scope: LedgerScope,
    pub tab: Tab,
    pub tick: u64,
    pub status: Option<skm_core::engine::StatusReport>,
    pub all_agents: Vec<ResolvedAgent>,
    pub plan: SyncPlan,
    pub plan_error: Option<String>,
    pub details: BTreeMap<String, SkillDetail>,
    pub detail_error: Option<String>,
    pub doctor: Option<skm_core::engine::DoctorReport>,
    pub doctor_error: Option<String>,
    pub refreshing: bool,
    pub applying: bool,
    pub checking_updates: bool,
    pub fixing_doctor: bool,
    pub toast: Option<Toast>,
    pub modal: Option<ModalState>,
    pub diff_modal: DiffModal,
    pub source_picker: Option<SourcePicker>,
    pub filter: String,
    pub filter_editing: bool,
    pub selected_skill: usize,
    pub selected_agent: usize,
    pub preview_visible: bool,
    pub undo_stack: Vec<UndoEntry>,
    pub update_available: HashSet<String>,
    pub updates_checked: bool,
    pub agents_selected: usize,
    pub agents_show_undetected: bool,
    pub doctor_selected: usize,
    pub discover: DiscoverState,
    pub instant_apply: bool,
    pub should_quit: bool,
    commands: VecDeque<Command>,
    next_id: u64,
    refresh_request: Option<u64>,
    apply_request: Option<u64>,
    updates_request: Option<u64>,
    doctor_fix_request: Option<u64>,
    override_request: Option<u64>,
}

impl App {
    pub fn new(
        paths: AppPaths,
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
            workspace_root,
            scope,
            tab: Tab::Matrix,
            tick: 0,
            status: None,
            all_agents: Vec::new(),
            plan: SyncPlan::default(),
            plan_error: None,
            details: BTreeMap::new(),
            detail_error: None,
            doctor: None,
            doctor_error: None,
            refreshing: false,
            applying: false,
            checking_updates: false,
            fixing_doctor: false,
            toast: None,
            modal: None,
            diff_modal: DiffModal::default(),
            source_picker: None,
            filter: String::new(),
            filter_editing: false,
            selected_skill: 0,
            selected_agent: 0,
            preview_visible: config.tui.preview_pane,
            undo_stack: Vec::new(),
            update_available: HashSet::new(),
            updates_checked: false,
            agents_selected: 0,
            agents_show_undetected: true,
            doctor_selected: 0,
            discover: DiscoverState::default(),
            instant_apply: config.tui.instant_apply,
            should_quit: false,
            commands: VecDeque::new(),
            next_id: 1,
            refresh_request: None,
            apply_request: None,
            updates_request: None,
            doctor_fix_request: None,
            override_request: None,
        };
        app.request_refresh();
        app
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

    fn request_apply(&mut self, resolutions: BTreeMap<PathBuf, ConflictResolution>) {
        let id = self.next_id();
        self.apply_request = Some(id);
        self.applying = true;
        self.commands.push_back(Command::ApplyPlan {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            resolutions,
        });
    }

    fn request_check_updates(&mut self) {
        if self.checking_updates {
            return;
        }
        let id = self.next_id();
        self.updates_request = Some(id);
        self.checking_updates = true;
        self.commands.push_back(Command::CheckUpdates {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
        });
    }

    fn request_doctor_fix(&mut self) {
        if self.fixing_doctor {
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
        self.commands
            .push_back(Command::OpenAgentToml { request_id: id, agent_id });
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
        self.commands.push_back(Command::SearchRegistries {
            request_id: id,
            query,
        });
    }

    fn request_discover_source(&mut self) {
        let source = self.discover.source_input.trim().to_string();
        if source.is_empty() {
            self.toast_error("Enter a Git URL or local path first");
            return;
        }
        let id = self.next_id();
        self.discover.discover_request = Some(id);
        if let Some(preset_source) = source.strip_prefix("preset:") {
            let preset_source = preset_source.trim().to_string();
            if preset_source.is_empty() {
                self.discover.source_loading = false;
                self.toast_error("Enter a Git URL after preset:");
                return;
            }
            self.discover.discover_request = None;
            self.discover.add_request = Some(id);
            self.discover.add_loading = true;
            self.discover.source_error = None;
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
        self.commands.push_back(Command::AddSourceSkills {
            request_id: id,
            scope: self.scope,
            workspace_root: self.workspace_root.clone(),
            source,
            ref_name,
            skills,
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
            self.details.clear();
        }
        self.scope = payload.scope;
        self.status = Some(payload.status);
        self.all_agents = payload.all_agents;
        self.plan = payload.plan;
        self.plan_error = payload.plan_error;
        self.detail_error = payload.detail_error;

        // Retain only active skills from the payload and ghost rows still staged for removal
        let ghost_ids: HashSet<&str> = self
            .plan
            .ops
            .iter()
            .filter_map(|op| match op {
                SyncOp::Remove { artifact_id, .. } => Some(artifact_id.as_str()),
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
            }
            Event::PlanApplied { request_id, result } => {
                if self.apply_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.applying = false;
                match result {
                    Ok(outcome) => self.finish_apply(outcome),
                    Err(e) => {
                        self.toast_error(format!("Apply failed: {e}"));
                        self.request_refresh();
                    }
                }
            }
            Event::UpdatesChecked { request_id, result } => {
                if self.updates_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.checking_updates = false;
                match result {
                    Ok(items) => {
                        let mut available: HashSet<String> = HashSet::new();
                        let mut preset_updates: HashSet<String> = HashSet::new();
                        for item in items.iter().filter(|i| i.has_update) {
                            if let Some(preset_id) = item.skill_id.strip_prefix("preset:") {
                                preset_updates.insert(preset_id.to_string());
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
                        }
                        self.update_available = available;
                        self.updates_checked = true;
                        let count = self.update_available.len();
                        if count == 0 {
                            self.toast_info("All Git-sourced skills are up to date");
                        } else {
                            self.toast_info(format!("{count} skill(s) have upstream updates"));
                        }
                    }
                    Err(e) => self.toast_error(format!("Update check failed: {e}")),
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
                    }
                    Err(e) => {
                        self.discover.results.clear();
                        self.discover.search_error = Some(e);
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
                    Ok(candidates) => {
                        self.discover.source_error = None;
                        if candidates.is_empty() {
                            self.toast_error(format!("No skills found in {source}"));
                        } else if candidates.len() == 1 {
                            let candidate = candidates[0].clone();
                            self.toast_info(format!("Adding skill '{}'", candidate.name));
                            self.request_add_source_skills(source, None, vec![candidate]);
                        } else {
                            let chosen: BTreeSet<usize> = (0..candidates.len()).collect();
                            self.source_picker = Some(SourcePicker {
                                source,
                                candidates,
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
                    Err(e) => {
                        self.toast_error(format!("Add failed: {e}"));
                        self.request_refresh();
                    }
                }
            }
            Event::RegistrySkillAdded { request_id, result } => {
                if self.discover.add_request.is_some_and(|id| id != request_id) {
                    return;
                }
                self.discover.add_loading = false;
                match result {
                    Ok(outcome) => self.finish_add(outcome, "Added"),
                    Err(e) => {
                        self.toast_error(format!("Add failed: {e}"));
                        self.request_refresh();
                    }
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
                        let scope = self.scope;
                        self.undo_stack.retain(|e| e.scope != scope);
                        self.update_available.clear();
                        if skipped > 0 {
                            self.toast_error(format!(
                                "Added preset '{preset_id}' ({applied} op(s)); skipped {skipped} conflict(s)"
                            ));
                        } else {
                            self.toast_info(format!(
                                "Added preset '{preset_id}' ({applied} op(s) applied)"
                            ));
                        }
                    }
                    Err(e) => {
                        self.toast_error(format!("Add preset failed: {e}"));
                        self.request_refresh();
                    }
                }
            }
        }
    }

    fn finish_apply(&mut self, outcome: ApplyOutcome) {
        let applied_ops = outcome.report.applied_ops;
        let skipped = outcome.report.skipped_conflicts;
        self.apply_refresh(outcome.refresh);
        let scope = self.scope;
        self.undo_stack.retain(|e| e.scope != scope);
        self.update_available.clear();
        if skipped > 0 {
            self.toast_error(format!(
                "Applied {applied_ops} operation(s); skipped {skipped} unresolved conflict(s)"
            ));
        } else {
            self.toast_info(format!("Applied {applied_ops} operation(s)"));
        }
    }

    fn finish_doctor_fix(&mut self, outcome: DoctorFixOutcome) {
        let fixed = outcome.report.diagnostics.iter().filter(|d| d.fixed).count();
        self.apply_refresh(outcome.refresh);
        self.toast_info(format!("Doctor repaired {fixed} diagnostic(s)"));
    }

    fn finish_add(&mut self, outcome: crate::worker::AddOutcome, verb: &str) {
        let added = outcome.added.clone();
        let skipped = outcome.report.skipped_conflicts;
        self.apply_refresh(outcome.refresh);
        let scope = self.scope;
        self.undo_stack.retain(|e| e.scope != scope);
        self.update_available.clear();
        if skipped > 0 {
            self.toast_error(format!(
                "{verb} {} skill(s): {}; skipped {skipped} conflict(s)",
                added.len(),
                added.join(", ")
            ));
        } else {
            self.toast_info(format!("{verb} {} skill(s): {}", added.len(), added.join(", ")));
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
                let badge = detail
                    .map(|d| d.source_badge.clone())
                    .unwrap_or_else(|| {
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
            if let SyncOp::Remove { artifact_id, .. } = op
                && !map.contains_key(artifact_id)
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
        agents
            .get(self.selected_agent)
            .map(|a| a.id().to_string())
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
            let (id, agent_ids, glyph) = match op {
                SyncOp::Install {
                    artifact_id,
                    agent_ids,
                    ..
                }
                | SyncOp::Update {
                    artifact_id,
                    agent_ids,
                    ..
                }
                | SyncOp::Adopt {
                    artifact_id,
                    agent_ids,
                    ..
                } => (artifact_id, agent_ids, CellGlyph::StagedAdd),
                SyncOp::Remove {
                    artifact_id,
                    agent_ids,
                    ..
                } => (artifact_id, agent_ids, CellGlyph::StagedRemove),
                SyncOp::SkipConflict {
                    artifact_id,
                    agent_ids,
                    ..
                } => (artifact_id, agent_ids, CellGlyph::Conflict),
                SyncOp::UpdateGitExclude { .. } => continue,
            };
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

    pub fn cell_conflict(&self, skill_id: &str, agent_id: &str) -> Option<(String, PathBuf)> {
        for op in &self.plan.ops {
            if let SyncOp::SkipConflict {
                artifact_id,
                agent_ids,
                target,
                reason,
            } = op
                && artifact_id == skill_id
                && agent_ids.iter().any(|a| a == agent_id)
            {
                return Some((format!("{reason:?}"), target.clone()));
            }
        }
        None
    }

    pub fn resolution_for(&self, target: &Path) -> ConflictResolution {
        self.diff_modal
            .resolutions
            .get(target)
            .copied()
            .unwrap_or(ConflictResolution::Skip)
    }

    pub fn staged_counts(&self) -> (usize, usize, usize, usize) {
        let mut adds = 0;
        let mut updates = 0;
        let mut removes = 0;
        let mut conflicts = 0;
        for op in &self.plan.ops {
            match op {
                SyncOp::Install { .. } | SyncOp::Adopt { .. } => adds += 1,
                SyncOp::Update { .. } | SyncOp::UpdateGitExclude { .. } => updates += 1,
                SyncOp::Remove { .. } => removes += 1,
                SyncOp::SkipConflict { .. } => conflicts += 1,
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

    pub fn has_pending_changes(&self) -> bool {
        !self.plan.ops.is_empty() || !self.undo_stack.is_empty()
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

    fn push_undo_snapshot(&mut self, path: &Path) {
        let previous = std::fs::read(path).ok();
        self.undo_stack.push(UndoEntry {
            scope: self.scope,
            path: path.to_path_buf(),
            previous,
        });
    }

    fn after_manifest_edit(&mut self) {
        if self.instant_apply {
            self.request_apply(BTreeMap::new());
        } else {
            self.request_refresh();
        }
    }

    fn stage_agent_selection(&mut self, skill_id: &str, selection: &AgentSelection) {
        let Some(path) = self.base_manifest_path() else {
            self.toast_error("No manifest available for the current scope");
            return;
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
        let detail = self.details.get(&row.skill_id).cloned();
        let base_manifest = match Manifest::load(&path) {
            Ok(m) => m,
            Err(e) => {
                self.toast_error(format!("Failed to read manifest: {e}"));
                return;
            }
        };
        let in_base = base_manifest.skills.contains_key(&row.skill_id);
        let from_preset = detail
            .as_ref()
            .and_then(|d| d.from_preset.as_ref())
            .is_some();
        let local_override = detail.as_ref().is_some_and(|d| d.is_local_override);

        self.push_undo_snapshot(&path);
        let result = if in_base && !from_preset && !local_override {
            remove_skill_from_manifest(&path, &row.skill_id).map(|_| ())
        } else {
            set_skill_enabled_in_manifest(&path, &row.skill_id, false)
        };
        if let Err(e) = result {
            self.undo_stack.pop();
            self.toast_error(format!("Failed to update skm.toml: {e}"));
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
        let entry = self.undo_stack.remove(pos);
        let restore = match entry.previous.as_ref() {
            Some(bytes) => atomic_write(&entry.path, bytes).map_err(|e| e.to_string()),
            None => {
                if entry.path.exists() {
                    std::fs::remove_file(&entry.path).map_err(|e| e.to_string())
                } else {
                    Ok(())
                }
            }
        };
        match restore {
            Ok(()) => {
                self.toast_info("Undid last staged change");
                self.request_refresh();
            }
            Err(e) => {
                self.undo_stack.insert(pos, entry);
                self.toast_error(format!("Undo failed: {e}"));
            }
        }
    }

    // ---------------------------------------------------------------------
    // Modal / navigation
    // ---------------------------------------------------------------------

    pub fn open_diff_modal(&mut self) {
        let ordered = ordered_plan_ops(&self.plan);
        let selected_op = ordered
            .iter()
            .copied()
            .find(|idx| matches!(self.plan.ops.get(*idx), Some(SyncOp::SkipConflict { .. })))
            .or_else(|| ordered.first().copied())
            .unwrap_or(0);
        self.diff_modal = DiffModal {
            selected_op,
            resolutions: BTreeMap::new(),
        };
        self.modal = Some(ModalState::DiffApply);
    }

    pub fn set_tab(&mut self, tab: Tab) {
        self.tab = tab;
        if tab != Tab::Matrix {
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
            Tab::Doctor => Tab::Matrix,
        };
        self.set_tab(next);
    }

    fn toggle_scope(&mut self) {
        if self.workspace_root.is_none() {
            self.toast_info("No workspace skm.toml found; staying in Global scope");
            return;
        }
        self.scope = match self.scope {
            LedgerScope::Global => LedgerScope::Project,
            LedgerScope::Project => LedgerScope::Global,
        };
        self.selected_skill = 0;
        self.selected_agent = 0;
        self.details.clear();
        self.update_available.clear();
        self.updates_checked = false;
        self.diff_modal.resolutions.clear();
        self.request_refresh();
        let label = match self.scope {
            LedgerScope::Global => "Global",
            LedgerScope::Project => "Project",
        };
        self.toast_info(format!("Switched to {label} scope"));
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
        if self.modal.is_some() {
            self.handle_modal_key(key);
            return;
        }
        if self.tab == Tab::Matrix && self.filter_editing {
            match key.code {
                KeyCode::Enter => {
                    self.filter_editing = false;
                }
                KeyCode::Esc => {
                    self.filter.clear();
                    self.filter_editing = false;
                    self.selected_skill = 0;
                    self.clamp_selection();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.selected_skill = 0;
                    self.clamp_selection();
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.filter.push(c);
                    self.selected_skill = 0;
                    self.clamp_selection();
                }
                _ => {}
            }
            return;
        }
        if key.code == KeyCode::Tab {
            self.cycle_tab();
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
            match c {
                '1' => {
                    self.set_tab(Tab::Matrix);
                    return;
                }
                '2' => {
                    self.set_tab(Tab::Discover);
                    return;
                }
                '3' => {
                    self.set_tab(Tab::Agents);
                    return;
                }
                '4' => {
                    self.set_tab(Tab::Doctor);
                    return;
                }
                '?' => {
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
                'U' => {
                    self.request_check_updates();
                    return;
                }
                'u' if key.modifiers.contains(KeyModifiers::SHIFT) => {
                    self.request_check_updates();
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
                self.selected_skill = 0;
                self.clamp_selection();
            }
            return;
        }
        match self.tab {
            Tab::Matrix => self.handle_matrix_key(key),
            Tab::Agents => self.handle_agents_key(key),
            Tab::Doctor => self.handle_doctor_key(key),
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
            ModalState::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?') | KeyCode::Char('q')
                ) {
                    self.modal = None;
                }
            }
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
        }
    }

    fn handle_diff_modal_key(&mut self, key: KeyEvent) {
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
            Some(SyncOp::SkipConflict { target, .. }) => {
                let target = target.clone();
                self.diff_modal.resolutions.insert(target, resolution);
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

    fn handle_matrix_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('/') => {
                self.filter_editing = true;
            }
            KeyCode::Char('p') => {
                self.preview_visible = !self.preview_visible;
            }
            KeyCode::Char(' ') => self.toggle_focused_agent(),
            KeyCode::Char('a') => self.toggle_all_agents_focused(),
            KeyCode::Char('d') => self.stage_remove_focused_skill(),
            KeyCode::Char('j') | KeyCode::Down => {
                let len = self.filtered_skill_indices().len();
                if len > 0 {
                    self.selected_skill = (self.selected_skill + 1).min(len - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected_skill = self.selected_skill.saturating_sub(1);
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
                    self.discover.selected_result =
                        self.discover.selected_result.saturating_sub(1);
                }
            }
            KeyCode::Down => {
                if !self.discover.results.is_empty() {
                    self.discover.selected_result = (self.discover.selected_result + 1)
                        .min(self.discover.results.len() - 1);
                }
            }
            KeyCode::Enter => match self.discover.focus {
                DiscoverFocus::Source => self.request_discover_source(),
                DiscoverFocus::Search => {
                    if self.discover.results.is_empty()
                        || self.discover.last_sent_query != self.discover.query
                    {
                        self.request_search();
                    } else if let Some(hit) =
                        self.discover.results.get(self.discover.selected_result).cloned()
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
                        self.discover.results.clear();
                        self.discover.search_error = None;
                        self.discover.last_sent_query.clear();
                        self.discover.last_edit = None;
                    }
                }
            },
            KeyCode::Backspace => match self.discover.focus {
                DiscoverFocus::Search => {
                    self.discover.query.pop();
                    self.discover.results.clear();
                    self.discover.search_error = None;
                    self.discover.last_edit = Some(Instant::now());
                }
                DiscoverFocus::Source => {
                    self.discover.source_input.pop();
                    self.discover.source_error = None;
                }
            },
            KeyCode::Char(c) if !ctrl && !alt => match self.discover.focus {
                DiscoverFocus::Search => {
                    self.discover.query.push(c);
                    self.discover.last_edit = Some(Instant::now());
                    self.discover.search_error = None;
                }
                DiscoverFocus::Source => {
                    self.discover.source_input.push(c);
                    self.discover.source_error = None;
                }
            },
            _ => {}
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
            _ => {}
        }
    }

    pub fn on_tick_at(&mut self, now: Instant) {
        self.tick = self.tick.wrapping_add(1);
        if self.tab == Tab::Discover
            && self.discover.focus == DiscoverFocus::Search
            && !self.discover.query.trim().is_empty()
            && self.discover.last_sent_query != self.discover.query
            && !self.discover.search_loading
            && self
                .discover
                .last_edit
                .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(200))
        {
            self.request_search();
        }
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
    let mut conflicts = Vec::new();
    let mut excludes = Vec::new();
    for (idx, op) in plan.ops.iter().enumerate() {
        match op {
            SyncOp::Install { .. } => installs.push(idx),
            SyncOp::Update { .. } => updates.push(idx),
            SyncOp::Remove { .. } => removals.push(idx),
            SyncOp::Adopt { .. } => adoptions.push(idx),
            SyncOp::SkipConflict { .. } => conflicts.push(idx),
            SyncOp::UpdateGitExclude { .. } => excludes.push(idx),
        }
    }
    let mut groups = Vec::new();
    for (title, items) in [
        ("Installs", installs),
        ("Updates", updates),
        ("Removals", removals),
        ("Adoptions", adoptions),
        ("Conflicts", conflicts),
        ("Git Exclude", excludes),
    ] {
        if !items.is_empty() {
            groups.push((title, items));
        }
    }
    groups
}

pub fn ordered_plan_ops(plan: &SyncPlan) -> Vec<usize> {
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
        assert_eq!(titles, vec!["Installs", "Removals", "Conflicts", "Git Exclude"]);
        assert_eq!(ordered_plan_ops(&plan), vec![2, 0, 3, 1]);
    }
}
