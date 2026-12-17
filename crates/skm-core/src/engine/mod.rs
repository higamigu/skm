pub mod deployer;
pub mod plan;

use crate::adapters::ArtifactAdapter;
use crate::agents::{probe_agents, ResolvedAgent};
use crate::config::{AppPaths, GlobalConfig};
use crate::discovery::{discover_skills, discover_skills_git, parse_skill_md};
use crate::engine::deployer::{
    deploy_target, is_broken_link, link_points_to, remove_existing_path_safely,
    remove_managed_target,
};
use crate::engine::plan::{MaterializedSkill, PlanContext, SkillAdapter, SyncOp, SyncPlan};
pub use crate::engine::plan::{ConflictReason, ConflictResolution};
use crate::error::{Result, SkmError};
use crate::git::{
    fenced_exclude_needs_update, resolve_git_exclude_file, workspace_fence_key,
    write_fenced_exclude_block, GitClient,
};
use crate::ledger::{
    ArtifactKind, DeployedStrategy, LedgerEntry, LedgerScope, OwnershipLedger, StateLock,
};
use crate::manifest::{
    init_manifest_file, merged_preset_specs, resolve_manifest, upsert_skill_in_manifest,
    AgentSelection, GitMode, LocalLinkMode, LockedPreset, LockedSkill, LockedSourceKind, Lockfile,
    Manifest, PresetManifest, PresetSpec, ResolvedManifest, SkillSpec,
};
use crate::store::{hash_directory, validate_leaf_tree_no_escape, validate_skill_id, ContentStore};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    pub dry_run: bool,
    pub adopt: bool,
    pub force: bool,
    pub force_fetch: bool,
    /// Optional skill or preset ID (with optional `preset:` prefix) to selectively force-fetch during `skm update <id>`.
    pub update_filter: Option<String>,
    pub agent_filter: Option<Vec<String>>,
    pub conflict_resolutions: BTreeMap<PathBuf, ConflictResolution>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncExecutionReport {
    pub scope: LedgerScope,
    pub workspace_root: Option<PathBuf>,
    pub dry_run: bool,
    pub plan: SyncPlan,
    pub applied_ops: usize,
    pub skipped_conflicts: usize,
    pub lockfile_updated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellStatus {
    Linked,
    Copied,
    InheritedShared,
    Conflict,
    Missing,
    Off,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillStatusRow {
    pub skill_id: String,
    pub from_preset: Option<String>,
    pub is_local_override: bool,
    pub locked_commit: Option<String>,
    pub cells: BTreeMap<String, CellStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub scope: LedgerScope,
    pub workspace_root: Option<PathBuf>,
    pub agents: Vec<ResolvedAgent>,
    pub rows: Vec<SkillStatusRow>,
    pub pending_ops: usize,
    pub conflicts: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: DiagnosticSeverity,
    pub code: String,
    pub message: String,
    pub path: Option<PathBuf>,
    pub fixed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub diagnostics: Vec<Diagnostic>,
}

impl DoctorReport {
    pub fn has_issues(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| !d.fixed && matches!(d.severity, DiagnosticSeverity::Error | DiagnosticSeverity::Warning))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcReport {
    pub dry_run: bool,
    pub pruned_workspaces: usize,
    pub removed_blobs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheckItem {
    pub skill_id: String,
    pub current_commit: Option<String>,
    pub latest_commit: String,
    pub has_update: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AddSourceOptions<'a> {
    pub source: &'a str,
    pub skill_filter: Option<&'a str>,
    pub all_skills: bool,
    pub ref_name: Option<&'a str>,
    pub local_override_file: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSkillCandidate {
    pub name: String,
    pub description: Option<String>,
    pub rel_subpath: String,
}

pub struct Engine {
    pub paths: AppPaths,
    pub config: GlobalConfig,
    pub store: ContentStore,
    pub git: GitClient,
}

impl Engine {
    pub fn open(paths: AppPaths) -> Result<Self> {
        let config = GlobalConfig::load(&paths)?;
        let store = ContentStore::new(paths.store_blobs_dir());
        let git = GitClient::new(paths.git_cache_dir());
        Ok(Self {
            paths,
            config,
            store,
            git,
        })
    }

    pub fn manifest_paths(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
    ) -> Result<(PathBuf, PathBuf, PathBuf)> {
        match scope {
            LedgerScope::Global => Ok((
                self.paths.global_manifest_file(),
                self.paths.global_local_manifest_file(),
                self.paths.global_lock_file(),
            )),
            LedgerScope::Project => {
                let ws = workspace_root.ok_or_else(|| {
                    SkmError::InvalidArgument(
                        "project scope requested outside a workspace with skm.toml".into(),
                    )
                })?;
                Ok((
                    ws.join("skm.toml"),
                    ws.join("skm.local.toml"),
                    ws.join("skm.lock"),
                ))
            }
        }
    }

    /// Loads base manifest, optional `skm.local.toml`, expands any presets (locking commits),
    /// and returns the merged `ResolvedManifest` alongside the updated `Lockfile`.
    pub fn load_and_resolve_manifest(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        force_fetch_presets: bool,
    ) -> Result<(ResolvedManifest, Lockfile, bool)> {
        self.load_and_resolve_manifest_filtered(scope, workspace_root, force_fetch_presets, None)
    }

    pub(crate) fn load_and_resolve_manifest_filtered(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        force_fetch_presets: bool,
        update_filter: Option<&str>,
    ) -> Result<(ResolvedManifest, Lockfile, bool)> {
        let (base_path, local_path, lock_path) = self.manifest_paths(scope, workspace_root)?;
        let base = Manifest::load(&base_path)?;
        let local = if local_path.exists() {
            Some(Manifest::load(&local_path)?)
        } else {
            None
        };
        let mut lockfile = Lockfile::load(&lock_path)?;
        let mut lock_dirty = false;

        let mut expanded_presets: BTreeMap<String, PresetManifest> = BTreeMap::new();
        let merged_presets = merged_preset_specs(&base, local.as_ref());
        for (preset_id, preset_spec) in &merged_presets {
            let force_this_preset = force_fetch_presets
                && match update_filter {
                    None => true,
                    Some(filter) => {
                        filter == preset_id || filter == format!("preset:{preset_id}")
                    }
                };
            let canonical_source = GitClient::normalize_source_url(&preset_spec.source);
            let matching_lock = if force_this_preset {
                None
            } else {
                lockfile.find_preset(preset_id).filter(|locked| {
                    locked.source == canonical_source
                        && locked.path == preset_spec.path
                        && (locked.ref_name.is_none() || locked.ref_name == preset_spec.ref_name)
                })
            };
            let pinned_sha = matching_lock.map(|p| p.resolved_commit.clone());

            let checkout = self.git.ensure_commit(
                &preset_spec.source,
                preset_spec.ref_name.as_deref(),
                pinned_sha.as_deref(),
                force_this_preset,
            )?;

            let raw_preset = self.git.show_file(
                &checkout.canonical_url,
                &checkout.resolved_commit,
                &preset_spec.path,
            )?;
            let actual_hash = format!("blake3:{}", blake3::hash(raw_preset.as_bytes()).to_hex());

            if let Some(locked) = matching_lock
                && locked.content_hash != actual_hash
            {
                return Err(SkmError::IntegrityMismatch {
                    skill_id: format!("preset:{preset_id}"),
                    expected: locked.content_hash.clone(),
                    actual: actual_hash,
                });
            }

            let parsed: PresetManifest = toml::from_str(&raw_preset).map_err(|e| {
                SkmError::Manifest {
                    path: PathBuf::from(format!("preset:{preset_id}:{}", preset_spec.path)),
                    message: e.to_string(),
                }
            })?;

            let new_locked = LockedPreset {
                id: preset_id.clone(),
                source: checkout.canonical_url,
                path: preset_spec.path.clone(),
                ref_name: preset_spec.ref_name.clone(),
                resolved_commit: checkout.resolved_commit,
                content_hash: actual_hash,
            };
            if lockfile.find_preset(preset_id) != Some(&new_locked) {
                lockfile.upsert_preset(new_locked);
                lock_dirty = true;
            }
            expanded_presets.insert(preset_id.clone(), parsed);
        }

        // Prune locked presets that were removed from the manifest.
        let preset_count = lockfile.presets.len();
        lockfile.presets.retain(|p| merged_presets.contains_key(&p.id));
        if lockfile.presets.len() != preset_count {
            lock_dirty = true;
        }

        let resolved = resolve_manifest(&base, local.as_ref(), &expanded_presets)?;
        Ok((resolved, lockfile, lock_dirty))
    }

    /// Materializes every skill in `resolved` into the content-addressed store (or direct path),
    /// verifying `skm.lock` hashes when locked and updating `lockfile` for newly added/updated skills.
    pub fn materialize_skills(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        resolved: &ResolvedManifest,
        lockfile: &mut Lockfile,
        force_fetch: bool,
    ) -> Result<(HashMap<String, MaterializedSkill>, bool)> {
        self.materialize_skills_with_options(
            scope,
            workspace_root,
            resolved,
            lockfile,
            force_fetch,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn materialize_skills_with_options(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        resolved: &ResolvedManifest,
        lockfile: &mut Lockfile,
        force_fetch: bool,
        update_filter: Option<&str>,
        dry_run: bool,
    ) -> Result<(HashMap<String, MaterializedSkill>, bool)> {
        let mut materialized = HashMap::new();
        let mut lock_dirty = false;
        let mut checkout_cache: HashMap<
            (String, Option<String>, Option<String>),
            crate::git::GitCheckoutResult,
        > = HashMap::new();
        let base_dir = match scope {
            LedgerScope::Project => workspace_root
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.paths.config_dir.clone()),
            LedgerScope::Global => self.paths.config_dir.clone(),
        };

        for (skill_id, entry) in &resolved.skills {
            validate_skill_id(skill_id)?;

            if let Some(local_raw) = &entry.spec.path {
                let resolved_path = resolve_local_path(&base_dir, local_raw);
                if !resolved_path.is_dir() {
                    return Err(SkmError::InvalidArgument(format!(
                        "local skill '{skill_id}' path does not exist: {}",
                        resolved_path.display()
                    )));
                }
                let skill_md = resolved_path.join("SKILL.md");
                let parsed = parse_skill_md(&skill_md)?;
                validate_leaf_tree_no_escape(&resolved_path)?;

                let mode = entry.spec.link_mode.unwrap_or(LocalLinkMode::Direct);
                match mode {
                    LocalLinkMode::Direct => {
                        let content_hash = hash_directory(&resolved_path)?;
                        materialized.insert(
                            skill_id.clone(),
                            MaterializedSkill {
                                id: skill_id.clone(),
                                skill_name: parsed.frontmatter.name,
                                source_dir: resolved_path,
                                store_blob_path: None,
                                content_hash,
                                is_local_direct: true,
                            },
                        );
                    }
                    LocalLinkMode::Snapshot => {
                        let (content_hash, blob_path) = if dry_run {
                            let hash = hash_directory(&resolved_path)?;
                            let bp = self.store.blob_path_for_hash(&hash);
                            (hash, bp)
                        } else {
                            let blob = self.store.ingest_directory(&resolved_path)?;
                            (blob.content_hash, blob.blob_path)
                        };
                        if !entry.is_local_override {
                            let new_locked = LockedSkill {
                                id: skill_id.clone(),
                                source_kind: LockedSourceKind::LocalSnapshot,
                                source: local_raw.clone(),
                                subpath: None,
                                ref_name: None,
                                resolved_commit: None,
                                content_hash: content_hash.clone(),
                                skill_name: parsed.frontmatter.name.clone(),
                                from_preset: entry.from_preset.clone(),
                            };
                            if lockfile.find_skill(skill_id) != Some(&new_locked) {
                                lockfile.upsert_skill(new_locked);
                                lock_dirty = true;
                            }
                        }
                        materialized.insert(
                            skill_id.clone(),
                            MaterializedSkill {
                                id: skill_id.clone(),
                                skill_name: parsed.frontmatter.name,
                                source_dir: blob_path.clone(),
                                store_blob_path: Some(blob_path),
                                content_hash,
                                is_local_direct: false,
                            },
                        );
                    }
                }
                continue;
            }

            let source = entry.spec.source.as_deref().ok_or_else(|| {
                SkmError::InvalidArgument(format!(
                    "skill '{skill_id}' must specify either 'source' or 'path'"
                ))
            })?;

            let force_this_skill = force_fetch
                && match update_filter {
                    None => true,
                    Some(filter) => {
                        let preset_filter = filter.strip_prefix("preset:").unwrap_or(filter);
                        skill_id == filter
                            || entry.from_preset.as_deref() == Some(preset_filter)
                    }
                };

            let canonical_source = GitClient::normalize_source_url(source);
            let existing_lock = if force_this_skill {
                None
            } else {
                lockfile
                    .find_skill(skill_id)
                    .filter(|locked| {
                        locked.source_kind == LockedSourceKind::Git
                            && locked.source == canonical_source
                            && locked.subpath == entry.spec.subpath
                            && (locked.ref_name.is_none() || locked.ref_name == entry.spec.ref_name)
                    })
                    .cloned()
            };

            // Fast offline path: if locked (with matching source/subpath/ref) and blob already exists with matching hash, skip git!
            if let Some(locked) = &existing_lock {
                let candidate_blob = self.store.blob_path_for_hash(&locked.content_hash);
                if self.store.verify_blob(&candidate_blob, &locked.content_hash)? {
                    materialized.insert(
                        skill_id.clone(),
                        MaterializedSkill {
                            id: skill_id.clone(),
                            skill_name: locked.skill_name.clone(),
                            source_dir: candidate_blob.clone(),
                            store_blob_path: Some(candidate_blob),
                            content_hash: locked.content_hash.clone(),
                            is_local_direct: false,
                        },
                    );
                    continue;
                }
            }

            let pinned_commit = existing_lock
                .as_ref()
                .and_then(|l| l.resolved_commit.as_deref());
            let cache_key = (
                canonical_source,
                entry.spec.ref_name.clone(),
                pinned_commit.map(str::to_string),
            );
            let checkout = if let Some(cached) = checkout_cache.get(&cache_key) {
                cached.clone()
            } else {
                let fetched = self.git.ensure_commit(
                    source,
                    entry.spec.ref_name.as_deref(),
                    pinned_commit,
                    force_this_skill,
                )?;
                checkout_cache.insert(cache_key, fetched.clone());
                fetched
            };

            let tmp_export = tempfile::TempDir::new()?;
            self.git.export_tree(
                &checkout.canonical_url,
                &checkout.resolved_commit,
                entry.spec.subpath.as_deref(),
                tmp_export.path(),
            )?;

            let skill_md_path = tmp_export.path().join("SKILL.md");
            let parsed = parse_skill_md(&skill_md_path)?;
            let (content_hash, blob_path) = if dry_run {
                validate_leaf_tree_no_escape(tmp_export.path())?;
                let hash = hash_directory(tmp_export.path())?;
                let bp = self.store.blob_path_for_hash(&hash);
                (hash, bp)
            } else {
                let blob = self.store.ingest_directory(tmp_export.path())?;
                (blob.content_hash, blob.blob_path)
            };

            // Verify integrity against lockfile when pinned
            if let Some(locked) = &existing_lock
                && locked.content_hash != content_hash
            {
                return Err(SkmError::IntegrityMismatch {
                    skill_id: skill_id.clone(),
                    expected: locked.content_hash.clone(),
                    actual: content_hash,
                });
            }

            if !entry.is_local_override {
                let new_locked = LockedSkill {
                    id: skill_id.clone(),
                    source_kind: LockedSourceKind::Git,
                    source: checkout.canonical_url,
                    subpath: entry.spec.subpath.clone(),
                    ref_name: entry.spec.ref_name.clone(),
                    resolved_commit: Some(checkout.resolved_commit),
                    content_hash: content_hash.clone(),
                    skill_name: parsed.frontmatter.name.clone(),
                    from_preset: entry.from_preset.clone(),
                };
                if lockfile.find_skill(skill_id) != Some(&new_locked) {
                    lockfile.upsert_skill(new_locked);
                    lock_dirty = true;
                }
            }

            materialized.insert(
                skill_id.clone(),
                MaterializedSkill {
                    id: skill_id.clone(),
                    skill_name: parsed.frontmatter.name,
                    source_dir: blob_path.clone(),
                    store_blob_path: Some(blob_path),
                    content_hash,
                    is_local_direct: false,
                },
            );
        }

        // Prune lockfile entries removed from manifest (excluding local overrides)
        let before_len = lockfile.skills.len();
        lockfile
            .skills
            .retain(|s| resolved.skills.contains_key(&s.id));
        if lockfile.skills.len() != before_len {
            lock_dirty = true;
        }

        Ok((materialized, lock_dirty))
    }

    /// Runs the full Plan -> Apply pipeline for a scope.
    pub fn sync(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        opts: &SyncOptions,
    ) -> Result<SyncExecutionReport> {
        let agents = probe_agents(&self.paths, &self.config, workspace_root)?;
        if let Some(filter) = &opts.agent_filter {
            for req in filter {
                if !agents.iter().any(|a| a.id() == req) {
                    return Err(SkmError::UnknownAgent(req.clone()));
                }
            }
        }

        let (resolved, mut lockfile, preset_lock_dirty) = self
            .load_and_resolve_manifest_filtered(
                scope,
                workspace_root,
                opts.force_fetch,
                opts.update_filter.as_deref(),
            )?;
        if let Some(target_id) = opts.update_filter.as_deref() {
            let preset_id = target_id.strip_prefix("preset:").unwrap_or(target_id);
            let known_skill = resolved.skills.contains_key(target_id);
            let known_preset = resolved.presets.contains_key(preset_id);
            if !known_skill && !known_preset {
                return Err(SkmError::UnknownSkill(target_id.to_string()));
            }
        }
        let (materialized, skill_lock_dirty) = self.materialize_skills_with_options(
            scope,
            workspace_root,
            &resolved,
            &mut lockfile,
            opts.force_fetch,
            opts.update_filter.as_deref(),
            opts.dry_run,
        )?;
        let lock_dirty = preset_lock_dirty || skill_lock_dirty;

        let link_mode = resolved
            .project
            .link_mode
            .unwrap_or(self.config.deploy.link_mode);
        let git_mode = resolved.project.git_mode;

        let _lock = if !opts.dry_run {
            Some(StateLock::acquire(&self.paths.ledger_lock_file())?)
        } else {
            None
        };
        let mut ledger = OwnershipLedger::load(&self.paths.ledger_file())?;

        let ctx = PlanContext {
            scope,
            workspace_root: workspace_root.map(Path::to_path_buf),
            link_mode,
            deploy_strategy: self.config.deploy.default_strategy,
            git_mode,
            materialized,
            agent_filter: opts.agent_filter.clone(),
            adopt: opts.adopt,
            force: opts.force,
            conflict_resolutions: opts.conflict_resolutions.clone(),
        };

        let adapter = SkillAdapter;
        let mut ops = adapter.plan(&resolved, &agents, &ledger, &ctx)?;

        // Compute project Git exclude op only when the fenced block would actually change
        if scope == LedgerScope::Project
            && let Some(ws) = workspace_root
                && let Some(exclude_file) = resolve_git_exclude_file(ws, git_mode)? {
                    let entries = compute_desired_exclude_entries(ws, &ledger, &ops);
                    let workspace_key = workspace_fence_key(ws);
                    if fenced_exclude_needs_update(&exclude_file, &workspace_key, &entries)? {
                        ops.push(SyncOp::UpdateGitExclude {
                            exclude_file,
                            workspace_key,
                            entries,
                        });
                    }
                }

        let plan = SyncPlan {
            scope: Some(scope),
            workspace_root: workspace_root.map(Path::to_path_buf),
            ops: ops.clone(),
        };

        let skipped_conflicts = plan
            .ops
            .iter()
            .filter(|op| matches!(op, SyncOp::SkipConflict { .. }))
            .count();

        if opts.dry_run {
            return Ok(SyncExecutionReport {
                scope,
                workspace_root: workspace_root.map(Path::to_path_buf),
                dry_run: true,
                plan,
                applied_ops: 0,
                skipped_conflicts,
                lockfile_updated: false,
            });
        }

        let mut applied_ops = 0usize;
        for op in &ops {
            match op {
                SyncOp::Install {
                    artifact_id,
                    agent_ids,
                    target,
                    source_dir,
                    store_path,
                    content_hash,
                    strategy,
                    supports_symlinks,
                    force_copy,
                }
                | SyncOp::Update {
                    artifact_id,
                    agent_ids,
                    target,
                    source_dir,
                    store_path,
                    new_hash: content_hash,
                    strategy,
                    supports_symlinks,
                    force_copy,
                    ..
                }
                | SyncOp::Adopt {
                    artifact_id,
                    agent_ids,
                    target,
                    source_dir,
                    store_path,
                    content_hash,
                    strategy,
                    supports_symlinks,
                    force_copy,
                } => {
                    let deployed = deploy_target(
                        source_dir,
                        target,
                        *strategy,
                        *supports_symlinks,
                        *force_copy,
                    )?;
                    ledger.upsert(LedgerEntry {
                        scope,
                        workspace_root: workspace_root.map(Path::to_path_buf),
                        artifact_kind: ArtifactKind::Skill,
                        artifact_id: artifact_id.clone(),
                        agent_ids: agent_ids.clone(),
                        target_path: target.clone(),
                        store_path: store_path.clone(),
                        strategy: deployed,
                        content_hash: content_hash.clone(),
                        updated_at: Utc::now(),
                    });
                    applied_ops += 1;
                }
                SyncOp::Remove {
                    target,
                    previous_strategy,
                    ..
                } => {
                    remove_managed_target(target, *previous_strategy)?;
                    ledger.remove_by_target(target);
                    applied_ops += 1;
                }
                SyncOp::UpdateGitExclude {
                    exclude_file,
                    workspace_key,
                    entries,
                } => {
                    if write_fenced_exclude_block(exclude_file, workspace_key, entries)? {
                        applied_ops += 1;
                    }
                }
                SyncOp::SkipConflict { .. } => {}
            }
        }

        ledger.save_atomic(&self.paths.ledger_file())?;

        let (_, _, lock_path) = self.manifest_paths(scope, workspace_root)?;
        if lock_dirty || (!lock_path.exists() && !lockfile.skills.is_empty()) {
            lockfile.save_atomic(&lock_path)?;
        }

        Ok(SyncExecutionReport {
            scope,
            workspace_root: workspace_root.map(Path::to_path_buf),
            dry_run: false,
            plan,
            applied_ops,
            skipped_conflicts,
            lockfile_updated: lock_dirty,
        })
    }

    /// Computes the Skills x Agents status matrix for `skm status` and the TUI.
    pub fn status(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
    ) -> Result<StatusReport> {
        let agents = probe_agents(&self.paths, &self.config, workspace_root)?;
        let (base_path, local_path, lock_path) = self.manifest_paths(scope, workspace_root)?;
        let base = Manifest::load(&base_path)?;
        let local = if local_path.exists() {
            Some(Manifest::load(&local_path)?)
        } else {
            None
        };
        let lockfile = Lockfile::load(&lock_path)?;
        let ledger = OwnershipLedger::load(&self.paths.ledger_file())?;

        // Load presets without forcing network fetch (best effort from cache)
        let mut expanded_presets = BTreeMap::new();
        for (preset_id, preset_spec) in merged_preset_specs(&base, local.as_ref()) {
            if let Some(locked) = lockfile.find_preset(&preset_id)
                && let Ok(raw) = self.git.show_file(
                    &locked.source,
                    &locked.resolved_commit,
                    &preset_spec.path,
                )
                    && let Ok(parsed) = toml::from_str::<PresetManifest>(&raw) {
                        expanded_presets.insert(preset_id.clone(), parsed);
                    }
        }
        let resolved = resolve_manifest(&base, local.as_ref(), &expanded_presets)?;
        let link_mode = resolved
            .project
            .link_mode
            .unwrap_or(self.config.deploy.link_mode);

        let visible_agents: Vec<&ResolvedAgent> = agents
            .iter()
            .filter(|a| a.state.visible_in_matrix())
            .collect();

        let base_dir = match scope {
            LedgerScope::Project => workspace_root
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.paths.config_dir.clone()),
            LedgerScope::Global => self.paths.config_dir.clone(),
        };

        let mut rows = Vec::new();
        let mut conflicts = 0usize;
        let mut pending_ops = 0usize;
        let mut desired_targets: HashSet<PathBuf> = HashSet::new();

        for (skill_id, entry) in &resolved.skills {
            let locked = lockfile.find_skill(skill_id);
            let locked_commit = locked.and_then(|l| l.resolved_commit.clone());

            let expected_source_dir: Option<PathBuf> = if let Some(local_raw) = &entry.spec.path {
                let resolved_local = resolve_local_path(&base_dir, local_raw);
                match entry.spec.link_mode.unwrap_or(LocalLinkMode::Direct) {
                    LocalLinkMode::Direct => Some(resolved_local),
                    LocalLinkMode::Snapshot => locked
                        .map(|l| self.store.blob_path_for_hash(&l.content_hash))
                        .filter(|p| p.is_dir()),
                }
            } else {
                locked
                    .map(|l| self.store.blob_path_for_hash(&l.content_hash))
                    .filter(|p| p.is_dir())
            };
            let expected_hash: Option<String> = if let Some(local_raw) = &entry.spec.path {
                let resolved_local = resolve_local_path(&base_dir, local_raw);
                hash_directory(&resolved_local).ok()
            } else {
                locked.map(|l| l.content_hash.clone())
            };

            let mut cells = BTreeMap::new();
            for agent in &visible_agents {
                let desired_for_agent =
                    agent.state.included_in_sync() && entry.agents.matches(agent.id());
                let target = agent
                    .target_skills_dir(scope, workspace_root, link_mode)
                    .map(|d| d.join(skill_id));
                if desired_for_agent
                    && let Some(t) = &target
                {
                    desired_targets.insert(t.clone());
                }

                let cell = match target {
                    Some(t) => {
                        let on_disk = std::fs::symlink_metadata(&t).is_ok();
                        let led = ledger.find_by_target(&t);
                        match (desired_for_agent, led, on_disk) {
                            (true, Some(l), true) => {
                                if is_broken_link(&t) {
                                    conflicts += 1;
                                    CellStatus::Conflict
                                } else if l.strategy == DeployedStrategy::Copy {
                                    let drifted = hash_directory(&t)
                                        .map(|h| h != l.content_hash)
                                        .unwrap_or(true);
                                    if drifted {
                                        conflicts += 1;
                                        CellStatus::Conflict
                                    } else if expected_hash
                                        .as_deref()
                                        .is_some_and(|eh| eh != l.content_hash)
                                    {
                                        pending_ops += 1;
                                        CellStatus::Missing
                                    } else {
                                        CellStatus::Copied
                                    }
                                } else {
                                    let stale_hash = expected_hash
                                        .as_deref()
                                        .is_some_and(|eh| eh != l.content_hash);
                                    let wrong_link = expected_source_dir
                                        .as_deref()
                                        .is_some_and(|sd| !link_points_to(&t, sd));
                                    if stale_hash || wrong_link {
                                        pending_ops += 1;
                                        CellStatus::Missing
                                    } else {
                                        CellStatus::Linked
                                    }
                                }
                            }
                            (true, None, true) => {
                                conflicts += 1;
                                CellStatus::Conflict
                            }
                            (true, _, false) => {
                                pending_ops += 1;
                                CellStatus::Missing
                            }
                            (false, _, _) => {
                                // Show shared-root inheritance glyph if agent's configured shared_project_dir has this skill
                                let shared_materialized = scope == LedgerScope::Project
                                    && workspace_root.is_some_and(|ws| {
                                        agent
                                            .descriptor
                                            .skills
                                            .shared_project_dir
                                            .as_deref()
                                            .is_some_and(|shared| {
                                                ws.join(shared).join(skill_id).exists()
                                            })
                                    });
                                if shared_materialized {
                                    CellStatus::InheritedShared
                                } else {
                                    CellStatus::Off
                                }
                            }
                        }
                    }
                    None => CellStatus::Off,
                };
                cells.insert(agent.id().to_string(), cell);
            }

            rows.push(SkillStatusRow {
                skill_id: skill_id.clone(),
                from_preset: entry.from_preset.clone(),
                is_local_override: entry.is_local_override,
                locked_commit,
                cells,
            });
        }

        // Count pending removals for managed targets in this scope no longer desired
        for entry in ledger.entries_for_scope(scope, workspace_root, ArtifactKind::Skill) {
            if !desired_targets.contains(&entry.target_path) {
                pending_ops += 1;
            }
        }

        Ok(StatusReport {
            scope,
            workspace_root: workspace_root.map(Path::to_path_buf),
            agents,
            rows,
            pending_ops,
            conflicts,
        })
    }

    /// Checks upstream commits for Git-sourced skills without mutating disk (`skm update --check`).
    pub fn check_updates(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        skill_filter: Option<&str>,
    ) -> Result<Vec<UpdateCheckItem>> {
        let (resolved, lockfile, _) = self.load_and_resolve_manifest(scope, workspace_root, false)?;
        if let Some(id) = skill_filter {
            let preset_id = id.strip_prefix("preset:").unwrap_or(id);
            let known_skill = resolved.skills.contains_key(id);
            let known_preset = resolved.presets.contains_key(preset_id);
            if !known_skill && !known_preset {
                return Err(SkmError::UnknownSkill(id.to_string()));
            }
        }

        let mut items = Vec::new();
        for (skill_id, entry) in &resolved.skills {
            if let Some(filter) = skill_filter
                && skill_id != filter {
                    continue;
                }
            let Some(source) = entry.spec.source.as_deref() else {
                continue;
            };
            let latest = self.git.ensure_commit(
                source,
                entry.spec.ref_name.as_deref(),
                None,
                true,
            )?;
            let current = lockfile
                .find_skill(skill_id)
                .and_then(|l| l.resolved_commit.clone());
            let has_update = current.as_deref() != Some(latest.resolved_commit.as_str());
            items.push(UpdateCheckItem {
                skill_id: skill_id.clone(),
                current_commit: current,
                latest_commit: latest.resolved_commit,
                has_update,
            });
        }
        for (preset_id, spec) in &resolved.presets {
            if let Some(filter) = skill_filter {
                let wanted = filter == preset_id || filter == format!("preset:{preset_id}");
                if !wanted {
                    continue;
                }
            }
            let latest = self.git.ensure_commit(
                &spec.source,
                spec.ref_name.as_deref(),
                None,
                true,
            )?;
            let current = lockfile
                .find_preset(preset_id)
                .map(|p| p.resolved_commit.clone());
            let has_update = current.as_deref() != Some(latest.resolved_commit.as_str());
            items.push(UpdateCheckItem {
                skill_id: format!("preset:{preset_id}"),
                current_commit: current,
                latest_commit: latest.resolved_commit,
                has_update,
            });
        }
        Ok(items)
    }

    /// Runs `skm doctor` diagnostics across ledger, targets, frontmatter, shadowing, and duplicates.
    pub fn doctor(&self, workspace_root: Option<&Path>, fix: bool) -> Result<DoctorReport> {
        let _lock = if fix {
            Some(StateLock::acquire(&self.paths.ledger_lock_file())?)
        } else {
            None
        };
        let mut ledger = OwnershipLedger::load(&self.paths.ledger_file())?;
        let mut diagnostics = Vec::new();
        let mut ledger_dirty = false;

        // 1. Stale workspaces in state.json
        let stale: Vec<LedgerEntry> = ledger
            .entries
            .iter()
            .filter(|e| {
                e.scope == LedgerScope::Project
                    && e.workspace_root.as_ref().is_some_and(|ws| !ws.exists())
            })
            .cloned()
            .collect();
        if !stale.is_empty() {
            if fix {
                ledger.prune_stale_workspaces();
                ledger_dirty = true;
            }
            for entry in stale {
                diagnostics.push(Diagnostic {
                    severity: DiagnosticSeverity::Warning,
                    code: "stale_workspace".into(),
                    message: format!(
                        "ledger references deleted workspace for skill '{}'",
                        entry.artifact_id
                    ),
                    path: entry.workspace_root,
                    fixed: fix,
                });
            }
        }

        // 2. Broken links, drifted managed copies, invalid SKILL.md, name mismatch
        for entry in &ledger.entries {
            let meta = std::fs::symlink_metadata(&entry.target_path);
            let missing_or_broken = meta.is_err() || is_broken_link(&entry.target_path);
            if missing_or_broken {
                let mut fixed = false;
                if fix
                    && let Some(blob) = &entry.store_path
                        && blob.is_dir() {
                            let strat = match entry.strategy {
                                DeployedStrategy::Symlink => crate::config::DeployStrategy::Symlink,
                                DeployedStrategy::Junction => {
                                    crate::config::DeployStrategy::Junction
                                }
                                DeployedStrategy::Copy => crate::config::DeployStrategy::Copy,
                            };
                            if deploy_target(blob, &entry.target_path, strat, true, false).is_ok() {
                                fixed = true;
                            }
                        }
                diagnostics.push(Diagnostic {
                    severity: DiagnosticSeverity::Error,
                    code: "broken_target".into(),
                    message: format!(
                        "managed target for skill '{}' is missing or broken",
                        entry.artifact_id
                    ),
                    path: Some(entry.target_path.clone()),
                    fixed,
                });
                continue;
            }

            if entry.strategy == DeployedStrategy::Copy
                && let Ok(actual) = hash_directory(&entry.target_path)
                    && actual != entry.content_hash {
                        let mut fixed = false;
                        if fix
                            && let Some(blob) = &entry.store_path
                                && blob.is_dir()
                                && deploy_target(
                                    blob,
                                    &entry.target_path,
                                    crate::config::DeployStrategy::Copy,
                                    true,
                                    true,
                                )
                                .is_ok()
                                {
                                    fixed = true;
                                }
                        diagnostics.push(Diagnostic {
                            severity: DiagnosticSeverity::Warning,
                            code: "copy_drift".into(),
                            message: format!(
                                "managed copy for '{}' has local modifications (run `skm sync --force` to overwrite)",
                                entry.artifact_id
                            ),
                            path: Some(entry.target_path.clone()),
                            fixed,
                        });
                    }

            let skill_md = entry.target_path.join("SKILL.md");
            match parse_skill_md(&skill_md) {
                Err(e) => {
                    diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Error,
                        code: "invalid_skill_md".into(),
                        message: format!("invalid SKILL.md for '{}': {e}", entry.artifact_id),
                        path: Some(skill_md),
                        fixed: false,
                    });
                }
                Ok(parsed) => {
                    if parsed.frontmatter.name != entry.artifact_id {
                        diagnostics.push(Diagnostic {
                            severity: DiagnosticSeverity::Info,
                            code: "skill_name_mismatch".into(),
                            message: format!(
                                "deployed folder '{}' differs from SKILL.md frontmatter name '{}'",
                                entry.artifact_id, parsed.frontmatter.name
                            ),
                            path: Some(entry.target_path.clone()),
                            fixed: false,
                        });
                    }
                }
            }
        }

        // 3. Duplicate shared-root collisions in project workspace (shared_project_dir + private dir)
        if let Some(ws) = workspace_root {
            let agents = probe_agents(&self.paths, &self.config, Some(ws))?;
            for agent in &agents {
                if agent.descriptor.skills.shared_root_only {
                    continue;
                }
                let Some(shared_rel) = agent.descriptor.skills.shared_project_dir.as_deref() else {
                    continue;
                };
                let shared_root = ws.join(shared_rel);
                if !shared_root.is_dir() {
                    continue;
                }
                let priv_dir = ws.join(&agent.descriptor.skills.project_dir);
                if !priv_dir.is_dir() || priv_dir == shared_root {
                    continue;
                }
                let Ok(rd) = std::fs::read_dir(&shared_root) else {
                    continue;
                };
                for e in rd.flatten() {
                    let Some(sid) = e.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    let dup = priv_dir.join(&sid);
                    if std::fs::symlink_metadata(&dup).is_ok() {
                        diagnostics.push(Diagnostic {
                            severity: DiagnosticSeverity::Warning,
                            code: "duplicate_shared_root".into(),
                            message: format!(
                                "skill '{sid}' exists in both {shared_rel} and {} ({})",
                                agent.descriptor.skills.project_dir,
                                agent.id()
                            ),
                            path: Some(dup),
                            fixed: false,
                        });
                    }
                }
            }

            // 4. Global vs project skill shadowing
            let global_m = Manifest::load(&self.paths.global_manifest_file())?;
            let proj_m = Manifest::load(&ws.join("skm.toml"))?;
            for skill_id in proj_m.skills.keys() {
                if global_m.skills.contains_key(skill_id) {
                    diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Info,
                        code: "scope_shadowing".into(),
                        message: format!(
                            "skill '{skill_id}' is defined in both global and project skm.toml"
                        ),
                        path: Some(ws.join("skm.toml")),
                        fixed: false,
                    });
                }
            }

            // 5. Out-of-sync lockfile check (exclude skm.local.toml-only skills and disabled skills)
            let local_m = if ws.join("skm.local.toml").is_file() {
                Some(Manifest::load(&ws.join("skm.local.toml"))?)
            } else {
                None
            };
            let lock = Lockfile::load(&ws.join("skm.lock"))?;
            for (skill_id, spec) in &proj_m.skills {
                let disabled_in_base = spec.enabled == Some(false);
                let disabled_in_local = local_m
                    .as_ref()
                    .and_then(|l| l.skills.get(skill_id))
                    .and_then(|s| s.enabled)
                    == Some(false);
                if disabled_in_base || disabled_in_local {
                    continue;
                }
                if spec.source.is_some() && lock.find_skill(skill_id).is_none() {
                    diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Warning,
                        code: "unlocked_skill".into(),
                        message: format!(
                            "skill '{skill_id}' is in skm.toml but missing from skm.lock (run `skm sync`)"
                        ),
                        path: Some(ws.join("skm.lock")),
                        fixed: false,
                    });
                }
            }
            for (preset_id, _) in merged_preset_specs(&proj_m, local_m.as_ref()) {
                if lock.find_preset(&preset_id).is_none() {
                    diagnostics.push(Diagnostic {
                        severity: DiagnosticSeverity::Warning,
                        code: "unlocked_preset".into(),
                        message: format!(
                            "preset '{preset_id}' is in manifest but missing from skm.lock (run `skm sync`)"
                        ),
                        path: Some(ws.join("skm.lock")),
                        fixed: false,
                    });
                }
            }
        }

        if ledger_dirty {
            ledger.save_atomic(&self.paths.ledger_file())?;
        }

        Ok(DoctorReport { diagnostics })
    }

    /// Garbage-collects dead workspaces from `state.json` and unreferenced blobs in `store/blobs/`.
    pub fn gc(&self, dry_run: bool) -> Result<GcReport> {
        let _lock = if !dry_run {
            Some(StateLock::acquire(&self.paths.ledger_lock_file())?)
        } else {
            None
        };
        let mut ledger = OwnershipLedger::load(&self.paths.ledger_file())?;
        let pruned = ledger.prune_stale_workspaces();
        let referenced = ledger.referenced_store_paths();
        let removed_blobs = self.store.garbage_collect(&referenced, dry_run)?;
        if !dry_run && !pruned.is_empty() {
            ledger.save_atomic(&self.paths.ledger_file())?;
        }
        Ok(GcReport {
            dry_run,
            pruned_workspaces: pruned.len(),
            removed_blobs,
        })
    }

    /// Scaffolds a project-local `skm.toml`, optionally adopting or importing existing agent skills.
    pub fn init_project(
        &self,
        workspace_root: &Path,
        git_mode: GitMode,
        from_existing: Option<&str>,
    ) -> Result<Vec<String>> {
        let manifest_path = workspace_root.join("skm.toml");
        if !manifest_path.exists() {
            init_manifest_file(&manifest_path, git_mode, true)?;
        }

        let Some(mode) = from_existing else {
            return Ok(Vec::new());
        };
        if mode != "adopt" && mode != "import" {
            return Err(SkmError::InvalidArgument(format!(
                "invalid --from-existing mode '{mode}', expected 'adopt' or 'import'"
            )));
        }

        let agents = probe_agents(&self.paths, &self.config, Some(workspace_root))?;
        let mut discovered_by_id: BTreeMap<String, (PathBuf, Vec<String>)> = BTreeMap::new();

        for agent in &agents {
            let mut candidate_dirs = vec![workspace_root.join(&agent.descriptor.skills.project_dir)];
            if let Some(shared) = &agent.descriptor.skills.shared_project_dir {
                candidate_dirs.push(workspace_root.join(shared));
            }
            for dir in candidate_dirs {
                if !dir.is_dir() {
                    continue;
                }
                for skill in discover_skills(&dir)? {
                    let skill_id = skill
                        .leaf_dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&skill.name)
                        .to_string();
                    discovered_by_id
                        .entry(skill_id)
                        .and_modify(|(_, ags)| {
                            if !ags.iter().any(|a| a == agent.id()) {
                                ags.push(agent.id().to_string());
                            }
                        })
                        .or_insert_with(|| (skill.leaf_dir, vec![agent.id().to_string()]));
                }
            }
        }

        let mut added = Vec::new();
        for (skill_id, (leaf_dir, _ags)) in discovered_by_id {
            validate_skill_id(&skill_id)?;
            let rel = leaf_dir
                .strip_prefix(workspace_root)
                .unwrap_or(&leaf_dir)
                .to_string_lossy()
                .replace('\\', "/");
            let rel_path = if rel.starts_with("./") {
                rel
            } else {
                format!("./{rel}")
            };

            let link_mode = if mode == "import" {
                LocalLinkMode::Snapshot
            } else {
                LocalLinkMode::Direct
            };

            upsert_skill_in_manifest(
                &manifest_path,
                &skill_id,
                &SkillSpec {
                    path: Some(rel_path),
                    link_mode: Some(link_mode),
                    agents: Some(AgentSelection::All),
                    ..Default::default()
                },
            )?;
            added.push(skill_id);
        }

        Ok(added)
    }

    /// Discovers skills inside a Git or local source and registers them into the target manifest.
    pub fn add_source(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        opts: &AddSourceOptions<'_>,
    ) -> Result<Vec<String>> {
        let source = opts.source;
        let skill_filter = opts.skill_filter;
        let all_skills = opts.all_skills;
        let ref_name = opts.ref_name;
        let local_override_file = opts.local_override_file;
        let (base_path, local_path, _) = self.manifest_paths(scope, workspace_root)?;
        let target_manifest = if local_override_file {
            local_path
        } else {
            base_path
        };

        let base_dir = match scope {
            LedgerScope::Project => workspace_root
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.paths.config_dir.clone()),
            LedgerScope::Global => self.paths.config_dir.clone(),
        };

        // Detect whether `source` is a local directory path
        let candidate_local = resolve_local_path(&base_dir, source);
        let is_local_dir = candidate_local.is_dir() && !candidate_local.join("HEAD").is_file();

        if is_local_dir {
            let discovered = discover_skills(&candidate_local)?;
            if discovered.is_empty() {
                return Err(SkmError::InvalidArgument(format!(
                    "no SKILL.md found under {}",
                    candidate_local.display()
                )));
            }
            let selected = select_discovered(&discovered, skill_filter, all_skills)?;
            let mut ids = Vec::new();
            for sk in selected {
                validate_skill_id(&sk.name)?;
                let path_str = if sk.rel_subpath == "." {
                    source.to_string()
                } else {
                    format!("{}/{}", source.trim_end_matches('/'), sk.rel_subpath)
                };
                upsert_skill_in_manifest(
                    &target_manifest,
                    &sk.name,
                    &SkillSpec {
                        path: Some(path_str),
                        link_mode: Some(LocalLinkMode::Direct),
                        agents: Some(AgentSelection::All),
                        ..Default::default()
                    },
                )?;
                ids.push(sk.name.clone());
            }
            return Ok(ids);
        }

        // Git source: fetch commit tree and inspect SKILL.md blobs without a full checkout
        let checkout = self.git.ensure_commit(source, ref_name, None, true)?;
        let discovered = discover_skills_git(
            &self.git,
            &checkout.canonical_url,
            &checkout.resolved_commit,
        )?;
        if discovered.is_empty() {
            return Err(SkmError::InvalidArgument(format!(
                "no SKILL.md found in repository {source}"
            )));
        }

        let selected = select_discovered(&discovered, skill_filter, all_skills)?;
        let mut ids = Vec::new();
        for sk in selected {
            validate_skill_id(&sk.name)?;
            let subpath = if sk.rel_subpath == "." {
                None
            } else {
                Some(sk.rel_subpath.clone())
            };
            upsert_skill_in_manifest(
                &target_manifest,
                &sk.name,
                &SkillSpec {
                    source: Some(source.to_string()),
                    subpath,
                    ref_name: ref_name.map(str::to_string),
                    agents: Some(AgentSelection::All),
                    ..Default::default()
                },
            )?;
            ids.push(sk.name.clone());
        }
        Ok(ids)
    }

    /// Discovers skill candidates from a local path or Git source without mutating the manifest.
    pub fn discover_source(
        &self,
        base_dir: &Path,
        source: &str,
        ref_name: Option<&str>,
    ) -> Result<Vec<SourceSkillCandidate>> {
        let candidate_local = resolve_local_path(base_dir, source);
        let is_local_dir = candidate_local.is_dir() && !candidate_local.join("HEAD").is_file();
        let discovered = if is_local_dir {
            discover_skills(&candidate_local)?
        } else {
            let checkout = self.git.ensure_commit(source, ref_name, None, true)?;
            discover_skills_git(
                &self.git,
                &checkout.canonical_url,
                &checkout.resolved_commit,
            )?
        };
        Ok(discovered
            .into_iter()
            .map(|d| SourceSkillCandidate {
                name: d.name,
                description: d.description,
                rel_subpath: d.rel_subpath,
            })
            .collect())
    }

    /// Registers already-discovered skill candidates from a source without re-fetching or re-scanning.
    pub fn add_source_candidates(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        source: &str,
        ref_name: Option<&str>,
        candidates: &[SourceSkillCandidate],
        local_override_file: bool,
    ) -> Result<Vec<String>> {
        if candidates.is_empty() {
            return Err(SkmError::InvalidArgument(
                "no skills selected to add".into(),
            ));
        }
        let (base_path, local_path, _) = self.manifest_paths(scope, workspace_root)?;
        let target_manifest = if local_override_file {
            local_path
        } else {
            base_path
        };
        let base_dir = match scope {
            LedgerScope::Project => workspace_root
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.paths.config_dir.clone()),
            LedgerScope::Global => self.paths.config_dir.clone(),
        };
        let candidate_local = resolve_local_path(&base_dir, source);
        let is_local_dir = candidate_local.is_dir() && !candidate_local.join("HEAD").is_file();
        let mut ids = Vec::new();
        for candidate in candidates {
            validate_skill_id(&candidate.name)?;
            let spec = if is_local_dir {
                let path_str = if candidate.rel_subpath == "." {
                    source.to_string()
                } else {
                    format!(
                        "{}/{}",
                        source.trim_end_matches('/'),
                        candidate.rel_subpath
                    )
                };
                SkillSpec {
                    path: Some(path_str),
                    link_mode: Some(LocalLinkMode::Direct),
                    agents: Some(AgentSelection::All),
                    ..Default::default()
                }
            } else {
                let subpath = if candidate.rel_subpath == "." {
                    None
                } else {
                    Some(candidate.rel_subpath.clone())
                };
                SkillSpec {
                    source: Some(source.to_string()),
                    subpath,
                    ref_name: ref_name.map(str::to_string),
                    agents: Some(AgentSelection::All),
                    ..Default::default()
                }
            };
            upsert_skill_in_manifest(&target_manifest, &candidate.name, &spec)?;
            ids.push(candidate.name.clone());
        }
        Ok(ids)
    }

    /// Registers a registry catalog entry in the manifest (recording its registry origin).
    pub fn add_registry_skill(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        provider_id: &str,
        entry: &crate::registry::RegistryEntry,
        local_override_file: bool,
    ) -> Result<String> {
        validate_skill_id(&entry.id)?;
        if entry.source.trim().is_empty() {
            return Err(SkmError::InvalidArgument(format!(
                "registry entry '{}' has an empty source",
                entry.id
            )));
        }
        let (base_path, local_path, _) = self.manifest_paths(scope, workspace_root)?;
        let target_manifest = if local_override_file {
            local_path
        } else {
            base_path
        };
        upsert_skill_in_manifest(
            &target_manifest,
            &entry.id,
            &SkillSpec {
                source: Some(entry.source.clone()),
                subpath: entry.subpath.clone(),
                ref_name: entry.default_ref.clone(),
                agents: Some(AgentSelection::All),
                registry: Some(provider_id.to_string()),
                ..Default::default()
            },
        )?;
        Ok(entry.id.clone())
    }

    /// Registers a preset (`[presets.<id>]`) in the target manifest without syncing.
    pub fn add_preset(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        preset_id: &str,
        spec: &PresetSpec,
        local_override_file: bool,
    ) -> Result<String> {
        validate_skill_id(preset_id)?;
        if spec.source.trim().is_empty() {
            return Err(SkmError::InvalidArgument(format!(
                "preset '{preset_id}' has an empty source"
            )));
        }
        let (base_path, local_path, _) = self.manifest_paths(scope, workspace_root)?;
        let target_manifest = if local_override_file {
            local_path
        } else {
            base_path
        };
        crate::manifest::upsert_preset_in_manifest(&target_manifest, preset_id, spec)?;
        Ok(preset_id.to_string())
    }

    /// Removes a skill from the manifest, unlinks all managed targets for it, and optionally purges its store blob.
    pub fn remove_skill(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        skill_id: &str,
        local_override_file: bool,
        purge_store: bool,
    ) -> Result<usize> {
        self.remove_skill_with_force(
            scope,
            workspace_root,
            skill_id,
            local_override_file,
            purge_store,
            false,
        )
    }

    pub fn remove_skill_with_force(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        skill_id: &str,
        local_override_file: bool,
        purge_store: bool,
        force: bool,
    ) -> Result<usize> {
        let (base_path, local_path, lock_path) = self.manifest_paths(scope, workspace_root)?;
        let target_manifest = if local_override_file {
            &local_path
        } else {
            &base_path
        };

        let _lock = StateLock::acquire(&self.paths.ledger_lock_file())?;
        let mut ledger = OwnershipLedger::load(&self.paths.ledger_file())?;

        let matching: Vec<LedgerEntry> = ledger
            .entries_for_scope(scope, workspace_root, ArtifactKind::Skill)
            .into_iter()
            .filter(|e| e.artifact_id == skill_id)
            .cloned()
            .collect();

        // Check whether removing from target_manifest leaves the skill active in the other manifest or a preset.
        let base_m = Manifest::load(&base_path)?;
        let local_m = if local_path.exists() {
            Some(Manifest::load(&local_path)?)
        } else {
            None
        };
        let lockfile_before = Lockfile::load(&lock_path)?;
        let mut expanded_presets = BTreeMap::new();
        for (preset_id, preset_spec) in merged_preset_specs(&base_m, local_m.as_ref()) {
            if let Some(locked) = lockfile_before.find_preset(&preset_id)
                && let Ok(raw) = self.git.show_file(
                    &locked.source,
                    &locked.resolved_commit,
                    &preset_spec.path,
                )
                && let Ok(parsed) = toml::from_str::<PresetManifest>(&raw)
            {
                expanded_presets.insert(preset_id, parsed);
            }
        }
        let in_target_manifest = if local_override_file {
            local_m
                .as_ref()
                .is_some_and(|l| l.skills.contains_key(skill_id))
        } else {
            base_m.skills.contains_key(skill_id)
        };
        let in_other_manifest = if local_override_file {
            base_m
                .skills
                .get(skill_id)
                .is_some_and(|s| s.enabled.unwrap_or(true))
        } else {
            local_m
                .as_ref()
                .and_then(|l| l.skills.get(skill_id))
                .is_some_and(|s| {
                    s.enabled.unwrap_or(true) && (s.source.is_some() || s.path.is_some())
                })
        };
        let in_preset = expanded_presets
            .values()
            .any(|p| p.skills.contains_key(skill_id));

        if !in_target_manifest && !in_preset && matching.is_empty() {
            return Err(SkmError::UnknownSkill(skill_id.to_string()));
        }

        // If removing only a local override while base/preset still owns the skill, keep targets & lockfile intact.
        if local_override_file && in_target_manifest && (in_other_manifest || in_preset) {
            crate::manifest::remove_skill_from_manifest(target_manifest, skill_id)?;
            return Ok(0);
        }

        // Protect drifted managed copies unless `--force` is passed (before mutating manifest or disk).
        if !force {
            for entry in &matching {
                if entry.strategy == DeployedStrategy::Copy
                    && entry.target_path.exists()
                    && hash_directory(&entry.target_path)
                        .map(|actual| actual != entry.content_hash)
                        .unwrap_or(false)
                {
                    return Err(SkmError::Other(anyhow::anyhow!(
                        "managed copy for '{skill_id}' at {} has local modifications; pass --force to remove anyway",
                        entry.target_path.display()
                    )));
                }
            }
        }

        if in_preset {
            // Preset-provided skills must be explicitly disabled so the next `skm sync` does not reinstall them.
            crate::manifest::set_skill_enabled_in_manifest(target_manifest, skill_id, false)?;
        } else if in_target_manifest {
            crate::manifest::remove_skill_from_manifest(target_manifest, skill_id)?;
        }

        // If the other manifest file still provides a standalone definition, don't unlink/delock it.
        if !in_preset && in_other_manifest {
            return Ok(0);
        }

        let mut unlinked = 0usize;
        for entry in &matching {
            remove_managed_target(&entry.target_path, entry.strategy)?;
            ledger.remove_by_target(&entry.target_path);
            unlinked += 1;
        }
        ledger.save_atomic(&self.paths.ledger_file())?;

        if !local_override_file && lock_path.exists() {
            let mut lockfile = Lockfile::load(&lock_path)?;
            lockfile.remove_skill(skill_id);
            lockfile.save_atomic(&lock_path)?;
        }

        // Refresh git exclude block if in project scope
        if scope == LedgerScope::Project
            && let Some(ws) = workspace_root
        {
            let manifest = Manifest::load(&base_path)?;
            if let Some(exclude_file) =
                resolve_git_exclude_file(ws, manifest.project.git_mode)?
            {
                let entries = compute_desired_exclude_entries(ws, &ledger, &[]);
                let _ = write_fenced_exclude_block(
                    &exclude_file,
                    &workspace_fence_key(ws),
                    &entries,
                );
            }
        }

        if purge_store {
            let referenced = ledger.referenced_store_paths();
            let _ = self.store.garbage_collect(&referenced, false)?;
        }

        Ok(unlinked)
    }
}

fn select_discovered<'a>(
    discovered: &'a [crate::discovery::DiscoveredSkill],
    skill_filter: Option<&str>,
    all_skills: bool,
) -> Result<Vec<&'a crate::discovery::DiscoveredSkill>> {
    if let Some(name) = skill_filter {
        let found = discovered
            .iter()
            .find(|d| d.name == name || d.rel_subpath == name)
            .ok_or_else(|| SkmError::UnknownSkill(name.to_string()))?;
        return Ok(vec![found]);
    }
    if discovered.len() == 1 || all_skills {
        return Ok(discovered.iter().collect());
    }
    let names: Vec<&str> = discovered.iter().map(|d| d.name.as_str()).collect();
    Err(SkmError::InvalidArgument(format!(
        "multi-skill source contains {} skills ({}); pass --skill <name> or --all",
        discovered.len(),
        names.join(", ")
    )))
}

fn resolve_local_path(base_dir: &Path, raw: &str) -> PathBuf {
    let expanded = crate::config::expand_path(raw);
    if expanded.is_absolute() {
        expanded
    } else {
        base_dir.join(expanded)
    }
}

fn compute_desired_exclude_entries(
    workspace_root: &Path,
    ledger: &OwnershipLedger,
    ops: &[SyncOp],
) -> Vec<String> {
    let mut targets: HashSet<PathBuf> = ledger
        .entries_for_scope(LedgerScope::Project, Some(workspace_root), ArtifactKind::Skill)
        .into_iter()
        .map(|e| e.target_path.clone())
        .collect();

    for op in ops {
        match op {
            SyncOp::Install { target, .. }
            | SyncOp::Update { target, .. }
            | SyncOp::Adopt { target, .. } => {
                targets.insert(target.clone());
            }
            SyncOp::Remove { target, .. } => {
                targets.remove(target);
            }
            _ => {}
        }
    }

    let mut entries: Vec<String> = targets
        .into_iter()
        .filter_map(|p| {
            p.strip_prefix(workspace_root)
                .ok()
                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        })
        .collect();

    if !entries.is_empty() || workspace_root.join("skm.local.toml").exists() {
        entries.push("skm.local.toml".to_string());
    }
    entries.sort();
    entries.dedup();
    entries
}

/// Helper exposed for tests/CLI to safely clean an existing path.
pub fn cleanup_path(path: &Path) -> Result<()> {
    remove_existing_path_safely(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppPaths;
    use crate::registry::RegistryEntry;
    use tempfile::TempDir;

    fn test_env() -> (TempDir, AppPaths) {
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
        (tmp, paths)
    }

    fn write_skill(dir: &Path, name: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name} test skill\n---\n{body}\n"),
        )
        .unwrap();
    }

    #[test]
    fn engine_discovers_local_source_skills() {
        let (tmp, paths) = test_env();
        let engine = Engine::open(paths).unwrap();
        let repo = tmp.path().join("skills-repo");
        write_skill(&repo.join("skills/beta"), "beta-skill", "# Beta");
        write_skill(&repo.join("skills/alpha"), "alpha-skill", "# Alpha");

        let found = engine.discover_source(tmp.path(), "./skills-repo", None).unwrap();
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha-skill", "beta-skill"]);
        assert_eq!(found[0].rel_subpath, "skills/alpha");
        assert!(found[0].description.as_deref().unwrap().contains("test skill"));
    }

    #[test]
    fn git_discovery_dedupes_and_uses_fast_tree_listing() {
        let (tmp, paths) = test_env();
        let engine = Engine::open(paths).unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&work)
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);

        write_skill(
            &work.join(".claude/skills/dup-skill"),
            "dup-skill",
            "# Hidden copy",
        );
        write_skill(
            &work.join("cli/assets/skills/dup-skill"),
            "dup-skill",
            "# Canonical copy",
        );
        write_skill(
            &work.join("cli/assets/skills/unique-skill"),
            "unique-skill",
            "# Unique",
        );
        std::fs::create_dir_all(work.join("assets")).unwrap();
        std::fs::write(work.join("assets/large.bin"), vec![0u8; 8192]).unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "skills"]);

        let bare = tmp.path().join("bare.git");
        let work_arg = work.to_string_lossy().replace('\\', "/");
        let bare_arg = bare.to_string_lossy().replace('\\', "/");
        let out = std::process::Command::new("git")
            .current_dir(tmp.path())
            .args(["clone", "--bare", &work_arg, &bare_arg])
            .output()
            .unwrap();
        assert!(out.status.success());

        let found = engine
            .discover_source(tmp.path(), &bare_arg, Some("main"))
            .unwrap();
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["dup-skill", "unique-skill"]);
        assert_eq!(found[0].rel_subpath, "cli/assets/skills/dup-skill");
        assert!(found[0].description.as_deref().unwrap().contains("dup-skill"));

        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("skm.toml"),
            "schema_version = 1\n[project]\ngit_mode = \"vendored\"\n",
        )
        .unwrap();
        let added = engine
            .add_source_candidates(
                LedgerScope::Project,
                Some(&ws),
                &bare_arg,
                Some("main"),
                &found,
                false,
            )
            .unwrap();
        assert_eq!(added, vec!["dup-skill", "unique-skill"]);
        let manifest = Manifest::load(&ws.join("skm.toml")).unwrap();
        assert_eq!(
            manifest.skills["dup-skill"].subpath.as_deref(),
            Some("cli/assets/skills/dup-skill")
        );
    }

    #[test]
    fn engine_add_registry_skill_records_registry_origin() {
        let (tmp, paths) = test_env();
        let engine = Engine::open(paths).unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("skm.toml"), "schema_version = 1\n").unwrap();

        let entry = RegistryEntry {
            id: "remote-one".into(),
            name: "Remote One".into(),
            description: Some("From catalog".into()),
            tags: vec!["ci".into()],
            source: "github:org/repo".into(),
            subpath: Some("skills/remote-one".into()),
            default_ref: Some("main".into()),
        };
        let added = engine
            .add_registry_skill(LedgerScope::Project, Some(&ws), "community", &entry, false)
            .unwrap();
        assert_eq!(added, "remote-one");
        let raw = std::fs::read_to_string(ws.join("skm.toml")).unwrap();
        assert!(raw.contains("registry = \"community\""));
        let parsed = Manifest::load(&ws.join("skm.toml")).unwrap();
        assert_eq!(parsed.skills["remote-one"].source.as_deref(), Some("github:org/repo"));
        assert_eq!(parsed.skills["remote-one"].subpath.as_deref(), Some("skills/remote-one"));
    }

    #[test]
    fn conflict_resolutions_adopt_and_replace_per_target() {
        let (tmp, paths) = test_env();
        let engine = Engine::open(paths.clone()).unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        write_skill(&ws.join("src-skill"), "safe-skill", "# Canonical");

        std::fs::write(
            ws.join("skm.toml"),
            r#"
schema_version = 1
[project]
git_mode = "vendored"
[skills.safe-skill]
path = "./src-skill"
link_mode = "snapshot"
agents = ["claude"]
"#,
        )
        .unwrap();

        // Pre-create unmanaged target
        let target = ws.join(".claude/skills/safe-skill");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("CUSTOM.txt"), "keep me").unwrap();

        let dry = engine
            .sync(
                LedgerScope::Project,
                Some(&ws),
                &SyncOptions {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(dry.plan.ops.iter().any(|op| matches!(
            op,
            SyncOp::SkipConflict {
                reason: ConflictReason::UnmanagedExisting,
                ..
            }
        )));

        let mut resolutions = BTreeMap::new();
        resolutions.insert(target.clone(), ConflictResolution::Adopt);
        let opts = SyncOptions {
            dry_run: true,
            conflict_resolutions: resolutions.clone(),
            ..Default::default()
        };
        let dry_adopt = engine.sync(LedgerScope::Project, Some(&ws), &opts).unwrap();
        assert!(!dry_adopt.plan.ops.iter().any(|op| matches!(op, SyncOp::SkipConflict { .. })));
        assert!(dry_adopt.plan.ops.iter().any(|op| matches!(
            op,
            SyncOp::Adopt { target: t, .. } if t == &target
        )));

        let applied = engine
            .sync(
                LedgerScope::Project,
                Some(&ws),
                &SyncOptions {
                    conflict_resolutions: resolutions,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(applied.skipped_conflicts, 0);
        assert!(target.join("SKILL.md").is_file());
        assert!(!target.join("CUSTOM.txt").exists());

        // Local edit to the managed copy triggers LocalEditsDetected unless replaced
        std::fs::write(
            target.join("SKILL.md"),
            "---\nname: safe-skill\n---\nlocal edit\n",
        )
        .unwrap();
        let dry_drift = engine
            .sync(
                LedgerScope::Project,
                Some(&ws),
                &SyncOptions {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(dry_drift.plan.ops.iter().any(|op| matches!(
            op,
            SyncOp::SkipConflict {
                reason: ConflictReason::LocalEditsDetected,
                ..
            }
        )));

        let mut replace = BTreeMap::new();
        replace.insert(target.clone(), ConflictResolution::Replace);
        let dry_replace = engine
            .sync(
                LedgerScope::Project,
                Some(&ws),
                &SyncOptions {
                    dry_run: true,
                    conflict_resolutions: replace.clone(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(dry_replace.plan.ops.iter().any(|op| matches!(op, SyncOp::Update { .. })));

        engine
            .sync(
                LedgerScope::Project,
                Some(&ws),
                &SyncOptions {
                    conflict_resolutions: replace,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(
            std::fs::read_to_string(target.join("SKILL.md"))
                .unwrap()
                .contains("Canonical")
        );
    }

    #[test]
    fn doctor_fix_repairs_drifted_managed_copy() {
        let (tmp, paths) = test_env();
        let engine = Engine::open(paths).unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        write_skill(&ws.join("src-skill"), "fix-skill", "# Canonical");
        std::fs::write(
            ws.join("skm.toml"),
            r#"
schema_version = 1
[project]
git_mode = "vendored"
[skills.fix-skill]
path = "./src-skill"
link_mode = "snapshot"
agents = ["claude"]
"#,
        )
        .unwrap();
        engine
            .sync(LedgerScope::Project, Some(&ws), &SyncOptions::default())
            .unwrap();
        let target = ws.join(".claude/skills/fix-skill/SKILL.md");
        std::fs::write(&target, "---\nname: fix-skill\n---\nlocal edit\n").unwrap();

        let before = engine.doctor(Some(&ws), false).unwrap();
        assert!(before.diagnostics.iter().any(|d| d.code == "copy_drift" && !d.fixed));

        let fixed = engine.doctor(Some(&ws), true).unwrap();
        let drift = fixed
            .diagnostics
            .iter()
            .find(|d| d.code == "copy_drift")
            .expect("copy_drift diagnostic present during fix");
        assert!(drift.fixed, "copy drift should be marked fixed");
        assert!(std::fs::read_to_string(&target).unwrap().contains("Canonical"));

        let after = engine.doctor(Some(&ws), false).unwrap();
        assert!(!after.diagnostics.iter().any(|d| d.code == "copy_drift"));
    }

    #[test]
    fn project_plan_omits_noop_git_exclude_operation() {
        let (tmp, paths) = test_env();
        let engine = Engine::open(paths).unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&ws)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-b", "main"]);
        write_skill(&ws.join("src-skill"), "git-skill", "# Git skill");
        std::fs::write(
            ws.join("skm.toml"),
            r#"
schema_version = 1
[skills.git-skill]
path = "./src-skill"
link_mode = "snapshot"
agents = ["claude"]
"#,
        )
        .unwrap();

        let first = engine
            .sync(LedgerScope::Project, Some(&ws), &SyncOptions::default())
            .unwrap();
        assert!(first.plan.ops.iter().any(|op| matches!(op, SyncOp::UpdateGitExclude { .. })));

        let second = engine
            .sync(
                LedgerScope::Project,
                Some(&ws),
                &SyncOptions {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(
            !second
                .plan
                .ops
                .iter()
                .any(|op| matches!(op, SyncOp::UpdateGitExclude { .. })),
            "expected no-op exclude op to be omitted, got {:?}",
            second.plan.ops
        );
        assert!(second.plan.ops.is_empty(), "ops: {:?}", second.plan.ops);
    }

    #[test]
    fn agent_filter_preserves_shared_root_ownership_and_strategy_switches_back_from_copy() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_file(),
            "schema_version = 1\n[agents.overrides]\npinned = [\"agy\", \"codex\"]\nignored = [\"claude\", \"cursor\", \"opencode\", \"pi\"]\n",
        )
        .unwrap();
        let engine = Engine::open(paths.clone()).unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        write_skill(&ws.join("src-skill"), "shared-skill", "# Shared");

        // Start in vendored (Copy) + shared_root mode
        std::fs::write(
            ws.join("skm.toml"),
            r#"
schema_version = 1
[project]
git_mode = "vendored"
link_mode = "shared_root"
[skills.shared-skill]
path = "./src-skill"
link_mode = "snapshot"
agents = "all"
"#,
        )
        .unwrap();
        engine
            .sync(LedgerScope::Project, Some(&ws), &SyncOptions::default())
            .unwrap();
        let target = ws.join(".agents/skills/shared-skill");
        assert!(target.is_dir());
        assert!(!std::fs::symlink_metadata(&target).unwrap().file_type().is_symlink());

        // Filtered sync for codex must NOT drop agy from ledger ownership!
        let filtered = engine
            .sync(
                LedgerScope::Project,
                Some(&ws),
                &SyncOptions {
                    agent_filter: Some(vec!["codex".into()]),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(filtered.plan.ops.is_empty(), "unexpected ops: {:?}", filtered.plan.ops);
        let ledger = OwnershipLedger::load(&paths.ledger_file()).unwrap();
        assert_eq!(ledger.find_by_target(&target).unwrap().agent_ids, vec!["agy", "codex"]);

        // Switching git_mode from vendored back to local_exclude switches Copy -> Symlink/Junction
        std::fs::write(
            ws.join("skm.toml"),
            r#"
schema_version = 1
[project]
git_mode = "local_exclude"
link_mode = "shared_root"
[skills.shared-skill]
path = "./src-skill"
link_mode = "snapshot"
agents = "all"
"#,
        )
        .unwrap();
        let switched = engine
            .sync(LedgerScope::Project, Some(&ws), &SyncOptions::default())
            .unwrap();
        assert!(switched
            .plan
            .ops
            .iter()
            .any(|op| matches!(op, SyncOp::Update { .. })));
        let ledger = OwnershipLedger::load(&paths.ledger_file()).unwrap();
        assert_ne!(
            ledger.find_by_target(&target).unwrap().strategy,
            DeployedStrategy::Copy
        );
    }

    #[test]
    fn dry_run_does_not_write_store_blobs_and_doctor_skips_local_and_disabled_skills() {
        let (tmp, paths) = test_env();
        let engine = Engine::open(paths.clone()).unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        write_skill(&ws.join("src-skill"), "snap-skill", "# Snap");

        std::fs::write(
            ws.join("skm.toml"),
            r#"
schema_version = 1
[project]
git_mode = "vendored"
[skills.snap-skill]
path = "./src-skill"
link_mode = "snapshot"
agents = ["claude"]
[skills.disabled-git]
source = "github:org/repo"
enabled = false
"#,
        )
        .unwrap();
        // dry_run on snapshot skill must NOT ingest into store/blobs
        let dry = engine
            .sync(
                LedgerScope::Project,
                Some(&ws),
                &SyncOptions {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!dry.plan.ops.is_empty());
        assert!(!paths.store_blobs_dir().exists());

        // Add skm.local.toml git skill and verify doctor ignores personal-git & disabled-git for unlocked_skill
        std::fs::write(
            ws.join("skm.local.toml"),
            "schema_version = 1\n[skills.personal-git]\nsource = \"github:org/personal\"\n",
        )
        .unwrap();
        let doc = engine.doctor(Some(&ws), false).unwrap();
        assert!(
            !doc.diagnostics.iter().any(|d| d.code == "unlocked_skill"),
            "unexpected unlocked_skill diagnostics: {:?}",
            doc.diagnostics
        );
    }

    #[test]
    fn remove_skill_protects_drifted_copy_and_preserves_base_on_local_remove() {
        let (tmp, paths) = test_env();
        let engine = Engine::open(paths).unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        write_skill(&ws.join("src-skill"), "demo", "# Demo");
        std::fs::write(
            ws.join("skm.toml"),
            r#"
schema_version = 1
[project]
git_mode = "vendored"
[skills.demo]
path = "./src-skill"
link_mode = "snapshot"
agents = ["claude"]
"#,
        )
        .unwrap();
        std::fs::write(
            ws.join("skm.local.toml"),
            "schema_version = 1\n[skills.demo]\nagents = [\"claude\"]\n",
        )
        .unwrap();
        engine
            .sync(LedgerScope::Project, Some(&ws), &SyncOptions::default())
            .unwrap();
        let target = ws.join(".claude/skills/demo");
        assert!(target.join("SKILL.md").is_file());

        // Removing --local override must keep base skill target intact
        let unlinked = engine
            .remove_skill_with_force(LedgerScope::Project, Some(&ws), "demo", true, false, false)
            .unwrap();
        assert_eq!(unlinked, 0);
        assert!(target.join("SKILL.md").is_file());

        // Local edits on managed copy block removal unless force = true
        std::fs::write(target.join("SKILL.md"), "---\nname: demo\n---\nedited\n").unwrap();
        assert!(engine
            .remove_skill_with_force(LedgerScope::Project, Some(&ws), "demo", false, false, false)
            .is_err());
        assert!(target.join("SKILL.md").is_file());

        let unlinked = engine
            .remove_skill_with_force(LedgerScope::Project, Some(&ws), "demo", false, false, true)
            .unwrap();
        assert_eq!(unlinked, 1);
        assert!(!target.exists());
    }
}
