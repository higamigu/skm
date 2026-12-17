use crate::error::{Result, SkmError};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub source: String,
    #[serde(default)]
    pub subpath: Option<String>,
    #[serde(default)]
    pub default_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillSourceSpec {
    pub id: String,
    pub source: String,
    pub subpath: Option<String>,
    pub ref_name: Option<String>,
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
        let parsed: StaticCatalogFile = if self
            .catalog_path
            .extension()
            .and_then(|e| e.to_str())
            == Some("toml")
        {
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
        Ok(parsed.skills)
    }
}

#[async_trait]
impl RegistryProvider for StaticCatalogProvider {
    fn id(&self) -> &str {
        &self.provider_id
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<RegistryEntry>> {
        let q = query.to_ascii_lowercase();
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
            .take(limit)
            .collect())
    }

    async fn resolve(&self, skill_id: &str) -> Result<SkillSourceSpec> {
        let entries = self.load_entries()?;
        let found = entries
            .into_iter()
            .find(|e| e.id == skill_id)
            .ok_or_else(|| SkmError::UnknownSkill(skill_id.to_string()))?;
        Ok(SkillSourceSpec {
            id: found.id,
            source: found.source,
            subpath: found.subpath,
            ref_name: found.default_ref,
        })
    }
}

/// Public community index provider (e.g., `skills.sh`), gated by `registries.enable_public`.
pub struct CommunityIndexProvider {
    pub provider_id: String,
    pub base_url: String,
    pub enabled: bool,
    client: reqwest::Client,
}

impl CommunityIndexProvider {
    pub fn new(provider_id: String, base_url: String, enabled: bool) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(format!("skm/{}", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(8))
            .build()
            .map_err(|e| SkmError::Other(e.into()))?;
        Ok(Self {
            provider_id,
            base_url: base_url.trim_end_matches('/').to_string(),
            enabled,
            client,
        })
    }
}

#[async_trait]
impl RegistryProvider for CommunityIndexProvider {
    fn id(&self) -> &str {
        &self.provider_id
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<RegistryEntry>> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        let url = format!("{}/api/search", self.base_url);
        let resp = self
            .client
            .get(&url)
            .query(&[("q", query), ("limit", &limit.to_string())])
            .send()
            .await
            .map_err(|e| SkmError::Other(e.into()))?;
        if !resp.status().is_success() {
            return Err(SkmError::Other(anyhow::anyhow!(
                "registry '{}' returned HTTP {}",
                self.provider_id,
                resp.status()
            )));
        }
        let entries: Vec<RegistryEntry> = resp
            .json()
            .await
            .map_err(|e| SkmError::Other(e.into()))?;
        Ok(entries.into_iter().take(limit).collect())
    }

    async fn resolve(&self, skill_id: &str) -> Result<SkillSourceSpec> {
        let results = self.search(skill_id, 20).await?;
        let found = results
            .into_iter()
            .find(|e| e.id == skill_id || e.name == skill_id)
            .ok_or_else(|| SkmError::UnknownSkill(skill_id.to_string()))?;
        Ok(SkillSourceSpec {
            id: found.id,
            source: found.source,
            subpath: found.subpath,
            ref_name: found.default_ref,
        })
    }
}
