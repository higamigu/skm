use crate::config::DeployStrategy;
use crate::error::{Result, SkmError};
use crate::ledger::DeployedStrategy;
use crate::store::copy_dir_recursive;
use std::io::Write;
use std::path::Path;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
static DEPLOY_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns true if `target_path` is a real (non-symlink/non-junction) entry resolving to the
/// same filesystem location as `source_dir` (e.g. an in-place direct local skill).
pub fn is_same_in_place_dir(source_dir: &Path, target_path: &Path) -> bool {
    if is_link_target(target_path) {
        return false;
    }
    match (
        std::fs::canonicalize(source_dir),
        std::fs::canonicalize(target_path),
    ) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => source_dir == target_path,
    }
}

/// Deploys a skill directory from `source_dir` (canonical blob or local direct path) to `target_path`.
/// Follows the cross-OS fallback chain: Symlink -> Windows Junction -> Managed Copy.
pub fn deploy_target(
    source_dir: &Path,
    target_path: &Path,
    preferred: DeployStrategy,
    agent_supports_symlinks: bool,
    force_copy: bool,
) -> Result<DeployedStrategy> {
    if is_same_in_place_dir(source_dir, target_path) {
        return Ok(DeployedStrategy::Copy);
    }
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let effective = if force_copy || !agent_supports_symlinks {
        DeployStrategy::Copy
    } else {
        preferred
    };

    match effective {
        DeployStrategy::Copy => {
            replace_with_copy(source_dir, target_path)?;
            Ok(DeployedStrategy::Copy)
        }
        DeployStrategy::Symlink => {
            replace_with_symlink(source_dir, target_path)?;
            Ok(DeployedStrategy::Symlink)
        }
        DeployStrategy::Junction => {
            #[cfg(windows)]
            {
                replace_with_junction(source_dir, target_path)?;
                Ok(DeployedStrategy::Junction)
            }
            #[cfg(not(windows))]
            {
                // Junction is Windows-only; fall back cleanly to symlink on Unix
                replace_with_symlink(source_dir, target_path)?;
                Ok(DeployedStrategy::Symlink)
            }
        }
        DeployStrategy::Auto => {
            if replace_with_symlink(source_dir, target_path).is_ok() {
                return Ok(DeployedStrategy::Symlink);
            }
            #[cfg(windows)]
            {
                if replace_with_junction(source_dir, target_path).is_ok() {
                    return Ok(DeployedStrategy::Junction);
                }
            }
            replace_with_copy(source_dir, target_path)?;
            Ok(DeployedStrategy::Copy)
        }
    }
}

/// Deploys a single file (rendered subagent) from `source_file` to `target_path`.
/// POSIX uses atomic temp-symlink + rename; Windows uses `symlink_file` when allowed and
/// falls back to an atomic managed copy. Junctions are never used for files.
pub fn deploy_file_target(
    source_file: &Path,
    target_path: &Path,
    preferred: DeployStrategy,
    agent_supports_symlinks: bool,
    force_copy: bool,
) -> Result<DeployedStrategy> {
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let effective = if force_copy || !agent_supports_symlinks {
        DeployStrategy::Copy
    } else {
        preferred
    };
    match effective {
        DeployStrategy::Copy => {
            replace_file_with_copy(source_file, target_path)?;
            Ok(DeployedStrategy::Copy)
        }
        DeployStrategy::Symlink => {
            if replace_file_with_symlink(source_file, target_path).is_ok() {
                Ok(DeployedStrategy::Symlink)
            } else {
                #[cfg(windows)]
                {
                    replace_file_with_copy(source_file, target_path)?;
                    Ok(DeployedStrategy::Copy)
                }
                #[cfg(not(windows))]
                {
                    Err(SkmError::Other(anyhow::anyhow!(
                        "failed to create symlink at {}",
                        target_path.display()
                    )))
                }
            }
        }
        DeployStrategy::Junction | DeployStrategy::Auto => {
            if replace_file_with_symlink(source_file, target_path).is_ok() {
                Ok(DeployedStrategy::Symlink)
            } else {
                replace_file_with_copy(source_file, target_path)?;
                Ok(DeployedStrategy::Copy)
            }
        }
    }
}

fn replace_file_with_symlink(source_file: &Path, target_path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let parent = target_path.parent().ok_or_else(|| {
            SkmError::InvalidArgument(format!("target has no parent: {}", target_path.display()))
        })?;
        std::fs::create_dir_all(parent)?;
        let existing_is_real_dir = std::fs::symlink_metadata(target_path)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);
        if existing_is_real_dir {
            std::fs::remove_dir_all(target_path)?;
        }
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = DEPLOY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_link = parent.join(format!(".skm-file-link-{pid}-{nanos}-{seq}"));
        std::os::unix::fs::symlink(source_file, &tmp_link)?;
        if let Err(e) = std::fs::rename(&tmp_link, target_path) {
            let _ = std::fs::remove_file(&tmp_link);
            return Err(SkmError::Io(e));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        // Windows needs the target removed before symlink_file; Auto/Symlink fall back to an
        // atomic managed copy if symlink creation fails (e.g. Developer Mode is off).
        remove_existing_path_safely(target_path)?;
        std::os::windows::fs::symlink_file(source_file, target_path)?;
        Ok(())
    }
}

fn replace_file_with_copy(source_file: &Path, target_path: &Path) -> Result<()> {
    let parent = target_path.parent().ok_or_else(|| {
        SkmError::InvalidArgument(format!("target has no parent: {}", target_path.display()))
    })?;
    std::fs::create_dir_all(parent)?;
    let bytes = std::fs::read(source_file)?;
    let mut staging = tempfile::Builder::new()
        .prefix(".skm-file-copy-")
        .tempfile_in(parent)?;
    staging.write_all(&bytes)?;
    staging.as_file().sync_all()?;
    let staging_path = staging
        .into_temp_path()
        .keep()
        .map_err(|e| SkmError::Io(e.error))?;
    if std::fs::symlink_metadata(target_path)
        .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
    {
        remove_existing_path_safely(target_path)?;
    }
    if let Err(e) = std::fs::rename(&staging_path, target_path) {
        let _ = std::fs::remove_file(&staging_path);
        return Err(SkmError::Io(e));
    }
    Ok(())
}

/// Safely removes a previously materialized target without ever traversing a symlink/junction into the store.
pub fn remove_managed_target(target_path: &Path, strategy: DeployedStrategy) -> Result<()> {
    let meta = match std::fs::symlink_metadata(target_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(SkmError::Io(e)),
    };

    match strategy {
        DeployedStrategy::Symlink => remove_link_entry(target_path, &meta),
        DeployedStrategy::Junction => {
            #[cfg(windows)]
            {
                // Always use junction::delete / remove_dir — NEVER remove_dir_all
                remove_windows_link(target_path, &meta)
            }
            #[cfg(not(windows))]
            {
                remove_link_entry(target_path, &meta)
            }
        }
        DeployedStrategy::Copy => {
            if meta.file_type().is_symlink() {
                remove_link_entry(target_path, &meta)
            } else if meta.is_dir() {
                std::fs::remove_dir_all(target_path)?;
                Ok(())
            } else {
                std::fs::remove_file(target_path)?;
                Ok(())
            }
        }
        DeployedStrategy::ConfigPatch | DeployedStrategy::Recipe => Ok(()),
    }
}

/// Removes an arbitrary existing path when replacing it (used on `--force` or after conflict approval).
pub fn remove_existing_path_safely(target_path: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(target_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(SkmError::Io(e)),
    };

    #[cfg(windows)]
    {
        if junction::exists(target_path).unwrap_or(false) {
            junction::delete(target_path).map_err(SkmError::Io)?;
            return Ok(());
        }
    }

    if meta.file_type().is_symlink() {
        remove_link_entry(target_path, &meta)
    } else if meta.is_dir() {
        std::fs::remove_dir_all(target_path)?;
        Ok(())
    } else {
        std::fs::remove_file(target_path)?;
        Ok(())
    }
}

fn remove_link_entry(target_path: &Path, meta: &std::fs::Metadata) -> Result<()> {
    #[cfg(unix)]
    {
        let _ = meta;
        if std::fs::remove_file(target_path).is_ok() {
            return Ok(());
        }
        std::fs::remove_dir(target_path)?;
        Ok(())
    }
    #[cfg(windows)]
    {
        remove_windows_link(target_path, meta)
    }
}

#[cfg(windows)]
fn remove_windows_link(target_path: &Path, meta: &std::fs::Metadata) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    if junction::exists(target_path).unwrap_or(false) {
        junction::delete(target_path).map_err(SkmError::Io)?;
        return Ok(());
    }
    // Directory symlinks/junctions report FILE_ATTRIBUTE_DIRECTORY; remove_dir deletes the
    // reparse point itself without traversing into the store.
    if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
        std::fs::remove_dir(target_path)?;
    } else {
        std::fs::remove_file(target_path)?;
    }
    Ok(())
}

fn replace_with_symlink(source_dir: &Path, target_path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let parent = target_path.parent().ok_or_else(|| {
            SkmError::InvalidArgument(format!("target has no parent: {}", target_path.display()))
        })?;
        std::fs::create_dir_all(parent)?;

        let existing_is_real_dir = std::fs::symlink_metadata(target_path)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);

        if existing_is_real_dir {
            std::fs::remove_dir_all(target_path)?;
        }

        // Atomic symlink replacement on POSIX: create temp link in same dir, then rename
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = DEPLOY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_link = parent.join(format!(".skm-link-{pid}-{nanos}-{seq}"));
        std::os::unix::fs::symlink(source_dir, &tmp_link)?;
        if let Err(e) = std::fs::rename(&tmp_link, target_path) {
            let _ = std::fs::remove_file(&tmp_link);
            return Err(SkmError::Io(e));
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        remove_existing_path_safely(target_path)?;
        std::os::windows::fs::symlink_dir(source_dir, target_path)?;
        Ok(())
    }
}

#[cfg(windows)]
fn replace_with_junction(source_dir: &Path, target_path: &Path) -> Result<()> {
    remove_existing_path_safely(target_path)?;
    junction::create(source_dir, target_path).map_err(SkmError::Io)?;
    Ok(())
}

fn replace_with_copy(source_dir: &Path, target_path: &Path) -> Result<()> {
    let parent = target_path.parent().ok_or_else(|| {
        SkmError::InvalidArgument(format!("target has no parent: {}", target_path.display()))
    })?;
    std::fs::create_dir_all(parent)?;

    let staging_dir = tempfile::Builder::new()
        .prefix(".skm-copy-")
        .tempdir_in(parent)?;
    copy_dir_recursive(source_dir, staging_dir.path())?;
    let staging = staging_dir.keep();

    remove_existing_path_safely(target_path)?;
    if let Err(e) = std::fs::rename(&staging, target_path) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(SkmError::Io(e));
    }
    Ok(())
}

/// Checks whether a target path currently exists as a symlink/junction pointing to `expected_dest`.
pub fn link_points_to(target_path: &Path, expected_dest: &Path) -> bool {
    let meta = match std::fs::symlink_metadata(target_path) {
        Ok(m) => m,
        Err(_) => return false,
    };

    #[cfg(windows)]
    {
        if let Ok(target) = junction::get_target(target_path) {
            let a = target.canonicalize().unwrap_or(target);
            let b = expected_dest
                .canonicalize()
                .unwrap_or_else(|_| expected_dest.to_path_buf());
            return a == b;
        }
    }

    if !meta.file_type().is_symlink() {
        return false;
    }
    match std::fs::read_link(target_path) {
        Ok(link_dest) => {
            if link_dest == expected_dest {
                return true;
            }
            match (target_path.canonicalize(), expected_dest.canonicalize()) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            }
        }
        Err(_) => false,
    }
}

/// Returns true if `target_path` is a symlink or (on Windows) a directory junction.
pub fn is_link_target(target_path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(target_path) else {
        return false;
    };
    #[cfg(windows)]
    if junction::exists(target_path).unwrap_or(false) {
        return true;
    }
    meta.file_type().is_symlink()
}

/// Returns true if `target_path` is a broken symlink / missing link target.
pub fn is_broken_link(target_path: &Path) -> bool {
    let meta = match std::fs::symlink_metadata(target_path) {
        Ok(m) => m,
        Err(_) => return false,
    };
    if meta.file_type().is_symlink() {
        return !target_path.exists();
    }
    #[cfg(windows)]
    {
        if junction::exists(target_path).unwrap_or(false) {
            return !target_path.exists();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DeployStrategy;
    use tempfile::TempDir;

    #[test]
    fn deploy_file_target_copies_and_symlinks_single_files() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source.md");
        let target = tmp.path().join("agents/reviewer.md");
        std::fs::write(&source, "one").unwrap();

        let strategy =
            deploy_file_target(&source, &target, DeployStrategy::Copy, true, false).unwrap();
        assert_eq!(strategy, DeployedStrategy::Copy);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "one");
        assert!(!is_link_target(&target));

        std::fs::write(&source, "two").unwrap();
        let strategy =
            deploy_file_target(&source, &target, DeployStrategy::Copy, true, false).unwrap();
        assert_eq!(strategy, DeployedStrategy::Copy);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "two");

        #[cfg(unix)]
        {
            let strategy =
                deploy_file_target(&source, &target, DeployStrategy::Symlink, true, false).unwrap();
            assert_eq!(strategy, DeployedStrategy::Symlink);
            assert!(is_link_target(&target));
            assert!(link_points_to(&target, &source));
            std::fs::write(&source, "three").unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "three");

            let strategy =
                deploy_file_target(&source, &target, DeployStrategy::Symlink, true, true).unwrap();
            assert_eq!(strategy, DeployedStrategy::Copy);
            assert!(!is_link_target(&target));
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "three");
        }

        let strategy =
            deploy_file_target(&source, &target, DeployStrategy::Symlink, false, false).unwrap();
        assert_eq!(strategy, DeployedStrategy::Copy);
        assert!(!is_link_target(&target));
        remove_managed_target(&target, strategy).unwrap();
        assert!(!target.exists());
    }
}
