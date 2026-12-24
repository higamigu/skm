use crate::adapters::ArtifactAdapter;
use crate::agents::{ResolvedAgent, SubagentFormat};
use crate::config::DeployStrategy;
use crate::engine::deployer::{is_broken_link, is_link_target, link_points_to};
use crate::engine::plan::{ConflictReason, ConflictResolution, PlanContext, SyncOp};
use crate::error::{Result, SkmError};
use crate::ledger::{ArtifactKind, DeployedStrategy, OwnershipLedger};
use crate::manifest::{GitMode, ResolvedManifest};
use crate::store::{hash_single_file_entry, validate_skill_id};
use crate::subagents::{RENDERER_VERSION, is_format_implemented};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// State of a managed subagent deployment with respect to local modifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentTargetEditState {
    /// Target is a clean managed link/copy, or does not exist on disk.
    Clean,
    /// Managed copy or non-symlink replacement has different content than recorded.
    Modified,
    /// Managed copy or non-symlink replacement cannot be hashed (e.g., unreadable or directory).
    Unreadable,
}

/// Checks whether a managed subagent target has local modifications that should be protected
/// before overwriting or deleting it. Applies to both `Copy`-strategy targets and
/// `Symlink`-strategy targets that were replaced by a non-symlink entry.
pub fn subagent_target_edit_state(
    target_path: &Path,
    strategy: DeployedStrategy,
    expected_hash: &str,
) -> SubagentTargetEditState {
    let should_check = match strategy {
        DeployedStrategy::Copy => std::fs::symlink_metadata(target_path).is_ok(),
        DeployedStrategy::Symlink => {
            std::fs::symlink_metadata(target_path).is_ok() && !is_link_target(target_path)
        }
        _ => false,
    };
    if !should_check {
        return SubagentTargetEditState::Clean;
    }
    let file_name = target_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    match deployed_file_hash(target_path, file_name) {
        Some(actual) if actual == expected_hash => SubagentTargetEditState::Clean,
        Some(_) => SubagentTargetEditState::Modified,
        None => SubagentTargetEditState::Unreadable,
    }
}

/// `SubagentAdapter` plans single-file subagent deployments through the shared engine.
pub struct SubagentAdapter;

struct DesiredSubagentBucket {
    artifact_id: String,
    format: SubagentFormat,
    agent_ids: Vec<String>,
    supports_symlinks: bool,
}

fn deployed_file_hash(target: &std::path::Path, file_name: &str) -> Option<String> {
    let bytes = std::fs::read(target).ok()?;
    Some(hash_single_file_entry(file_name, &bytes))
}

impl ArtifactAdapter for SubagentAdapter {
    fn kind(&self) -> ArtifactKind {
        ArtifactKind::Subagent
    }

    fn plan(
        &self,
        desired: &ResolvedManifest,
        agents: &[ResolvedAgent],
        ledger: &OwnershipLedger,
        ctx: &PlanContext,
    ) -> Result<Vec<SyncOp>> {
        let force_copy =
            ctx.scope == crate::ledger::LedgerScope::Project && ctx.git_mode == GitMode::Vendored;
        let current_version = RENDERER_VERSION.to_string();
        let all_sync_agents: Vec<&ResolvedAgent> = agents
            .iter()
            .filter(|agent| agent.state.included_in_sync())
            .collect();

        let mut desired_buckets: BTreeMap<PathBuf, DesiredSubagentBucket> = BTreeMap::new();
        let mut ops = Vec::new();

        for (subagent_id, entry) in &desired.subagents {
            validate_skill_id(subagent_id)?;
            if !ctx.materialized_subagents.contains_key(subagent_id) {
                continue;
            }
            let Some(renders) = ctx.rendered_subagents.get(subagent_id) else {
                continue;
            };
            for agent in &all_sync_agents {
                if !entry.agents.matches(agent.id()) {
                    continue;
                }
                let agent_selected = ctx
                    .agent_filter
                    .as_ref()
                    .is_none_or(|filter| filter.iter().any(|id| id == agent.id()));
                let Some(subagents_cfg) = agent.descriptor.subagents.as_ref() else {
                    if agent_selected {
                        ops.push(SyncOp::Notice {
                            artifact_kind: ArtifactKind::Subagent,
                            artifact_id: subagent_id.clone(),
                            agent_id: agent.id().to_string(),
                            code: "unsupported_agent".into(),
                            message: format!("{} does not support subagents", agent.id()),
                        });
                    }
                    continue;
                };
                if !is_format_implemented(subagents_cfg.format) {
                    if agent_selected {
                        ops.push(SyncOp::Notice {
                            artifact_kind: ArtifactKind::Subagent,
                            artifact_id: subagent_id.clone(),
                            agent_id: agent.id().to_string(),
                            code: "unsupported_format".into(),
                            message: format!(
                                "{} does not support subagent format '{}' yet",
                                agent.id(),
                                subagents_cfg.format.as_str()
                            ),
                        });
                    }
                    continue;
                }
                let Some(rendered) = renders.get(&subagents_cfg.format) else {
                    return Err(SkmError::InvalidArgument(format!(
                        "rendered subagent '{}' is missing format '{}'",
                        subagent_id,
                        subagents_cfg.format.as_str()
                    )));
                };
                let Some(dir) =
                    agent.target_subagents_dir(ctx.scope, ctx.workspace_root.as_deref())
                else {
                    continue;
                };
                let target_path = dir.join(&rendered.file_name);
                if agent_selected {
                    for notice in &rendered.notices {
                        ops.push(SyncOp::Notice {
                            artifact_kind: ArtifactKind::Subagent,
                            artifact_id: subagent_id.clone(),
                            agent_id: agent.id().to_string(),
                            code: notice.code.clone(),
                            message: notice.message.clone(),
                        });
                    }
                }
                if let Some(bucket) = desired_buckets.get_mut(&target_path) {
                    if bucket.artifact_id != *subagent_id || bucket.format != subagents_cfg.format {
                        return Err(SkmError::InvalidArgument(format!(
                            "subagent target {} is claimed by both '{}' ({}) and '{}' ({})",
                            target_path.display(),
                            bucket.artifact_id,
                            bucket.format.as_str(),
                            subagent_id,
                            subagents_cfg.format.as_str()
                        )));
                    }
                    if !bucket.agent_ids.iter().any(|id| id == agent.id()) {
                        bucket.agent_ids.push(agent.id().to_string());
                    }
                    bucket.supports_symlinks &= subagents_cfg.supports_symlinks;
                } else {
                    desired_buckets.insert(
                        target_path,
                        DesiredSubagentBucket {
                            artifact_id: subagent_id.clone(),
                            format: subagents_cfg.format,
                            agent_ids: vec![agent.id().to_string()],
                            supports_symlinks: subagents_cfg.supports_symlinks,
                        },
                    );
                }
            }
        }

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
            let rendered = &ctx.rendered_subagents[&bucket.artifact_id][&bucket.format];
            let exists_on_disk = std::fs::symlink_metadata(target_path).is_ok();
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
                                source_dir: rendered.source_file.clone(),
                                store_path: Some(rendered.store_blob_path.clone()),
                                content_hash: rendered.content_hash.clone(),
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
                            source_dir: rendered.source_file.clone(),
                            store_path: Some(rendered.store_blob_path.clone()),
                            content_hash: rendered.content_hash.clone(),
                            strategy: ctx.deploy_strategy,
                            supports_symlinks: bucket.supports_symlinks,
                            force_copy,
                        });
                    }
                }
                Some(existing) => {
                    if !exists_on_disk || is_broken_link(target_path) {
                        ops.push(SyncOp::Update {
                            artifact_id: bucket.artifact_id.clone(),
                            agent_ids: bucket.agent_ids.clone(),
                            target: target_path.clone(),
                            source_dir: rendered.source_file.clone(),
                            store_path: Some(rendered.store_blob_path.clone()),
                            old_hash: existing.content_hash.clone(),
                            new_hash: rendered.content_hash.clone(),
                            strategy: ctx.deploy_strategy,
                            supports_symlinks: bucket.supports_symlinks,
                            force_copy,
                        });
                        continue;
                    }

                    let edit_state = subagent_target_edit_state(
                        target_path,
                        existing.strategy,
                        &existing.content_hash,
                    );
                    if edit_state != SubagentTargetEditState::Clean {
                        let force_this = resolution != Some(ConflictResolution::Skip)
                            && (ctx.force || resolution_forces);
                        if force_this {
                            ops.push(SyncOp::Update {
                                artifact_id: bucket.artifact_id.clone(),
                                agent_ids: bucket.agent_ids.clone(),
                                target: target_path.clone(),
                                source_dir: rendered.source_file.clone(),
                                store_path: Some(rendered.store_blob_path.clone()),
                                old_hash: existing.content_hash.clone(),
                                new_hash: rendered.content_hash.clone(),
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

                    let effective_wants_copy = force_copy
                        || !bucket.supports_symlinks
                        || ctx.deploy_strategy == DeployStrategy::Copy;
                    let needs_strategy_switch = if effective_wants_copy {
                        existing.strategy != DeployedStrategy::Copy || is_link_target(target_path)
                    } else {
                        existing.strategy != DeployedStrategy::Symlink
                    };
                    let link_mismatch = existing.strategy == DeployedStrategy::Symlink
                        && !link_points_to(target_path, &rendered.source_file);
                    let stale_render =
                        existing.managed_value_json.as_deref() != Some(current_version.as_str());
                    let store_changed =
                        existing.store_path.as_deref() != Some(rendered.store_blob_path.as_path());

                    if existing.content_hash != rendered.content_hash
                        || existing.agent_ids != bucket.agent_ids
                        || needs_strategy_switch
                        || link_mismatch
                        || stale_render
                        || store_changed
                    {
                        ops.push(SyncOp::Update {
                            artifact_id: bucket.artifact_id.clone(),
                            agent_ids: bucket.agent_ids.clone(),
                            target: target_path.clone(),
                            source_dir: rendered.source_file.clone(),
                            store_path: Some(rendered.store_blob_path.clone()),
                            old_hash: existing.content_hash.clone(),
                            new_hash: rendered.content_hash.clone(),
                            strategy: ctx.deploy_strategy,
                            supports_symlinks: bucket.supports_symlinks,
                            force_copy,
                        });
                    }
                }
            }
        }

        for entry in ledger.entries_for_scope(
            ctx.scope,
            ctx.workspace_root.as_deref(),
            ArtifactKind::Subagent,
        ) {
            if let Some(filter) = &ctx.agent_filter {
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
                let edit_state = subagent_target_edit_state(
                    &entry.target_path,
                    entry.strategy,
                    &entry.content_hash,
                );
                if edit_state != SubagentTargetEditState::Clean
                    && (resolution == Some(ConflictResolution::Skip)
                        || !(ctx.force || resolution_forces))
                {
                    ops.push(SyncOp::SkipConflict {
                        artifact_id: entry.artifact_id.clone(),
                        agent_ids: entry.agent_ids.clone(),
                        target: entry.target_path.clone(),
                        reason: if edit_state == SubagentTargetEditState::Unreadable {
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
