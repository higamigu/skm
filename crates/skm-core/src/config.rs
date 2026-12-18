use crate::error::{Result, SkmError};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Result<Self> {
        let proj = ProjectDirs::from("", "", "skm")
            .ok_or_else(|| SkmError::Other(anyhow::anyhow!("could not resolve OS home directories")))?;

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
}

fn default_config_dir(proj: &ProjectDirs) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("skm");
            }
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
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            instant_apply: true,
            show_hidden_agents: false,
            preview_pane: true,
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
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            tui: TuiConfig::default(),
            deploy: DeployConfig::default(),
            registries: RegistriesConfig::default(),
            agents: AgentsConfigSection::default(),
        }
    }
}

impl GlobalConfig {
    pub fn load(paths: &AppPaths) -> Result<Self> {
        let path = paths.config_file();
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&path)?;
        toml::from_str(&raw).map_err(|e| SkmError::Manifest {
            path,
            message: e.to_string(),
        })
    }

    pub fn save(&self, paths: &AppPaths) -> Result<()> {
        let path = paths.config_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let serialized = toml::to_string_pretty(self)
            .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to serialize config.toml: {e}")))?;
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
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let parent = path
        .parent()
        .ok_or_else(|| SkmError::InvalidArgument(format!("path has no parent: {}", path.display())))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let prefix = format!(".{file_name}.skm-tmp-");
    let mut tmp = tempfile::Builder::new()
        .prefix(&prefix)
        .tempfile_in(parent)?;
    {
        use std::io::Write;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
    }
    tmp.persist(path).map_err(|e| SkmError::Io(e.error))?;
    Ok(())
}

/// Expands `~`, `$VAR`, `${VAR}`, and `%VAR%` consistently across OSes.
pub fn expand_path(raw: &str) -> PathBuf {
    // Expand %VAR% (Windows style) with single-pass cursor scan
    let mut s = expand_windows_env_vars(raw);

    // Expand ${VAR} and $VAR
    s = expand_unix_env_vars(&s);

    // Expand leading ~
    if (s == "~" || s.starts_with("~/") || s.starts_with("~\\"))
        && let Some(home) = home_dir() {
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
        && !h.is_empty() {
            return Some(PathBuf::from(h));
        }
    if let Ok(h) = std::env::var("USERPROFILE")
        && !h.is_empty() {
            return Some(PathBuf::from(h));
        }
    directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf())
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
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut cur = start.to_path_buf();
    loop {
        if cur.join(".git").exists() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
