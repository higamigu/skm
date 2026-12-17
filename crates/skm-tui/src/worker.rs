use skm_core::agents::{ensure_user_descriptor_file, probe_agents, ResolvedAgent};
use skm_core::config::{expand_path, AppPaths, GlobalConfig};
use skm_core::discovery::parse_skill_md_str;
use skm_core::engine::plan::SyncPlan;
use skm_core::engine::{
    AddSourceOptions, ConflictResolution, DoctorReport, Engine, SourceSkillCandidate,
    StatusReport, SyncExecutionReport, SyncOptions, UpdateCheckItem,
};
use skm_core::git::GitClient;
use skm_core::ledger::LedgerScope;
use skm_core::manifest::{AgentSelection, Lockfile};
use skm_core::registry::{
    CommunityIndexProvider, RegistryEntry, RegistryProvider, StaticCatalogProvider,
};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub struct SkillDetail {
    pub id: String,
    /// One of: git, reg, preset, local
    pub source_badge: String,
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
pub struct RefreshPayload {
    pub scope: LedgerScope,
    pub status: StatusReport,
    pub all_agents: Vec<ResolvedAgent>,
    pub plan: SyncPlan,
    pub plan_error: Option<String>,
    pub details: BTreeMap<String, SkillDetail>,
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

#[derive(Debug, Clone)]
pub struct RegistrySearchHit {
    pub provider_id: String,
    pub entry: RegistryEntry,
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
        resolutions: BTreeMap<PathBuf, ConflictResolution>,
    },
    CheckUpdates {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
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
    SearchRegistries {
        request_id: u64,
        query: String,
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
        skill_names: Vec<String>,
    },
    AddRegistrySkill {
        request_id: u64,
        scope: LedgerScope,
        workspace_root: Option<PathBuf>,
        provider_id: String,
        entry: RegistryEntry,
    },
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
    RegistrySearched {
        request_id: u64,
        query: String,
        result: Result<Vec<RegistrySearchHit>, String>,
    },
    SourceDiscovered {
        request_id: u64,
        source: String,
        result: Result<Vec<SourceSkillCandidate>, String>,
    },
    SourceSkillsAdded {
        request_id: u64,
        result: Result<AddOutcome, String>,
    },
    RegistrySkillAdded {
        request_id: u64,
        result: Result<AddOutcome, String>,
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
            while let Some(cmd) = cmd_rx.recv().await {
                let events = process_command(&paths, cmd).await;
                for event in events {
                    if evt_tx.send(event).await.is_err() {
                        return;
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

async fn run_blocking<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(res) => res,
        Err(e) => Err(format!("background task failed: {e}")),
    }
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
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let opts = SyncOptions {
                    conflict_resolutions: resolutions,
                    ..Default::default()
                };
                let report = engine
                    .sync(scope, workspace_root.as_deref(), &opts)
                    .map_err(|e| e.to_string())?;
                let refresh = build_refresh(&paths, scope, workspace_root)
                    .map_err(|e| e.to_string())?;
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
                let refresh = build_refresh(&paths, scope, workspace_root)
                    .map_err(|e| e.to_string())?;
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
                let path = ensure_user_descriptor_file(&paths, &agent_id)
                    .map_err(|e| e.to_string())?;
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
                engine
                    .discover_source(&base_dir, &source, ref_name.as_deref())
                    .map_err(|e| e.to_string())
            })
            .await;
            vec![Event::SourceDiscovered {
                request_id,
                source: source_copy,
                result,
            }]
        }
        Command::AddSourceSkills {
            request_id,
            scope,
            workspace_root,
            source,
            ref_name,
            skill_names,
        } => {
            let paths = paths.clone();
            let result = run_blocking(move || {
                let engine = Engine::open(paths.clone()).map_err(|e| e.to_string())?;
                let mut added = Vec::new();
                for name in &skill_names {
                    let ids = engine
                        .add_source(
                            scope,
                            workspace_root.as_deref(),
                            &AddSourceOptions {
                                source: &source,
                                skill_filter: Some(name.as_str()),
                                all_skills: false,
                                ref_name: ref_name.as_deref(),
                                local_override_file: false,
                            },
                        )
                        .map_err(|e| e.to_string())?;
                    added.extend(ids);
                }
                let report = engine
                    .sync(scope, workspace_root.as_deref(), &SyncOptions::default())
                    .map_err(|e| e.to_string())?;
                let refresh = build_refresh(&paths, scope, workspace_root)
                    .map_err(|e| e.to_string())?;
                Ok(AddOutcome {
                    added,
                    report,
                    refresh,
                })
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
                let id = engine
                    .add_registry_skill(
                        scope,
                        workspace_root.as_deref(),
                        &provider_id,
                        &entry,
                        false,
                    )
                    .map_err(|e| e.to_string())?;
                let report = engine
                    .sync(scope, workspace_root.as_deref(), &SyncOptions::default())
                    .map_err(|e| e.to_string())?;
                let refresh = build_refresh(&paths, scope, workspace_root)
                    .map_err(|e| e.to_string())?;
                Ok(AddOutcome {
                    added: vec![id],
                    report,
                    refresh,
                })
            })
            .await;
            vec![Event::RegistrySkillAdded { request_id, result }]
        }
    }
}

fn scope_base_dir(
    paths: &AppPaths,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
) -> PathBuf {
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
    let all_agents = probe_agents(paths, &engine.config, workspace_root.as_deref())?;
    let status = engine.status(scope, workspace_root.as_deref())?;
    let (_, _, lock_path) = engine.manifest_paths(scope, workspace_root.as_deref())?;
    let lockfile = Lockfile::load(&lock_path)?;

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
    let mut detail_error = None;
    match engine.load_and_resolve_manifest(scope, workspace_root.as_deref(), false) {
        Ok((resolved, _, _)) => {
            let base_dir = scope_base_dir(paths, scope, workspace_root.as_deref());
            for (id, entry) in &resolved.skills {
                let locked = lockfile.find_skill(id);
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
                    && md_path.is_file() {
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
        detail_error,
        doctor,
    })
}

async fn search_registries(
    paths: &AppPaths,
    query: &str,
) -> Result<Vec<RegistrySearchHit>, String> {
    let config = GlobalConfig::load(paths).map_err(|e| e.to_string())?;
    let mut hits = Vec::new();
    let mut errors = Vec::new();
    let mut seen = HashSet::new();

    for source in &config.registries.sources {
        if !source.enabled {
            continue;
        }
        let provider_kind = source.provider.to_ascii_lowercase();
        if provider_kind == "skills_sh" || provider_kind == "community" || provider_kind == "community_index" {
            let enabled = config.registries.enable_public;
            let provider = match CommunityIndexProvider::new(
                source.id.clone(),
                source.url.clone(),
                enabled,
            ) {
                Ok(p) => p,
                Err(e) => {
                    errors.push(format!("{}: {e}", source.id));
                    continue;
                }
            };
            if !enabled {
                continue;
            }
            match provider.search(query, 20).await {
                Ok(entries) => {
                    for entry in entries {
                        if seen.insert((source.id.clone(), entry.id.clone())) {
                            hits.push(RegistrySearchHit {
                                provider_id: source.id.clone(),
                                entry,
                            });
                        }
                    }
                }
                Err(e) => errors.push(format!("{}: {e}", source.id)),
            }
            continue;
        }

        let paths_clone = paths.clone();
        let source_clone = source.clone();
        let catalog = run_blocking(move || {
            resolve_static_catalog(&paths_clone, &source_clone).map_err(|e| e.to_string())
        })
        .await;
        match catalog {
            Ok(catalog_path) => {
                let provider = StaticCatalogProvider {
                    provider_id: source.id.clone(),
                    catalog_path,
                };
                match provider.search(query, 20).await {
                    Ok(entries) => {
                        for entry in entries {
                            if seen.insert((source.id.clone(), entry.id.clone())) {
                                hits.push(RegistrySearchHit {
                                    provider_id: source.id.clone(),
                                    entry,
                                });
                            }
                        }
                    }
                    Err(e) => errors.push(format!("{}: {e}", source.id)),
                }
            }
            Err(e) => errors.push(format!("{}: {e}", source.id)),
        }
    }

    if hits.is_empty() && !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(hits)
}

fn resolve_static_catalog(
    paths: &AppPaths,
    source: &skm_core::config::RegistrySourceConfig,
) -> skm_core::error::Result<PathBuf> {
    let raw = source.url.trim();
    let local_raw = raw.strip_prefix("file://").unwrap_or(raw);
    let direct = expand_path(local_raw);
    if direct.exists() {
        if direct.is_dir() {
            for name in ["catalog.json", "catalog.toml"] {
                let candidate = direct.join(name);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
            return Err(skm_core::error::SkmError::InvalidArgument(format!(
                "no catalog.json or catalog.toml found in {}",
                direct.display()
            )));
        }
        return Ok(direct);
    }

    let git = GitClient::new(paths.git_cache_dir());
    let checkout = git.ensure_commit(raw, source.ref_name.as_deref(), None, true)?;
    let mut last_err = None;
    for file_name in ["catalog.json", "catalog.toml"] {
        match git.show_file(&checkout.canonical_url, &checkout.resolved_commit, file_name) {
            Ok(raw_catalog) => {
                let cache_path = paths
                    .registry_cache_dir()
                    .join(format!("{}-{file_name}", source.id));
                skm_core::config::atomic_write(&cache_path, raw_catalog.as_bytes())?;
                return Ok(cache_path);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        skm_core::error::SkmError::InvalidArgument(format!(
            "catalog not found in {}",
            source.url
        ))
    }))
}

fn open_with_os(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(path).spawn().map(|_| ())
    }
    #[cfg(target_os = "windows")]
    {
        let path_str = path.to_string_lossy().into_owned();
        std::process::Command::new("cmd")
            .args(["/C", "start", "", path_str.as_str()])
            .spawn()
            .map(|_| ())
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        std::process::Command::new("xdg-open").arg(path).spawn().map(|_| ())
    }
}

