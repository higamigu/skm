use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use skm_core::agents::{probe_agents, AgentState};
use skm_core::config::{find_workspace_root, AppPaths, GlobalConfig};
use skm_core::engine::plan::SyncOp;
use skm_core::engine::{AddSourceOptions, CellStatus, DiagnosticSeverity, Engine, SyncOptions};
use skm_core::error::{Result, SkmError};
use skm_core::ledger::LedgerScope;
use skm_core::manifest::{derive_preset_id, GitMode, PresetSpec};
use skm_core::registry::RegistryManager;
use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ScopeArg {
    Global,
    Project,
    All,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum GitModeArg {
    LocalExclude,
    Gitignore,
    Vendored,
}

impl From<GitModeArg> for GitMode {
    fn from(v: GitModeArg) -> Self {
        match v {
            GitModeArg::LocalExclude => GitMode::LocalExclude,
            GitModeArg::Gitignore => GitMode::Gitignore,
            GitModeArg::Vendored => GitMode::Vendored,
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "skm", version, about = "Agent-agnostic skills manager")]
struct Cli {
    /// Scope when launching TUI or fallback status
    #[arg(long, value_enum)]
    scope: Option<ScopeArg>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Scaffold a project-local skm.toml
    Init {
        /// Adopt or import existing agent skills (modes: adopt | import)
        #[arg(long, num_args = 0..=1, default_missing_value = "adopt")]
        from_existing: Option<String>,
        /// Project Git integration mode
        #[arg(long, value_enum, default_value = "local-exclude")]
        git_mode: GitModeArg,
    },
    /// Add a skill, multi-skill pack, or preset from Git or a local path
    Add {
        /// Git URL, shorthand (github:owner/repo), or local directory path
        source: String,
        /// Select a single skill from a multi-skill repository
        #[arg(long)]
        skill: Option<String>,
        /// Add all discovered skills from a multi-skill repository
        #[arg(long)]
        all: bool,
        /// Git branch, tag, or commit ref
        #[arg(long = "ref")]
        ref_name: Option<String>,
        /// Register source as a team preset instead of an individual skill
        #[arg(long)]
        preset: bool,
        /// Preset file path inside the repo (used with --preset)
        #[arg(long, default_value = "preset.toml")]
        preset_path: String,
        /// Add to global skm.toml instead of project skm.toml
        #[arg(long)]
        global: bool,
        /// Write to gitignored skm.local.toml instead of skm.toml
        #[arg(long)]
        local: bool,
        /// Skip syncing after updating the manifest
        #[arg(long)]
        no_sync: bool,
    },
    /// Remove a skill from the manifest and unlink managed targets
    Remove {
        /// Skill ID to remove
        id: String,
        /// Remove from global skm.toml
        #[arg(long)]
        global: bool,
        /// Remove from skm.local.toml
        #[arg(long)]
        local: bool,
        /// Garbage-collect unreferenced store blobs after removal
        #[arg(long)]
        purge_store: bool,
        /// Force removal even if managed copies have local edits
        #[arg(long)]
        force: bool,
    },
    /// Reconcile disk state against manifest + lockfile for detected agents
    Sync {
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Compute and preview SyncPlan without modifying disk
        #[arg(long)]
        dry_run: bool,
        /// Limit sync to specific agent ID(s)
        #[arg(long = "agent")]
        agents: Vec<String>,
        /// Sync all scopes (alias for --scope all)
        #[arg(long)]
        all: bool,
        /// Adopt unmanaged existing paths instead of skipping as conflicts
        #[arg(long)]
        adopt: bool,
        /// Overwrite drifted managed copies and unmanaged existing paths
        #[arg(long)]
        force: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Fetch upstream changes, update skm.lock, and re-sync
    Update {
        /// Optional specific skill ID to update
        id: Option<String>,
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Check for upstream updates without modifying lockfile or disk
        #[arg(long)]
        check: bool,
        /// Preview update plan without applying
        #[arg(long)]
        dry_run: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Show desired vs. actual Skills x Agents matrix and drift summary
    Status {
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Search enabled skill registries
    Search {
        /// Search query (skill id, name, description, or tag)
        query: String,
        /// Maximum results per registry
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// List agents, detection states, matched probes, and manage overrides
    Agents {
        /// Show all agents including NotFound and Ignored
        #[arg(long)]
        all: bool,
        /// Pin an agent ID so it is always active in sync & matrix
        #[arg(long, conflicts_with_all = ["ignore", "reset"])]
        pin: Option<String>,
        /// Ignore an agent ID even if detected
        #[arg(long, conflicts_with_all = ["pin", "reset"])]
        ignore: Option<String>,
        /// Remove an agent ID from pinned/ignored overrides
        #[arg(long, conflicts_with_all = ["pin", "ignore"])]
        reset: Option<String>,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Audit links, copy drift, frontmatter validity, shadowing, and duplicate roots
    Doctor {
        /// Attempt safe automatic repairs
        #[arg(long)]
        fix: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Prune stale workspaces from state.json and delete unreferenced store blobs
    Gc {
        /// Preview what would be pruned without deleting
        #[arg(long)]
        dry_run: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Generate shell completion scripts
    Completions {
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { 3 } else { 0 };
            let _ = e.print();
            return ExitCode::from(code as u8);
        }
    };

    match run(cli).await {
        Ok(code) => ExitCode::from(code as u8),
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(err.exit_code() as u8)
        }
    }
}

async fn run(cli: Cli) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let paths = AppPaths::resolve()?;
    let workspace_root = find_workspace_root(&cwd);

    match cli.command {
        None => {
            if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
                let scope_str = cli.scope.map(|s| match s {
                    ScopeArg::Global => "global",
                    ScopeArg::Project => "project",
                    ScopeArg::All => "all",
                });
                skm_tui::run_tui(&paths, scope_str).await?;
                Ok(0)
            } else {
                let engine = Engine::open(paths)?;
                cmd_status(&engine, cli.scope, workspace_root.as_deref(), false)
            }
        }
        Some(Commands::Completions { shell }) => {
            let mut cmd = Cli::command();
            clap_complete::generate(shell, &mut cmd, "skm", &mut std::io::stdout());
            Ok(0)
        }
        Some(Commands::Init {
            from_existing,
            git_mode,
        }) => {
            let engine = Engine::open(paths)?;
            let added = engine.init_project(&cwd, git_mode.into(), from_existing.as_deref())?;
            println!("Initialized {}", cwd.join("skm.toml").display());
            if !added.is_empty() {
                println!("Registered {} existing skill(s): {}", added.len(), added.join(", "));
            }
            Ok(0)
        }
        Some(Commands::Add {
            source,
            skill,
            all,
            ref_name,
            preset,
            preset_path,
            global,
            local,
            no_sync,
        }) => {
            let engine = Engine::open(paths)?;
            let (scope, ws) = resolve_write_scope(global, workspace_root.as_deref())?;

            if preset {
                let (base_path, local_path, _) = engine.manifest_paths(scope, ws)?;
                let target_manifest = if local { local_path } else { base_path };
                let preset_id = skill.clone().unwrap_or_else(|| derive_preset_id(&source));
                engine.add_preset(
                    scope,
                    ws,
                    &preset_id,
                    &PresetSpec {
                        source: source.clone(),
                        ref_name: ref_name.clone(),
                        path: preset_path,
                    },
                    local,
                )?;
                println!("Added preset '{preset_id}' to {}", target_manifest.display());
            } else {
                let manager = RegistryManager::new(engine.paths.clone(), &engine.config);
                if let Some(mut resolved) = manager.resolve_source(&source).await? {
                    if let Some(requested) = skill.as_deref()
                        && requested != resolved.entry.id
                    {
                        return Err(SkmError::UnknownSkill(requested.to_string()));
                    }
                    if let Some(override_ref) = &ref_name {
                        resolved.entry.default_ref = Some(override_ref.clone());
                    }
                    let added = engine.add_registry_skill(
                        scope,
                        ws,
                        &resolved.provider_id,
                        &resolved.entry,
                        local,
                    )?;
                    println!("Added 1 skill(s): {added}");
                } else {
                    let added = engine.add_source(
                        scope,
                        ws,
                        &AddSourceOptions {
                            source: &source,
                            skill_filter: skill.as_deref(),
                            all_skills: all,
                            ref_name: ref_name.as_deref(),
                            local_override_file: local,
                        },
                    )?;
                    println!("Added {} skill(s): {}", added.len(), added.join(", "));
                }
            }

            if !no_sync {
                let report = engine.sync(scope, ws, &SyncOptions::default())?;
                print_sync_human(&report);
                if report.skipped_conflicts > 0 {
                    return Ok(2);
                }
            }
            Ok(0)
        }
        Some(Commands::Remove {
            id,
            global,
            local,
            purge_store,
            force,
        }) => {
            let engine = Engine::open(paths)?;
            let (scope, ws) = resolve_write_scope(global, workspace_root.as_deref())?;
            let unlinked =
                engine.remove_skill_with_force(scope, ws, &id, local, purge_store, force)?;
            println!("Removed skill '{id}' ({unlinked} target(s) unlinked)");
            Ok(0)
        }
        Some(Commands::Sync {
            scope,
            dry_run,
            agents,
            all,
            adopt,
            force,
            json,
        }) => {
            let engine = Engine::open(paths)?;
            let effective_scope = if all { Some(ScopeArg::All) } else { scope };
            let scopes = resolve_target_scopes(effective_scope, workspace_root.as_deref())?;
            let opts = SyncOptions {
                dry_run,
                adopt,
                force,
                force_fetch: false,
                update_filter: None,
                agent_filter: if agents.is_empty() {
                    None
                } else {
                    Some(agents)
                },
                conflict_resolutions: Default::default(),
            };

            let mut reports = Vec::new();
            let mut has_conflicts = false;
            for sc in scopes {
                let ws = if sc == LedgerScope::Project {
                    workspace_root.as_deref()
                } else {
                    None
                };
                let report = engine.sync(sc, ws, &opts)?;
                if report.skipped_conflicts > 0 {
                    has_conflicts = true;
                }
                reports.push(report);
            }

            if json {
                if reports.len() == 1 {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&reports[0])
                            .map_err(|e| SkmError::Other(e.into()))?
                    );
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&reports)
                            .map_err(|e| SkmError::Other(e.into()))?
                    );
                }
            } else {
                for r in &reports {
                    print_sync_human(r);
                }
            }

            Ok(if has_conflicts { 2 } else { 0 })
        }
        Some(Commands::Update {
            id,
            scope,
            check,
            dry_run,
            json,
        }) => {
            let engine = Engine::open(paths)?;
            let scopes = resolve_target_scopes(scope, workspace_root.as_deref())?;

            if check {
                let mut all_items = Vec::new();
                let mut matched_any = false;
                let multi_scope = scopes.len() > 1;
                for sc in scopes {
                    let ws = if sc == LedgerScope::Project {
                        workspace_root.as_deref()
                    } else {
                        None
                    };
                    match engine.check_updates(sc, ws, id.as_deref()) {
                        Ok(mut items) => {
                            matched_any = true;
                            all_items.append(&mut items);
                        }
                        Err(SkmError::UnknownSkill(_)) if multi_scope && id.is_some() => continue,
                        Err(e) => return Err(e),
                    }
                }
                if !matched_any
                    && let Some(target_id) = id
                {
                    return Err(SkmError::UnknownSkill(target_id));
                }
                let has_updates = all_items.iter().any(|i| i.has_update);
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&all_items)
                            .map_err(|e| SkmError::Other(e.into()))?
                    );
                } else if all_items.is_empty() {
                    println!("No Git-sourced skills to check.");
                } else {
                    for item in &all_items {
                        let cur = item
                            .current_commit
                            .as_deref()
                            .map(|s| &s[..s.len().min(7)])
                            .unwrap_or("unlocked");
                        let latest = &item.latest_commit[..item.latest_commit.len().min(7)];
                        let marker = if item.has_update { "↑ update" } else { "up-to-date" };
                        println!("{:<28} {} -> {} [{}]", item.skill_id, cur, latest, marker);
                    }
                }
                return Ok(if has_updates { 2 } else { 0 });
            }

            let opts = SyncOptions {
                dry_run,
                force_fetch: true,
                update_filter: id.clone(),
                ..Default::default()
            };
            let mut reports = Vec::new();
            let mut has_conflicts = false;
            let multi_scope = scopes.len() > 1;
            for sc in scopes {
                let ws = if sc == LedgerScope::Project {
                    workspace_root.as_deref()
                } else {
                    None
                };
                match engine.sync(sc, ws, &opts) {
                    Ok(r) => {
                        if r.skipped_conflicts > 0 {
                            has_conflicts = true;
                        }
                        reports.push(r);
                    }
                    Err(SkmError::UnknownSkill(_)) if multi_scope && id.is_some() => continue,
                    Err(e) => return Err(e),
                }
            }
            if reports.is_empty()
                && let Some(target_id) = id
            {
                return Err(SkmError::UnknownSkill(target_id));
            }
            if json {
                if reports.len() == 1 {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&reports[0])
                            .map_err(|e| SkmError::Other(e.into()))?
                    );
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&reports)
                            .map_err(|e| SkmError::Other(e.into()))?
                    );
                }
            } else {
                for r in &reports {
                    print_sync_human(r);
                }
            }
            Ok(if has_conflicts { 2 } else { 0 })
        }
        Some(Commands::Status { scope, json }) => {
            let engine = Engine::open(paths)?;
            cmd_status(&engine, scope, workspace_root.as_deref(), json)
        }
        Some(Commands::Search { query, limit, json }) => {
            let engine = Engine::open(paths)?;
            let manager = RegistryManager::new(engine.paths.clone(), &engine.config);
            let hits = manager.search(&query, limit).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&hits)
                        .map_err(|e| SkmError::Other(e.into()))?
                );
            } else if hits.is_empty() {
                println!("No matching skills found.");
            } else {
                println!(
                    "{:<12} {:<28} {:<24} DESCRIPTION",
                    "PROVIDER", "SKILL ID", "NAME"
                );
                for hit in &hits {
                    println!(
                        "{:<12} {:<28} {:<24} {}",
                        hit.provider_id,
                        hit.entry.id,
                        hit.entry.name,
                        hit.entry.description.clone().unwrap_or_default()
                    );
                }
            }
            Ok(0)
        }
        Some(Commands::Agents {
            all,
            pin,
            ignore,
            reset,
            json,
        }) => {
            let mut config = GlobalConfig::load(&paths)?;
            let mut config_changed = false;

            if let Some(id) = pin {
                validate_known_agent(&paths, &config, workspace_root.as_deref(), &id)?;
                config.agents.overrides.ignored.retain(|a| a != &id);
                if !config.agents.overrides.pinned.contains(&id) {
                    config.agents.overrides.pinned.push(id);
                }
                config_changed = true;
            }
            if let Some(id) = ignore {
                validate_known_agent(&paths, &config, workspace_root.as_deref(), &id)?;
                config.agents.overrides.pinned.retain(|a| a != &id);
                if !config.agents.overrides.ignored.contains(&id) {
                    config.agents.overrides.ignored.push(id);
                }
                config_changed = true;
            }
            if let Some(id) = reset {
                validate_known_agent(&paths, &config, workspace_root.as_deref(), &id)?;
                config.agents.overrides.pinned.retain(|a| a != &id);
                config.agents.overrides.ignored.retain(|a| a != &id);
                config_changed = true;
            }

            if config_changed {
                config.save(&paths)?;
            }

            let agents = probe_agents(&paths, &config, workspace_root.as_deref())?;
            let shown: Vec<_> = agents
                .into_iter()
                .filter(|a| {
                    all || matches!(
                        a.state,
                        AgentState::Active
                            | AgentState::Pinned
                            | AgentState::ConfigOnly
                            | AgentState::ProjectVisible
                    )
                })
                .collect();

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&shown).map_err(|e| SkmError::Other(e.into()))?
                );
            } else {
                println!(
                    "{:<12} {:<20} {:<15} {:<30} PROBE",
                    "ID", "NAME", "STATE", "GLOBAL SKILLS"
                );
                for a in &shown {
                    println!(
                        "{:<12} {:<20} {:<15} {:<30} {}",
                        a.id(),
                        a.descriptor.name,
                        format!("{:?}", a.state),
                        a.resolved_global_skills_dir.display(),
                        a.matched_probe.as_deref().unwrap_or("-")
                    );
                }
                if shown.is_empty() {
                    println!("No agents detected. Run `skm agents --all` to view all descriptors.");
                }
            }
            Ok(0)
        }
        Some(Commands::Doctor { fix, json }) => {
            let engine = Engine::open(paths)?;
            let report = engine.doctor(workspace_root.as_deref(), fix)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| SkmError::Other(e.into()))?
                );
            } else if report.diagnostics.is_empty() {
                println!("Doctor: no issues found.");
            } else {
                for d in &report.diagnostics {
                    let sev = match d.severity {
                        DiagnosticSeverity::Error => "ERROR",
                        DiagnosticSeverity::Warning => "WARN ",
                        DiagnosticSeverity::Info => "INFO ",
                    };
                    let tag = if d.fixed { " [FIXED]" } else { "" };
                    let loc = d
                        .path
                        .as_ref()
                        .map(|p| format!(" ({})", p.display()))
                        .unwrap_or_default();
                    println!("[{sev}] {}{tag}: {}{loc}", d.code, d.message);
                }
            }
            Ok(if report.has_issues() { 2 } else { 0 })
        }
        Some(Commands::Gc { dry_run, json }) => {
            let engine = Engine::open(paths)?;
            let report = engine.gc(dry_run)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| SkmError::Other(e.into()))?
                );
            } else {
                let prefix = if dry_run { "[dry-run] Would prune" } else { "Pruned" };
                println!(
                    "{prefix} {} stale workspace entry(s) and {} unreferenced store blob(s).",
                    report.pruned_workspaces,
                    report.removed_blobs.len()
                );
            }
            Ok(0)
        }
    }
}

fn cmd_status(
    engine: &Engine,
    scope: Option<ScopeArg>,
    workspace_root: Option<&Path>,
    json: bool,
) -> Result<i32> {
    let scopes = resolve_target_scopes(scope, workspace_root)?;
    let mut reports = Vec::new();
    for sc in scopes {
        let ws = if sc == LedgerScope::Project {
            workspace_root
        } else {
            None
        };
        reports.push(engine.status(sc, ws)?);
    }

    if json {
        if reports.len() == 1 {
            println!(
                "{}",
                serde_json::to_string_pretty(&reports[0]).map_err(|e| SkmError::Other(e.into()))?
            );
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(&reports).map_err(|e| SkmError::Other(e.into()))?
            );
        }
        return Ok(0);
    }

    for report in &reports {
        let scope_label = match report.scope {
            LedgerScope::Global => "Global".to_string(),
            LedgerScope::Project => format!(
                "Project ({})",
                report
                    .workspace_root
                    .as_deref()
                    .unwrap_or(Path::new("."))
                    .display()
            ),
        };
        println!("== Scope: {scope_label} ==");
        let visible_agents: Vec<_> = report
            .agents
            .iter()
            .filter(|a| a.state.visible_in_matrix())
            .collect();

        if report.rows.is_empty() {
            println!("  (no skills configured)");
            continue;
        }

        print!("{:<28}", "SKILL");
        for a in &visible_agents {
            print!(" {:<10}", a.id());
        }
        println!();

        for row in &report.rows {
            print!("{:<28}", row.skill_id);
            for a in &visible_agents {
                let glyph = match row.cells.get(a.id()).copied().unwrap_or(CellStatus::Off) {
                    CellStatus::Linked => "● linked",
                    CellStatus::Copied => "◐ copy",
                    CellStatus::InheritedShared => "⫘ shared",
                    CellStatus::Conflict => "⚠ conflict",
                    CellStatus::Missing => "◇ pending",
                    CellStatus::Off => "○ off",
                };
                print!(" {:<10}", glyph);
            }
            println!();
        }
        println!(
            "Summary: {} pending, {} conflict(s)\n",
            report.pending_ops, report.conflicts
        );
    }
    Ok(0)
}

fn print_sync_human(report: &skm_core::engine::SyncExecutionReport) {
    let tag = if report.dry_run { " [dry-run]" } else { "" };
    println!("Sync ({:?}){tag}:", report.scope);
    if report.plan.ops.is_empty() {
        println!("  Already in sync.");
        return;
    }
    for op in &report.plan.ops {
        match op {
            SyncOp::Install {
                artifact_id,
                agent_ids,
                target,
                ..
            } => println!(
                "  + install  {artifact_id} [{}] -> {}",
                agent_ids.join(","),
                target.display()
            ),
            SyncOp::Update {
                artifact_id,
                agent_ids,
                target,
                ..
            } => println!(
                "  ~ update   {artifact_id} [{}] -> {}",
                agent_ids.join(","),
                target.display()
            ),
            SyncOp::Adopt {
                artifact_id,
                agent_ids,
                target,
                ..
            } => println!(
                "  * adopt    {artifact_id} [{}] -> {}",
                agent_ids.join(","),
                target.display()
            ),
            SyncOp::Remove {
                artifact_id,
                target,
                ..
            } => println!("  - remove   {artifact_id} -> {}", target.display()),
            SyncOp::SkipConflict {
                artifact_id,
                target,
                reason,
                ..
            } => println!(
                "  ! conflict {artifact_id} ({reason:?}) -> {}",
                target.display()
            ),
            SyncOp::UpdateGitExclude {
                exclude_file,
                entries,
                ..
            } => println!(
                "  # exclude  {} ({} entry(s))",
                exclude_file.display(),
                entries.len()
            ),
        }
    }
}

fn resolve_target_scopes(
    scope: Option<ScopeArg>,
    workspace_root: Option<&Path>,
) -> Result<Vec<LedgerScope>> {
    match scope {
        Some(ScopeArg::Global) => Ok(vec![LedgerScope::Global]),
        Some(ScopeArg::Project) => {
            if workspace_root.is_none() {
                return Err(SkmError::InvalidArgument(
                    "no skm.toml found in current directory or ancestors (run `skm init` first)"
                        .into(),
                ));
            }
            Ok(vec![LedgerScope::Project])
        }
        Some(ScopeArg::All) => {
            let mut out = vec![LedgerScope::Global];
            if workspace_root.is_some() {
                out.push(LedgerScope::Project);
            }
            Ok(out)
        }
        None => {
            if workspace_root.is_some() {
                Ok(vec![LedgerScope::Project])
            } else {
                Ok(vec![LedgerScope::Global])
            }
        }
    }
}

fn resolve_write_scope(
    global: bool,
    workspace_root: Option<&Path>,
) -> Result<(LedgerScope, Option<&Path>)> {
    if global {
        Ok((LedgerScope::Global, None))
    } else if let Some(ws) = workspace_root {
        Ok((LedgerScope::Project, Some(ws)))
    } else {
        Ok((LedgerScope::Global, None))
    }
}

fn validate_known_agent(
    paths: &AppPaths,
    config: &GlobalConfig,
    workspace_root: Option<&Path>,
    agent_id: &str,
) -> Result<()> {
    let agents = probe_agents(paths, config, workspace_root)?;
    if agents.iter().any(|a| a.id() == agent_id) {
        Ok(())
    } else {
        Err(SkmError::UnknownAgent(agent_id.to_string()))
    }
}

