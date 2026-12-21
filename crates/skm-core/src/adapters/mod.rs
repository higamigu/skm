pub mod hooks;
pub mod mcp;
pub mod patcher;
pub mod subagents;

use crate::agents::ResolvedAgent;
use crate::engine::plan::{PlanContext, SyncOp};
use crate::error::Result;
use crate::ledger::{ArtifactKind, OwnershipLedger};
use crate::manifest::ResolvedManifest;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Core trait seam enabling Phase 1.5 (MCP) and Phase 2 (Hooks) to snap into
/// `skm-core`'s planner, ledger, and TUI Diff/Apply modal without refactoring.
pub trait ArtifactAdapter: Send + Sync {
    fn kind(&self) -> ArtifactKind;

    /// Plans across all resolved agents for a scope simultaneously so adapters can
    /// deduplicate shared-root targets (e.g. `.agents/skills`) and coordinate
    /// workspace-wide tools (e.g. external hook recipes).
    fn plan(
        &self,
        desired: &ResolvedManifest,
        agents: &[ResolvedAgent],
        ledger: &OwnershipLedger,
        ctx: &PlanContext,
    ) -> Result<Vec<SyncOp>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PatchOp {
    SetKey {
        key: String,
        value_json: String,
    },
    RemoveKey {
        key: String,
    },
    UpsertArrayItem {
        key: String,
        match_json: Option<String>,
        value_json: String,
    },
    RemoveArrayItem {
        key: String,
        match_json: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: PathBuf,
    pub before: String,
    pub after: String,
}

impl FileDiff {
    pub fn is_changed(&self) -> bool {
        self.before != self.after
    }
}

/// Lossless config patching trait seam (activated in Phase 1.5 for JSON/JSONC/TOML MCP & Hook configs).
pub trait ConfigPatcher: Send + Sync {
    fn plan_patch(&self, file: &Path, managed_ops: &[PatchOp]) -> Result<FileDiff>;
    fn apply_patch(&self, file: &Path, diff: &FileDiff) -> Result<()>;
}
