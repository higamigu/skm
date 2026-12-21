use crate::config::{
    AppPaths, GlobalConfig, RegistriesConfig, RegistrySourceConfig, atomic_write, expand_path,
};
use crate::error::{Result, SkmError};
use crate::git::{GitClient, configured_github_hosts};
use async_trait::async_trait;
use chrono::Utc;
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_COMMUNITY_CACHE_TTL_SECS: i64 = 3600;

/// Artifact kind advertised by a registry catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RegistryEntryKind {
    #[default]
    Skill,
    Subagent,
}

impl RegistryEntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RegistryEntryKind::Skill => "skill",
            RegistryEntryKind::Subagent => "subagent",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryEntry {
    /// Entry kind. Existing catalogs without `kind` are skills.
    #[serde(default)]
    pub kind: RegistryEntryKind,
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installs: Option<u64>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub source: String,
    #[serde(default)]
    pub subpath: Option<String>,
    #[serde(default)]
    pub default_ref: Option<String>,
    /// Registry-reported verification flag, when a provider exposes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    /// Registry-reported official/owner flag, when a provider exposes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official: Option<bool>,
}

impl RegistryEntry {
    /// Returns the explicit author if set, otherwise infers the owner segment from `source`.
    pub fn display_author(&self) -> Option<String> {
        self.author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| infer_author_from_source(&self.source))
    }

    /// Whether this entry describes a subagent.
    pub fn is_subagent(&self) -> bool {
        self.kind == RegistryEntryKind::Subagent
    }

    /// Human marker for verified/official registry entries, when exposed.
    pub fn trust_marker(&self) -> Option<&'static str> {
        if self.official == Some(true) {
            Some("official")
        } else if self.verified == Some(true) {
            Some("verified")
        } else {
            None
        }
    }
}

/// Extracts an owner/author name from common Git source specs (`github:owner/repo`,
/// `https://github.com/owner/repo`, `git@github.com:owner/repo`).
///
/// Best-effort: does not parse `ssh://`, `git+https://`, `https://www.github.com/...`,
/// or self-hosted Git hosts.
pub fn infer_author_from_source(source: &str) -> Option<String> {
    let trimmed = source.trim().trim_end_matches('/').trim_end_matches(".git");
    let rest = trimmed
        .strip_prefix("github:")
        .or_else(|| trimmed.strip_prefix("gitlab:"))
        .or_else(|| {
            trimmed
                .strip_prefix("https://github.com/")
                .or_else(|| trimmed.strip_prefix("http://github.com/"))
                .or_else(|| trimmed.strip_prefix("https://gitlab.com/"))
                .or_else(|| trimmed.strip_prefix("http://gitlab.com/"))
                .or_else(|| trimmed.strip_prefix("git@github.com:"))
                .or_else(|| trimmed.strip_prefix("git@gitlab.com:"))
        })?;
    let owner = rest.trim_start_matches('/').split('/').next()?.trim();
    (!owner.is_empty() && !owner.contains(' ') && !owner.contains(':')).then(|| owner.to_string())
}

/// Formats an install count compactly for CLI/TUI columns (e.g. `842`, `12k`, `254.4k`, `1M`, `1.2M`, `1B`).
pub fn format_install_count(n: u64) -> String {
    fn round_one_decimal(value: f64) -> f64 {
        (value * 10.0).round() / 10.0
    }
    fn format_scaled(value: f64, suffix: char) -> String {
        let s = format!("{value:.1}");
        let trimmed = s.strip_suffix(".0").unwrap_or(&s);
        format!("{trimmed}{suffix}")
    }
    if n < 1_000 {
        return n.to_string();
    }
    let k = round_one_decimal(n as f64 / 1_000.0);
    if k < 1_000.0 {
        return format_scaled(k, 'k');
    }
    let m = round_one_decimal(n as f64 / 1_000_000.0);
    if m < 1_000.0 {
        return format_scaled(m, 'M');
    }
    format_scaled(round_one_decimal(n as f64 / 1_000_000_000.0), 'B')
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSourceSpec {
    pub id: String,
    pub source: String,
    pub subpath: Option<String>,
    pub ref_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistrySearchHit {
    pub provider_id: String,
    pub entry: RegistryEntry,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedRegistrySkill {
    pub provider_id: String,
    pub entry: RegistryEntry,
    #[serde(default)]
    pub is_public: bool,
    #[serde(default)]
    pub from_bare_id: bool,
}

#[derive(Debug, Clone)]
pub enum RegistryResolveOutcome {
    Single(ResolvedRegistrySkill),
    Ambiguous {
        query: String,
        matches: Vec<RegistrySearchHit>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistryReference {
    Explicit {
        provider_id: String,
        skill_id: String,
    },
    Bare {
        skill_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryProviderKind {
    Community,
    Static,
}

/// Returns whether the public community index is effectively active: enabled and at
/// least one enabled community registry source exists.
pub fn public_index_effective(registries: &RegistriesConfig) -> bool {
    registries.enable_public
        && registries.sources.iter().any(|source| {
            source.enabled && classify_provider_kind(source) == RegistryProviderKind::Community
        })
}

pub fn classify_provider_kind(source: &RegistrySourceConfig) -> RegistryProviderKind {
    match source.provider.trim().to_ascii_lowercase().as_str() {
        "skills_sh" | "community" | "community_index" => RegistryProviderKind::Community,
        _ => RegistryProviderKind::Static,
    }
}

/// True for sources that should be resolved via local filesystem / Git rather than a registry lookup.
pub fn looks_like_git_or_local(source: &str) -> bool {
    let s = source.trim();
    s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with('/')
        || s.starts_with('~')
        || s.starts_with("file://")
        || s.contains("://")
        || s.starts_with("git@")
        || s.starts_with("github:")
        || s.starts_with("gitlab:")
        || s.contains('/')
        || s.contains('\\')
}

/// Parses explicit `registry:<provider>/<skill-id>` syntax (error on malformed prefix).
pub fn parse_explicit_registry_reference(source: &str) -> Result<Option<RegistryReference>> {
    let Some(rest) = source.trim().strip_prefix("registry:") else {
        return Ok(None);
    };
    let Some((provider_id, skill_id)) = rest.split_once('/') else {
        return Err(SkmError::InvalidArgument(format!(
            "malformed registry reference '{source}', expected registry:<provider>/<skill-id>"
        )));
    };
    let provider_id = provider_id.trim();
    let skill_id = skill_id.trim();
    if provider_id.is_empty()
        || skill_id.is_empty()
        || skill_id.split('/').any(|segment| segment.trim().is_empty())
    {
        return Err(SkmError::InvalidArgument(format!(
            "malformed registry reference '{source}', expected registry:<provider>/<skill-id>"
        )));
    }
    Ok(Some(RegistryReference::Explicit {
        provider_id: provider_id.to_string(),
        skill_id: skill_id.to_string(),
    }))
}

/// Classifies an `skm add` source as a registry reference or a Git/local source.
pub fn classify_source_reference(source: &str) -> Result<Option<RegistryReference>> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err(SkmError::InvalidArgument(
            "source cannot be empty".to_string(),
        ));
    }
    if let Some(explicit) = parse_explicit_registry_reference(trimmed)? {
        return Ok(Some(explicit));
    }
    if looks_like_git_or_local(trimmed) {
        return Ok(None);
    }
    Ok(Some(RegistryReference::Bare {
        skill_id: trimmed.to_string(),
    }))
}

pub fn safe_cache_name(id: &str) -> String {
    let mut out = String::new();
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.starts_with('.') {
        format!("registry_{out}")
    } else {
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaticCatalogFile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub name: String,
    #[serde(default)]
    pub skills: Vec<RegistryEntry>,
}

fn default_schema_version() -> u32 {
    1
}

#[async_trait]
pub trait RegistryProvider: Send + Sync {
    fn id(&self) -> &str;
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<RegistryEntry>>;
    async fn resolve(&self, skill_id: &str) -> Result<SkillSourceSpec>;
}

/// Loads a static `catalog.json` or `catalog.toml` from a local file or cached checkout.
pub struct StaticCatalogProvider {
    pub provider_id: String,
    pub catalog_path: PathBuf,
}

impl StaticCatalogProvider {
    pub fn load_entries(&self) -> Result<Vec<RegistryEntry>> {
        let raw = std::fs::read_to_string(&self.catalog_path)?;
        let is_toml = self
            .catalog_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("toml"));
        let parsed: StaticCatalogFile = if is_toml {
            toml::from_str(&raw).map_err(|e| SkmError::Manifest {
                path: self.catalog_path.clone(),
                message: e.to_string(),
            })?
        } else {
            serde_json::from_str(&raw).map_err(|e| SkmError::Manifest {
                path: self.catalog_path.clone(),
                message: e.to_string(),
            })?
        };
        if parsed.schema_version != 1 {
            return Err(SkmError::Registry(format!(
                "unsupported catalog schema_version {} in {}",
                parsed.schema_version,
                self.catalog_path.display()
            )));
        }
        Ok(parsed.skills)
    }

    pub fn search_filtered(
        &self,
        query: &str,
        tag: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RegistryEntry>> {
        let q = query.trim().to_ascii_lowercase();
        let wanted_tag = tag
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_ascii_lowercase);
        let entries = self.load_entries()?;
        Ok(entries
            .into_iter()
            .filter(|e| {
                q.is_empty()
                    || e.id.to_ascii_lowercase().contains(&q)
                    || e.name.to_ascii_lowercase().contains(&q)
                    || e.description
                        .as_deref()
                        .is_some_and(|d| d.to_ascii_lowercase().contains(&q))
                    || e.tags.iter().any(|t| t.to_ascii_lowercase().contains(&q))
            })
            .filter(|e| {
                wanted_tag
                    .as_ref()
                    .is_none_or(|tag| e.tags.iter().any(|t| t.trim().eq_ignore_ascii_case(tag)))
            })
            .take(limit)
            .collect())
    }

    pub fn find_entry(&self, id_or_name: &str) -> Result<RegistryEntry> {
        self.matching_entries(id_or_name)?
            .into_iter()
            .next()
            .ok_or_else(|| SkmError::UnknownSkill(id_or_name.to_string()))
    }

    /// Returns all entries matching `id_or_name` by exact ID, falling back to
    /// case-insensitive display name, then the ID's leaf segment. Preserves catalog order.
    pub fn matching_entries(&self, id_or_name: &str) -> Result<Vec<RegistryEntry>> {
        let entries = self.load_entries()?;
        let exact: Vec<RegistryEntry> = entries
            .iter()
            .filter(|e| e.id == id_or_name)
            .cloned()
            .collect();
        if !exact.is_empty() {
            return Ok(exact);
        }
        let by_name: Vec<RegistryEntry> = entries
            .iter()
            .filter(|e| e.name.eq_ignore_ascii_case(id_or_name))
            .cloned()
            .collect();
        if !by_name.is_empty() {
            return Ok(by_name);
        }
        Ok(entries
            .into_iter()
            .filter(|e| {
                e.id.rsplit('/')
                    .next()
                    .is_some_and(|leaf| leaf.eq_ignore_ascii_case(id_or_name))
            })
            .collect())
    }
}

#[async_trait]
impl RegistryProvider for StaticCatalogProvider {
    fn id(&self) -> &str {
        &self.provider_id
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<RegistryEntry>> {
        self.search_filtered(query, None, limit)
    }

    async fn resolve(&self, skill_id: &str) -> Result<SkillSourceSpec> {
        let found = self.find_entry(skill_id)?;
        Ok(SkillSourceSpec {
            id: found.id,
            source: found.source,
            subpath: found.subpath,
            ref_name: found.default_ref,
        })
    }
}

fn strip_file_url_prefix(raw: &str) -> &str {
    let Some(rest) = raw.strip_prefix("file://") else {
        return raw;
    };
    #[cfg(windows)]
    {
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return &rest[1..];
        }
    }
    rest
}

fn is_git_catalog_source(source: &RegistrySourceConfig, raw_url: &str) -> bool {
    let provider = source.provider.trim().to_ascii_lowercase();
    if matches!(provider.as_str(), "static_git" | "git" | "git_catalog") {
        return true;
    }
    let lower = raw_url.to_ascii_lowercase();
    lower.ends_with(".git")
}

fn validate_catalog_text(raw: &str, ext: &str, url: &str) -> Result<()> {
    let parsed: StaticCatalogFile = if ext.eq_ignore_ascii_case("toml") {
        toml::from_str(raw)
            .map_err(|e| SkmError::Registry(format!("invalid TOML catalog from {url}: {e}")))?
    } else {
        serde_json::from_str(raw)
            .map_err(|e| SkmError::Registry(format!("invalid JSON catalog from {url}: {e}")))?
    };
    if parsed.schema_version != 1 {
        return Err(SkmError::Registry(format!(
            "unsupported catalog schema_version {} from {url}",
            parsed.schema_version
        )));
    }
    Ok(())
}

/// Materializes a configured static catalog from a local file/dir, HTTPS URL, or Git repo
/// and caches remote snapshots under `<cache>/registries/<provider-id>.{json,toml}`.
pub async fn materialize_static_catalog(
    paths: &AppPaths,
    source: &RegistrySourceConfig,
) -> Result<StaticCatalogProvider> {
    let client = build_http_client(10)?;
    materialize_static_catalog_with_client(paths, source, &client).await
}

async fn materialize_static_catalog_with_client(
    paths: &AppPaths,
    source: &RegistrySourceConfig,
    client: &reqwest::Client,
) -> Result<StaticCatalogProvider> {
    let raw_url = source.url.trim();
    if raw_url.is_empty() {
        return Err(SkmError::InvalidArgument(format!(
            "registry source '{}' has an empty url",
            source.id
        )));
    }

    let local_raw = strip_file_url_prefix(raw_url);
    let local = expand_path(local_raw);
    if local.exists() {
        if local.is_dir() {
            if let Some(catalog_path) = ["catalog.json", "catalog.toml"]
                .iter()
                .map(|name| local.join(name))
                .find(|p| p.is_file())
            {
                return Ok(StaticCatalogProvider {
                    provider_id: source.id.clone(),
                    catalog_path,
                });
            }
            let is_git_repo = local.join("HEAD").is_file() || local.join(".git").exists();
            if !is_git_repo {
                return Err(SkmError::InvalidArgument(format!(
                    "no catalog.json or catalog.toml found in {}",
                    local.display()
                )));
            }
            // Local Git repo without a root catalog: fall through to Git checkout below.
        } else {
            return Ok(StaticCatalogProvider {
                provider_id: source.id.clone(),
                catalog_path: local,
            });
        }
    }

    if (raw_url.starts_with("http://") || raw_url.starts_with("https://"))
        && !is_git_catalog_source(source, raw_url)
    {
        let ext = if raw_url.to_ascii_lowercase().ends_with(".toml") {
            "toml"
        } else {
            "json"
        };
        let cache_path = paths
            .registry_cache_dir()
            .join(format!("{}.{ext}", safe_cache_name(&source.id)));
        match fetch_http_text(client, raw_url).await {
            Ok(body) => {
                if let Err(parse_err) = validate_catalog_text(&body, ext, raw_url) {
                    if cache_path.is_file() {
                        return Ok(StaticCatalogProvider {
                            provider_id: source.id.clone(),
                            catalog_path: cache_path,
                        });
                    }
                    return Err(parse_err);
                }
                let write_path = cache_path.clone();
                tokio::task::spawn_blocking(move || atomic_write(&write_path, body.as_bytes()))
                    .await
                    .map_err(|e| {
                        SkmError::Registry(format!("catalog cache write failed: {e}"))
                    })??;
                return Ok(StaticCatalogProvider {
                    provider_id: source.id.clone(),
                    catalog_path: cache_path,
                });
            }
            Err(e) => {
                if cache_path.is_file() {
                    return Ok(StaticCatalogProvider {
                        provider_id: source.id.clone(),
                        catalog_path: cache_path,
                    });
                }
                return Err(e);
            }
        }
    }

    let paths_clone = paths.clone();
    let source_clone = source.clone();
    let fetched =
        tokio::task::spawn_blocking(move || materialize_git_catalog(&paths_clone, &source_clone))
            .await
            .map_err(|e| SkmError::Registry(format!("catalog fetch task failed: {e}")))?;

    match fetched {
        Ok(catalog_path) => Ok(StaticCatalogProvider {
            provider_id: source.id.clone(),
            catalog_path,
        }),
        Err(e) => {
            for ext in ["json", "toml"] {
                let cache_path = paths
                    .registry_cache_dir()
                    .join(format!("{}.{ext}", safe_cache_name(&source.id)));
                if cache_path.is_file() {
                    return Ok(StaticCatalogProvider {
                        provider_id: source.id.clone(),
                        catalog_path: cache_path,
                    });
                }
            }
            Err(e)
        }
    }
}

fn build_http_client(timeout_secs: u64) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("skm/{}", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .map_err(|e| SkmError::Registry(format!("failed to create HTTP client: {e}")))
}

async fn fetch_http_text(client: &reqwest::Client, url: &str) -> Result<String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| SkmError::Registry(format!("failed to fetch {url}: {e}")))?;
    if !resp.status().is_success() {
        return Err(SkmError::Registry(format!(
            "catalog URL {url} returned HTTP {}",
            resp.status()
        )));
    }
    resp.text()
        .await
        .map_err(|e| SkmError::Registry(format!("failed to read catalog body from {url}: {e}")))
}

fn materialize_git_catalog(paths: &AppPaths, source: &RegistrySourceConfig) -> Result<PathBuf> {
    let github_hosts = GlobalConfig::load(paths)
        .map(|config| configured_github_hosts(&config.updates.compare_urls))
        .unwrap_or_else(|_| configured_github_hosts(&BTreeMap::new()));
    let git = GitClient::new(paths.git_cache_dir()).with_github_hosts(github_hosts);
    let checkout = git.ensure_commit(&source.url, source.ref_name.as_deref(), None, true)?;
    for file_name in ["catalog.json", "catalog.toml"] {
        if let Ok(raw) = git.show_file(
            &checkout.canonical_url,
            &checkout.resolved_commit,
            file_name,
        ) {
            let ext = if file_name.ends_with(".toml") {
                "toml"
            } else {
                "json"
            };
            let cache_path = paths
                .registry_cache_dir()
                .join(format!("{}.{ext}", safe_cache_name(&source.id)));
            atomic_write(&cache_path, raw.as_bytes())?;
            return Ok(cache_path);
        }
    }
    Err(SkmError::Registry(format!(
        "no catalog.json or catalog.toml found in registry repo {}",
        source.url
    )))
}

/// Public community index provider (e.g., `skills.sh`), gated by `registries.enable_public`.
pub struct CommunityIndexProvider {
    pub provider_id: String,
    pub base_url: String,
    pub enabled: bool,
    pub cache_path: Option<PathBuf>,
    pub cache_ttl_secs: i64,
    client: reqwest::Client,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct SkillsShSearchSkill {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default, rename = "skillId")]
    skill_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    installs: Option<u64>,
    #[serde(default)]
    verified: Option<bool>,
    #[serde(default, alias = "ownerVerified", alias = "owner_verified")]
    owner_verified: Option<bool>,
    #[serde(default)]
    official: Option<bool>,
    #[serde(default)]
    kind: Option<String>,
}

impl SkillsShSearchSkill {
    fn into_registry_entry(self) -> Option<RegistryEntry> {
        let raw_id = self
            .id
            .as_deref()
            .unwrap_or_default()
            .trim()
            .trim_matches('/');
        let leaf_id = self
            .skill_id
            .as_deref()
            .map(|s| s.trim().trim_matches('/'))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                raw_id
                    .rsplit('/')
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })?;
        let source_trimmed = self
            .source
            .as_deref()
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/');
        if source_trimmed.is_empty() {
            return None;
        }
        let has_scheme = source_trimmed.starts_with("github:")
            || source_trimmed.starts_with("gitlab:")
            || source_trimmed.starts_with("git@")
            || source_trimmed.contains("://");
        let id = if !has_scheme {
            format!("{source_trimmed}/{leaf_id}")
        } else if let Some(rest) = source_trimmed
            .strip_prefix("github:")
            .or_else(|| source_trimmed.strip_prefix("gitlab:"))
        {
            let rest = rest.trim_matches('/').trim_end_matches(".git");
            if rest.is_empty() {
                return None;
            }
            format!("{rest}/{leaf_id}")
        } else if !raw_id.is_empty() && !raw_id.contains("://") && !raw_id.starts_with("git@") {
            raw_id.to_string()
        } else {
            format!("{source_trimmed}/{leaf_id}")
        };
        let id = sanitize_remote_text(&id);
        if id.is_empty() {
            return None;
        }
        let name = self
            .name
            .as_deref()
            .map(sanitize_remote_text)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.rsplit('/').next().unwrap_or(leaf_id).to_string());
        let source = if has_scheme {
            source_trimmed.to_string()
        } else {
            format!("github:{source_trimmed}")
        };
        let author = infer_author_from_source(&source);
        let description = self
            .description
            .as_deref()
            .map(collapse_whitespace)
            .filter(|s| !s.is_empty());
        let kind = match self
            .kind
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("subagent") | Some("subagents") => RegistryEntryKind::Subagent,
            _ => RegistryEntryKind::Skill,
        };
        Some(RegistryEntry {
            kind,
            id,
            name,
            author,
            description,
            installs: self.installs,
            tags: Vec::new(),
            source,
            subpath: None,
            default_ref: None,
            verified: self.verified.or(self.owner_verified),
            official: self.official,
        })
    }
}

const MAX_ENRICH_ENTRIES: usize = 20;
const ENRICH_CONCURRENCY: usize = 6;
const ENRICH_TIMEOUT_SECS: u64 = 3;
const ENRICH_DEADLINE_SECS: u64 = 4;
const ABSENT_DESCRIPTION_TTL_SECS: i64 = 300;
const MAX_DETAIL_BODY_BYTES: usize = 1024 * 1024;
const MAX_CACHED_DESCRIPTIONS: usize = 512;

fn is_bidi_or_zero_width(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
    )
}

/// Strips control, bidi, and zero-width formatting characters, then collapses whitespace.
pub fn sanitize_remote_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter_map(|c| {
            if c.is_whitespace() {
                Some(' ')
            } else if c.is_control() || is_bidi_or_zero_width(c) {
                None
            } else {
                Some(c)
            }
        })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Sanitizes multi-line untrusted text (such as `SKILL.md`) for safe human terminal display.
///
/// Preserves `\n` (normalizing `\r\n` to `\n`) and `\t`, while replacing other control,
/// bidi-override, and zero-width characters with visible `\u{...}` escapes so concealed text
/// or terminal-control sequences cannot hide instructions or hijack the terminal.
pub fn sanitize_terminal_multiline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    out.push('\n');
                } else {
                    out.push_str("\\u{d}");
                }
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() || is_bidi_or_zero_width(c) => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn collapse_whitespace(raw: &str) -> String {
    sanitize_remote_text(raw)
}

fn unescape_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some("&".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "quot" => Some("\"".to_string()),
                "apos" => Some("'".to_string()),
                "nbsp" => Some(" ".to_string()),
                "hellip" => Some("…".to_string()),
                s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                s if s.starts_with('#') => s[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push_str(&ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let pos = search_from + rel;
        let prev = lower[..pos].chars().next_back();
        if prev.is_some_and(|c| !c.is_whitespace()) {
            search_from = pos + needle.len();
            continue;
        }
        let val_start = pos + needle.len();
        let after = &tag[val_start..];
        let quote = after.chars().next()?;
        if quote == '"' || quote == '\'' {
            let inner = &after[quote.len_utf8()..];
            let end = inner.find(quote)?;
            return Some(inner[..end].to_string());
        }
        let end = after
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(after.len());
        return Some(after[..end].to_string());
    }
    None
}

fn is_software_application_type(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::String(s) => s.eq_ignore_ascii_case("SoftwareApplication"),
        serde_json::Value::Array(items) => items.iter().any(|item| {
            item.as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("SoftwareApplication"))
        }),
        _ => false,
    }
}

fn find_software_application_description(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::Array(items) => {
            items.iter().find_map(find_software_application_description)
        }
        serde_json::Value::Object(obj) => {
            if obj.get("@type").is_some_and(is_software_application_type)
                && let Some(desc) = obj.get("description").and_then(|v| v.as_str())
            {
                let cleaned = collapse_whitespace(desc);
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
            }
            if let Some(graph) = obj.get("@graph") {
                return find_software_application_description(graph);
            }
            None
        }
        _ => None,
    }
}

/// Extracts a skill description from a `skills.sh` detail HTML page.
///
/// Prefers the untruncated JSON-LD `SoftwareApplication.description` field (including inside
/// arrays or `@graph`, ignoring unrelated blocks like `WebSite`) and falls back to
/// `<meta name="description" content="...">`.
pub fn parse_skills_sh_description(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<script") {
        let start = pos + rel;
        let Some(tag_end_rel) = lower[start..].find('>') else {
            break;
        };
        let tag = &html[start..start + tag_end_rel + 1];
        let body_start = start + tag_end_rel + 1;
        let Some(close_rel) = lower[body_start..].find("</script>") else {
            break;
        };
        let body = html[body_start..body_start + close_rel].trim();
        pos = body_start + close_rel + "</script>".len();

        let is_ld_json = extract_html_attr(tag, "type")
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/ld+json"));
        if !is_ld_json {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(body)
            && let Some(desc) = find_software_application_description(&val)
        {
            return Some(desc);
        }
    }

    let mut mpos = 0;
    while let Some(rel) = lower[mpos..].find("<meta") {
        let start = mpos + rel;
        let Some(tag_end_rel) = lower[start..].find('>') else {
            break;
        };
        let tag = &html[start..start + tag_end_rel + 1];
        mpos = start + tag_end_rel + 1;
        let is_desc = extract_html_attr(tag, "name")
            .is_some_and(|n| n.trim().eq_ignore_ascii_case("description"));
        if !is_desc {
            continue;
        }
        if let Some(content) = extract_html_attr(tag, "content") {
            let decoded = unescape_html_entities(&content);
            let cleaned = collapse_whitespace(&decoded);
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    None
}

fn is_safe_skill_detail_path(id: &str) -> bool {
    let trimmed = id.trim().trim_matches('/');
    let mut count = 0usize;
    for seg in trimmed.split('/') {
        count += 1;
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return false;
        }
    }
    count >= 2
}

fn skills_sh_detail_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed == "https://skills.sh" {
        "https://www.skills.sh".to_string()
    } else if trimmed == "http://skills.sh" {
        "http://www.skills.sh".to_string()
    } else {
        trimmed.to_string()
    }
}

enum DescriptionFetchOutcome {
    Found(String),
    Absent,
    Transient,
}

async fn read_body_limited(mut resp: reqwest::Response, max_bytes: usize) -> Option<String> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return None;
    }
    let mut buf = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len() + chunk.len() > max_bytes {
                    return None;
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return None,
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn community_entry_match_rank(entry: &RegistryEntry, requested: &str) -> Option<u8> {
    if requested.contains('/') {
        if entry.id == requested {
            Some(0)
        } else if entry.id.eq_ignore_ascii_case(requested) {
            Some(1)
        } else {
            None
        }
    } else if entry.id == requested {
        Some(0)
    } else if entry.id.rsplit('/').next() == Some(requested) {
        Some(1)
    } else if entry
        .id
        .rsplit('/')
        .next()
        .is_some_and(|leaf| leaf.eq_ignore_ascii_case(requested))
    {
        Some(2)
    } else if entry.name.eq_ignore_ascii_case(requested) {
        Some(3)
    } else {
        None
    }
}

#[cfg(test)]
fn select_community_entry(entries: Vec<RegistryEntry>, requested: &str) -> Option<RegistryEntry> {
    entries
        .into_iter()
        .filter_map(|entry| community_entry_match_rank(&entry, requested).map(|rank| (rank, entry)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, entry)| entry)
}

/// Returns all entries that tie at the best match rank for `requested`.
fn select_community_best_matches(
    entries: Vec<RegistryEntry>,
    requested: &str,
) -> Vec<RegistryEntry> {
    let ranked: Vec<(u8, RegistryEntry)> = entries
        .into_iter()
        .filter_map(|entry| community_entry_match_rank(&entry, requested).map(|rank| (rank, entry)))
        .collect();
    let Some(best_rank) = ranked.iter().map(|(r, _)| *r).min() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    ranked
        .into_iter()
        .filter(|(r, _)| *r == best_rank)
        .map(|(_, e)| e)
        .filter(|e| seen.insert(e.id.to_ascii_lowercase()))
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
struct SkillsShSearchResponse {
    #[serde(default)]
    skills: Vec<SkillsShSearchSkill>,
}

fn parse_community_search_response(body: &str, provider_id: &str) -> Result<Vec<RegistryEntry>> {
    let invalid = |e: serde_json::Error| {
        SkmError::Registry(format!(
            "registry '{provider_id}' returned invalid JSON: {e}"
        ))
    };
    let value: serde_json::Value = serde_json::from_str(body).map_err(invalid)?;
    match value {
        serde_json::Value::Array(_) => serde_json::from_value(value).map_err(invalid),
        serde_json::Value::Object(ref obj) if obj.contains_key("skills") => {
            let parsed: SkillsShSearchResponse = serde_json::from_value(value).map_err(invalid)?;
            Ok(parsed
                .skills
                .into_iter()
                .filter_map(SkillsShSearchSkill::into_registry_entry)
                .collect())
        }
        _ => Err(SkmError::Registry(format!(
            "registry '{provider_id}' returned invalid JSON: expected a JSON array or an object with a 'skills' array"
        ))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedQuery {
    fetched_at: i64,
    #[serde(default)]
    requested_limit: usize,
    entries: Vec<RegistryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedDescription {
    fetched_at: i64,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CommunityCacheFile {
    #[serde(default)]
    queries: BTreeMap<String, CachedQuery>,
    #[serde(default)]
    descriptions: BTreeMap<String, CachedDescription>,
}

fn cached_descriptions_sync(
    path: &PathBuf,
    ttl_secs: i64,
    keys: &[String],
) -> BTreeMap<String, Option<String>> {
    let mut found = BTreeMap::new();
    if ttl_secs <= 0 {
        return found;
    }
    let cache = CommunityIndexProvider::read_cache_file(path);
    let now = Utc::now().timestamp();
    let absent_ttl = ttl_secs.min(ABSENT_DESCRIPTION_TTL_SECS);
    for key in keys {
        if let Some(entry) = cache.descriptions.get(key) {
            let effective_ttl = if entry.description.is_some() {
                ttl_secs
            } else {
                absent_ttl
            };
            if now.saturating_sub(entry.fetched_at) <= effective_ttl {
                found.insert(key.clone(), entry.description.clone());
            }
        }
    }
    found
}

fn store_descriptions_sync(path: &PathBuf, updates: &[(String, Option<String>)]) {
    if updates.is_empty() {
        return;
    }
    let mut cache = CommunityIndexProvider::read_cache_file(path);
    let now = Utc::now().timestamp();
    for (key, desc) in updates {
        cache.descriptions.insert(
            key.clone(),
            CachedDescription {
                fetched_at: now,
                description: desc.clone(),
            },
        );
    }
    while cache.descriptions.len() > MAX_CACHED_DESCRIPTIONS {
        let Some(oldest) = cache
            .descriptions
            .iter()
            .min_by_key(|(_, v)| v.fetched_at)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        cache.descriptions.remove(&oldest);
    }
    if let Ok(raw) = serde_json::to_string_pretty(&cache) {
        let _ = atomic_write(path, raw.as_bytes());
    }
}

impl CommunityIndexProvider {
    pub fn new(provider_id: String, base_url: String, enabled: bool) -> Result<Self> {
        let client = build_http_client(8)?;
        Ok(Self::with_client(provider_id, base_url, enabled, client))
    }

    pub fn with_client(
        provider_id: String,
        base_url: String,
        enabled: bool,
        client: reqwest::Client,
    ) -> Self {
        Self {
            provider_id,
            base_url: base_url.trim_end_matches('/').to_string(),
            enabled,
            cache_path: None,
            cache_ttl_secs: DEFAULT_COMMUNITY_CACHE_TTL_SECS,
            client,
        }
    }

    pub fn with_cache(mut self, cache_path: PathBuf, ttl_secs: i64) -> Self {
        self.cache_path = Some(cache_path);
        self.cache_ttl_secs = ttl_secs;
        self
    }

    fn cache_key(query: &str) -> String {
        query.trim().to_ascii_lowercase()
    }

    fn read_cache_file(path: &PathBuf) -> CommunityCacheFile {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn cached_search_sync(
        path: &PathBuf,
        ttl_secs: i64,
        query: &str,
        limit: usize,
    ) -> Option<Vec<RegistryEntry>> {
        if ttl_secs <= 0 {
            return None;
        }
        let cache = Self::read_cache_file(path);
        let entry = cache.queries.get(&Self::cache_key(query))?;
        let age = Utc::now().timestamp().saturating_sub(entry.fetched_at);
        if age > ttl_secs {
            return None;
        }
        // Satisfy cache hit only if we have enough results or the original fetch requested >= limit
        if entry.entries.len() < limit && entry.requested_limit < limit {
            return None;
        }
        Some(entry.entries.iter().take(limit).cloned().collect())
    }

    fn store_cache_sync(
        path: &PathBuf,
        query: &str,
        requested_limit: usize,
        entries: &[RegistryEntry],
    ) {
        let mut cache = Self::read_cache_file(path);
        cache.queries.insert(
            Self::cache_key(query),
            CachedQuery {
                fetched_at: Utc::now().timestamp(),
                requested_limit,
                entries: entries.to_vec(),
            },
        );
        if cache.queries.len() > 64
            && let Some(oldest) = cache
                .queries
                .iter()
                .min_by_key(|(_, v)| v.fetched_at)
                .map(|(k, _)| k.clone())
        {
            cache.queries.remove(&oldest);
        }
        if let Ok(raw) = serde_json::to_string_pretty(&cache) {
            let _ = atomic_write(path, raw.as_bytes());
        }
    }

    fn cached_descriptions_sync(
        path: &PathBuf,
        ttl_secs: i64,
        keys: &[String],
    ) -> BTreeMap<String, Option<String>> {
        cached_descriptions_sync(path, ttl_secs, keys)
    }

    fn store_descriptions_sync(path: &PathBuf, updates: &[(String, Option<String>)]) {
        store_descriptions_sync(path, updates);
    }

    /// Populates missing descriptions on up to `max_fetch` entries from cached or live
    /// `skills.sh` detail pages. Network/parse errors leave `description` as `None`.
    pub async fn enrich_descriptions(&self, entries: &mut [RegistryEntry], max_fetch: usize) {
        if !self.enabled || max_fetch == 0 || entries.is_empty() {
            return;
        }
        let candidates: Vec<(usize, String, String)> = entries
            .iter()
            .enumerate()
            .take(max_fetch)
            .filter(|(_, e)| {
                e.description.as_deref().is_none_or(|d| d.trim().is_empty())
                    && is_safe_skill_detail_path(&e.id)
            })
            .map(|(idx, e)| {
                let id = e.id.trim().trim_matches('/').to_string();
                (idx, id.to_ascii_lowercase(), id)
            })
            .collect();
        if candidates.is_empty() {
            return;
        }

        let mut cached_map = BTreeMap::new();
        if let Some(path) = self.cache_path.clone() {
            let ttl = self.cache_ttl_secs;
            let keys: Vec<String> = candidates.iter().map(|(_, k, _)| k.clone()).collect();
            if let Ok(map) = tokio::task::spawn_blocking(move || {
                Self::cached_descriptions_sync(&path, ttl, &keys)
            })
            .await
            {
                cached_map = map;
            }
        }

        let mut to_fetch = Vec::new();
        for (idx, key, id) in candidates {
            if let Some(desc) = cached_map.get(&key) {
                if desc.is_some() {
                    entries[idx].description = desc.clone();
                }
            } else {
                to_fetch.push((idx, key, id));
            }
        }
        if to_fetch.is_empty() {
            return;
        }

        let detail_base = skills_sh_detail_base_url(&self.base_url);
        let mut cache_updates = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(ENRICH_DEADLINE_SECS);
        let mut stream = futures_util::stream::iter(to_fetch.into_iter().map(|(idx, key, id)| {
            let url = format!("{detail_base}/{id}");
            let client = self.client.clone();
            async move {
                let resp = client
                    .get(&url)
                    .timeout(Duration::from_secs(ENRICH_TIMEOUT_SECS))
                    .send()
                    .await;
                let outcome = match resp {
                    Ok(r) if r.status().is_success() => {
                        match read_body_limited(r, MAX_DETAIL_BODY_BYTES).await {
                            Some(html) => match parse_skills_sh_description(&html) {
                                Some(desc) => DescriptionFetchOutcome::Found(desc),
                                None => DescriptionFetchOutcome::Absent,
                            },
                            None => DescriptionFetchOutcome::Transient,
                        }
                    }
                    Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => {
                        DescriptionFetchOutcome::Absent
                    }
                    _ => DescriptionFetchOutcome::Transient,
                };
                (idx, key, outcome)
            }
        }))
        .buffer_unordered(ENRICH_CONCURRENCY);

        use futures_util::StreamExt;
        while let Ok(Some((idx, key, outcome))) =
            tokio::time::timeout_at(deadline, stream.next()).await
        {
            match outcome {
                DescriptionFetchOutcome::Found(desc) => {
                    entries[idx].description = Some(desc.clone());
                    cache_updates.push((key, Some(desc)));
                }
                DescriptionFetchOutcome::Absent => {
                    cache_updates.push((key, None));
                }
                DescriptionFetchOutcome::Transient => {}
            }
        }

        if let Some(path) = self.cache_path.clone() {
            let _ = tokio::task::spawn_blocking(move || {
                Self::store_descriptions_sync(&path, &cache_updates);
            })
            .await;
        }
    }

    pub async fn resolve_entry(&self, skill_id: &str) -> Result<Option<RegistryEntry>> {
        let mut matches = self.resolve_best_matches(skill_id).await?;
        Ok(if matches.is_empty() {
            None
        } else {
            Some(matches.remove(0))
        })
    }

    pub async fn resolve_best_matches(&self, skill_id: &str) -> Result<Vec<RegistryEntry>> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        let requested = skill_id.trim();
        if requested.is_empty() {
            return Ok(Vec::new());
        }
        let leaf = requested.rsplit('/').next().unwrap_or(requested);
        let mut queries = Vec::new();
        if !leaf.is_empty() {
            queries.push(leaf.to_string());
        }
        if requested.contains('/') {
            let spaced = requested.replace('/', " ");
            if !queries.iter().any(|q| q.eq_ignore_ascii_case(&spaced)) {
                queries.push(spaced);
            }
            if !queries.iter().any(|q| q.eq_ignore_ascii_case(requested)) {
                queries.push(requested.to_string());
            }
        }
        for query in queries {
            let entries = self.search(&query, 100).await?;
            let matched = select_community_best_matches(entries, requested);
            if !matched.is_empty() {
                return Ok(matched);
            }
        }
        Ok(Vec::new())
    }
}

#[async_trait]
impl RegistryProvider for CommunityIndexProvider {
    fn id(&self) -> &str {
        &self.provider_id
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<RegistryEntry>> {
        if !self.enabled || query.trim().chars().count() < 2 {
            return Ok(Vec::new());
        }
        if let Some(path) = self.cache_path.clone() {
            let ttl = self.cache_ttl_secs;
            let q = query.to_string();
            if let Ok(Some(cached)) =
                tokio::task::spawn_blocking(move || Self::cached_search_sync(&path, ttl, &q, limit))
                    .await
            {
                return Ok(cached);
            }
        }
        let url = format!("{}/api/search", self.base_url);
        let request_limit = limit.max(20);
        let resp = self
            .client
            .get(&url)
            .query(&[("q", query), ("limit", &request_limit.to_string())])
            .send()
            .await
            .map_err(|e| {
                SkmError::Registry(format!(
                    "registry '{}' request failed: {e}",
                    self.provider_id
                ))
            })?;
        if !resp.status().is_success() {
            return Err(SkmError::Registry(format!(
                "registry '{}' returned HTTP {}",
                self.provider_id,
                resp.status()
            )));
        }
        let body = resp.text().await.map_err(|e| {
            SkmError::Registry(format!(
                "registry '{}' could not read response body: {e}",
                self.provider_id
            ))
        })?;
        let entries = parse_community_search_response(&body, &self.provider_id)?;
        if let Some(path) = self.cache_path.clone() {
            let q = query.to_string();
            let to_store = entries.clone();
            let _ = tokio::task::spawn_blocking(move || {
                Self::store_cache_sync(&path, &q, request_limit, &to_store);
            })
            .await;
        }
        Ok(entries.into_iter().take(limit).collect())
    }

    async fn resolve(&self, skill_id: &str) -> Result<SkillSourceSpec> {
        let found = self
            .resolve_entry(skill_id)
            .await?
            .ok_or_else(|| SkmError::UnknownSkill(skill_id.to_string()))?;
        Ok(SkillSourceSpec {
            id: found.id,
            source: found.source,
            subpath: found.subpath,
            ref_name: found.default_ref,
        })
    }
}

/// Unified registry manager shared by CLI and TUI.
pub struct RegistryManager {
    pub paths: AppPaths,
    pub registries: RegistriesConfig,
    github_hosts: BTreeSet<String>,
    client: reqwest::Client,
}

const STATIC_DESCRIPTION_TTL_SECS: i64 = 86_400;
/// Serializes git-backed description fallback fetches so concurrent/aborted searches cannot
/// race on the same bare cache repository (`remote add` / `shallow.lock`).
static STATIC_DESCRIPTION_GIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

type StaticDescriptionCandidate = (usize, String, Option<String>);
type StaticDescriptionGroupKey = (String, Option<String>);
type StaticDescriptionGroups = BTreeMap<StaticDescriptionGroupKey, Vec<StaticDescriptionCandidate>>;

fn static_description_cache_path(paths: &AppPaths) -> PathBuf {
    paths
        .registry_cache_dir()
        .join("static-skill-descriptions.json")
}

fn static_description_cache_key(
    source: &str,
    default_ref: Option<&str>,
    subpath: Option<&str>,
) -> String {
    let subpath = subpath
        .map(str::trim)
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty() && *s != ".")
        .unwrap_or("");
    format!(
        "{}\u{1f}{}\u{1f}{}",
        source.trim(),
        default_ref.map(str::trim).unwrap_or(""),
        subpath
    )
}

fn parse_skill_md_description(raw_md: &str) -> Option<String> {
    let parsed =
        crate::discovery::parse_skill_md_str(raw_md, std::path::Path::new("SKILL.md")).ok()?;
    let desc = sanitize_remote_text(parsed.frontmatter.description.as_deref()?.trim());
    (!desc.is_empty()).then_some(desc)
}

fn local_source_dir(raw_source: &str) -> Option<PathBuf> {
    let raw_source = raw_source.trim();
    if raw_source.starts_with("github:")
        || raw_source.starts_with("gitlab:")
        || raw_source.starts_with("git@")
    {
        return None;
    }
    let candidate = if raw_source.starts_with("file://") {
        PathBuf::from(strip_file_url_prefix(raw_source))
    } else {
        expand_path(raw_source)
    };
    (candidate.is_dir() && !candidate.join("HEAD").is_file()).then_some(candidate)
}

impl RegistryManager {
    pub fn new(paths: AppPaths, config: &GlobalConfig) -> Self {
        let client = build_http_client(10).unwrap_or_else(|_| reqwest::Client::new());
        Self {
            paths,
            registries: config.registries.clone(),
            github_hosts: configured_github_hosts(&config.updates.compare_urls),
            client,
        }
    }

    pub fn source_enabled(&self, source: &RegistrySourceConfig) -> bool {
        if !source.enabled {
            return false;
        }
        match classify_provider_kind(source) {
            RegistryProviderKind::Community => self.registries.enable_public,
            RegistryProviderKind::Static => true,
        }
    }

    fn community_provider(&self, source: &RegistrySourceConfig) -> CommunityIndexProvider {
        let provider = CommunityIndexProvider::with_client(
            source.id.clone(),
            source.url.clone(),
            self.source_enabled(source),
            self.client.clone(),
        );
        let cache_path = self
            .paths
            .registry_cache_dir()
            .join(format!("{}.json", safe_cache_name(&source.id)));
        provider.with_cache(cache_path, DEFAULT_COMMUNITY_CACHE_TTL_SECS)
    }

    async fn search_source(
        &self,
        source: &RegistrySourceConfig,
        query: &str,
        tag: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RegistryEntry>> {
        match classify_provider_kind(source) {
            RegistryProviderKind::Community => {
                if tag.is_some_and(|t| !t.trim().is_empty()) || query.trim().chars().count() < 2 {
                    return Ok(Vec::new());
                }
                let provider = self.community_provider(source);
                let mut entries = provider.search(query, limit).await?;
                let enrich_count = entries.len().min(MAX_ENRICH_ENTRIES);
                provider
                    .enrich_descriptions(&mut entries, enrich_count)
                    .await;
                Ok(entries)
            }
            RegistryProviderKind::Static => {
                let mut entries =
                    materialize_static_catalog_with_client(&self.paths, source, &self.client)
                        .await?
                        .search_filtered(query, tag, limit)?;
                self.enrich_static_descriptions(&mut entries).await;
                Ok(entries)
            }
        }
    }

    /// Fills missing descriptions from cached or live `SKILL.md` frontmatter.
    ///
    /// Entries sharing a source/ref are grouped so git-fetched repositories are synced once,
    /// and results (including absent descriptions) are cached to keep live search responsive.
    async fn enrich_static_descriptions(&self, entries: &mut [RegistryEntry]) {
        let candidates: Vec<StaticDescriptionCandidate> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry
                    .description
                    .as_deref()
                    .is_none_or(|d| d.trim().is_empty())
            })
            .take(MAX_ENRICH_ENTRIES)
            .map(|(idx, entry)| {
                let subpath = entry
                    .subpath
                    .as_deref()
                    .map(str::trim)
                    .map(|s| s.trim_matches('/'))
                    .filter(|s| !s.is_empty() && *s != ".")
                    .map(str::to_string);
                let key = static_description_cache_key(
                    &entry.source,
                    entry.default_ref.as_deref(),
                    subpath.as_deref(),
                );
                (idx, key, subpath)
            })
            .collect();
        if candidates.is_empty() {
            return;
        }

        let cache_path = static_description_cache_path(&self.paths);
        let keys: Vec<String> = candidates.iter().map(|(_, key, _)| key.clone()).collect();
        let cached = {
            let path = cache_path.clone();
            tokio::task::spawn_blocking(move || {
                cached_descriptions_sync(&path, STATIC_DESCRIPTION_TTL_SECS, &keys)
            })
            .await
            .unwrap_or_default()
        };

        let mut groups = StaticDescriptionGroups::new();
        for (idx, key, subpath) in candidates {
            if let Some(desc) = cached.get(&key) {
                if desc.is_some() {
                    entries[idx].description = desc.clone();
                }
                continue;
            }
            let entry = &entries[idx];
            let source = entry.source.trim().to_string();
            let ref_name = entry
                .default_ref
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            groups
                .entry((source, ref_name))
                .or_default()
                .push((idx, key, subpath));
        }

        for ((source, ref_name), unresolved) in groups {
            let updates = if let Some(dir) = local_source_dir(&source) {
                tokio::task::spawn_blocking(move || {
                    unresolved
                        .into_iter()
                        .map(|(idx, key, subpath)| {
                            let md = match subpath {
                                Some(sub) => dir.join(sub).join("SKILL.md"),
                                None => dir.join("SKILL.md"),
                            };
                            let desc = std::fs::read_to_string(md)
                                .ok()
                                .and_then(|raw| parse_skill_md_description(&raw));
                            (idx, key, desc)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default()
            } else {
                let git_cache_dir = self.paths.git_cache_dir();
                let github_hosts = self.github_hosts.clone();
                tokio::task::spawn_blocking(move || {
                    let _guard = STATIC_DESCRIPTION_GIT_LOCK
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let git = GitClient::new(git_cache_dir).with_github_hosts(github_hosts);
                    let Ok(checkout) = git.ensure_commit(&source, ref_name.as_deref(), None, false)
                    else {
                        return unresolved
                            .into_iter()
                            .map(|(idx, key, _)| (idx, key, None))
                            .collect();
                    };
                    unresolved
                        .into_iter()
                        .map(|(idx, key, subpath)| {
                            let md_path = match subpath {
                                Some(sub) => format!("{sub}/SKILL.md"),
                                None => "SKILL.md".to_string(),
                            };
                            let desc = git
                                .show_file(
                                    &checkout.canonical_url,
                                    &checkout.resolved_commit,
                                    &md_path,
                                )
                                .ok()
                                .and_then(|raw| parse_skill_md_description(&raw));
                            (idx, key, desc)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default()
            };
            if updates.is_empty() {
                continue;
            }
            let cache_updates: Vec<(String, Option<String>)> = updates
                .iter()
                .map(|(_, key, desc)| (key.clone(), desc.clone()))
                .collect();
            for (idx, _, desc) in updates {
                if let Some(desc) = desc {
                    entries[idx].description = Some(desc);
                }
            }
            let path = cache_path.clone();
            let _ = tokio::task::spawn_blocking(move || {
                store_descriptions_sync(&path, &cache_updates);
            })
            .await;
        }
    }

    async fn resolve_in_source(
        &self,
        source: &RegistrySourceConfig,
        skill_id: &str,
    ) -> Result<Option<RegistryEntry>> {
        match classify_provider_kind(source) {
            RegistryProviderKind::Community => {
                self.community_provider(source)
                    .resolve_entry(skill_id)
                    .await
            }
            RegistryProviderKind::Static => {
                let provider =
                    materialize_static_catalog_with_client(&self.paths, source, &self.client)
                        .await?;
                match provider.find_entry(skill_id) {
                    Ok(entry) => Ok(Some(entry)),
                    Err(SkmError::UnknownSkill(_)) => Ok(None),
                    Err(e) => Err(e),
                }
            }
        }
    }

    /// Searches all enabled registries concurrently, returning hits in configured priority order.
    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<RegistrySearchHit>> {
        self.search_filtered(query, None, limit).await
    }

    /// Searches all enabled registries, optionally keeping only entries carrying `tag`.
    pub async fn search_filtered(
        &self,
        query: &str,
        tag: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RegistrySearchHit>> {
        let config_path = self.paths.config_file();
        for source in &self.registries.sources {
            if source.enabled {
                crate::config::validate_registry_provider(
                    &source.provider,
                    &source.id,
                    Some(&config_path),
                )?;
            }
        }
        let enabled_sources: Vec<&RegistrySourceConfig> = self
            .registries
            .sources
            .iter()
            .filter(|s| self.source_enabled(s))
            .collect();
        let results = join_all(enabled_sources.iter().map(|source| async move {
            (
                source.id.as_str(),
                self.search_source(source, query, tag, limit).await,
            )
        }))
        .await;

        let mut hits = Vec::new();
        let mut errors = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for (source_id, res) in results {
            match res {
                Ok(entries) => {
                    for entry in entries {
                        if seen.insert((source_id.to_string(), entry.id.clone())) {
                            hits.push(RegistrySearchHit {
                                provider_id: source_id.to_string(),
                                entry,
                            });
                        }
                    }
                }
                Err(e) => errors.push(format!("{source_id}: {e}")),
            }
        }
        if hits.is_empty() && !errors.is_empty() {
            return Err(SkmError::Registry(errors.join("; ")));
        }
        Ok(hits)
    }

    pub async fn resolve_reference(
        &self,
        reference: RegistryReference,
    ) -> Result<ResolvedRegistrySkill> {
        let config_path = self.paths.config_file();
        match reference {
            RegistryReference::Explicit {
                provider_id,
                skill_id,
            } => {
                let source = self
                    .registries
                    .sources
                    .iter()
                    .find(|s| s.id == provider_id)
                    .ok_or_else(|| {
                        let valid: Vec<&str> = self
                            .registries
                            .sources
                            .iter()
                            .map(|s| s.id.as_str())
                            .collect();
                        let hint = crate::config::suggest_closest(&provider_id, &valid)
                            .map(|s| format!(" (did you mean '{s}'?)"))
                            .unwrap_or_default();
                        SkmError::InvalidArgument(format!(
                            "unknown registry provider '{provider_id}'{hint}"
                        ))
                    })?;
                crate::config::validate_registry_provider(
                    &source.provider,
                    &source.id,
                    Some(&config_path),
                )?;
                if !self.source_enabled(source) {
                    return Err(SkmError::Registry(format!(
                        "registry provider '{provider_id}' is disabled"
                    )));
                }
                let is_public = classify_provider_kind(source) == RegistryProviderKind::Community;
                match self.resolve_in_source(source, &skill_id).await? {
                    Some(entry) => Ok(ResolvedRegistrySkill {
                        provider_id: source.id.clone(),
                        entry,
                        is_public,
                        from_bare_id: false,
                    }),
                    None => Err(SkmError::UnknownSkill(skill_id)),
                }
            }
            RegistryReference::Bare { skill_id } => {
                for source in &self.registries.sources {
                    if source.enabled {
                        crate::config::validate_registry_provider(
                            &source.provider,
                            &source.id,
                            Some(&config_path),
                        )?;
                    }
                }
                let mut errors = Vec::new();
                for source in &self.registries.sources {
                    if !self.source_enabled(source) {
                        continue;
                    }
                    let is_public =
                        classify_provider_kind(source) == RegistryProviderKind::Community;
                    match self.resolve_in_source(source, &skill_id).await {
                        Ok(Some(entry)) => {
                            return Ok(ResolvedRegistrySkill {
                                provider_id: source.id.clone(),
                                entry,
                                is_public,
                                from_bare_id: true,
                            });
                        }
                        Ok(None) => {}
                        Err(e) => errors.push(format!("{}: {e}", source.id)),
                    }
                }
                if !errors.is_empty() {
                    return Err(SkmError::Registry(format!(
                        "could not resolve registry entry '{skill_id}': {}",
                        errors.join("; ")
                    )));
                }
                Err(SkmError::UnknownSkill(skill_id))
            }
        }
    }

    /// Resolves a source if it is a registry reference, returning `None` for Git/local sources.
    pub async fn resolve_source(&self, raw: &str) -> Result<Option<ResolvedRegistrySkill>> {
        match classify_source_reference(raw)? {
            None => Ok(None),
            Some(reference) => Ok(Some(self.resolve_reference(reference).await?)),
        }
    }

    /// Resolves a registry source for interactive/CLI `skm add`: detects ambiguous bare matches
    /// against public registries and enriches descriptions for provenance display.
    pub async fn resolve_source_detailed(
        &self,
        raw: &str,
    ) -> Result<Option<RegistryResolveOutcome>> {
        self.resolve_source_detailed_for(raw, None).await
    }

    fn registry_kind_mismatch_error(
        entry: &RegistryEntry,
        expected: RegistryEntryKind,
    ) -> SkmError {
        let hint = match expected {
            RegistryEntryKind::Skill => "use `skm subagents add` for subagents",
            RegistryEntryKind::Subagent => "use `skm add` for skills",
        };
        SkmError::InvalidArgument(format!(
            "registry entry '{}' is a {}, not a {}; {hint}",
            entry.id,
            entry.kind.as_str(),
            expected.as_str()
        ))
    }

    /// Like [`RegistryManager::resolve_source_detailed`], optionally requiring entries of
    /// `expected_kind`. A bare ID that matches entries of both kinds is reported as ambiguous so
    /// callers can ask the user which one to use.
    pub async fn resolve_source_detailed_for(
        &self,
        raw: &str,
        expected_kind: Option<RegistryEntryKind>,
    ) -> Result<Option<RegistryResolveOutcome>> {
        let Some(reference) = classify_source_reference(raw)? else {
            return Ok(None);
        };
        let config_path = self.paths.config_file();
        match reference {
            RegistryReference::Explicit {
                provider_id,
                skill_id,
            } => {
                let mut resolved = self
                    .resolve_reference(RegistryReference::Explicit {
                        provider_id: provider_id.clone(),
                        skill_id,
                    })
                    .await?;
                if let Some(expected) = expected_kind
                    && resolved.entry.kind != expected
                {
                    return Err(Self::registry_kind_mismatch_error(
                        &resolved.entry,
                        expected,
                    ));
                }
                if resolved.is_public
                    && let Some(source) =
                        self.registries.sources.iter().find(|s| s.id == provider_id)
                {
                    let provider = self.community_provider(source);
                    provider
                        .enrich_descriptions(std::slice::from_mut(&mut resolved.entry), 1)
                        .await;
                }
                Ok(Some(RegistryResolveOutcome::Single(resolved)))
            }
            RegistryReference::Bare { skill_id } => {
                for source in &self.registries.sources {
                    if source.enabled {
                        crate::config::validate_registry_provider(
                            &source.provider,
                            &source.id,
                            Some(&config_path),
                        )?;
                    }
                }
                let mut errors = Vec::new();
                let mut skill_match: Option<ResolvedRegistrySkill> = None;
                let mut subagent_match: Option<ResolvedRegistrySkill> = None;
                for source in &self.registries.sources {
                    if !self.source_enabled(source) {
                        continue;
                    }
                    match classify_provider_kind(source) {
                        RegistryProviderKind::Static => {
                            let provider = match materialize_static_catalog_with_client(
                                &self.paths,
                                source,
                                &self.client,
                            )
                            .await
                            {
                                Ok(p) => p,
                                Err(e) => {
                                    errors.push(format!("{}: {e}", source.id));
                                    continue;
                                }
                            };
                            let entries = match provider.matching_entries(&skill_id) {
                                Ok(entries) => entries,
                                Err(e) => {
                                    errors.push(format!("{}: {e}", source.id));
                                    continue;
                                }
                            };
                            if entries.is_empty() {
                                continue;
                            }
                            if entries.len() > 1 {
                                // A higher-priority catalog that already matched wins; only ask
                                // for disambiguation when this is the first catalog match.
                                if skill_match.is_some() || subagent_match.is_some() {
                                    continue;
                                }
                                let hits = entries
                                    .into_iter()
                                    .take(10)
                                    .map(|entry| RegistrySearchHit {
                                        provider_id: source.id.clone(),
                                        entry,
                                    })
                                    .collect();
                                return Ok(Some(RegistryResolveOutcome::Ambiguous {
                                    query: skill_id,
                                    matches: hits,
                                }));
                            }
                            let entry = entries.into_iter().next().expect("one entry");
                            let slot = if entry.is_subagent() {
                                &mut subagent_match
                            } else {
                                &mut skill_match
                            };
                            if slot.is_none() {
                                *slot = Some(ResolvedRegistrySkill {
                                    provider_id: source.id.clone(),
                                    entry,
                                    is_public: false,
                                    from_bare_id: true,
                                });
                            }
                        }
                        RegistryProviderKind::Community => {
                            // Preserve static-catalog priority: don't query the public index
                            // once a configured static catalog matched.
                            if skill_match.is_some() || subagent_match.is_some() {
                                continue;
                            }
                            let provider = self.community_provider(source);
                            match provider.resolve_best_matches(&skill_id).await {
                                Ok(mut matches) if matches.len() > 1 => {
                                    matches.sort_by(|a, b| {
                                        b.installs
                                            .unwrap_or(0)
                                            .cmp(&a.installs.unwrap_or(0))
                                            .then_with(|| a.id.cmp(&b.id))
                                    });
                                    matches.truncate(10);
                                    let n = matches.len();
                                    provider.enrich_descriptions(&mut matches, n).await;
                                    let hits = matches
                                        .into_iter()
                                        .map(|entry| RegistrySearchHit {
                                            provider_id: source.id.clone(),
                                            entry,
                                        })
                                        .collect();
                                    return Ok(Some(RegistryResolveOutcome::Ambiguous {
                                        query: skill_id,
                                        matches: hits,
                                    }));
                                }
                                Ok(mut matches) if matches.len() == 1 => {
                                    let mut entry = matches.remove(0);
                                    provider
                                        .enrich_descriptions(std::slice::from_mut(&mut entry), 1)
                                        .await;
                                    let resolved = ResolvedRegistrySkill {
                                        provider_id: source.id.clone(),
                                        entry,
                                        is_public: true,
                                        from_bare_id: true,
                                    };
                                    match resolved.entry.kind {
                                        RegistryEntryKind::Skill => {
                                            if skill_match.is_none() {
                                                skill_match = Some(resolved);
                                            }
                                        }
                                        RegistryEntryKind::Subagent => {
                                            if subagent_match.is_none() {
                                                subagent_match = Some(resolved);
                                            }
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(e) => errors.push(format!("{}: {e}", source.id)),
                            }
                        }
                    }
                }

                if let (Some(skill), Some(subagent)) = (&skill_match, &subagent_match) {
                    return Ok(Some(RegistryResolveOutcome::Ambiguous {
                        query: skill_id,
                        matches: vec![
                            RegistrySearchHit {
                                provider_id: skill.provider_id.clone(),
                                entry: skill.entry.clone(),
                            },
                            RegistrySearchHit {
                                provider_id: subagent.provider_id.clone(),
                                entry: subagent.entry.clone(),
                            },
                        ],
                    }));
                }

                match expected_kind {
                    Some(expected) => match expected {
                        RegistryEntryKind::Skill => {
                            if let Some(resolved) = skill_match {
                                return Ok(Some(RegistryResolveOutcome::Single(resolved)));
                            }
                            if let Some(resolved) = subagent_match {
                                return Err(Self::registry_kind_mismatch_error(
                                    &resolved.entry,
                                    expected,
                                ));
                            }
                        }
                        RegistryEntryKind::Subagent => {
                            if let Some(resolved) = subagent_match {
                                return Ok(Some(RegistryResolveOutcome::Single(resolved)));
                            }
                            if let Some(resolved) = skill_match {
                                return Err(Self::registry_kind_mismatch_error(
                                    &resolved.entry,
                                    expected,
                                ));
                            }
                        }
                    },
                    None => {
                        if let Some(resolved) = skill_match.or(subagent_match) {
                            return Ok(Some(RegistryResolveOutcome::Single(resolved)));
                        }
                    }
                }
                if !errors.is_empty() {
                    return Err(SkmError::Registry(format!(
                        "could not resolve registry entry '{skill_id}': {}",
                        errors.join("; ")
                    )));
                }
                Err(SkmError::UnknownSkill(skill_id))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RegistriesConfig;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use tempfile::TempDir;

    fn test_paths(tmp: &TempDir) -> AppPaths {
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::create_dir_all(&paths.cache_dir).unwrap();
        paths
    }

    fn source(id: &str, provider: &str, url: &str) -> RegistrySourceConfig {
        RegistrySourceConfig {
            id: id.into(),
            provider: provider.into(),
            url: url.into(),
            ref_name: None,
            enabled: true,
        }
    }

    fn manager(
        paths: &AppPaths,
        sources: Vec<RegistrySourceConfig>,
        enable_public: bool,
    ) -> RegistryManager {
        let config = GlobalConfig {
            registries: RegistriesConfig {
                enable_public,
                sources,
            },
            ..Default::default()
        };
        RegistryManager::new(paths.clone(), &config)
    }

    fn entry(id: &str, source_url: &str) -> RegistryEntry {
        RegistryEntry {
            kind: Default::default(),
            id: id.into(),
            name: format!("{id} name"),
            author: None,
            description: Some(format!("{id} description")),
            installs: None,
            tags: vec!["test".into()],
            source: source_url.into(),
            subpath: Some(format!("skills/{id}")),
            default_ref: Some("main".into()),
            verified: None,
            official: None,
        }
    }

    fn write_catalog(path: &Path, entries: &[RegistryEntry]) {
        let doc = StaticCatalogFile {
            schema_version: 1,
            name: "Test Catalog".into(),
            skills: entries.to_vec(),
        };
        std::fs::write(path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    }

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .output()
            .expect("git failed to start");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn make_bare_catalog_repo(root: &Path, entries: &[RegistryEntry]) -> PathBuf {
        let work = root.join("catalog-work");
        let bare = root.join("catalog.git");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-b", "main"]);
        git(&work, &["config", "user.email", "test@example.com"]);
        git(&work, &["config", "user.name", "Test"]);
        write_catalog(&work.join("catalog.json"), entries);
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "catalog"]);
        git(
            root,
            &[
                "clone",
                "--bare",
                work.to_string_lossy().replace('\\', "/").as_str(),
                bare.to_string_lossy().replace('\\', "/").as_str(),
            ],
        );
        bare
    }

    #[test]
    fn classifies_registry_references_and_git_or_local_sources() {
        assert_eq!(
            classify_source_reference("registry:company/internal-deploy").unwrap(),
            Some(RegistryReference::Explicit {
                provider_id: "company".into(),
                skill_id: "internal-deploy".into(),
            })
        );
        assert_eq!(
            classify_source_reference("internal-deploy").unwrap(),
            Some(RegistryReference::Bare {
                skill_id: "internal-deploy".into(),
            })
        );
        assert!(classify_source_reference("registry:missing-slash").is_err());
        assert!(classify_source_reference("registry:community/owner/repo/").is_err());
        assert!(classify_source_reference("registry:community//caveman").is_err());
        assert!(classify_source_reference("registry:community/owner//caveman").is_err());
        assert_eq!(
            classify_source_reference("registry:a/b/c").unwrap(),
            Some(RegistryReference::Explicit {
                provider_id: "a".into(),
                skill_id: "b/c".into(),
            })
        );
        assert!(classify_source_reference("").is_err());
        for raw in [
            "./skills/foo",
            "../foo",
            "/abs/path",
            "~/skill",
            "github:org/repo",
            "gitlab:org/repo",
            "https://example.com/repo.git",
            "git@github.com:org/repo.git",
            "foo/bar",
        ] {
            assert_eq!(classify_source_reference(raw).unwrap(), None, "{raw}");
        }
    }

    #[tokio::test]
    async fn manager_searches_and_resolves_local_static_catalog() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let catalog_path = tmp.path().join("catalog.json");
        write_catalog(
            &catalog_path,
            &[
                entry("internal-deploy", "github:org/deploy"),
                entry("code-review", "github:org/review"),
            ],
        );
        let mgr = manager(
            &paths,
            vec![source(
                "company",
                "static",
                catalog_path.to_string_lossy().as_ref(),
            )],
            false,
        );

        let hits = mgr.search("deploy", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].provider_id, "company");
        assert_eq!(hits[0].entry.id, "internal-deploy");

        let resolved = mgr
            .resolve_reference(RegistryReference::Bare {
                skill_id: "code-review".into(),
            })
            .await
            .unwrap();
        assert_eq!(resolved.provider_id, "company");
        assert_eq!(resolved.entry.source, "github:org/review");

        let err = mgr
            .resolve_reference(RegistryReference::Bare {
                skill_id: "missing".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, SkmError::UnknownSkill(_)));
        assert!(
            mgr.resolve_source("github:org/repo")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn static_catalog_ambiguous_same_kind_bare_matches_require_specific_id() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let catalog_path = tmp.path().join("catalog.json");
        write_catalog(
            &catalog_path,
            &[
                RegistryEntry {
                    id: "acme/a/shared-skill".into(),
                    name: "shared-skill".into(),
                    ..entry("shared-a", "github:org/a")
                },
                RegistryEntry {
                    id: "acme/b/shared-skill".into(),
                    name: "shared-skill".into(),
                    ..entry("shared-b", "github:org/b")
                },
            ],
        );
        let mgr = manager(
            &paths,
            vec![source(
                "company",
                "static",
                catalog_path.to_string_lossy().as_ref(),
            )],
            false,
        );
        let outcome = mgr
            .resolve_source_detailed_for("shared-skill", Some(RegistryEntryKind::Skill))
            .await
            .unwrap()
            .unwrap();
        match outcome {
            RegistryResolveOutcome::Ambiguous { matches, .. } => {
                assert_eq!(matches.len(), 2);
            }
            RegistryResolveOutcome::Single(_) => panic!("expected same-kind ambiguity"),
        }
        let resolved = mgr
            .resolve_source_detailed_for(
                "registry:company/acme/b/shared-skill",
                Some(RegistryEntryKind::Skill),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(resolved, RegistryResolveOutcome::Single(_)));
    }

    #[tokio::test]
    async fn static_catalog_priority_wins_over_later_ambiguous_catalog() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let primary = tmp.path().join("primary.json");
        let secondary = tmp.path().join("secondary.json");
        write_catalog(
            &primary,
            &[RegistryEntry {
                id: "shared-skill".into(),
                name: "shared-skill".into(),
                ..entry("primary-shared", "github:org/primary")
            }],
        );
        write_catalog(
            &secondary,
            &[
                RegistryEntry {
                    id: "acme/a/shared-skill".into(),
                    name: "shared-skill".into(),
                    ..entry("secondary-a", "github:org/a")
                },
                RegistryEntry {
                    id: "acme/b/shared-skill".into(),
                    name: "shared-skill".into(),
                    ..entry("secondary-b", "github:org/b")
                },
            ],
        );
        let mgr = manager(
            &paths,
            vec![
                source("primary", "static", primary.to_string_lossy().as_ref()),
                source("secondary", "static", secondary.to_string_lossy().as_ref()),
            ],
            false,
        );
        let outcome = mgr
            .resolve_source_detailed_for("shared-skill", Some(RegistryEntryKind::Skill))
            .await
            .unwrap()
            .unwrap();
        match outcome {
            RegistryResolveOutcome::Single(resolved) => {
                assert_eq!(resolved.provider_id, "primary");
                assert_eq!(resolved.entry.id, "shared-skill");
            }
            RegistryResolveOutcome::Ambiguous { .. } => {
                panic!("higher-priority exact match should win")
            }
        }
    }

    #[tokio::test]
    async fn catalog_without_kind_still_lists_skills() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let catalog_path = tmp.path().join("catalog.json");
        std::fs::write(
            &catalog_path,
            serde_json::json!({
                "schema_version": 1,
                "name": "Legacy Catalog",
                "skills": [{
                    "id": "legacy-skill",
                    "name": "Legacy Skill",
                    "description": "Old catalog entry",
                    "source": "github:org/repo",
                    "subpath": "skills/legacy"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mgr = manager(
            &paths,
            vec![source(
                "company",
                "static",
                catalog_path.to_string_lossy().as_ref(),
            )],
            false,
        );
        let hits = mgr.search("legacy", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.kind, RegistryEntryKind::Skill);
        let resolved = mgr
            .resolve_source_detailed_for("legacy-skill", Some(RegistryEntryKind::Subagent))
            .await
            .unwrap_err();
        assert!(
            resolved.to_string().contains("is a skill, not a subagent"),
            "{resolved}"
        );
    }

    #[tokio::test]
    async fn subagent_catalog_entries_resolve_by_kind_and_ask_on_mixed_bare_id() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let catalog_path = tmp.path().join("catalog.json");
        write_catalog(
            &catalog_path,
            &[
                RegistryEntry {
                    kind: RegistryEntryKind::Skill,
                    id: "acme/skill/shared".into(),
                    name: "shared".into(),
                    source: "github:org/skills".into(),
                    subpath: Some("skills/shared".into()),
                    ..entry("shared-skill", "github:org/skills")
                },
                RegistryEntry {
                    kind: RegistryEntryKind::Subagent,
                    id: "acme/subagent/shared".into(),
                    name: "shared".into(),
                    source: "github:org/agents".into(),
                    subpath: Some("agents/shared.md".into()),
                    ..entry("shared-subagent", "github:org/agents")
                },
                entry("solo-skill", "github:org/skills"),
            ],
        );
        let mgr = manager(
            &paths,
            vec![source(
                "company",
                "static",
                catalog_path.to_string_lossy().as_ref(),
            )],
            false,
        );
        let outcome = mgr
            .resolve_source_detailed_for("shared", Some(RegistryEntryKind::Subagent))
            .await
            .unwrap()
            .unwrap();
        match outcome {
            RegistryResolveOutcome::Ambiguous { matches, .. } => {
                assert_eq!(matches.len(), 2);
                assert!(matches.iter().any(|h| h.entry.is_subagent()));
                assert!(
                    matches
                        .iter()
                        .any(|h| h.entry.kind == RegistryEntryKind::Skill)
                );
            }
            RegistryResolveOutcome::Single(_) => panic!("expected mixed-kind ambiguity"),
        }

        let explicit = mgr
            .resolve_source_detailed_for(
                "registry:company/acme/subagent/shared",
                Some(RegistryEntryKind::Subagent),
            )
            .await
            .unwrap()
            .unwrap();
        match explicit {
            RegistryResolveOutcome::Single(resolved) => {
                assert!(resolved.entry.is_subagent());
                assert_eq!(resolved.entry.subpath.as_deref(), Some("agents/shared.md"));
            }
            RegistryResolveOutcome::Ambiguous { .. } => panic!("expected Single"),
        }
        let mismatch = mgr
            .resolve_source_detailed_for(
                "registry:company/acme/subagent/shared",
                Some(RegistryEntryKind::Skill),
            )
            .await
            .unwrap_err();
        assert!(
            mismatch.to_string().contains("is a subagent, not a skill"),
            "{mismatch}"
        );

        let solo = mgr
            .resolve_source_detailed_for("solo-skill", Some(RegistryEntryKind::Skill))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(solo, RegistryResolveOutcome::Single(_)));
    }

    #[tokio::test]
    async fn static_catalog_surfaces_verified_markers() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let catalog_path = tmp.path().join("catalog.json");
        std::fs::write(
            &catalog_path,
            serde_json::json!({
                "schema_version": 1,
                "name": "Verified Catalog",
                "skills": [
                    {
                        "id": "official-skill",
                        "name": "Official Skill",
                        "description": "Official entry",
                        "source": "github:org/official",
                        "subpath": "skills/official",
                        "official": true
                    },
                    {
                        "id": "verified-skill",
                        "name": "Verified Skill",
                        "description": "Verified entry",
                        "source": "github:org/verified",
                        "subpath": "skills/verified",
                        "verified": true
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let mgr = manager(
            &paths,
            vec![source(
                "company",
                "static",
                catalog_path.to_string_lossy().as_ref(),
            )],
            false,
        );
        let official = mgr.search("official", 5).await.unwrap();
        assert_eq!(official[0].entry.trust_marker(), Some("official"));
        let verified = mgr.search("verified", 5).await.unwrap();
        assert_eq!(verified[0].entry.trust_marker(), Some("verified"));
    }

    #[tokio::test]
    async fn static_catalog_supports_toml_files() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let catalog_path = tmp.path().join("catalog.toml");
        std::fs::write(
            &catalog_path,
            r#"
schema_version = 1
name = "TOML Catalog"

[[skills]]
id = "toml-skill"
name = "TOML Skill"
description = "Loaded from toml"
source = "github:org/toml-skill"
subpath = "skills/toml-skill"
default_ref = "main"
"#,
        )
        .unwrap();
        let mgr = manager(
            &paths,
            vec![source(
                "tomlcat",
                "static",
                catalog_path.to_string_lossy().as_ref(),
            )],
            false,
        );
        let hits = mgr.search("toml", 5).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.id, "toml-skill");
        let resolved = mgr
            .resolve_reference(RegistryReference::Bare {
                skill_id: "TOML Skill".into(),
            })
            .await
            .unwrap();
        assert_eq!(resolved.entry.id, "toml-skill");
    }

    #[tokio::test]
    async fn static_catalog_tag_filter_applies_before_limit() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let catalog_path = tmp.path().join("catalog.json");
        let skills: Vec<serde_json::Value> = (0..4)
            .map(|idx| {
                serde_json::json!({
                    "id": format!("skill-{idx}"),
                    "name": format!("Skill {idx}"),
                    "description": format!("Entry {idx}"),
                    "tags": if idx == 3 { vec!["rare"] } else { vec!["common"] },
                    "source": format!("github:org/skill-{idx}")
                })
            })
            .collect();
        std::fs::write(
            &catalog_path,
            serde_json::json!({
                "schema_version": 1,
                "name": "Tagged Catalog",
                "skills": skills
            })
            .to_string(),
        )
        .unwrap();
        let mgr = manager(
            &paths,
            vec![source(
                "tagcat",
                "static",
                catalog_path.to_string_lossy().as_ref(),
            )],
            false,
        );
        let hits = mgr.search_filtered("", Some("rare"), 1).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.id, "skill-3");
    }

    #[tokio::test]
    async fn manager_resolves_bare_references_by_config_order() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let first = tmp.path().join("first.json");
        let second = tmp.path().join("second.json");
        write_catalog(&first, &[entry("shared-skill", "github:first/skill")]);
        write_catalog(&second, &[entry("shared-skill", "github:second/skill")]);

        let mgr = manager(
            &paths,
            vec![
                source("first", "static", first.to_string_lossy().as_ref()),
                source("second", "static", second.to_string_lossy().as_ref()),
            ],
            false,
        );
        let bare = mgr
            .resolve_reference(RegistryReference::Bare {
                skill_id: "shared-skill".into(),
            })
            .await
            .unwrap();
        assert_eq!(bare.provider_id, "first");
        assert_eq!(bare.entry.source, "github:first/skill");

        let explicit = mgr
            .resolve_reference(RegistryReference::Explicit {
                provider_id: "second".into(),
                skill_id: "shared-skill".into(),
            })
            .await
            .unwrap();
        assert_eq!(explicit.provider_id, "second");
        assert_eq!(explicit.entry.source, "github:second/skill");

        // Disabling the first provider makes bare lookup fall through to the second
        let mut first_disabled = source("first", "static", first.to_string_lossy().as_ref());
        first_disabled.enabled = false;
        let mgr2 = manager(
            &paths,
            vec![
                first_disabled,
                source("second", "static", second.to_string_lossy().as_ref()),
            ],
            false,
        );
        let bare2 = mgr2
            .resolve_reference(RegistryReference::Bare {
                skill_id: "shared-skill".into(),
            })
            .await
            .unwrap();
        assert_eq!(bare2.provider_id, "second");

        let bad_provider = mgr
            .resolve_reference(RegistryReference::Explicit {
                provider_id: "nope".into(),
                skill_id: "x".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(bad_provider, SkmError::InvalidArgument(_)));
    }

    #[test]
    fn provider_dispatch_trims_whitespace_like_validation() {
        let community = source("community", " skills_sh ", "https://skills.sh");
        crate::config::validate_registry_provider(&community.provider, &community.id, None)
            .unwrap();
        assert_eq!(
            classify_provider_kind(&community),
            RegistryProviderKind::Community
        );

        let git = source("company", " static_git", "https://example.com/catalog.json");
        crate::config::validate_registry_provider(&git.provider, &git.id, None).unwrap();
        assert!(is_git_catalog_source(
            &git,
            "https://example.com/catalog.json"
        ));
    }

    #[tokio::test]
    async fn manager_rejects_typo_registry_provider_before_network() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let mgr = manager(
            &paths,
            vec![source(
                "company",
                "static_gti",
                "http://127.0.0.1:1/never-fetched.json",
            )],
            false,
        );
        let err = mgr.search("deploy", 5).await.unwrap_err();
        assert_eq!(err.exit_code(), 3);
        let msg = err.to_string();
        assert!(msg.contains("static_gti"), "{msg}");
        assert!(msg.contains("did you mean 'static_git'"), "{msg}");
    }

    #[tokio::test]
    async fn static_description_fallback_reads_skill_md_frontmatter() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let skill_dir = tmp.path().join("skills/described");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: described\ndescription: Frontmatter description fallback\n---\n# Described\n",
        )
        .unwrap();
        let catalog_path = tmp.path().join("catalog.json");
        std::fs::write(
            &catalog_path,
            serde_json::json!({
                "schema_version": 1,
                "name": "Description Catalog",
                "skills": [{
                    "id": "described",
                    "name": "Described",
                    "source": tmp.path().to_string_lossy(),
                    "subpath": "skills/described"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mgr = manager(
            &paths,
            vec![source(
                "company",
                "static",
                catalog_path.to_string_lossy().as_ref(),
            )],
            false,
        );
        let described = mgr.search("described", 5).await.unwrap();
        assert_eq!(
            described[0].entry.description.as_deref(),
            Some("Frontmatter description fallback")
        );
    }

    #[tokio::test]
    async fn static_description_fallback_groups_shared_repo_and_caches_results() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let work = tmp.path().join("skills-work");
        let bare = tmp.path().join("skills.git");
        std::fs::create_dir_all(work.join("skills/one")).unwrap();
        std::fs::create_dir_all(work.join("skills/two")).unwrap();
        std::fs::write(
            work.join("skills/one/SKILL.md"),
            "---\nname: one\ndescription: First shared repo skill\n---\n# One\n",
        )
        .unwrap();
        std::fs::write(
            work.join("skills/two/SKILL.md"),
            "---\nname: two\ndescription: Second shared repo skill\n---\n# Two\n",
        )
        .unwrap();
        git(&work, &["init", "-b", "main"]);
        git(&work, &["config", "user.email", "test@example.com"]);
        git(&work, &["config", "user.name", "Test"]);
        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "skills"]);
        git(
            tmp.path(),
            &[
                "clone",
                "--bare",
                work.to_string_lossy().replace('\\', "/").as_str(),
                bare.to_string_lossy().replace('\\', "/").as_str(),
            ],
        );
        let bare_str = bare.to_string_lossy().replace('\\', "/");
        let catalog_path = tmp.path().join("catalog.json");
        std::fs::write(
            &catalog_path,
            serde_json::json!({
                "schema_version": 1,
                "name": "Repo Catalog",
                "skills": [
                    {
                        "id": "one",
                        "name": "One",
                        "source": bare_str,
                        "subpath": "skills/one",
                        "default_ref": "main"
                    },
                    {
                        "id": "two",
                        "name": "Two",
                        "source": bare_str,
                        "subpath": "skills/two",
                        "default_ref": "main"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let mgr = manager(
            &paths,
            vec![source(
                "repocat",
                "static",
                catalog_path.to_string_lossy().as_ref(),
            )],
            false,
        );
        let hits = mgr.search("", 5).await.unwrap();
        assert_eq!(hits.len(), 2);
        let descriptions: BTreeMap<&str, &str> = hits
            .iter()
            .map(|hit| {
                (
                    hit.entry.id.as_str(),
                    hit.entry.description.as_deref().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(descriptions["one"], "First shared repo skill");
        assert_eq!(descriptions["two"], "Second shared repo skill");
        assert!(static_description_cache_path(&paths).is_file());

        // Cached descriptions let a second search succeed even when the repo is unreachable.
        std::fs::remove_dir_all(&bare).unwrap();
        let cached = mgr.search("", 5).await.unwrap();
        assert_eq!(cached.len(), 2);
        assert!(
            cached
                .iter()
                .all(|hit| hit.entry.description.as_deref().is_some())
        );

        // Bare-id resolution does not pay for extra description fetches.
        let resolved = mgr
            .resolve_reference(RegistryReference::Bare {
                skill_id: "one".into(),
            })
            .await
            .unwrap();
        assert_eq!(resolved.entry.id, "one");
        assert!(resolved.entry.description.is_none());
    }

    #[tokio::test]
    async fn static_description_fallback_caches_fetch_failures() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let missing = tmp.path().join("missing-repo");
        let catalog_path = tmp.path().join("catalog.json");
        std::fs::write(
            &catalog_path,
            serde_json::json!({
                "schema_version": 1,
                "name": "Offline Catalog",
                "skills": [{
                    "id": "offline",
                    "name": "Offline",
                    "source": missing.to_string_lossy(),
                    "subpath": "skills/offline"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mgr = manager(
            &paths,
            vec![source(
                "offlinecat",
                "static",
                catalog_path.to_string_lossy().as_ref(),
            )],
            false,
        );
        let hits = mgr.search("offline", 5).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].entry.description.is_none());

        let cache_raw = std::fs::read_to_string(static_description_cache_path(&paths)).unwrap();
        let cache: serde_json::Value = serde_json::from_str(&cache_raw).unwrap();
        let descriptions = cache["descriptions"].as_object().unwrap();
        assert_eq!(descriptions.len(), 1);
        assert!(
            descriptions
                .values()
                .all(|entry| entry["description"].is_null())
        );
    }

    #[tokio::test]
    async fn static_git_catalog_caches_snapshot_and_falls_back_offline() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let bare =
            make_bare_catalog_repo(tmp.path(), &[entry("cached-skill", "github:org/cached")]);
        let mut src = source(
            "company",
            "static_git",
            &bare.to_string_lossy().replace('\\', "/"),
        );
        src.ref_name = Some("main".into());
        let mgr = manager(&paths, vec![src], false);

        let hits = mgr.search("cached", 5).await.unwrap();
        assert_eq!(hits.len(), 1);
        let cache_path = paths.registry_cache_dir().join("company.json");
        assert!(
            cache_path.is_file(),
            "expected cached snapshot at {}",
            cache_path.display()
        );

        // Delete upstream entirely; snapshot fallback still resolves from cache
        std::fs::remove_dir_all(&bare).unwrap();
        let offline = mgr
            .resolve_reference(RegistryReference::Bare {
                skill_id: "cached-skill".into(),
            })
            .await
            .unwrap();
        assert_eq!(offline.entry.id, "cached-skill");
    }

    #[tokio::test]
    async fn static_http_catalog_caches_snapshot_and_falls_back_offline() {
        let entries = vec![entry("http-skill", "github:org/http-skill")];
        let doc = StaticCatalogFile {
            schema_version: 1,
            name: "HTTP Catalog".into(),
            skills: entries,
        };
        let body = serde_json::to_string(&doc).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let mgr = manager(
            &paths,
            vec![source(
                "httpcat",
                "static",
                &format!("http://{addr}/catalog.json"),
            )],
            false,
        );
        let hits = mgr.search("http", 5).await.unwrap();
        assert_eq!(hits.len(), 1);
        server.join().unwrap();
        let cache_path = paths.registry_cache_dir().join("httpcat.json");
        assert!(cache_path.is_file());

        // Server is gone: snapshot cache answers resolution offline
        let resolved = mgr
            .resolve_reference(RegistryReference::Bare {
                skill_id: "http-skill".into(),
            })
            .await
            .unwrap();
        assert_eq!(resolved.entry.id, "http-skill");
    }

    #[tokio::test]
    async fn community_search_skips_empty_short_queries_and_tag_filters() {
        let provider =
            CommunityIndexProvider::new("community".into(), "http://127.0.0.1:1".into(), true)
                .unwrap();
        assert!(provider.search("", 10).await.unwrap().is_empty());
        assert!(provider.search("a", 10).await.unwrap().is_empty());

        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let mgr = manager(
            &paths,
            vec![source("community", "skills_sh", "http://127.0.0.1:1")],
            true,
        );
        assert!(mgr.search("", 10).await.unwrap().is_empty());
        assert!(mgr.search("a", 10).await.unwrap().is_empty());
        assert!(
            mgr.search_filtered("deploy", Some("infra"), 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn community_provider_caches_search_responses_within_ttl() {
        let entries = vec![entry("community-skill", "github:org/community")];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = serde_json::to_string(&entries).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let tmp = TempDir::new().unwrap();
        let cache_path = tmp.path().join("community.json");
        let provider =
            CommunityIndexProvider::new("community".into(), format!("http://{addr}"), true)
                .unwrap()
                .with_cache(cache_path.clone(), 3600);

        let first = provider.search("deploy", 10).await.unwrap();
        assert_eq!(first.len(), 1);
        server.join().unwrap();

        // With the mock server gone, a second call must be served from the TTL cache
        let second = provider.search("deploy", 10).await.unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, "community-skill");

        // Expiring the cache forces a network attempt, which now fails
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
        value["queries"]["deploy"]["fetched_at"] = serde_json::json!(1);
        std::fs::write(&cache_path, serde_json::to_string(&value).unwrap()).unwrap();
        assert!(provider.search("deploy", 10).await.is_err());

        // Disabled provider never touches network/cache
        let disabled =
            CommunityIndexProvider::new("community".into(), format!("http://{addr}"), false)
                .unwrap();
        assert!(disabled.search("deploy", 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn community_provider_parses_skills_sh_search_response() {
        let body = serde_json::json!({
            "query": "caveman",
            "searchType": "fuzzy",
            "searchVersion": "algolia",
            "skills": [
                {
                    "id": "juliusbrussee/caveman/caveman",
                    "source": "juliusbrussee/caveman",
                    "skillId": "caveman",
                    "name": "caveman",
                    "installs": 683572
                },
                {
                    "id": "mattpocock/skills/caveman",
                    "source": "mattpocock/skills",
                    "skillId": "caveman",
                    "name": "caveman",
                    "installs": 214575
                }
            ],
            "count": 2,
            "duration_ms": 217,
            "timings_ms": {
                "rate_limit": 13.1,
                "retrieval": 205.3,
                "total": 230.6
            },
            "provider_duration_ms": 205.3
        })
        .to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let provider =
            CommunityIndexProvider::new("community".into(), format!("http://{addr}"), true)
                .unwrap();
        let entries = provider.search("caveman", 10).await.unwrap();
        server.join().unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "juliusbrussee/caveman/caveman");
        assert_eq!(entries[0].name, "caveman");
        assert_eq!(entries[0].source, "github:juliusbrussee/caveman");
        assert_eq!(entries[1].id, "mattpocock/skills/caveman");
        assert_eq!(entries[1].source, "github:mattpocock/skills");
        assert!(community_entry_match_rank(&entries[1], "mattpocock/skills/caveman").is_some());
        assert!(community_entry_match_rank(&entries[1], "MattPocock/Skills/caveman").is_some());
        assert!(community_entry_match_rank(&entries[0], "mattpocock/skills/caveman").is_none());
        assert!(community_entry_match_rank(&entries[1], "caveman").is_some());
        assert_eq!(
            parse_explicit_registry_reference("registry:community/mattpocock/skills/caveman")
                .unwrap(),
            Some(RegistryReference::Explicit {
                provider_id: "community".into(),
                skill_id: "mattpocock/skills/caveman".into(),
            })
        );
    }

    #[test]
    fn community_search_parser_handles_nulls_trailing_slashes_and_prefixed_sources() {
        let body = serde_json::json!({
            "skills": [
                {
                    "id": null,
                    "source": "owner/repo/",
                    "skillId": "caveman",
                    "name": null
                },
                {
                    "id": "org/tools/review",
                    "source": "https://github.com/org/tools/",
                    "skillId": "review",
                    "name": "Review"
                },
                {
                    "id": "org/git/deploy",
                    "source": "github:org/git/",
                    "skillId": "deploy",
                    "name": "Deploy"
                },
                {
                    "id": null,
                    "source": null,
                    "skillId": null,
                    "name": "ignored"
                }
            ]
        })
        .to_string();

        let entries = parse_community_search_response(&body, "community").unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].id, "owner/repo/caveman");
        assert_eq!(entries[0].name, "caveman");
        assert_eq!(entries[0].source, "github:owner/repo");
        assert_eq!(entries[1].id, "org/tools/review");
        assert_eq!(entries[1].source, "https://github.com/org/tools");
        assert_eq!(entries[2].id, "org/git/deploy");
        assert_eq!(entries[2].source, "github:org/git");

        // Invalid envelope without "skills" key is rejected
        assert!(parse_community_search_response(r#"{"other":[]}"#, "community").is_err());

        // Exact leaf match takes precedence over display-name match
        let picked = select_community_entry(
            vec![
                RegistryEntry {
                    kind: Default::default(),
                    id: "other/repo/different".into(),
                    name: "caveman".into(),
                    author: None,
                    description: None,
                    installs: None,
                    tags: vec![],
                    source: "github:other/repo".into(),
                    subpath: None,
                    default_ref: None,
                    verified: None,
                    official: None,
                },
                entries[0].clone(),
            ],
            "caveman",
        )
        .unwrap();
        assert_eq!(picked.id, "owner/repo/caveman");
    }

    #[test]
    fn infer_author_and_format_install_count_work() {
        assert_eq!(
            infer_author_from_source("github:anthropics/skills"),
            Some("anthropics".into())
        );
        assert_eq!(
            infer_author_from_source("https://github.com/openai/skills.git"),
            Some("openai".into())
        );
        assert_eq!(
            infer_author_from_source("git@github.com:org/repo.git"),
            Some("org".into())
        );
        assert_eq!(infer_author_from_source("./local/skill"), None);

        assert_eq!(format_install_count(842), "842");
        assert_eq!(format_install_count(999), "999");
        assert_eq!(format_install_count(1_000), "1k");
        assert_eq!(format_install_count(254_393), "254.4k");
        assert_eq!(format_install_count(999_950), "1M");
        assert_eq!(format_install_count(999_999), "1M");
        assert_eq!(format_install_count(1_200_000), "1.2M");
        assert_eq!(format_install_count(2_000_000), "2M");
        assert_eq!(format_install_count(999_950_000), "1B");
    }

    #[test]
    fn sanitize_and_safe_path_reject_terminal_controls_and_traversal() {
        assert_eq!(
            sanitize_remote_text("hi\x1b[31m\u{202E}\n\tworld"),
            "hi[31m world"
        );
        let multi = sanitize_terminal_multiline("line1\r\n\t\x1b[8mHIDDEN\x1b[0m\u{202E}\rbad");
        assert!(!multi.contains('\x1b'), "{multi}");
        assert!(!multi.contains('\r'), "{multi}");
        assert!(!multi.contains('\u{202E}'), "{multi}");
        assert_eq!(
            multi,
            "line1\n\t\\u{1b}[8mHIDDEN\\u{1b}[0m\\u{202e}\\u{d}bad"
        );
        assert!(is_safe_skill_detail_path("anthropics/skills/pdf"));
        assert!(!is_safe_skill_detail_path("owner/%2e%2e/admin"));
        assert!(!is_safe_skill_detail_path("owner/../admin"));
        assert!(!is_safe_skill_detail_path("single"));
    }

    #[test]
    fn parse_skills_sh_description_prefers_ld_json_and_falls_back_to_meta() {
        let with_ld = r#"<html><head>
            <meta name="description" content="Truncated summary&hellip;">
            <script type="application/ld+json">{"@type":"SoftwareApplication","description":"Full PDF\n   toolkit &amp; guide"}</script>
        </head></html>"#;
        assert_eq!(
            parse_skills_sh_description(with_ld),
            Some("Full PDF toolkit &amp; guide".into())
        );

        // Real 3-block layout: SoftwareApplication has no description, WebSite has site tagline.
        let three_blocks_missing_app_desc = r#"<html><head>
            <meta name="description" content="Fallback summary&hellip;">
            <script type="application/ld+json">{"@type":"SoftwareApplication","name":"pdf"}</script>
            <script type="application/ld+json">{"@type":"BreadcrumbList","itemListElement":[]}</script>
            <script type="application/ld+json">{"@type":"WebSite","description":"Discover and install skills for AI agents."}</script>
        </head></html>"#;
        assert_eq!(
            parse_skills_sh_description(three_blocks_missing_app_desc),
            Some("Fallback summary…".into())
        );

        // @graph support
        let graph_ld = r#"<html><head>
            <script type="application/ld+json">{"@graph":[{"@type":"WebSite","description":"Wrong"},{"@type":["Product","SoftwareApplication"],"description":"From graph"}]}</script>
        </head></html>"#;
        assert_eq!(
            parse_skills_sh_description(graph_ld),
            Some("From graph".into())
        );

        // Meta control character entity is stripped
        let meta_only = r#"<html><head>
            <meta content='Read &#27;[31m&amp; edit PDFs &#39;fast&#39;' name='description'/>
        </head></html>"#;
        assert_eq!(
            parse_skills_sh_description(meta_only),
            Some("Read [31m& edit PDFs 'fast'".into())
        );

        assert_eq!(
            parse_skills_sh_description("<html><body></body></html>"),
            None
        );
    }

    #[test]
    fn community_search_response_carries_optional_kind() {
        let entries = parse_community_search_response(
            r#"{"skills":[
                {"id":"acme/tools/reviewer","source":"acme/tools","skillId":"reviewer","name":"Reviewer","kind":"subagent"},
                {"id":"acme/tools/pdf","source":"acme/tools","skillId":"pdf","name":"pdf"}
            ]}"#,
            "community",
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, RegistryEntryKind::Subagent);
        assert_eq!(entries[1].kind, RegistryEntryKind::Skill);
    }

    #[tokio::test]
    async fn community_provider_parses_installs_author_and_caches_descriptions() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let detail_hits = Arc::new(AtomicUsize::new(0));
        let detail_hits_srv = detail_hits.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, content_type, body) = if path.starts_with("/api/search") {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"skills":[
                            {"id":"anthropics/skills/pdf","source":"anthropics/skills","skillId":"pdf","name":"pdf","installs":254393},
                            {"id":"acme/tools/missing","source":"acme/tools","skillId":"missing","name":"missing","installs":42},
                            {"id":"acme/tools/ratelimited","source":"acme/tools","skillId":"ratelimited","name":"ratelimited","installs":10}
                        ]}"#,
                    )
                } else if path == "/anthropics/skills/pdf" {
                    detail_hits_srv.fetch_add(1, Ordering::SeqCst);
                    (
                        "200 OK",
                        "text/html",
                        r#"<html><head><script type="application/ld+json">{"@type":"SoftwareApplication","description":"Read, merge, and extract PDF files."}</script></head></html>"#,
                    )
                } else if path == "/acme/tools/ratelimited" {
                    detail_hits_srv.fetch_add(1, Ordering::SeqCst);
                    ("429 Too Many Requests", "text/plain", "slow down")
                } else {
                    detail_hits_srv.fetch_add(1, Ordering::SeqCst);
                    ("404 Not Found", "text/plain", "not found")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("community.json");
        let provider =
            CommunityIndexProvider::new("community".into(), format!("http://{addr}"), true)
                .unwrap()
                .with_cache(cache_path, 3600);

        let mut entries = provider.search("pdf", 10).await.unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].author.as_deref(), Some("anthropics"));
        assert_eq!(entries[0].installs, Some(254_393));
        assert_eq!(entries[1].author.as_deref(), Some("acme"));
        assert_eq!(entries[1].installs, Some(42));

        provider.enrich_descriptions(&mut entries, 10).await;
        assert_eq!(
            entries[0].description.as_deref(),
            Some("Read, merge, and extract PDF files.")
        );
        assert_eq!(entries[1].description, None);
        assert_eq!(entries[2].description, None);
        assert_eq!(detail_hits.load(Ordering::SeqCst), 3);

        // Second enrich call hits cache for Found and 404 Absent, and retries transient 429.
        let mut second = provider.search("pdf", 10).await.unwrap();
        provider.enrich_descriptions(&mut second, 10).await;
        assert_eq!(
            second[0].description.as_deref(),
            Some("Read, merge, and extract PDF files.")
        );
        assert_eq!(second[1].description, None);
        assert_eq!(second[2].description, None);
        assert_eq!(detail_hits.load(Ordering::SeqCst), 4);

        server.abort();
    }

    #[tokio::test]
    async fn resolve_source_detailed_flags_ambiguous_bare_public_matches() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, ct, body) = if path.starts_with("/api/search") {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"skills":[
                            {"id":"anthropics/skills/pdf","source":"anthropics/skills","skillId":"pdf","name":"pdf","installs":254000},
                            {"id":"openai/skills/pdf","source":"openai/skills","skillId":"pdf","name":"pdf","installs":14500}
                        ]}"#,
                    )
                } else {
                    ("404 Not Found", "text/plain", "not found")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let mgr = manager(
            &paths,
            vec![source("community", "skills_sh", &format!("http://{addr}"))],
            true,
        );

        let outcome = mgr.resolve_source_detailed("pdf").await.unwrap().unwrap();
        match outcome {
            RegistryResolveOutcome::Ambiguous { query, matches } => {
                assert_eq!(query, "pdf");
                assert_eq!(matches.len(), 2);
            }
            RegistryResolveOutcome::Single(_) => panic!("expected Ambiguous for bare 'pdf'"),
        }

        // Qualified ID resolves unambiguously to a single entry.
        let single = mgr
            .resolve_source_detailed("registry:community/anthropics/skills/pdf")
            .await
            .unwrap()
            .unwrap();
        match single {
            RegistryResolveOutcome::Single(resolved) => {
                assert_eq!(resolved.entry.id, "anthropics/skills/pdf");
                assert!(resolved.is_public);
                assert!(!resolved.from_bare_id);
            }
            RegistryResolveOutcome::Ambiguous { .. } => panic!("expected Single"),
        }

        server.abort();
    }

    #[tokio::test]
    async fn manager_resolves_qualified_community_reference_with_fallback_query() {
        let leaf_body = serde_json::json!({
            "skills": [
                {
                    "id": "popular/repo/review",
                    "source": "popular/repo",
                    "skillId": "review",
                    "name": "review"
                }
            ]
        })
        .to_string();
        let qualified_body = serde_json::json!({
            "skills": [
                {
                    "id": "acme/tools/review",
                    "source": "acme/tools",
                    "skillId": "review",
                    "name": "review"
                }
            ]
        })
        .to_string();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let body = if req.contains("q=acme") {
                    &qualified_body
                } else {
                    &leaf_body
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let mgr = manager(
            &paths,
            vec![source("community", "skills_sh", &format!("http://{addr}"))],
            true,
        );

        let resolved = mgr
            .resolve_source("registry:community/Acme/Tools/review")
            .await
            .unwrap()
            .unwrap();
        server.join().unwrap();

        assert_eq!(resolved.provider_id, "community");
        assert_eq!(resolved.entry.id, "acme/tools/review");
        assert_eq!(resolved.entry.source, "github:acme/tools");
    }

    #[tokio::test]
    async fn community_sources_respect_enable_public() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let mgr = manager(
            &paths,
            vec![source("community", "skills_sh", "http://127.0.0.1:1")],
            false,
        );
        // Disabled public registry should not try the unreachable port
        let hits = mgr.search("anything", 5).await.unwrap();
        assert!(hits.is_empty());
        let err = mgr
            .resolve_reference(RegistryReference::Bare {
                skill_id: "anything".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, SkmError::UnknownSkill(_)));
    }
}
