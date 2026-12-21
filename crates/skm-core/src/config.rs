use crate::error::{Result, SkmError};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Result<Self> {
        let proj = ProjectDirs::from("", "", "skm").ok_or_else(|| {
            SkmError::Other(anyhow::anyhow!("could not resolve OS home directories"))
        })?;

        let config_dir = if let Ok(v) = std::env::var("SKM_CONFIG_DIR") {
            if !v.trim().is_empty() {
                PathBuf::from(v)
            } else {
                default_config_dir(&proj)
            }
        } else {
            default_config_dir(&proj)
        };

        let data_dir = std::env::var("SKM_DATA_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| proj.data_local_dir().to_path_buf());

        let cache_dir = std::env::var("SKM_CACHE_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| proj.cache_dir().to_path_buf());

        Ok(Self {
            config_dir,
            data_dir,
            cache_dir,
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn global_manifest_file(&self) -> PathBuf {
        self.config_dir.join("skm.toml")
    }

    pub fn global_local_manifest_file(&self) -> PathBuf {
        self.config_dir.join("skm.local.toml")
    }

    pub fn global_lock_file(&self) -> PathBuf {
        self.config_dir.join("skm.lock")
    }

    pub fn global_local_lock_file(&self) -> PathBuf {
        self.config_dir.join("skm.local.lock")
    }

    pub fn user_agents_dir(&self) -> PathBuf {
        self.config_dir.join("agents")
    }

    pub fn user_recipes_dir(&self) -> PathBuf {
        self.config_dir.join("recipes")
    }

    pub fn store_blobs_dir(&self) -> PathBuf {
        self.data_dir.join("store").join("blobs")
    }

    pub fn ledger_file(&self) -> PathBuf {
        self.data_dir.join("state.json")
    }

    pub fn ledger_lock_file(&self) -> PathBuf {
        self.data_dir.join("state.lock")
    }

    pub fn git_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("git")
    }

    pub fn registry_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("registries")
    }

    pub fn subagent_render_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("subagent-renders")
    }
}

fn default_config_dir(proj: &ProjectDirs) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("skm");
        }
    }
    proj.config_dir().to_path_buf()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeployStrategy {
    #[default]
    Auto,
    Symlink,
    Junction,
    Copy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LinkMode {
    #[default]
    Isolated,
    SharedRoot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TuiConfig {
    #[serde(default = "default_true")]
    pub instant_apply: bool,
    #[serde(default)]
    pub show_hidden_agents: bool,
    #[serde(default = "default_true")]
    pub preview_pane: bool,
    /// Replace status glyphs with ASCII fallbacks and use ASCII legends.
    #[serde(default)]
    pub ascii_glyphs: bool,
    /// Render without foreground/background colors, using text modifiers for emphasis.
    #[serde(default)]
    pub monochrome: bool,
    /// Enable terminal mouse capture (disable to keep native terminal text selection).
    #[serde(default = "default_true")]
    pub mouse: bool,
    /// Check for upstream skill/preset updates automatically on launch and periodically.
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            instant_apply: true,
            show_hidden_agents: false,
            preview_pane: true,
            ascii_glyphs: false,
            monochrome: false,
            mouse: true,
            auto_check_updates: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DeployConfig {
    #[serde(default)]
    pub default_strategy: DeployStrategy,
    #[serde(default)]
    pub link_mode: LinkMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistrySourceConfig {
    pub id: String,
    pub provider: String,
    pub url: String,
    #[serde(rename = "ref", default)]
    pub ref_name: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistriesConfig {
    #[serde(default = "default_true")]
    pub enable_public: bool,
    #[serde(default = "default_registry_sources")]
    pub sources: Vec<RegistrySourceConfig>,
}

impl Default for RegistriesConfig {
    fn default() -> Self {
        Self {
            enable_public: true,
            sources: default_registry_sources(),
        }
    }
}

fn default_registry_sources() -> Vec<RegistrySourceConfig> {
    vec![RegistrySourceConfig {
        id: "community".to_string(),
        provider: "skills_sh".to_string(),
        url: "https://skills.sh".to_string(),
        ref_name: None,
        enabled: true,
    }]
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentOverridesConfig {
    #[serde(default)]
    pub pinned: Vec<String>,
    #[serde(default)]
    pub ignored: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentsConfigSection {
    #[serde(default)]
    pub overrides: AgentOverridesConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpdatesConfig {
    /// Map of Git host to compare-link style. Values can be `github`, `gitlab`, or a URL
    /// template using `{host}`, `{repo}`, `{old}`, and `{new}` placeholders.
    #[serde(default)]
    pub compare_urls: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub tui: TuiConfig,
    #[serde(default)]
    pub deploy: DeployConfig,
    #[serde(default)]
    pub registries: RegistriesConfig,
    #[serde(default)]
    pub agents: AgentsConfigSection,
    #[serde(default)]
    pub updates: UpdatesConfig,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            tui: TuiConfig::default(),
            deploy: DeployConfig::default(),
            registries: RegistriesConfig::default(),
            agents: AgentsConfigSection::default(),
            updates: UpdatesConfig::default(),
        }
    }
}

pub const CANONICAL_REGISTRY_PROVIDERS: &[&str] = &["skills_sh", "static", "static_git"];
pub const ACCEPTED_REGISTRY_PROVIDERS: &[&str] = &[
    "skills_sh",
    "community",
    "community_index",
    "static",
    "static_git",
    "git",
    "git_catalog",
];

/// Computes Levenshtein edit distance between two ASCII/UTF-8 strings (case-insensitive).
fn levenshtein_ci(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.to_ascii_lowercase().chars().collect();
    let b: Vec<char> = b.to_ascii_lowercase().chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Returns the closest candidate to `input` when within a reasonable typo distance.
pub fn suggest_closest<'a>(input: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let max_dist = (trimmed.chars().count() / 2).clamp(1, 3);
    candidates
        .iter()
        .copied()
        .filter_map(|cand| {
            if cand == trimmed {
                return None;
            }
            // IDs match case-sensitively, so a case-only difference (distance 0) is still a typo worth suggesting.
            let d = levenshtein_ci(trimmed, cand);
            (d <= max_dist).then_some((d, cand))
        })
        .min_by_key(|(d, cand)| (*d, *cand))
        .map(|(_, cand)| cand)
}

/// Validates a registry source's `provider` field, returning an actionable error on typos.
pub fn validate_registry_provider(
    provider: &str,
    source_id: &str,
    config_path: Option<&Path>,
) -> Result<()> {
    let normalized = provider.trim().to_ascii_lowercase();
    if ACCEPTED_REGISTRY_PROVIDERS.contains(&normalized.as_str()) {
        return Ok(());
    }
    let valid = CANONICAL_REGISTRY_PROVIDERS.join(", ");
    let hint = suggest_closest(provider, ACCEPTED_REGISTRY_PROVIDERS)
        .map(|s| format!(" (did you mean '{s}'?)"))
        .unwrap_or_default();
    let location = config_path
        .map(|p| format!(" in {}", p.display()))
        .unwrap_or_default();
    Err(SkmError::InvalidArgument(format!(
        "unknown registry provider '{provider}' for source '{source_id}'{location} (registries.sources[].provider); valid providers: {valid}{hint}"
    )))
}

impl GlobalConfig {
    pub fn load(paths: &AppPaths) -> Result<Self> {
        let path = paths.config_file();
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&path)?;
        let cfg: Self = toml::from_str(&raw).map_err(|e| SkmError::Manifest {
            path: path.clone(),
            message: e.to_string(),
        })?;
        for source in &cfg.registries.sources {
            validate_registry_provider(&source.provider, &source.id, Some(&path))?;
        }
        Ok(cfg)
    }

    pub fn save(&self, paths: &AppPaths) -> Result<()> {
        let path = paths.config_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let serialized = toml::to_string_pretty(self).map_err(|e| {
            SkmError::Other(anyhow::anyhow!("failed to serialize config.toml: {e}"))
        })?;
        atomic_write(&path, serialized.as_bytes())
    }
}

fn default_true() -> bool {
    true
}

fn default_schema_version() -> u32 {
    1
}

/// Atomically writes bytes to `path` via a unique temp file in the same parent directory.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write_with_mode(path, bytes, None)
}

fn atomic_write_with_mode(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let parent = path.parent().ok_or_else(|| {
        SkmError::InvalidArgument(format!("path has no parent: {}", path.display()))
    })?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let prefix = format!(".{file_name}.skm-tmp-");
    let mut tmp = tempfile::Builder::new()
        .prefix(&prefix)
        .tempfile_in(parent)?;
    {
        use std::io::Write;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
    }
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    tmp.persist(path).map_err(|e| SkmError::Io(e.error))?;
    Ok(())
}

fn resolve_symlink_target(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        let is_symlink = std::fs::symlink_metadata(&current)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if !is_symlink {
            return current;
        }
        match std::fs::read_link(&current) {
            Ok(target) => {
                current = if target.is_absolute() {
                    target
                } else {
                    current
                        .parent()
                        .map(|parent| parent.join(&target))
                        .unwrap_or(target)
                };
            }
            Err(_) => return current,
        }
    }
    current
}

/// Writes `bytes` atomically, following symlinks to their target and preserving existing Unix
/// file permissions so config rewrites never replace a symlink or reset its mode.
pub fn atomic_write_preserving_metadata(path: &Path, bytes: &[u8]) -> Result<()> {
    let write_target = resolve_symlink_target(path);
    #[cfg(unix)]
    let existing_mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&write_target)
            .ok()
            .map(|m| m.permissions().mode())
    };
    #[cfg(not(unix))]
    let existing_mode: Option<u32> = None;
    atomic_write_with_mode(&write_target, bytes, existing_mode)
}

/// Expands `~`, `$VAR`, `${VAR}`, and `%VAR%` consistently across OSes.
pub fn expand_path(raw: &str) -> PathBuf {
    // Expand %VAR% (Windows style) with single-pass cursor scan
    let mut s = expand_windows_env_vars(raw);

    // Expand ${VAR} and $VAR
    s = expand_unix_env_vars(&s);

    // Expand leading ~
    if (s == "~" || s.starts_with("~/") || s.starts_with("~\\"))
        && let Some(home) = home_dir()
    {
        let suffix = if s.len() > 2 { &s[2..] } else { "" };
        return if suffix.is_empty() {
            home
        } else {
            home.join(suffix)
        };
    }

    PathBuf::from(s)
}

fn expand_windows_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(end_rel) = input[i + 1..].find('%')
        {
            let var_name = &input[i + 1..i + 1 + end_rel];
            if !var_name.is_empty()
                && var_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                && let Ok(val) = std::env::var(var_name)
            {
                out.push_str(&val);
                i += 1 + end_rel + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn expand_unix_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() {
            if chars[i + 1] == '{' {
                if let Some(end) = chars[i + 2..].iter().position(|&c| c == '}') {
                    let var: String = chars[i + 2..i + 2 + end].iter().collect();
                    if let Ok(val) = std::env::var(&var) {
                        out.push_str(&val);
                        i = i + 2 + end + 1;
                        continue;
                    }
                }
            } else if chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_' {
                let mut j = i + 1;
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                let var: String = chars[i + 1..j].iter().collect();
                if let Ok(val) = std::env::var(&var) {
                    out.push_str(&val);
                    i = j;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn home_dir() -> Option<PathBuf> {
    if let Ok(h) = std::env::var("HOME")
        && !h.is_empty()
    {
        return Some(PathBuf::from(h));
    }
    if let Ok(h) = std::env::var("USERPROFILE")
        && !h.is_empty()
    {
        return Some(PathBuf::from(h));
    }
    directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf())
}

/// Normalizes `.` and `..` components lexically without accessing the filesystem.
pub fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

/// Normalizes `path` like [`normalize_lexical_path`], except that a `..` which would
/// cancel a symlink (or a component below one) is resolved the way the filesystem
/// resolves it.
///
/// The OS follows `link/..` to the parent of the link's *target*, not the directory
/// holding the link, so lexically cancelling it would name a different directory.
/// When any `..` is preceded by a symlink, the prefix up to the last `..` is
/// canonicalized and the trailing components are appended unchanged, so a symlink
/// after the last `..` keeps the path the user wrote.
pub fn normalize_path_following_parent_symlinks(path: &Path) -> PathBuf {
    use std::path::Component;
    let comps: Vec<Component<'_>> = path.components().collect();
    let Some(last_parent) = comps
        .iter()
        .rposition(|c| matches!(c, Component::ParentDir))
    else {
        return normalize_lexical_path(path);
    };
    let head: PathBuf = comps[..=last_parent].iter().collect();
    if !has_symlink_before_parent_dir(&head) {
        return normalize_lexical_path(path);
    }
    match head.canonicalize() {
        Ok(canon_head) => {
            let tail: PathBuf = comps[last_parent + 1..].iter().collect();
            normalize_lexical_path(&canon_head.join(tail))
        }
        Err(_) => normalize_lexical_path(path),
    }
}

fn has_symlink_before_parent_dir(head: &Path) -> bool {
    use std::path::Component;
    let mut acc = PathBuf::new();
    let mut saw_symlink = false;
    for comp in head.components() {
        acc.push(comp.as_os_str());
        match comp {
            Component::ParentDir if saw_symlink => return true,
            Component::Normal(_)
                if std::fs::symlink_metadata(&acc).is_ok_and(|m| m.file_type().is_symlink()) =>
            {
                saw_symlink = true;
            }
            _ => {}
        }
    }
    false
}

/// Returns `path` relative to `workspace_root` when `path` lies inside the workspace.
///
/// Prefers lexical normalization (resolving `.` and `..` without following symlinks)
/// so symlinks inside the workspace retain the path the user provided. A `..` that
/// follows a symlink is resolved through the filesystem instead (see
/// [`normalize_path_following_parent_symlinks`]). Falls back to matching a
/// canonicalized ancestor of `path` against the canonicalized workspace root (for
/// example when the workspace itself is reached via a symlink such as macOS
/// `/tmp` -> `/private/tmp`), still without following symlinks inside the workspace.
pub fn strip_workspace_prefix(workspace_root: &Path, path: &Path) -> Option<PathBuf> {
    let norm_ws = normalize_lexical_path(workspace_root);
    let norm_path = normalize_path_following_parent_symlinks(path);
    if let Ok(rel) = norm_path.strip_prefix(&norm_ws) {
        return Some(rel.to_path_buf());
    }

    let canon_ws = workspace_root.canonicalize().ok()?;
    let mut ancestors: Vec<&Path> = norm_path.ancestors().collect();
    ancestors.reverse();
    for ancestor in ancestors {
        if let Ok(canon_anc) = ancestor.canonicalize()
            && canon_anc == canon_ws
            && let Ok(rel) = norm_path.strip_prefix(ancestor)
        {
            return Some(rel.to_path_buf());
        }
    }
    None
}

/// Walks upward from `start` looking for a directory containing `skm.toml`.
pub fn find_workspace_root(start: &Path) -> Option<PathBuf> {
    let mut cur = start.to_path_buf();
    loop {
        if cur.join("skm.toml").is_file() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// Walks upward from `start` looking for a `.git` file or directory.
///
/// Respects `GIT_CEILING_DIRECTORIES` the same way `git` does: searching stops
/// before inspecting any ancestor directory listed in `GIT_CEILING_DIRECTORIES`.
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let ceilings = std::env::var_os("GIT_CEILING_DIRECTORIES")
        .map(|raw| parse_git_ceiling_directories(&raw))
        .unwrap_or_default();
    find_git_root_with_ceilings(start, &ceilings)
}

fn parse_git_ceiling_directories(raw: &std::ffi::OsStr) -> Vec<PathBuf> {
    std::env::split_paths(raw)
        .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
        .collect()
}

fn find_git_root_with_ceilings(start: &Path, ceilings: &[PathBuf]) -> Option<PathBuf> {
    let resolved_ceilings: Vec<(PathBuf, Option<PathBuf>)> = ceilings
        .iter()
        .map(|p| (p.clone(), std::fs::canonicalize(p).ok()))
        .collect();

    let mut cur = start.to_path_buf();
    loop {
        if cur.join(".git").exists() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
        if matches_git_ceiling(&cur, &resolved_ceilings) {
            return None;
        }
    }
}

fn matches_git_ceiling(dir: &Path, ceilings: &[(PathBuf, Option<PathBuf>)]) -> bool {
    if ceilings.is_empty() {
        return false;
    }
    let dir_canon = std::fs::canonicalize(dir).ok();
    ceilings.iter().any(|(raw, canon)| {
        dir == raw
            || dir_canon
                .as_deref()
                .zip(canon.as_deref())
                .is_some_and(|(a, b)| a == b)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_config_loads_compare_url_host_map() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_file(),
            r#"
schema_version = 1

[updates.compare_urls]
"github.enterprise.test" = "github"
"gitlab.internal.test" = "gitlab"
"code.internal.test" = "https://code.internal.test/{repo}/compare/{old}...{new}"
"#,
        )
        .unwrap();
        let config = GlobalConfig::load(&paths).unwrap();
        assert_eq!(
            config
                .updates
                .compare_urls
                .get("github.enterprise.test")
                .map(String::as_str),
            Some("github")
        );
        assert_eq!(
            config
                .updates
                .compare_urls
                .get("code.internal.test")
                .map(String::as_str),
            Some("https://code.internal.test/{repo}/compare/{old}...{new}")
        );
    }

    #[test]
    fn expand_path_handles_tilde_and_env() {
        let p = expand_path("~/skills/test");
        assert!(p.ends_with("skills/test"));
        assert!(!p.to_string_lossy().starts_with('~'));
    }

    #[test]
    fn expand_windows_env_vars_handles_unmatched_percent_and_no_infinite_loop() {
        // Unset or literal % should not prevent later %VAR% from expanding
        let out = expand_windows_env_vars("100%/%SKM_DEFINITELY_UNSET_VAR%/tail");
        assert_eq!(out, "100%/%SKM_DEFINITELY_UNSET_VAR%/tail");

        // Expanding PATH (always set) after an unmatched % works in a single pass
        let with_path = expand_windows_env_vars("prefix/%SKM_UNSET%/%PATH%/suffix");
        assert!(with_path.starts_with("prefix/%SKM_UNSET%/"));
        assert!(with_path.ends_with("/suffix"));
        assert!(!with_path.contains("%PATH%"));
    }

    #[test]
    fn suggest_closest_matches_typos_and_ignores_unrelated() {
        let agents = ["agy", "claude", "codex", "cursor", "opencode", "pi"];
        assert_eq!(suggest_closest("claud", &agents), Some("claude"));
        assert_eq!(suggest_closest("opnecode", &agents), Some("opencode"));
        assert_eq!(suggest_closest("bogus-agent", &agents), None);
        assert_eq!(suggest_closest("Claude", &agents), Some("claude"));
        assert_eq!(suggest_closest("claude", &agents), None);
        assert_eq!(
            suggest_closest("static_gti", ACCEPTED_REGISTRY_PROVIDERS),
            Some("static_git")
        );
    }

    #[test]
    fn global_config_load_rejects_unknown_registry_provider_with_suggestion() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(
            paths.config_file(),
            r#"
schema_version = 1

[[registries.sources]]
id = "company"
provider = "static_gti"
url = "https://example.com/catalog.json"
enabled = true
"#,
        )
        .unwrap();

        let err = GlobalConfig::load(&paths).unwrap_err();
        assert_eq!(err.exit_code(), 3);
        let msg = err.to_string();
        assert!(msg.contains("static_gti"), "{msg}");
        assert!(msg.contains("config.toml"), "{msg}");
        assert!(msg.contains("registries.sources[].provider"), "{msg}");
        assert!(msg.contains("skills_sh, static, static_git"), "{msg}");
        assert!(msg.contains("did you mean 'static_git'"), "{msg}");
    }

    #[test]
    fn find_git_root_respects_ceiling_directories() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let sub = repo.join("sub");
        let deep = sub.join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();

        // Without ceilings, walks up to repo
        assert_eq!(find_git_root_with_ceilings(&deep, &[]), Some(repo.clone()));

        // Ceiling at an ancestor stops search before inspecting the ceiling
        assert_eq!(
            find_git_root_with_ceilings(&deep, std::slice::from_ref(&sub)),
            None
        );
        assert_eq!(
            find_git_root_with_ceilings(&sub, std::slice::from_ref(&repo)),
            None
        );

        // Matching git(1): ceiling only applies to parent directories, not start itself
        assert_eq!(
            find_git_root_with_ceilings(&sub, std::slice::from_ref(&sub)),
            Some(repo.clone())
        );
        assert_eq!(
            find_git_root_with_ceilings(&repo, std::slice::from_ref(&repo)),
            Some(repo.clone())
        );

        // Nested repo inside start is still found even if an ancestor is a ceiling
        std::fs::create_dir(sub.join(".git")).unwrap();
        assert_eq!(
            find_git_root_with_ceilings(&sub, std::slice::from_ref(&repo)),
            Some(sub.clone())
        );

        // Parser ignores empty and relative entries
        let joined =
            std::env::join_paths([Path::new(""), Path::new("relative/dir"), &repo]).unwrap();
        assert_eq!(parse_git_ceiling_directories(&joined), vec![repo]);
    }

    #[cfg(unix)]
    #[test]
    fn strip_workspace_prefix_preserves_in_project_symlinks_and_handles_symlinked_root() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real_ws = tmp.path().join("real-proj");
        let vendor = real_ws.join("vendor/foo");
        let outside = tmp.path().join("outside/shared");
        std::fs::create_dir_all(&vendor).unwrap();
        std::fs::create_dir_all(real_ws.join("skills")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let link_in = real_ws.join("skills/foo");
        let link_out = real_ws.join("skills/shared");
        std::os::unix::fs::symlink(&vendor, &link_in).unwrap();
        std::os::unix::fs::symlink(&outside, &link_out).unwrap();

        // In-project symlink pointing inside stays at its symlink path
        assert_eq!(
            strip_workspace_prefix(&real_ws, &link_in),
            Some(PathBuf::from("skills/foo"))
        );
        // In-project symlink pointing outside stays at its symlink path
        assert_eq!(
            strip_workspace_prefix(&real_ws, &link_out),
            Some(PathBuf::from("skills/shared"))
        );
        // Lexical `..` escaping workspace is outside
        assert_eq!(
            strip_workspace_prefix(&real_ws, &real_ws.join("skills/../../outside/shared")),
            None
        );

        // Workspace reached through a symlink (like macOS /tmp -> /private/tmp)
        let ws_alias = tmp.path().join("proj-alias");
        std::os::unix::fs::symlink(&real_ws, &ws_alias).unwrap();
        assert_eq!(
            strip_workspace_prefix(&real_ws, &ws_alias.join("skills/shared")),
            Some(PathBuf::from("skills/shared"))
        );
        assert_eq!(
            strip_workspace_prefix(&ws_alias, &real_ws.join("skills/foo")),
            Some(PathBuf::from("skills/foo"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn strip_workspace_prefix_resolves_parent_dir_after_symlink_physically() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        let pack = tmp.path().join("outside/pack");
        let other_outside = tmp.path().join("outside/other");
        std::fs::create_dir_all(ws.join("skills/other")).unwrap();
        std::fs::create_dir_all(ws.join("vendor/foo")).unwrap();
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::create_dir_all(&other_outside).unwrap();
        std::os::unix::fs::symlink(&pack, ws.join("skills/link")).unwrap();
        std::os::unix::fs::symlink(ws.join("vendor/foo"), ws.join("skills/foo")).unwrap();

        // `link/..` is the target's parent (outside/), not `skills/`
        assert_eq!(
            strip_workspace_prefix(&ws, &ws.join("skills/link/../other")),
            None
        );
        // `..` before the symlink stays lexical; a symlink after the last `..` is kept
        assert_eq!(
            strip_workspace_prefix(&ws, &ws.join("skills/other/../foo")),
            Some(PathBuf::from("skills/foo"))
        );
        // `..` after a symlink that points inside the workspace resolves to the real dir
        assert_eq!(
            strip_workspace_prefix(&ws, &ws.join("skills/foo/..")),
            Some(PathBuf::from("vendor"))
        );
    }
}
