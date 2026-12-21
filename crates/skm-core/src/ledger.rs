use crate::config::atomic_write;
use crate::error::{Result, SkmError};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LedgerScope {
    Global,
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Skill,
    Subagent,
    Mcp,
    Hook,
    Recipe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployedStrategy {
    Symlink,
    Junction,
    Copy,
    ConfigPatch,
    Recipe,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LedgerEntry {
    pub scope: LedgerScope,
    #[serde(default)]
    pub workspace_root: Option<PathBuf>,
    pub artifact_kind: ArtifactKind,
    pub artifact_id: String,
    pub agent_ids: Vec<String>,
    pub target_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_value_json: Option<String>,
    #[serde(default)]
    pub store_path: Option<PathBuf>,
    pub strategy: DeployedStrategy,
    pub content_hash: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnershipLedger {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub entries: Vec<LedgerEntry>,
}

fn default_schema_version() -> u32 {
    1
}

impl Default for OwnershipLedger {
    fn default() -> Self {
        Self {
            schema_version: 1,
            entries: Vec::new(),
        }
    }
}

/// RAII advisory file lock guarding concurrent `state.json` / `skm.lock` mutations.
pub struct StateLock {
    _file: File,
}

impl StateLock {
    pub fn acquire(lock_path: &Path) -> Result<Self> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)?;
        file.lock()?;
        Ok(Self { _file: file })
    }
}

impl OwnershipLedger {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        serde_json::from_str(&raw).map_err(|e| SkmError::Manifest {
            path: path.to_path_buf(),
            message: format!("invalid state.json: {e}"),
        })
    }

    pub fn save_atomic(&mut self, path: &Path) -> Result<()> {
        self.entries.sort_by(|a, b| {
            a.target_path
                .cmp(&b.target_path)
                .then_with(|| a.managed_key.cmp(&b.managed_key))
        });
        if path.exists()
            && let Ok(previous) = std::fs::read(path)
        {
            let backup = path.with_extension("json.bak");
            if let Err(err) = crate::config::atomic_write(&backup, &previous) {
                eprintln!(
                    "Warning: could not update ledger backup {}: {err}",
                    backup.display()
                );
            }
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to serialize state.json: {e}")))?;
        atomic_write(path, json.as_bytes())
    }

    pub fn find_by_target(&self, target: &Path) -> Option<&LedgerEntry> {
        self.entries
            .iter()
            .find(|e| e.target_path == target && e.managed_key.is_none())
    }

    pub fn find_by_target_and_key(&self, target: &Path, managed_key: &str) -> Option<&LedgerEntry> {
        self.entries
            .iter()
            .find(|e| e.target_path == target && e.managed_key.as_deref() == Some(managed_key))
    }

    pub fn entries_for_scope(
        &self,
        scope: LedgerScope,
        workspace_root: Option<&Path>,
        kind: ArtifactKind,
    ) -> Vec<&LedgerEntry> {
        self.entries
            .iter()
            .filter(|e| {
                e.scope == scope
                    && e.artifact_kind == kind
                    && match (scope, workspace_root, &e.workspace_root) {
                        (LedgerScope::Global, _, _) => true,
                        (LedgerScope::Project, Some(ws), Some(entry_ws)) => ws == entry_ws,
                        _ => false,
                    }
            })
            .collect()
    }

    pub fn upsert(&mut self, mut entry: LedgerEntry) {
        entry.agent_ids.sort();
        entry.agent_ids.dedup();
        if let Some(slot) = self
            .entries
            .iter_mut()
            .find(|e| e.target_path == entry.target_path && e.managed_key == entry.managed_key)
        {
            *slot = entry;
        } else {
            self.entries.push(entry);
        }
    }

    pub fn remove_by_target(&mut self, target: &Path) -> Option<LedgerEntry> {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.target_path == target && e.managed_key.is_none())
        {
            Some(self.entries.remove(pos))
        } else {
            None
        }
    }

    pub fn remove_by_target_and_key(
        &mut self,
        target: &Path,
        managed_key: &str,
    ) -> Option<LedgerEntry> {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.target_path == target && e.managed_key.as_deref() == Some(managed_key))
        {
            Some(self.entries.remove(pos))
        } else {
            None
        }
    }

    /// Removes project ledger entries whose `workspace_root` no longer exists on disk.
    pub fn prune_stale_workspaces(&mut self) -> Vec<LedgerEntry> {
        let mut pruned = Vec::new();
        self.entries.retain(|entry| {
            if entry.scope == LedgerScope::Project
                && let Some(ws) = &entry.workspace_root
                && !ws.exists()
            {
                pruned.push(entry.clone());
                return false;
            }
            true
        });
        pruned
    }

    pub fn referenced_store_paths(&self) -> HashSet<PathBuf> {
        self.entries
            .iter()
            .filter_map(|e| e.store_path.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn ledger_roundtrip_and_stale_workspace_pruning() {
        let tmp = TempDir::new().unwrap();
        let ledger_path = tmp.path().join("state.json");
        let lock_path = tmp.path().join("state.lock");
        let _lock = StateLock::acquire(&lock_path).unwrap();

        let existing_ws = tmp.path().join("live_repo");
        std::fs::create_dir_all(&existing_ws).unwrap();
        let dead_ws = tmp.path().join("deleted_repo");

        let mut ledger = OwnershipLedger::default();
        ledger.upsert(LedgerEntry {
            scope: LedgerScope::Project,
            workspace_root: Some(existing_ws.clone()),
            artifact_kind: ArtifactKind::Skill,
            artifact_id: "s1".into(),
            agent_ids: vec!["codex".into(), "agy".into()],
            target_path: existing_ws.join(".agents/skills/s1"),
            managed_key: None,
            managed_value_json: None,
            store_path: Some(tmp.path().join("store/blobs/abc")),
            strategy: DeployedStrategy::Symlink,
            content_hash: "blake3:abc".into(),
            updated_at: Utc::now(),
        });
        ledger.upsert(LedgerEntry {
            scope: LedgerScope::Project,
            workspace_root: Some(dead_ws.clone()),
            artifact_kind: ArtifactKind::Skill,
            artifact_id: "s2".into(),
            agent_ids: vec!["claude".into()],
            target_path: dead_ws.join(".claude/skills/s2"),
            managed_key: None,
            managed_value_json: None,
            store_path: Some(tmp.path().join("store/blobs/def")),
            strategy: DeployedStrategy::Symlink,
            content_hash: "blake3:def".into(),
            updated_at: Utc::now(),
        });

        ledger.save_atomic(&ledger_path).unwrap();
        let mut loaded = OwnershipLedger::load(&ledger_path).unwrap();
        assert_eq!(loaded.entries.len(), 2);
        assert_eq!(loaded.entries[0].agent_ids, vec!["claude"]); // sorted by target_path

        let pruned = loaded.prune_stale_workspaces();
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].artifact_id, "s2");
        assert_eq!(loaded.entries.len(), 1);
    }

    #[test]
    fn artifact_kind_subagent_serializes_as_subagent() {
        let json = serde_json::to_string(&ArtifactKind::Subagent).unwrap();
        assert_eq!(json, "\"subagent\"");
        let back: ArtifactKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ArtifactKind::Subagent);
    }

    #[test]
    fn save_atomic_rotates_last_known_good_backup() {
        let tmp = TempDir::new().unwrap();
        let ledger_path = tmp.path().join("state.json");
        let backup_path = ledger_path.with_extension("json.bak");
        let mut first = OwnershipLedger::default();
        first.upsert(LedgerEntry {
            scope: LedgerScope::Global,
            workspace_root: None,
            artifact_kind: ArtifactKind::Skill,
            artifact_id: "first".into(),
            agent_ids: vec!["claude".into()],
            target_path: tmp.path().join("first"),
            managed_key: None,
            managed_value_json: None,
            store_path: None,
            strategy: DeployedStrategy::Symlink,
            content_hash: "blake3:first".into(),
            updated_at: Utc::now(),
        });
        first.save_atomic(&ledger_path).unwrap();
        assert!(!backup_path.exists());

        let mut second = first.clone();
        second.entries[0].artifact_id = "second".into();
        second.save_atomic(&ledger_path).unwrap();
        assert!(backup_path.is_file());
        let backup = OwnershipLedger::load(&backup_path).unwrap();
        assert_eq!(backup.entries[0].artifact_id, "first");
        let current = OwnershipLedger::load(&ledger_path).unwrap();
        assert_eq!(current.entries[0].artifact_id, "second");
    }
}
