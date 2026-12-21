use crate::error::{Result, SkmError};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

const IGNORED_OS_JUNK: &[&str] = &[".DS_Store", "Thumbs.db", "desktop.ini"];

#[derive(Debug, Clone)]
pub struct StoredBlob {
    pub content_hash: String,
    pub blob_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ContentStore {
    pub blobs_dir: PathBuf,
}

impl ContentStore {
    pub fn new(blobs_dir: PathBuf) -> Self {
        Self { blobs_dir }
    }

    pub fn blob_path_for_hash(&self, content_hash: &str) -> PathBuf {
        let hex = content_hash.strip_prefix("blake3:").unwrap_or(content_hash);
        let key = &hex[..hex.len().min(16)];
        self.blobs_dir.join(key)
    }

    /// Validates, hashes, and atomically ingests a skill leaf directory into `store/blobs/<blake3-16>/`.
    pub fn ingest_directory(&self, src_dir: &Path) -> Result<StoredBlob> {
        if !src_dir.is_dir() {
            return Err(SkmError::InvalidArgument(format!(
                "source skill path is not a directory: {}",
                src_dir.display()
            )));
        }
        validate_leaf_tree_no_escape(src_dir)?;
        let content_hash = hash_directory(src_dir)?;
        let dest = self.blob_path_for_hash(&content_hash);

        if dest.exists() {
            if let Ok(existing_hash) = hash_directory(&dest)
                && existing_hash == content_hash
            {
                return Ok(StoredBlob {
                    content_hash,
                    blob_path: dest,
                });
            }
            // Corrupted blob dir: replace atomically below
            std::fs::remove_dir_all(&dest)?;
        }

        std::fs::create_dir_all(&self.blobs_dir)?;
        let staging_dir = tempfile::Builder::new()
            .prefix(".ingest-")
            .tempdir_in(&self.blobs_dir)?;
        copy_dir_recursive(src_dir, staging_dir.path())?;
        let staging = staging_dir.keep();

        if let Err(e) = std::fs::rename(&staging, &dest) {
            // Concurrent process may have populated the same content-addressed blob
            let _ = std::fs::remove_dir_all(&staging);
            if dest.exists() && hash_directory(&dest).ok().as_deref() == Some(&content_hash) {
                return Ok(StoredBlob {
                    content_hash,
                    blob_path: dest,
                });
            }
            return Err(SkmError::Io(e));
        }

        Ok(StoredBlob {
            content_hash,
            blob_path: dest,
        })
    }

    pub fn verify_blob(&self, blob_path: &Path, expected_hash: &str) -> Result<bool> {
        if !blob_path.is_dir() {
            return Ok(false);
        }
        Ok(hash_directory(blob_path)? == expected_hash)
    }

    pub fn garbage_collect(
        &self,
        referenced_blobs: &HashSet<PathBuf>,
        dry_run: bool,
    ) -> Result<Vec<PathBuf>> {
        let mut removed = Vec::new();
        if !self.blobs_dir.is_dir() {
            return Ok(removed);
        }
        for entry in std::fs::read_dir(&self.blobs_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            let is_ref = referenced_blobs.contains(&path) || referenced_blobs.contains(&canonical);
            if !is_ref {
                if !dry_run {
                    std::fs::remove_dir_all(&path)?;
                }
                removed.push(path);
            }
        }
        removed.sort();
        Ok(removed)
    }
}

/// Validates that `skill_id` is a single safe directory name across POSIX & Windows.
pub fn validate_skill_id(id: &str) -> Result<()> {
    if id.is_empty() {
        return Err(SkmError::UnsafePath {
            value: id.to_string(),
            reason: "skill id cannot be empty".into(),
        });
    }
    if id.starts_with('.') || id.ends_with('.') || id.ends_with(' ') {
        return Err(SkmError::UnsafePath {
            value: id.to_string(),
            reason: "skill id cannot start/end with '.' or end with whitespace".into(),
        });
    }
    if id.contains('/') || id.contains('\\') || id.contains("..") || id.contains('\0') {
        return Err(SkmError::UnsafePath {
            value: id.to_string(),
            reason: "skill id must be a single path segment".into(),
        });
    }
    if id
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err(SkmError::UnsafePath {
            value: id.to_string(),
            reason: "skill id contains invalid filename characters".into(),
        });
    }
    let upper = id.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or(&upper);
    if WINDOWS_RESERVED_NAMES.contains(&stem) {
        return Err(SkmError::UnsafePath {
            value: id.to_string(),
            reason: "Windows reserved device name".into(),
        });
    }
    Ok(())
}

/// Validates that a repository `subpath` stays inside the repo root.
pub fn validate_subpath(subpath: &str) -> Result<PathBuf> {
    let p = Path::new(subpath);
    if p.is_absolute() {
        return Err(SkmError::UnsafePath {
            value: subpath.to_string(),
            reason: "subpath must be relative".into(),
        });
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => clean.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SkmError::UnsafePath {
                    value: subpath.to_string(),
                    reason: "subpath cannot traverse outside repository root".into(),
                });
            }
        }
    }
    Ok(clean)
}

/// Ensures no symlink inside `root` resolves outside `root` or forms a directory cycle.
pub fn validate_leaf_tree_no_escape(root: &Path) -> Result<()> {
    let canonical_root = root.canonicalize()?;
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|e| SkmError::Other(e.into()))?;
        if entry.path_is_symlink() {
            let resolved = entry
                .path()
                .canonicalize()
                .map_err(|_| SkmError::UnsafePath {
                    value: entry.path().display().to_string(),
                    reason: "dangling symlink inside skill directory".into(),
                })?;
            if !resolved.starts_with(&canonical_root) {
                return Err(SkmError::UnsafePath {
                    value: entry.path().display().to_string(),
                    reason: "symlink escapes skill directory boundary".into(),
                });
            }
            if resolved.is_dir() {
                let parent_canon = entry
                    .path()
                    .parent()
                    .unwrap_or(root)
                    .canonicalize()
                    .unwrap_or_else(|_| canonical_root.clone());
                if parent_canon.starts_with(&resolved) {
                    return Err(SkmError::UnsafePath {
                        value: entry.path().display().to_string(),
                        reason: "cyclic directory symlink inside skill directory".into(),
                    });
                }
            }
        }
    }
    Ok(())
}

fn collect_tree_entries(
    dir: &Path,
    rel_prefix: &str,
    canonical_root: &Path,
    ancestors: &mut Vec<PathBuf>,
    files: &mut Vec<(String, PathBuf)>,
    dirs: &mut Vec<String>,
) -> Result<()> {
    let mut entries: Vec<std::fs::DirEntry> =
        std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        if IGNORED_OS_JUNK.contains(&name_str.as_ref()) {
            continue;
        }
        let path = entry.path();
        let rel = if rel_prefix.is_empty() {
            name_str.into_owned()
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        let ft = entry.file_type()?;
        if ft.is_dir() {
            let canon = path.canonicalize()?;
            dirs.push(rel.clone());
            ancestors.push(canon);
            collect_tree_entries(&path, &rel, canonical_root, ancestors, files, dirs)?;
            ancestors.pop();
        } else if ft.is_file() {
            files.push((rel, path));
        } else if ft.is_symlink() {
            let resolved = path.canonicalize().map_err(|_| SkmError::UnsafePath {
                value: path.display().to_string(),
                reason: "dangling symlink inside skill directory".into(),
            })?;
            if !resolved.starts_with(canonical_root) {
                return Err(SkmError::UnsafePath {
                    value: path.display().to_string(),
                    reason: "symlink escapes skill directory boundary".into(),
                });
            }
            if resolved.is_file() {
                files.push((rel, resolved));
            } else if resolved.is_dir() {
                if ancestors.iter().any(|a| a == &resolved) {
                    return Err(SkmError::UnsafePath {
                        value: path.display().to_string(),
                        reason: "cyclic directory symlink inside skill directory".into(),
                    });
                }
                dirs.push(rel.clone());
                ancestors.push(resolved.clone());
                collect_tree_entries(&resolved, &rel, canonical_root, ancestors, files, dirs)?;
                ancestors.pop();
            }
        }
    }
    Ok(())
}

/// Deterministic digest for a directory holding a single file entry, matching [`hash_directory`].
pub fn hash_single_file_entry(file_name: &str, bytes: &[u8]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(file_name.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
    hasher.update(&[0xffu8]);
    format!("blake3:{}", hasher.finalize().to_hex())
}

/// Deterministic cross-OS `blake3` digest over a skill directory.
/// Sorts relative paths lexicographically using `/` separators and ignores OS junk files.
pub fn hash_directory(root: &Path) -> Result<String> {
    let canonical_root = root.canonicalize()?;
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    let mut ancestors = vec![canonical_root.clone()];
    collect_tree_entries(
        root,
        "",
        &canonical_root,
        &mut ancestors,
        &mut files,
        &mut dirs,
    )?;

    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = blake3::Hasher::new();
    for (rel_norm, abs_path) in files {
        let bytes = std::fs::read(&abs_path)?;
        hasher.update(rel_norm.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
        hasher.update(&[0xffu8]);
    }

    Ok(format!("blake3:{}", hasher.finalize().to_hex()))
}

pub fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    let canonical_root = src.canonicalize()?;
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    let mut ancestors = vec![canonical_root.clone()];
    collect_tree_entries(
        src,
        "",
        &canonical_root,
        &mut ancestors,
        &mut files,
        &mut dirs,
    )?;

    for rel_dir in dirs {
        let mut target = dst.to_path_buf();
        for seg in rel_dir.split('/') {
            target.push(seg);
        }
        std::fs::create_dir_all(&target)?;
    }
    for (rel_file, src_path) in files {
        let mut target = dst.to_path_buf();
        for seg in rel_file.split('/') {
            target.push(seg);
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&src_path, &target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn skill_id_validation_rejects_traversal_and_reserved_names() {
        assert!(validate_skill_id("spec-driven-dev").is_ok());
        assert!(validate_skill_id("../evil").is_err());
        assert!(validate_skill_id("a/b").is_err());
        assert!(validate_skill_id(".hidden").is_err());
        assert!(validate_skill_id("CON").is_err());
        assert!(validate_skill_id("nul.txt").is_err());
        assert!(validate_skill_id("bad:name").is_err());
        assert!(validate_skill_id("bad?name").is_err());
        assert!(validate_skill_id("bad*name").is_err());
        assert!(validate_skill_id("bad\nname").is_err());
    }

    #[test]
    fn hash_directory_is_deterministic_and_ignores_os_junk() {
        let tmp1 = TempDir::new().unwrap();
        let tmp2 = TempDir::new().unwrap();

        std::fs::write(tmp1.path().join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
        std::fs::write(tmp1.path().join(".DS_Store"), "junk").unwrap();
        std::fs::create_dir_all(tmp1.path().join("scripts")).unwrap();
        std::fs::write(tmp1.path().join("scripts/run.sh"), "#!/bin/sh\necho hi\n").unwrap();

        std::fs::write(tmp2.path().join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
        std::fs::create_dir_all(tmp2.path().join("scripts")).unwrap();
        std::fs::write(tmp2.path().join("scripts/run.sh"), "#!/bin/sh\necho hi\n").unwrap();
        std::fs::write(tmp2.path().join("Thumbs.db"), "junk").unwrap();

        assert_eq!(
            hash_directory(tmp1.path()).unwrap(),
            hash_directory(tmp2.path()).unwrap()
        );
    }

    #[test]
    fn content_store_ingests_deduplicates_and_gcs() {
        let tmp = TempDir::new().unwrap();
        let store = ContentStore::new(tmp.path().join("blobs"));
        let skill_src = tmp.path().join("src_skill");
        std::fs::create_dir_all(&skill_src).unwrap();
        std::fs::write(skill_src.join("SKILL.md"), "---\nname: demo\n---\nhello").unwrap();

        let blob1 = store.ingest_directory(&skill_src).unwrap();
        let blob2 = store.ingest_directory(&skill_src).unwrap();
        assert_eq!(blob1.blob_path, blob2.blob_path);
        assert!(
            store
                .verify_blob(&blob1.blob_path, &blob1.content_hash)
                .unwrap()
        );

        let mut refs = HashSet::new();
        refs.insert(blob1.blob_path.clone());
        assert!(store.garbage_collect(&refs, false).unwrap().is_empty());

        let removed = store.garbage_collect(&HashSet::new(), false).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(!blob1.blob_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn internal_dir_symlink_hashes_and_ingests_consistently_and_rejects_cycles() {
        let tmp = TempDir::new().unwrap();
        let store = ContentStore::new(tmp.path().join("blobs"));
        let skill_src = tmp.path().join("src_skill");
        std::fs::create_dir_all(skill_src.join("real_docs")).unwrap();
        std::fs::write(skill_src.join("SKILL.md"), "---\nname: demo\n---\nhello").unwrap();
        std::fs::write(skill_src.join("real_docs/guide.md"), "# Guide").unwrap();
        std::os::unix::fs::symlink(skill_src.join("real_docs"), skill_src.join("docs_link"))
            .unwrap();

        let blob = store.ingest_directory(&skill_src).unwrap();
        assert!(
            store
                .verify_blob(&blob.blob_path, &blob.content_hash)
                .unwrap()
        );
        assert!(blob.blob_path.join("docs_link/guide.md").is_file());

        // Cyclic directory symlink pointing to skill root must be rejected
        std::os::unix::fs::symlink(&skill_src, skill_src.join("loop")).unwrap();
        assert!(store.ingest_directory(&skill_src).is_err());
    }
}
