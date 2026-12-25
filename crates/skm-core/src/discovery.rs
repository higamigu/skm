use crate::error::{Result, SkmError};
use crate::git::GitClient;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

const SKIPPED_SCAN_DIRS: &[&str] = &[".git", "node_modules", "target", ".hg", ".svn"];
const RESERVED_SUBAGENT_STEMS: &[&str] = &[
    "README",
    "CHANGELOG",
    "LICENSE",
    "SECURITY",
    "AGENTS",
    "CLAUDE",
    "SKILL",
];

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

/// Turns a folder/filename into a lowercase, hyphenated ID, e.g. `My Skill` -> `my-skill`.
pub(crate) fn slugify_skill_name(raw: &str) -> String {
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

fn split_markdown_frontmatter(raw: &str, header_hint: &str) -> Result<(String, String)> {
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim_start_matches('\u{feff}');
    if !trimmed.starts_with("---\n") && trimmed != "---" {
        return Err(SkmError::InvalidArgument(format!(
            "needs a header at the top, like:\n{header_hint}"
        )));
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
        .ok_or_else(|| {
            SkmError::InvalidArgument(format!(
                "missing closing '---' in the top header; expected:\n{header_hint}"
            ))
        })?;

    let yaml_block = after_open[..close_idx].to_string();
    let body_start = (close_idx + 5).min(after_open.len());
    let body = after_open[body_start..]
        .trim_start_matches('\n')
        .to_string();
    Ok((yaml_block, body))
}

pub fn parse_skill_md_str(raw: &str, source_path: &Path) -> Result<ParsedSkillMd> {
    let header = example_skill_header(source_path);
    let (yaml_block, body) = match split_markdown_frontmatter(raw, &header) {
        Ok(parts) => parts,
        Err(SkmError::InvalidArgument(message)) => {
            return Err(SkmError::SkillMd {
                path: source_path.to_path_buf(),
                message,
            });
        }
        Err(other) => return Err(other),
    };

    let frontmatter: SkillFrontmatter =
        serde_yml::from_str(&yaml_block).map_err(|e| SkmError::SkillMd {
            path: source_path.to_path_buf(),
            message: format!("invalid top YAML header ({e}); expected:\n{header}"),
        })?;

    if frontmatter.name.trim().is_empty() {
        return Err(SkmError::SkillMd {
            path: source_path.to_path_buf(),
            message: format!("top header 'name' cannot be empty; expected:\n{header}"),
        });
    }

    Ok(ParsedSkillMd { frontmatter, body })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentFrontmatter {
    pub name: String,
    pub description: String,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_subagent_tools",
        skip_serializing_if = "Option::is_none"
    )]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_yml::Value>,
}

fn deserialize_optional_subagent_tools<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawTools {
        String(String),
        List(Vec<String>),
    }

    let raw = Option::<RawTools>::deserialize(deserializer)?;
    Ok(raw.map(|tools| match tools {
        RawTools::String(s) => s
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect(),
        RawTools::List(items) => items
            .into_iter()
            .map(|item| item.trim().to_string())
            .filter(|item| !item.is_empty())
            .collect(),
    }))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedSubagent {
    pub frontmatter: SubagentFrontmatter,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct DiscoveredSubagent {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub rel_subpath: String,
    pub file_path: PathBuf,
    pub parsed: ParsedSubagent,
}

#[derive(Debug, Clone)]
pub struct SkippedSubagent {
    pub rel_path: String,
    pub path: PathBuf,
    pub reason: String,
}

fn example_subagent_header(source_path: &Path) -> String {
    let example_name = source_path
        .file_stem()
        .and_then(|n| n.to_str())
        .map(slugify_skill_name)
        .filter(|n| !n.is_empty() && crate::store::validate_skill_id(n).is_ok())
        .unwrap_or_else(|| "my-subagent".to_string());
    format!("  ---\n  name: {example_name}\n  description: What this subagent does\n  ---")
}

/// Parses YAML frontmatter + Markdown body from a subagent `.md` file.
pub fn parse_subagent_md(path: &Path) -> Result<ParsedSubagent> {
    let raw = std::fs::read_to_string(path)?;
    parse_subagent_md_str(&raw, path)
}

pub fn parse_subagent_md_str(raw: &str, source_path: &Path) -> Result<ParsedSubagent> {
    let header = example_subagent_header(source_path);
    let (yaml_block, body) = match split_markdown_frontmatter(raw, &header) {
        Ok(parts) => parts,
        Err(SkmError::InvalidArgument(message)) => {
            return Err(SkmError::SubagentMd {
                path: source_path.to_path_buf(),
                message,
            });
        }
        Err(other) => return Err(other),
    };

    let frontmatter: SubagentFrontmatter =
        serde_yml::from_str(&yaml_block).map_err(|e| SkmError::SubagentMd {
            path: source_path.to_path_buf(),
            message: format!("invalid top YAML header ({e}); expected:\n{header}"),
        })?;

    if frontmatter.name.trim().is_empty() {
        return Err(SkmError::SubagentMd {
            path: source_path.to_path_buf(),
            message: format!("top header 'name' cannot be empty; expected:\n{header}"),
        });
    }
    if frontmatter.description.trim().is_empty() {
        return Err(SkmError::SubagentMd {
            path: source_path.to_path_buf(),
            message: format!("top header 'description' cannot be empty; expected:\n{header}"),
        });
    }
    if body.trim().is_empty() {
        return Err(SkmError::SubagentMd {
            path: source_path.to_path_buf(),
            message: format!("subagent body cannot be empty; expected:\n{header}"),
        });
    }

    Ok(ParsedSubagent { frontmatter, body })
}

fn is_skipped_subagent_dir(name: &str) -> bool {
    SKIPPED_SCAN_DIRS.contains(&name) || name == ".github"
}

fn is_reserved_subagent_file_name(file_name: &str) -> bool {
    let upper = file_name.to_ascii_uppercase();
    if !upper.ends_with(".MD") {
        return true;
    }
    let stem = upper.strip_suffix(".MD").unwrap_or(&upper);
    stem.starts_with("CONTRIBUTING") || RESERVED_SUBAGENT_STEMS.contains(&stem)
}

fn subagent_id_from_path(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    slugify_skill_name(stem)
}

pub(crate) fn normalize_subagent_subdirs(
    subdirs: &[String],
    root: Option<&Path>,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for raw in subdirs {
        let clean = crate::store::validate_subpath(raw)?;
        let normalized = clean
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        if normalized.is_empty() || normalized == "." {
            continue;
        }
        if let Some(root) = root {
            let candidate = root.join(&normalized);
            if !candidate.is_dir() && !candidate.is_file() {
                return Err(SkmError::InvalidArgument(format!(
                    "--subdir '{raw}' was not found under {}",
                    root.display()
                )));
            }
        }
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

struct ParsedSubagentGitTree {
    tree_entries: Vec<(String, String)>,
    skill_dirs: HashSet<String>,
    tree_dirs: HashSet<String>,
    tree_files: HashSet<String>,
}

fn parse_subagent_git_tree(raw_tree: &str) -> ParsedSubagentGitTree {
    let mut tree_entries: Vec<(String, String)> = Vec::new();
    let mut skill_dirs: HashSet<String> = HashSet::new();
    let mut tree_dirs: HashSet<String> = HashSet::new();
    let mut tree_files: HashSet<String> = HashSet::new();
    for entry in raw_tree.split('\0') {
        if entry.is_empty() {
            continue;
        }
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        tree_files.insert(path.to_string());
        let path_parts: Vec<&str> = path.split('/').collect();
        for depth in 1..path_parts.len() {
            tree_dirs.insert(path_parts[..depth].join("/"));
        }
        let mut parts = meta.split(' ');
        let mode = parts.next().unwrap_or("");
        let _kind = parts.next();
        let oid = parts.next().unwrap_or("");
        if !matches!(mode, "100644" | "100755") {
            continue;
        }
        if path == "SKILL.md" {
            skill_dirs.insert(String::new());
            continue;
        }
        if let Some(dir) = path.strip_suffix("/SKILL.md") {
            skill_dirs.insert(dir.to_string());
            continue;
        }
        tree_entries.push((path.to_string(), oid.to_string()));
    }
    ParsedSubagentGitTree {
        tree_entries,
        skill_dirs,
        tree_dirs,
        tree_files,
    }
}

fn validate_subagent_git_subdirs_in_sets(
    tree: &ParsedSubagentGitTree,
    normalized_subdirs: &[String],
    canonical_url: &str,
) -> Result<()> {
    for dir in normalized_subdirs {
        if !tree.tree_dirs.contains(dir) && !tree.tree_files.contains(dir) {
            return Err(SkmError::InvalidArgument(format!(
                "--subdir '{dir}' was not found in repository {canonical_url}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn subagent_path_in_subdirs(rel: &str, subdirs: &[String]) -> bool {
    subdirs.is_empty()
        || subdirs.iter().any(|dir| {
            rel == dir
                || rel
                    .strip_prefix(dir)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

fn finalize_discovered_subagents(
    mut found: Vec<DiscoveredSubagent>,
) -> Result<Vec<DiscoveredSubagent>> {
    found.sort_by(|a, b| a.rel_subpath.cmp(&b.rel_subpath));
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for candidate in &found {
        if let Some(first) = seen.get(&candidate.id) {
            return Err(SkmError::InvalidArgument(format!(
                "duplicate subagent id '{}' found at '{}' and '{}'; narrow the source with --subdir <dir>",
                candidate.id, first, candidate.rel_subpath
            )));
        }
        seen.insert(candidate.id.clone(), candidate.rel_subpath.clone());
    }
    Ok(found)
}

/// Discovers valid subagent Markdown files under `root`, optionally limited to `subdirs`.
pub fn discover_subagents(root: &Path, subdirs: &[String]) -> Result<Vec<DiscoveredSubagent>> {
    let (found, _) = discover_subagents_with_skipped(root, subdirs)?;
    Ok(found)
}

/// Like [`discover_subagents`], also returning candidate files skipped due to invalid
/// frontmatter/body (used by verbose CLI output).
pub fn discover_subagents_with_skipped(
    root: &Path,
    subdirs: &[String],
) -> Result<(Vec<DiscoveredSubagent>, Vec<SkippedSubagent>)> {
    let normalized_subdirs = normalize_subagent_subdirs(subdirs, Some(root))?;
    let mut found = Vec::new();
    let mut skipped = Vec::new();
    if root.join("SKILL.md").is_file() {
        return Ok((found, skipped));
    }

    let walker = WalkDir::new(root).into_iter().filter_entry(|entry| {
        if entry.depth() > 0 && entry.file_type().is_dir() {
            let name = entry.file_name().to_string_lossy();
            if is_skipped_subagent_dir(&name) {
                return false;
            }
            if entry.path().join("SKILL.md").is_file() {
                return false;
            }
        }
        true
    });

    for entry in walker {
        let entry = entry.map_err(|e| SkmError::Other(e.into()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if is_reserved_subagent_file_name(&file_name) {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .unwrap_or(entry.path())
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        if rel.split('/').any(is_skipped_subagent_dir) {
            continue;
        }
        if !subagent_path_in_subdirs(&rel, &normalized_subdirs) {
            continue;
        }
        let id = subagent_id_from_path(entry.path());
        if let Err(err) = crate::store::validate_skill_id(&id) {
            skipped.push(SkippedSubagent {
                rel_path: rel.clone(),
                path: entry.path().to_path_buf(),
                reason: format!("invalid subagent id '{id}': {err}"),
            });
            continue;
        }
        match parse_subagent_md(entry.path()) {
            Ok(parsed) => found.push(DiscoveredSubagent {
                id,
                display_name: parsed.frontmatter.name.clone(),
                description: parsed.frontmatter.description.clone(),
                rel_subpath: rel,
                file_path: entry.path().to_path_buf(),
                parsed,
            }),
            Err(err) => skipped.push(SkippedSubagent {
                rel_path: rel,
                path: entry.path().to_path_buf(),
                reason: err.to_string(),
            }),
        }
    }
    skipped.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok((finalize_discovered_subagents(found)?, skipped))
}

/// Discovers subagent files directly from a Git commit using a single tree listing and
/// batched blob prefetch/read.
pub fn discover_subagents_git(
    git: &GitClient,
    canonical_url: &str,
    commit: &str,
    subdirs: &[String],
) -> Result<Vec<DiscoveredSubagent>> {
    let (found, _) = discover_subagents_git_with_skipped(git, canonical_url, commit, subdirs)?;
    Ok(found)
}

/// Like [`discover_subagents_git`], also returning candidate files skipped due to an
/// invalid ID or frontmatter/body (used by verbose CLI output).
pub fn discover_subagents_git_with_skipped(
    git: &GitClient,
    canonical_url: &str,
    commit: &str,
    subdirs: &[String],
) -> Result<(Vec<DiscoveredSubagent>, Vec<SkippedSubagent>)> {
    let normalized_subdirs = normalize_subagent_subdirs(subdirs, None)?;
    discover_subagents_git_core(git, canonical_url, commit, &normalized_subdirs, &[])
}

/// Like [`discover_subagents_git_with_skipped`], with a second filter list intersected with
/// the first (used when a Git URL subpath and `--subdir` filters are combined).
pub(crate) fn discover_subagents_git_scoped_with_skipped(
    git: &GitClient,
    canonical_url: &str,
    commit: &str,
    subdirs: &[String],
    extra_subdirs: &[String],
) -> Result<(Vec<DiscoveredSubagent>, Vec<SkippedSubagent>)> {
    let normalized_subdirs = normalize_subagent_subdirs(subdirs, None)?;
    let extra_filters = normalize_subagent_subdirs(extra_subdirs, None)?;
    discover_subagents_git_core(
        git,
        canonical_url,
        commit,
        &normalized_subdirs,
        &extra_filters,
    )
}

fn discover_subagents_git_core(
    git: &GitClient,
    canonical_url: &str,
    commit: &str,
    normalized_subdirs: &[String],
    extra_filters: &[String],
) -> Result<(Vec<DiscoveredSubagent>, Vec<SkippedSubagent>)> {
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
    let tree = parse_subagent_git_tree(&raw_tree);
    validate_subagent_git_subdirs_in_sets(&tree, normalized_subdirs, canonical_url)?;
    validate_subagent_git_subdirs_in_sets(&tree, extra_filters, canonical_url)?;
    if tree.skill_dirs.contains("") {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut subagent_paths = Vec::new();
    let mut blob_oids = Vec::new();
    for (path, oid) in tree.tree_entries {
        if path.split('/').any(is_skipped_subagent_dir) {
            continue;
        }
        let inside_skill = path.split('/').collect::<Vec<_>>()[..path.matches('/').count()]
            .iter()
            .scan(String::new(), |acc, part| {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(part);
                Some(acc.clone())
            })
            .any(|dir| tree.skill_dirs.contains(&dir));
        if inside_skill {
            continue;
        }
        let file_name = path.rsplit('/').next().unwrap_or(&path);
        if is_reserved_subagent_file_name(file_name) {
            continue;
        }
        if !subagent_path_in_subdirs(&path, normalized_subdirs)
            || !subagent_path_in_subdirs(&path, extra_filters)
        {
            continue;
        }
        subagent_paths.push(path);
        blob_oids.push(oid);
    }
    if subagent_paths.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    if git.is_promisor_repo(canonical_url) {
        blob_oids.sort();
        blob_oids.dedup();
        let _ = git.fetch_object_ids(canonical_url, &blob_oids);
    }
    let contents = git.read_files_at_commit(canonical_url, commit, &subagent_paths)?;
    let mut found = Vec::with_capacity(contents.len());
    let mut skipped = Vec::new();
    for (path, raw) in subagent_paths.iter().zip(contents) {
        let rel_path = Path::new(path);
        let id = subagent_id_from_path(rel_path);
        if let Err(err) = crate::store::validate_skill_id(&id) {
            skipped.push(SkippedSubagent {
                rel_path: path.clone(),
                path: PathBuf::from(path),
                reason: format!("invalid subagent id '{id}': {err}"),
            });
            continue;
        }
        let parsed = match parse_subagent_md_str(&raw, rel_path) {
            Ok(parsed) => parsed,
            Err(err) => {
                skipped.push(SkippedSubagent {
                    rel_path: path.clone(),
                    path: PathBuf::from(path),
                    reason: err.to_string(),
                });
                continue;
            }
        };
        found.push(DiscoveredSubagent {
            id,
            display_name: parsed.frontmatter.name.clone(),
            description: parsed.frontmatter.description.clone(),
            rel_subpath: path.clone(),
            file_path: PathBuf::from(path),
            parsed,
        });
    }
    skipped.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok((finalize_discovered_subagents(found)?, skipped))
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
    discover_skills_git_in_subpath(git, canonical_url, commit, None)
}

/// Like [`discover_skills_git`], scoped to an optional repository subpath before deduplication.
/// Returns an error if `subpath` does not exist anywhere in the commit tree.
pub fn discover_skills_git_in_subpath(
    git: &GitClient,
    canonical_url: &str,
    commit: &str,
    subpath: Option<&str>,
) -> Result<Vec<DiscoveredSkill>> {
    crate::git::validate_git_ref(commit)?;
    let scoped_subpath = subpath
        .map(str::trim)
        .map(|s| s.trim_start_matches("./").trim_matches('/'))
        .filter(|s| !s.is_empty() && *s != ".");
    let scoped_prefix = scoped_subpath.map(|sp| format!("{sp}/"));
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

    let mut subpath_exists = scoped_subpath.is_none();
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
        if let Some(sp) = scoped_subpath {
            let matches_scope = path == sp
                || scoped_prefix
                    .as_deref()
                    .is_some_and(|prefix| path.starts_with(prefix));
            if !matches_scope {
                continue;
            }
            subpath_exists = true;
        }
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
        if let Some(sp) = scoped_subpath {
            let dir_matches = rel_dir == sp
                || scoped_prefix
                    .as_deref()
                    .is_some_and(|prefix| rel_dir.starts_with(prefix));
            if !dir_matches {
                continue;
            }
        }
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

    if let Some(sp) = scoped_subpath
        && !subpath_exists
    {
        return Err(SkmError::InvalidArgument(format!(
            "subpath '{sp}' not found in repository {canonical_url}"
        )));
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

    #[test]
    fn parses_subagent_frontmatter_with_tools_string_and_list() {
        let tmp = TempDir::new().unwrap();
        let string_tools = tmp.path().join("growth.md");
        std::fs::write(
            &string_tools,
            "---\nname: Growth Hacker\ndescription: Data-driven growth strategist.\ntools: WebFetch, WebSearch, Read\ncolor: green\nmodel: sonnet\nemoji: rocket\n---\n# Growth Hacker\nBody\n---\nnot frontmatter\n",
        )
        .unwrap();
        let parsed = parse_subagent_md(&string_tools).unwrap();
        assert_eq!(parsed.frontmatter.name, "Growth Hacker");
        assert_eq!(
            parsed.frontmatter.description,
            "Data-driven growth strategist."
        );
        assert_eq!(
            parsed.frontmatter.tools.as_deref(),
            Some(
                &[
                    "WebFetch".to_string(),
                    "WebSearch".to_string(),
                    "Read".to_string()
                ][..]
            )
        );
        assert_eq!(parsed.frontmatter.color.as_deref(), Some("green"));
        assert_eq!(parsed.frontmatter.model.as_deref(), Some("sonnet"));
        assert!(parsed.frontmatter.extra.contains_key("emoji"));
        assert!(parsed.body.contains("# Growth Hacker"));
        assert!(parsed.body.contains("---\nnot frontmatter"));

        let list_tools = tmp.path().join("list.md");
        std::fs::write(
            &list_tools,
            "\u{feff}---\r\nname: Reviewer\r\ndescription: Reviews code\r\ntools:\r\n  - Read\r\n  - Grep\r\n---\r\n\r\n# Reviewer\r\n",
        )
        .unwrap();
        let parsed = parse_subagent_md(&list_tools).unwrap();
        assert_eq!(
            parsed.frontmatter.tools.as_deref(),
            Some(&["Read".to_string(), "Grep".to_string()][..])
        );
        assert_eq!(parsed.body, "# Reviewer\n");
        assert!(parsed.frontmatter.extra.is_empty());
    }

    #[test]
    fn parse_subagent_rejects_missing_fields_and_empty_body() {
        let tmp = TempDir::new().unwrap();
        let write = |name: &str, raw: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, raw).unwrap();
            path
        };

        let missing_desc = write("a.md", "---\nname: Demo\n---\n# Body\n");
        let err = parse_subagent_md(&missing_desc).unwrap_err().to_string();
        assert!(err.contains("description"), "{err}");

        let missing_name = write("b.md", "---\ndescription: Demo\n---\n# Body\n");
        let err = parse_subagent_md(&missing_name).unwrap_err().to_string();
        assert!(err.contains("name"), "{err}");

        let empty_body = write("c.md", "---\nname: Demo\ndescription: Demo\n---\n \n");
        let err = parse_subagent_md(&empty_body).unwrap_err().to_string();
        assert!(err.contains("body"), "{err}");

        let no_header = write("d.md", "# Just markdown\n");
        let err = parse_subagent_md(&no_header).unwrap_err().to_string();
        assert!(err.contains("header"), "{err}");
    }

    #[test]
    fn discover_subagents_follows_fixture_rules() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let write = |rel: &str, raw: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, raw).unwrap();
        };
        let valid = |name: &str, desc: &str| {
            format!("---\nname: {name}\ndescription: {desc}\n---\n# {name}\nBody for {name}\n")
        };

        write(
            "marketing/marketing-growth-hacker.md",
            &valid("Growth Hacker", "Growth"),
        );
        write(
            "engineering/engineering-backend-architect.md",
            &valid("Backend Architect", "Backend"),
        );
        write(
            "extra/with-tools.md",
            "---\nname: With Tools\ndescription: Tools\ntools:\n  - Read\n---\n# With Tools\n",
        );
        write(
            "integrations/claude-code/README.md",
            &valid("Readme", "skip"),
        );
        write(
            "integrations/foo/CONTRIBUTING.md",
            &valid("Contributing", "skip"),
        );
        write(
            "strategy/playbook.md",
            "# Strategy Playbook\nNo frontmatter.\n",
        );
        write("docs/AGENTS.md", &valid("Agents", "skip"));
        write("docs/CLAUDE.md", &valid("Claude", "skip"));
        write("docs/LICENSE.md", &valid("License", "skip"));
        write("docs/SECURITY.md", &valid("Security", "skip"));
        write("docs/CHANGELOG.md", &valid("Changelog", "skip"));
        write("node_modules/pkg/agent.md", &valid("Npm", "skip"));
        write(".github/agents/ci.md", &valid("CI", "skip"));
        write("skills/banner-design/SKILL.md", &valid("Banner", "skill"));
        write(
            "skills/banner-design/references/guide.md",
            &valid("Guide", "inside skill folder"),
        );

        let found = discover_subagents(root, &[]).unwrap();
        let ids: Vec<&str> = found.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "engineering-backend-architect",
                "with-tools",
                "marketing-growth-hacker"
            ]
        );
        assert_eq!(
            found
                .iter()
                .find(|s| s.id == "marketing-growth-hacker")
                .unwrap()
                .rel_subpath,
            "marketing/marketing-growth-hacker.md"
        );
        assert_eq!(
            found
                .iter()
                .find(|s| s.id == "marketing-growth-hacker")
                .unwrap()
                .display_name,
            "Growth Hacker"
        );

        let (found, skipped) = discover_subagents_with_skipped(root, &[]).unwrap();
        assert_eq!(found.len(), 3);
        let skipped_paths: Vec<String> = skipped.iter().map(|s| s.rel_path.clone()).collect();
        assert!(skipped_paths.contains(&"strategy/playbook.md".to_string()));
        let strategy = skipped
            .iter()
            .find(|s| s.rel_path == "strategy/playbook.md")
            .unwrap();
        assert!(!strategy.reason.is_empty());
    }

    #[test]
    fn discover_subagents_duplicate_ids_error_and_subdir_filters() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        for rel in ["marketing/foo.md", "sales/foo.md", "marketing/bar.md"] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                path,
                "---\nname: Foo\ndescription: Foo agent\n---\n# Foo\nBody\n",
            )
            .unwrap();
        }

        let err = discover_subagents(root, &[]).unwrap_err().to_string();
        assert!(err.contains("marketing/foo.md"), "{err}");
        assert!(err.contains("sales/foo.md"), "{err}");
        assert!(err.contains("--subdir"), "{err}");

        let found = discover_subagents(root, &["marketing".to_string()]).unwrap();
        let ids: Vec<&str> = found.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["bar", "foo"]);
        assert_eq!(found[1].rel_subpath, "marketing/foo.md");
        let single_file = discover_subagents(root, &["marketing/foo.md".to_string()]).unwrap();
        assert_eq!(
            single_file
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["foo"]
        );
        assert!(discover_subagents(root, &["../escape".to_string()]).is_err());
    }
}
