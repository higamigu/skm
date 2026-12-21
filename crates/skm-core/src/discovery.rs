use crate::error::{Result, SkmError};
use crate::git::GitClient;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

const SKIPPED_SCAN_DIRS: &[&str] = &[".git", "node_modules", "target", ".hg", ".svn"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillFrontmatter {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedSkillMd {
    pub frontmatter: SkillFrontmatter,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredSkill {
    pub name: String,
    pub description: Option<String>,
    pub leaf_dir: PathBuf,
    /// Canonical source directory when `leaf_dir` is a symlink to a skill folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_dir: Option<PathBuf>,
    pub rel_subpath: String,
    pub body: String,
}

/// Parses YAML frontmatter + Markdown body from a `SKILL.md` file.
pub fn parse_skill_md(path: &Path) -> Result<ParsedSkillMd> {
    let raw = std::fs::read_to_string(path)?;
    parse_skill_md_str(&raw, path)
}

/// Turns a folder name into a lowercase, hyphenated skill name, e.g. `My Skill` -> `my-skill`.
fn slugify_skill_name(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if matches!(c, '-' | '_' | ' ' | '.') && !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

fn example_skill_header(source_path: &Path) -> String {
    let example_name = source_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(slugify_skill_name)
        .filter(|n| !n.is_empty() && crate::store::validate_skill_id(n).is_ok())
        .unwrap_or_else(|| "my-skill".to_string());
    format!("  ---\n  name: {example_name}\n  description: What this skill does\n  ---")
}

pub fn parse_skill_md_str(raw: &str, source_path: &Path) -> Result<ParsedSkillMd> {
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim_start_matches('\u{feff}');
    if !trimmed.starts_with("---\n") && trimmed != "---" {
        return Err(SkmError::SkillMd {
            path: source_path.to_path_buf(),
            message: format!(
                "needs a header at the top, like:\n{}",
                example_skill_header(source_path)
            ),
        });
    }

    let after_open = &trimmed[4..];
    let close_idx = after_open
        .find("\n---\n")
        .or_else(|| {
            if after_open.ends_with("\n---") {
                Some(after_open.len() - 4)
            } else {
                None
            }
        })
        .ok_or_else(|| SkmError::SkillMd {
            path: source_path.to_path_buf(),
            message: format!(
                "missing closing '---' in the top header; expected:\n{}",
                example_skill_header(source_path)
            ),
        })?;

    let yaml_block = &after_open[..close_idx];
    let body_start = (close_idx + 5).min(after_open.len());
    let body = after_open[body_start..]
        .trim_start_matches('\n')
        .to_string();

    let frontmatter: SkillFrontmatter =
        serde_yml::from_str(yaml_block).map_err(|e| SkmError::SkillMd {
            path: source_path.to_path_buf(),
            message: format!(
                "invalid top YAML header ({e}); expected:\n{}",
                example_skill_header(source_path)
            ),
        })?;

    if frontmatter.name.trim().is_empty() {
        return Err(SkmError::SkillMd {
            path: source_path.to_path_buf(),
            message: format!(
                "top header 'name' cannot be empty; expected:\n{}",
                example_skill_header(source_path)
            ),
        });
    }

    Ok(ParsedSkillMd { frontmatter, body })
}

/// Walks `root` looking for leaf directories containing valid `SKILL.md` files.
pub fn discover_skills(root: &Path) -> Result<Vec<DiscoveredSkill>> {
    discover_skills_impl(root, false)
}

/// Like [`discover_skills`], but also treats symlinked directories inside `root` as
/// candidate skill leaves. Symlink targets are resolved for reads/display while the logical
/// symlink name still identifies the skill; loops, broken links, and filesystem-root targets
/// are skipped without recursing into the target tree.
pub fn discover_skills_following_symlinks(root: &Path) -> Result<Vec<DiscoveredSkill>> {
    discover_skills_impl(root, true)
}

fn discover_skills_impl(
    root: &Path,
    follow_symlinked_leaves: bool,
) -> Result<Vec<DiscoveredSkill>> {
    let mut found = Vec::new();
    let mut first_parse_error: Option<SkmError> = None;
    let walker = WalkDir::new(root).into_iter().filter_entry(|e| {
        if e.depth() > 0 && e.file_type().is_dir() {
            let name = e.file_name().to_string_lossy();
            if SKIPPED_SCAN_DIRS.contains(&name.as_ref()) {
                return false;
            }
        }
        true
    });

    for entry in walker {
        let entry = entry.map_err(|e| SkmError::Other(e.into()))?;
        let is_symlinked_skill_md = entry.file_type().is_symlink()
            && entry.file_name() == "SKILL.md"
            && std::fs::metadata(entry.path()).is_ok_and(|meta| meta.is_file())
            && {
                let leaf_dir = entry.path().parent().unwrap_or(root);
                match (
                    std::fs::canonicalize(entry.path()),
                    std::fs::canonicalize(leaf_dir),
                ) {
                    (Ok(file), Ok(root)) => file.starts_with(root),
                    _ => false,
                }
            };
        let (skill_md_path, leaf_dir, resolved_dir) =
            if entry.file_type().is_file() || is_symlinked_skill_md {
                if entry.file_name() != "SKILL.md" {
                    continue;
                }
                let skill_md_path = entry.path().to_path_buf();
                let leaf_dir = skill_md_path.parent().unwrap_or(root).to_path_buf();
                (skill_md_path, leaf_dir, None)
            } else if follow_symlinked_leaves && entry.file_type().is_symlink() {
                let logical = entry.path().to_path_buf();
                let Ok(target_meta) = std::fs::metadata(&logical) else {
                    continue;
                };
                if !target_meta.is_dir() {
                    continue;
                }
                let Ok(canonical) = std::fs::canonicalize(&logical) else {
                    continue;
                };
                // Guard against symlinks resolving to the filesystem root or back to the scan root.
                if canonical.parent().is_none()
                    || std::fs::canonicalize(root)
                        .ok()
                        .is_some_and(|root_canon| root_canon == canonical)
                {
                    continue;
                }
                let skill_md = canonical.join("SKILL.md");
                if !skill_md.is_file() {
                    continue;
                }
                (skill_md, logical, Some(canonical))
            } else {
                continue;
            };

        // Plain discovery validates the full skill tree so an escaping nested symlink is
        // rejected before preview/add instead of failing later during project sync.
        if !follow_symlinked_leaves {
            crate::store::validate_leaf_tree_no_escape(&leaf_dir)?;
        }

        let parsed = match parse_skill_md(&skill_md_path) {
            Ok(p) => p,
            Err(e) => {
                if first_parse_error.is_none() {
                    first_parse_error = Some(e);
                }
                continue;
            }
        };
        let rel = leaf_dir
            .strip_prefix(root)
            .unwrap_or(Path::new(""))
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        let rel_subpath = if rel.is_empty() { ".".to_string() } else { rel };

        found.push(DiscoveredSkill {
            name: parsed.frontmatter.name,
            description: parsed.frontmatter.description,
            leaf_dir,
            resolved_dir,
            rel_subpath,
            body: parsed.body,
        });
    }

    if found.is_empty()
        && let Some(err) = first_parse_error
    {
        return Err(err);
    }
    Ok(finalize_discovered(found))
}

/// Discovers skills directly from a Git commit without checking out the whole tree.
/// Only `SKILL.md` blobs are read via one batched `git cat-file` call.
pub fn discover_skills_git(
    git: &GitClient,
    canonical_url: &str,
    commit: &str,
) -> Result<Vec<DiscoveredSkill>> {
    crate::git::validate_git_ref(commit)?;
    let bare_dir = git.cache_repo_path(canonical_url);
    let bare_str = bare_dir.to_string_lossy().into_owned();
    let raw_tree = crate::git::run_git(
        &[
            "--git-dir",
            bare_str.as_str(),
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            commit,
        ],
        None,
        &[],
    )?;

    let mut skill_paths = Vec::new();
    let mut rel_dirs = Vec::new();
    let mut blob_oids = Vec::new();
    for entry in raw_tree.split('\0') {
        if entry.is_empty() {
            continue;
        }
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let mut parts = meta.split(' ');
        let mode = parts.next().unwrap_or("");
        let _kind = parts.next();
        let oid = parts.next().unwrap_or("");
        // Regular files only: skip symlinks (120000) and submodules (160000).
        if !matches!(mode, "100644" | "100755") {
            continue;
        }
        if path.rsplit('/').next() != Some("SKILL.md") {
            continue;
        }
        let rel_dir = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        if rel_dir
            .split('/')
            .any(|component| SKIPPED_SCAN_DIRS.contains(&component))
        {
            continue;
        }
        skill_paths.push(path.to_string());
        rel_dirs.push(rel_dir.to_string());
        blob_oids.push(oid.to_string());
    }

    // Partial (treeless/blobless) caches can prefetch just the SKILL.md blobs in one request,
    // avoiding one lazy network fetch per file.
    if !blob_oids.is_empty() && git.is_promisor_repo(canonical_url) {
        blob_oids.sort();
        blob_oids.dedup();
        let _ = git.fetch_object_ids(canonical_url, &blob_oids);
    }

    let contents = git.read_files_at_commit(canonical_url, commit, &skill_paths)?;
    let mut found = Vec::with_capacity(contents.len());
    let mut first_parse_error: Option<SkmError> = None;
    for ((path, rel_dir), raw) in skill_paths.iter().zip(rel_dirs.iter()).zip(contents) {
        let parsed = match parse_skill_md_str(&raw, Path::new(path)) {
            Ok(p) => p,
            Err(e) => {
                if first_parse_error.is_none() {
                    first_parse_error = Some(e);
                }
                continue;
            }
        };
        let rel_subpath = if rel_dir.is_empty() {
            ".".to_string()
        } else {
            rel_dir.clone()
        };
        let leaf_dir = if rel_dir.is_empty() {
            PathBuf::new()
        } else {
            PathBuf::from(rel_dir)
        };
        found.push(DiscoveredSkill {
            name: parsed.frontmatter.name,
            description: parsed.frontmatter.description,
            leaf_dir,
            resolved_dir: None,
            rel_subpath,
            body: parsed.body,
        });
    }
    if found.is_empty()
        && let Some(err) = first_parse_error
    {
        return Err(err);
    }
    Ok(finalize_discovered(found))
}

/// Deduplicates by skill name (the manifest key) and picks a deterministic canonical leaf:
/// non-hidden paths win over hidden directories, then shallower paths, then lexical order.
fn finalize_discovered(found: Vec<DiscoveredSkill>) -> Vec<DiscoveredSkill> {
    let mut by_name: BTreeMap<String, DiscoveredSkill> = BTreeMap::new();
    for candidate in found {
        let replace = match by_name.get(&candidate.name) {
            None => true,
            Some(existing) => {
                let rank = |s: &DiscoveredSkill| {
                    (
                        s.rel_subpath.split('/').any(|c| c.starts_with('.')),
                        s.rel_subpath.matches('/').count(),
                    )
                };
                let new_rank = rank(&candidate);
                let old_rank = rank(existing);
                new_rank < old_rank
                    || (new_rank == old_rank && candidate.rel_subpath < existing.rel_subpath)
            }
        };
        if replace {
            by_name.insert(candidate.name.clone(), candidate);
        }
    }
    by_name.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn discovery_dedupes_skill_names_preferring_non_hidden_canonical_paths() {
        let tmp = TempDir::new().unwrap();
        let write = |rel: &str, body: &str| {
            let dir = tmp.path().join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: banner-design\ndescription: {body}\n---\n{body}\n"),
            )
            .unwrap();
        };
        write(".claude/skills/banner-design", "hidden copy");
        write("cli/assets/skills/banner-design", "canonical copy");

        let unique = tmp.path().join("cli/assets/skills/unique");
        std::fs::create_dir_all(&unique).unwrap();
        std::fs::write(
            unique.join("SKILL.md"),
            "---\nname: unique-skill\ndescription: Unique\n---\n",
        )
        .unwrap();

        let found = discover_skills(tmp.path()).unwrap();
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["banner-design", "unique-skill"]);
        let banner = &found[0];
        assert_eq!(banner.rel_subpath, "cli/assets/skills/banner-design");
        assert!(banner.description.as_deref().unwrap().contains("canonical"));
    }

    #[test]
    fn parses_frontmatter_and_discovers_multi_skill_repo() {
        let tmp = TempDir::new().unwrap();
        let s1 = tmp.path().join("skills/alpha");
        let s2 = tmp.path().join("skills/beta");
        let ignored = tmp.path().join("node_modules/ignored");
        std::fs::create_dir_all(&s1).unwrap();
        std::fs::create_dir_all(&s2).unwrap();
        std::fs::create_dir_all(&ignored).unwrap();

        std::fs::write(
            s1.join("SKILL.md"),
            "---\nname: alpha-skill\ndescription: First skill\n---\n# Alpha\nBody text\n",
        )
        .unwrap();
        std::fs::write(s2.join("SKILL.md"), "---\nname: beta-skill\n---\n# Beta\n").unwrap();
        std::fs::write(ignored.join("SKILL.md"), "---\nname: should-skip\n---\n").unwrap();

        let discovered = discover_skills(tmp.path()).unwrap();
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].name, "alpha-skill");
        assert_eq!(discovered[0].rel_subpath, "skills/alpha");
        assert_eq!(discovered[1].name, "beta-skill");
        assert_eq!(discovered[1].rel_subpath, "skills/beta");
    }

    #[test]
    fn discovery_skips_stray_malformed_skill_md_when_valid_skills_exist() {
        let tmp = TempDir::new().unwrap();
        let good = tmp.path().join("skills/good");
        let bad = tmp.path().join("templates/broken");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(
            good.join("SKILL.md"),
            "---\nname: good-skill\n---\n# Good\n",
        )
        .unwrap();
        std::fs::write(bad.join("SKILL.md"), "# No frontmatter template\n").unwrap();

        let discovered = discover_skills(tmp.path()).unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "good-skill");

        // When ONLY malformed SKILL.md exists, return the parse error with a helpful header example
        let only_bad = TempDir::new().unwrap();
        let bad_dir = only_bad.path().join("badskill");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("SKILL.md"), "# Missing frontmatter\n").unwrap();
        let err = discover_skills(&bad_dir).unwrap_err().to_string();
        assert!(!err.contains("manifest error"), "{err}");
        assert!(err.contains("needs a header at the top"), "{err}");
        assert!(err.contains("name: badskill"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn discovery_follows_skill_folder_symlinks_and_symlinked_skill_md() {
        let tmp = TempDir::new().unwrap();
        let linked_target = tmp.path().join("shared/real-dir");
        std::fs::create_dir_all(&linked_target).unwrap();
        std::fs::write(
            linked_target.join("SKILL.md"),
            "---\nname: linked\ndescription: Linked\n---\n# Linked\n",
        )
        .unwrap();
        let scan_root = tmp.path().join("agent/skills");
        std::fs::create_dir_all(&scan_root).unwrap();
        std::os::unix::fs::symlink(&linked_target, scan_root.join("alias")).unwrap();

        let found = discover_skills_following_symlinks(&scan_root).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "linked");
        let canonical_target = std::fs::canonicalize(&linked_target).unwrap();
        assert_eq!(
            found[0].resolved_dir.as_deref(),
            Some(canonical_target.as_path())
        );

        let symlink_md_dir = scan_root.join("symlink-md");
        let in_folder_md = symlink_md_dir.join("real/SKILL.md");
        std::fs::create_dir_all(in_folder_md.parent().unwrap()).unwrap();
        std::fs::write(
            &in_folder_md,
            "---\nname: symlink-md\ndescription: Symlink md\n---\n# Symlink\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("real/SKILL.md", symlink_md_dir.join("SKILL.md")).unwrap();

        let escaping_md_dir = scan_root.join("escaping-md");
        std::fs::create_dir_all(&escaping_md_dir).unwrap();
        let outside_md = tmp.path().join("elsewhere/SKILL.md");
        std::fs::create_dir_all(outside_md.parent().unwrap()).unwrap();
        std::fs::write(
            &outside_md,
            "---\nname: escaping-md\ndescription: Escapes\n---\n# Escape\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_md, escaping_md_dir.join("SKILL.md")).unwrap();

        let found = discover_skills(&scan_root).unwrap();
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["symlink-md"]);
    }

    #[cfg(unix)]
    #[test]
    fn discovery_rejects_skill_with_escaping_nested_symlink() {
        let tmp = TempDir::new().unwrap();
        let skill = tmp.path().join("skills/bad-skill");
        std::fs::create_dir_all(skill.join("scripts")).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: bad-skill\ndescription: Bad\n---\n# Bad\n",
        )
        .unwrap();
        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, skill.join("scripts/escape.txt")).unwrap();

        let err = discover_skills(tmp.path()).unwrap_err().to_string();
        assert!(
            err.contains("symlink escapes skill directory boundary"),
            "{err}"
        );
    }

    #[test]
    fn example_skill_header_slugifies_folder_names() {
        let header = |dir: &str| example_skill_header(&Path::new(dir).join("SKILL.md"));
        assert!(header("My Skill").contains("name: my-skill"));
        assert!(header("Data_Viz  Tool").contains("name: data-viz-tool"));
        assert!(header("CON").contains("name: my-skill"));
        assert!(header("???").contains("name: my-skill"));
    }
}
