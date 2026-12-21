use crate::adapters::patcher::ConfigFormat;
use crate::adapters::{ArtifactAdapter, FileDiff, PatchOp};
use crate::agents::{ResolvedAgent, SubagentFormat};
use crate::config::{DeployStrategy, LinkMode};
use crate::engine::deployer::{is_broken_link, is_link_target, link_points_to};
use crate::error::Result;
use crate::ledger::{ArtifactKind, DeployedStrategy, LedgerScope, OwnershipLedger};
use crate::manifest::{GitMode, ResolvedManifest};
use crate::recipes::ResolvedRecipe;
use crate::store::{hash_directory, validate_skill_id};
use crate::subagents::RenderNotice;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct MaterializedSkill {
    pub id: String,
    pub skill_name: String,
    pub source_dir: PathBuf,
    pub store_blob_path: Option<PathBuf>,
    pub content_hash: String,
    pub is_local_direct: bool,
}

#[derive(Debug, Clone)]
pub struct MaterializedSubagent {
    pub id: String,
    pub display_name: String,
    /// The source file to render from: the live local file for direct mode, otherwise
    /// `<store blob>/source.md`.
    pub source_file: PathBuf,
    pub store_blob_path: Option<PathBuf>,
    pub content_hash: String,
    pub is_local_direct: bool,
    /// Raw source Markdown text, carried so dry-run planning can render even when the
    /// content-addressed source blob has not been written yet.
    pub raw_source: String,
}

/// A rendered subagent file stored as a single-file content-addressed blob.
#[derive(Debug, Clone)]
pub struct MaterializedSubagentRender {
    pub format: SubagentFormat,
    pub file_name: String,
    pub source_file: PathBuf,
    pub store_blob_path: PathBuf,
    pub content_hash: String,
    pub notices: Vec<RenderNotice>,
}

#[derive(Debug, Clone)]
pub struct PlanContext {
    pub scope: LedgerScope,
    pub workspace_root: Option<PathBuf>,
    pub link_mode: LinkMode,
    pub deploy_strategy: DeployStrategy,
    pub git_mode: GitMode,
    pub materialized: HashMap<String, MaterializedSkill>,
    pub materialized_subagents: HashMap<String, MaterializedSubagent>,
    pub rendered_subagents: HashMap<String, BTreeMap<SubagentFormat, MaterializedSubagentRender>>,
    pub recipes: Vec<ResolvedRecipe>,
    pub agent_filter: Option<Vec<String>>,
    pub adopt: bool,
    pub force: bool,
    pub conflict_resolutions: BTreeMap<ConflictKey, ConflictResolution>,
    /// Allow running inline recipe commands defined in the committed project `skm.toml`.
    pub trust_recipes: bool,
}

impl PlanContext {
    pub fn resolution_for_path(&self, target: &Path) -> Option<ConflictResolution> {
        self.conflict_resolutions
            .get(&ConflictKey::path(target))
            .copied()
    }

    pub fn resolution_for_entry(
        &self,
        target: &Path,
        managed_key: &str,
    ) -> Option<ConflictResolution> {
        self.conflict_resolutions
            .get(&ConflictKey::entry(target, managed_key))
            .copied()
    }
}

/// Identifies a specific conflict target for resolution during sync.
///
/// Skill targets use `entry: None` (one item per filesystem path).
/// Config-key conflicts (MCP servers, native hooks) use `entry: Some(key)` so a
/// resolution applies only to that entry and not to sibling entries in the same file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ConflictKey {
    pub target: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
}

impl ConflictKey {
    pub fn path(target: impl Into<PathBuf>) -> Self {
        Self {
            target: target.into(),
            entry: None,
        }
    }

    pub fn entry(target: impl Into<PathBuf>, key: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            entry: Some(key.into()),
        }
    }

    pub fn for_conflict(target: impl Into<PathBuf>, reason: &ConflictReason) -> Self {
        let entry = match reason {
            ConflictReason::UnmanagedConfigKey { key } | ConflictReason::ConfigKeyDrift { key } => {
                Some(key.clone())
            }
            _ => None,
        };
        Self {
            target: target.into(),
            entry,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolution {
    Adopt,
    Replace,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictReason {
    UnmanagedExisting,
    LocalEditsDetected,
    UnreadableManagedCopy,
    BrokenLink,
    UnmanagedConfigKey {
        key: String,
    },
    ConfigKeyDrift {
        key: String,
    },
    MissingRecipeBinary {
        binary: String,
    },
    RecipeVersionTooLow {
        binary: String,
        found: String,
        required: String,
    },
    /// The MCP server spec failed validation (missing fields, raw secret literal, or a value
    /// the target agent's config format cannot express). Only this server is skipped.
    InvalidMcpServer {
        message: String,
    },
    /// A recipe hook runs commands defined in a manifest skm does not trust by default
    /// (a team preset, or a committed project `skm.toml`).
    UntrustedRecipeCommand {
        source: String,
        hint: String,
    },
}

fn default_hook_artifact_kind() -> ArtifactKind {
    ArtifactKind::Hook
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecipeAction {
    Install,
    Uninstall,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedConfigRecord {
    pub artifact_id: String,
    pub agent_ids: Vec<String>,
    pub managed_key: String,
    pub content_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_value_json: Option<String>,
    pub remove: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SyncOp {
    Install {
        artifact_id: String,
        agent_ids: Vec<String>,
        target: PathBuf,
        source_dir: PathBuf,
        store_path: Option<PathBuf>,
        content_hash: String,
        strategy: DeployStrategy,
        supports_symlinks: bool,
        force_copy: bool,
    },
    Update {
        artifact_id: String,
        agent_ids: Vec<String>,
        target: PathBuf,
        source_dir: PathBuf,
        store_path: Option<PathBuf>,
        old_hash: String,
        new_hash: String,
        strategy: DeployStrategy,
        supports_symlinks: bool,
        force_copy: bool,
    },
    Remove {
        artifact_id: String,
        agent_ids: Vec<String>,
        target: PathBuf,
        previous_strategy: DeployedStrategy,
    },
    Adopt {
        artifact_id: String,
        agent_ids: Vec<String>,
        target: PathBuf,
        source_dir: PathBuf,
        store_path: Option<PathBuf>,
        content_hash: String,
        strategy: DeployStrategy,
        supports_symlinks: bool,
        force_copy: bool,
    },
    SkipConflict {
        artifact_id: String,
        agent_ids: Vec<String>,
        target: PathBuf,
        reason: ConflictReason,
    },
    UpdateGitExclude {
        exclude_file: PathBuf,
        workspace_key: String,
        entries: Vec<String>,
    },
    PatchConfig {
        artifact_kind: ArtifactKind,
        artifact_ids: Vec<String>,
        agent_ids: Vec<String>,
        target: PathBuf,
        format: ConfigFormat,
        patch_ops: Vec<PatchOp>,
        diff: FileDiff,
        managed_entries: Vec<ManagedConfigRecord>,
    },
    RunHookRecipe {
        #[serde(default = "default_hook_artifact_kind")]
        artifact_kind: ArtifactKind,
        hook_id: String,
        recipe_id: String,
        action: RecipeAction,
        binary: String,
        command: Vec<String>,
        working_dir: Option<PathBuf>,
        agent_ids: Vec<String>,
        content_hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        managed_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uninstall_metadata_json: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hook_status_message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hook_command_prefix: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        touches: Vec<String>,
    },
    Notice {
        artifact_kind: ArtifactKind,
        artifact_id: String,
        agent_id: String,
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncPlan {
    pub scope: Option<LedgerScope>,
    pub workspace_root: Option<PathBuf>,
    pub ops: Vec<SyncOp>,
}

impl SyncPlan {
    pub fn has_conflicts(&self) -> bool {
        self.ops
            .iter()
            .any(|op| matches!(op, SyncOp::SkipConflict { .. }))
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

/// v1 `SkillAdapter` implementing target-grouped multi-agent planning.
pub struct SkillAdapter;

struct DesiredTargetBucket {
    artifact_id: String,
    agent_ids: Vec<String>,
    supports_symlinks: bool,
}

impl ArtifactAdapter for SkillAdapter {
    fn kind(&self) -> ArtifactKind {
        ArtifactKind::Skill
    }

    fn plan(
        &self,
        desired: &ResolvedManifest,
        agents: &[ResolvedAgent],
        ledger: &OwnershipLedger,
        ctx: &PlanContext,
    ) -> Result<Vec<SyncOp>> {
        let force_copy = ctx.scope == LedgerScope::Project && ctx.git_mode == GitMode::Vendored;

        // Compute desired targets across ALL active/pinned agents first so shared-root
        // ownership (e.g. `.agents/skills/<id>`) is never truncated by `--agent` filters.
        let all_sync_agents: Vec<&ResolvedAgent> = agents
            .iter()
            .filter(|a| a.state.included_in_sync())
            .collect();

        // Group desired (skill, agent) deployments by canonical target_path so
        // shared roots (e.g., `.agents/skills/<id>`) produce a single deduplicated op.
        let mut desired_buckets: BTreeMap<PathBuf, DesiredTargetBucket> = BTreeMap::new();

        for (skill_id, entry) in &desired.skills {
            validate_skill_id(skill_id)?;
            if !ctx.materialized.contains_key(skill_id) {
                continue;
            }
            for agent in &all_sync_agents {
                if !entry.agents.matches(agent.id()) {
                    continue;
                }
                let Some(skills_dir) = agent.target_skills_dir(
                    ctx.scope,
                    ctx.workspace_root.as_deref(),
                    ctx.link_mode,
                ) else {
                    continue;
                };
                let target_path = skills_dir.join(skill_id);
                desired_buckets
                    .entry(target_path)
                    .and_modify(|bucket| {
                        if !bucket.agent_ids.iter().any(|id| id == agent.id()) {
                            bucket.agent_ids.push(agent.id().to_string());
                        }
                        bucket.supports_symlinks &= agent.descriptor.skills.supports_symlinks;
                    })
                    .or_insert_with(|| DesiredTargetBucket {
                        artifact_id: skill_id.clone(),
                        agent_ids: vec![agent.id().to_string()],
                        supports_symlinks: agent.descriptor.skills.supports_symlinks,
                    });
            }
        }

        let mut ops = Vec::new();

        // 1. Plan installs / updates / adoptions / conflicts for all desired targets
        for (target_path, bucket) in desired_buckets.iter_mut() {
            bucket.agent_ids.sort();
            let ledger_entry = ledger.find_by_target(target_path);
            if let Some(filter) = &ctx.agent_filter {
                let touches_desired = bucket
                    .agent_ids
                    .iter()
                    .any(|id| filter.iter().any(|f| f == id));
                let touches_existing = ledger_entry
                    .is_some_and(|e| e.agent_ids.iter().any(|id| filter.iter().any(|f| f == id)));
                if !touches_desired && !touches_existing {
                    continue;
                }
            }
            let mat = &ctx.materialized[&bucket.artifact_id];
            let exists_on_disk = std::fs::symlink_metadata(target_path).is_ok();
            // If a direct local skill already lives in place at this agent's target directory,
            // never overwrite or delete the user's source directory.
            if exists_on_disk
                && ledger_entry.is_none()
                && crate::engine::deployer::is_same_in_place_dir(&mat.source_dir, target_path)
            {
                continue;
            }
            let resolution = ctx.resolution_for_path(target_path);
            let resolution_forces = matches!(
                resolution,
                Some(ConflictResolution::Adopt | ConflictResolution::Replace)
            );

            match ledger_entry {
                None => {
                    if exists_on_disk {
                        if resolution == Some(ConflictResolution::Skip) {
                            ops.push(SyncOp::SkipConflict {
                                artifact_id: bucket.artifact_id.clone(),
                                agent_ids: bucket.agent_ids.clone(),
                                target: target_path.clone(),
                                reason: ConflictReason::UnmanagedExisting,
                            });
                        } else if ctx.adopt || ctx.force || resolution_forces {
                            ops.push(SyncOp::Adopt {
                                artifact_id: bucket.artifact_id.clone(),
                                agent_ids: bucket.agent_ids.clone(),
                                target: target_path.clone(),
                                source_dir: mat.source_dir.clone(),
                                store_path: mat.store_blob_path.clone(),
                                content_hash: mat.content_hash.clone(),
                                strategy: ctx.deploy_strategy,
                                supports_symlinks: bucket.supports_symlinks,
                                force_copy,
                            });
                        } else {
                            ops.push(SyncOp::SkipConflict {
                                artifact_id: bucket.artifact_id.clone(),
                                agent_ids: bucket.agent_ids.clone(),
                                target: target_path.clone(),
                                reason: ConflictReason::UnmanagedExisting,
                            });
                        }
                    } else {
                        ops.push(SyncOp::Install {
                            artifact_id: bucket.artifact_id.clone(),
                            agent_ids: bucket.agent_ids.clone(),
                            target: target_path.clone(),
                            source_dir: mat.source_dir.clone(),
                            store_path: mat.store_blob_path.clone(),
                            content_hash: mat.content_hash.clone(),
                            strategy: ctx.deploy_strategy,
                            supports_symlinks: bucket.supports_symlinks,
                            force_copy,
                        });
                    }
                }
                Some(existing) => {
                    // Check for broken link or missing target
                    if !exists_on_disk || is_broken_link(target_path) {
                        ops.push(SyncOp::Update {
                            artifact_id: bucket.artifact_id.clone(),
                            agent_ids: bucket.agent_ids.clone(),
                            target: target_path.clone(),
                            source_dir: mat.source_dir.clone(),
                            store_path: mat.store_blob_path.clone(),
                            old_hash: existing.content_hash.clone(),
                            new_hash: mat.content_hash.clone(),
                            strategy: ctx.deploy_strategy,
                            supports_symlinks: bucket.supports_symlinks,
                            force_copy,
                        });
                        continue;
                    }

                    // Check for local drift on managed copies
                    if existing.strategy == DeployedStrategy::Copy {
                        let actual_hash = hash_directory(target_path)?;
                        if actual_hash != existing.content_hash {
                            let force_this = resolution != Some(ConflictResolution::Skip)
                                && (ctx.force || resolution_forces);
                            if force_this {
                                ops.push(SyncOp::Update {
                                    artifact_id: bucket.artifact_id.clone(),
                                    agent_ids: bucket.agent_ids.clone(),
                                    target: target_path.clone(),
                                    source_dir: mat.source_dir.clone(),
                                    store_path: mat.store_blob_path.clone(),
                                    old_hash: actual_hash,
                                    new_hash: mat.content_hash.clone(),
                                    strategy: ctx.deploy_strategy,
                                    supports_symlinks: bucket.supports_symlinks,
                                    force_copy,
                                });
                            } else {
                                ops.push(SyncOp::SkipConflict {
                                    artifact_id: bucket.artifact_id.clone(),
                                    agent_ids: bucket.agent_ids.clone(),
                                    target: target_path.clone(),
                                    reason: ConflictReason::LocalEditsDetected,
                                });
                            }
                            continue;
                        }
                    }

                    // Check whether strategy, hash, destination, or owning agents changed
                    let effective_wants_copy = force_copy
                        || !bucket.supports_symlinks
                        || ctx.deploy_strategy == DeployStrategy::Copy;
                    let needs_strategy_switch = if effective_wants_copy {
                        existing.strategy != DeployedStrategy::Copy || is_link_target(target_path)
                    } else {
                        match ctx.deploy_strategy {
                            DeployStrategy::Symlink => {
                                existing.strategy != DeployedStrategy::Symlink
                            }
                            DeployStrategy::Junction => {
                                #[cfg(windows)]
                                {
                                    existing.strategy != DeployedStrategy::Junction
                                }
                                #[cfg(not(windows))]
                                {
                                    existing.strategy != DeployedStrategy::Symlink
                                }
                            }
                            DeployStrategy::Auto => existing.strategy == DeployedStrategy::Copy,
                            DeployStrategy::Copy => existing.strategy != DeployedStrategy::Copy,
                        }
                    };
                    let link_mismatch = matches!(
                        existing.strategy,
                        DeployedStrategy::Symlink | DeployedStrategy::Junction
                    ) && !link_points_to(target_path, &mat.source_dir);

                    if existing.content_hash != mat.content_hash
                        || existing.agent_ids != bucket.agent_ids
                        || needs_strategy_switch
                        || link_mismatch
                    {
                        ops.push(SyncOp::Update {
                            artifact_id: bucket.artifact_id.clone(),
                            agent_ids: bucket.agent_ids.clone(),
                            target: target_path.clone(),
                            source_dir: mat.source_dir.clone(),
                            store_path: mat.store_blob_path.clone(),
                            old_hash: existing.content_hash.clone(),
                            new_hash: mat.content_hash.clone(),
                            strategy: ctx.deploy_strategy,
                            supports_symlinks: bucket.supports_symlinks,
                            force_copy,
                        });
                    }
                }
            }
        }

        // 2. Plan removals for managed targets in this scope no longer desired
        for entry in ledger.entries_for_scope(
            ctx.scope,
            ctx.workspace_root.as_deref(),
            ArtifactKind::Skill,
        ) {
            if let Some(filter) = &ctx.agent_filter {
                // Only remove entries fully scoped to filtered agents
                let all_in_filter = entry
                    .agent_ids
                    .iter()
                    .all(|id| filter.iter().any(|f| f == id));
                if !all_in_filter {
                    continue;
                }
            }
            if !desired_buckets.contains_key(&entry.target_path) {
                let resolution = ctx.resolution_for_path(&entry.target_path);
                let resolution_forces = matches!(
                    resolution,
                    Some(ConflictResolution::Adopt | ConflictResolution::Replace)
                );
                // Guard local edits on managed copy before removal unless forced.
                // Fail closed: if the copy cannot be hashed (unreadable, unstatable, or
                // replaced by a non-directory), treat it as drifted and keep it.
                let mut unreadable = false;
                let drifted =
                    if entry.strategy == DeployedStrategy::Copy && entry.target_path.exists() {
                        match hash_directory(&entry.target_path) {
                            Ok(actual) => actual != entry.content_hash,
                            Err(_) => {
                                unreadable = true;
                                true
                            }
                        }
                    } else {
                        false
                    };
                if drifted
                    && (resolution == Some(ConflictResolution::Skip)
                        || !(ctx.force || resolution_forces))
                {
                    ops.push(SyncOp::SkipConflict {
                        artifact_id: entry.artifact_id.clone(),
                        agent_ids: entry.agent_ids.clone(),
                        target: entry.target_path.clone(),
                        reason: if unreadable {
                            ConflictReason::UnreadableManagedCopy
                        } else {
                            ConflictReason::LocalEditsDetected
                        },
                    });
                    continue;
                }
                ops.push(SyncOp::Remove {
                    artifact_id: entry.artifact_id.clone(),
                    agent_ids: entry.agent_ids.clone(),
                    target: entry.target_path.clone(),
                    previous_strategy: entry.strategy,
                });
            }
        }

        Ok(ops)
    }
}
