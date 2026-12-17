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
    #[serde(default)]
    pub instant_apply: bool,
    #[serde(default)]
    pub show_hidden_agents: bool,
    #[serde(default = "default_true")]
    pub preview_pane: bool,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            instant_apply: false,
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

/// Atomically writes bytes to `path` via a temp file in the same parent directory.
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
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".{file_name}.skm-tmp-{pid}-{nanos}"));
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Expands `~`, `$VAR`, `${VAR}`, and `%VAR%` consistently across OSes.
pub fn expand_path(raw: &str) -> PathBuf {
    let mut s = raw.to_string();

    // Expand %VAR% (Windows style)
    while let Some(start) = s.find('%') {
        let rest = &s[start + 1..];
        if let Some(end_rel) = rest.find('%') {
            let var_name = &rest[..end_rel];
            if !var_name.is_empty() && var_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && let Ok(val) = std::env::var(var_name) {
                    s.replace_range(start..start + 1 + end_rel + 1, &val);
                    continue;
                }
        }
        break;
    }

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
}
