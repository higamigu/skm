use crate::error::{Result, SkmError};
use serde::{Deserialize, Serialize};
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
    pub rel_subpath: String,
    pub body: String,
}

/// Parses YAML frontmatter + Markdown body from a `SKILL.md` file.
pub fn parse_skill_md(path: &Path) -> Result<ParsedSkillMd> {
    let raw = std::fs::read_to_string(path)?;
    parse_skill_md_str(&raw, path)
}

pub fn parse_skill_md_str(raw: &str, source_path: &Path) -> Result<ParsedSkillMd> {
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim_start_matches('\u{feff}');
    if !trimmed.starts_with("---\n") && trimmed != "---" {
        return Err(SkmError::Manifest {
            path: source_path.to_path_buf(),
            message: "SKILL.md missing opening YAML frontmatter delimiter '---'".into(),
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
        .ok_or_else(|| SkmError::Manifest {
            path: source_path.to_path_buf(),
            message: "SKILL.md missing closing YAML frontmatter delimiter '---'".into(),
        })?;

    let yaml_block = &after_open[..close_idx];
    let body_start = (close_idx + 5).min(after_open.len());
    let body = after_open[body_start..].trim_start_matches('\n').to_string();

    let frontmatter: SkillFrontmatter =
        serde_yml::from_str(yaml_block).map_err(|e| SkmError::Manifest {
            path: source_path.to_path_buf(),
            message: format!("invalid SKILL.md YAML frontmatter: {e}"),
        })?;

    if frontmatter.name.trim().is_empty() {
        return Err(SkmError::Manifest {
            path: source_path.to_path_buf(),
            message: "SKILL.md frontmatter 'name' cannot be empty".into(),
        });
    }

    Ok(ParsedSkillMd { frontmatter, body })
}

/// Walks `root` looking for leaf directories containing valid `SKILL.md` files.
pub fn discover_skills(root: &Path) -> Result<Vec<DiscoveredSkill>> {
    let mut found = Vec::new();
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
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.file_name() != "SKILL.md" {
            continue;
        }
        let skill_md_path = entry.path();
        let leaf_dir = skill_md_path
            .parent()
            .unwrap_or(root)
            .to_path_buf();

        let parsed = parse_skill_md(skill_md_path)?;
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
        let rel_subpath = if rel.is_empty() {
            ".".to_string()
        } else {
            rel
        };

        found.push(DiscoveredSkill {
            name: parsed.frontmatter.name,
            description: parsed.frontmatter.description,
            leaf_dir,
            rel_subpath,
            body: parsed.body,
        });
    }

    found.sort_by(|a, b| a.name.cmp(&b.name).then(a.rel_subpath.cmp(&b.rel_subpath)));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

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
        std::fs::write(
            s2.join("SKILL.md"),
            "---\nname: beta-skill\n---\n# Beta\n",
        )
        .unwrap();
        std::fs::write(
            ignored.join("SKILL.md"),
            "---\nname: should-skip\n---\n",
        )
        .unwrap();

        let discovered = discover_skills(tmp.path()).unwrap();
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].name, "alpha-skill");
        assert_eq!(discovered[0].rel_subpath, "skills/alpha");
        assert_eq!(discovered[1].name, "beta-skill");
        assert_eq!(discovered[1].rel_subpath, "skills/beta");
    }
}
