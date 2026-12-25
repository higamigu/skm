use crate::config::atomic_write;
use crate::error::{Result, SkmError};
use crate::manifest::GitMode;
use crate::store::validate_subpath;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;

static GIT_VERBOSE_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Enables or disables streaming sanitized Git transfer progress to stderr.
pub fn set_verbose_progress(enabled: bool) {
    GIT_VERBOSE_PROGRESS.store(enabled, Ordering::Relaxed);
}

/// Returns whether verbose Git progress streaming is currently enabled.
pub fn verbose_progress_enabled() -> bool {
    GIT_VERBOSE_PROGRESS.load(Ordering::Relaxed)
}
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_INDEX_SEQ: AtomicU64 = AtomicU64::new(0);

/// Validates a Git remote URL/path against option injection and dangerous remote helpers.
pub fn validate_git_source(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(SkmError::InvalidArgument(
            "git source URL cannot be empty".into(),
        ));
    }
    if trimmed.starts_with('-') {
        return Err(SkmError::UnsafePath {
            value: url.to_string(),
            reason: "git source URL cannot start with '-'".into(),
        });
    }
    if trimmed.contains('\0') || trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(SkmError::UnsafePath {
            value: url.to_string(),
            reason: "git source URL contains invalid control characters".into(),
        });
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("ext::") || lower.starts_with("fd::") {
        return Err(SkmError::UnsafePath {
            value: url.to_string(),
            reason: "unsafe git remote helper scheme is not allowed".into(),
        });
    }
    Ok(())
}

/// Validates a Git ref / revision spec against option injection.
pub fn validate_git_ref(ref_spec: &str) -> Result<()> {
    let trimmed = ref_spec.trim();
    if trimmed.is_empty() {
        return Err(SkmError::InvalidArgument("git ref cannot be empty".into()));
    }
    if trimmed.starts_with('-') {
        return Err(SkmError::UnsafePath {
            value: ref_spec.to_string(),
            reason: "git ref cannot start with '-'".into(),
        });
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(SkmError::UnsafePath {
            value: ref_spec.to_string(),
            reason: "git ref contains whitespace or control characters".into(),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSource {
    pub source: String,
    pub ref_name: Option<String>,
    pub subpath: Option<String>,
}

/// Bounded added lines extracted from a `git diff -U0` along with each line's 1-based line
/// number in the new file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffAddedLines {
    pub text: String,
    pub line_numbers: Vec<usize>,
}

fn parse_hunk_new_start(header: &str) -> Option<usize> {
    let after_open = header.strip_prefix("@@ ")?;
    let range_part = after_open.split(" @@").next()?;
    let plus_part = range_part
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix('+'))?;
    let start_str = plus_part.split(',').next()?;
    start_str.parse::<usize>().ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: String,
    pub entry_type: String,
    pub size: Option<u64>,
    pub path: String,
}

impl TreeEntry {
    /// True for regular file blobs (excludes symlinks `120000` and submodules `160000`/`commit`).
    pub fn is_regular_blob(&self) -> bool {
        self.entry_type == "blob" && self.mode != "120000"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Added,
    Modified,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub kind: FileChangeKind,
}

/// Derives a web comparison URL (GitHub or GitLab) between two commits when `source` refers
/// to a supported hosted repository. Returns `None` for local paths, `file://`, or custom hosts
/// when no host map is supplied (see [`upstream_compare_url_with_hosts`]).
pub fn upstream_compare_url(source: &str, old_commit: &str, new_commit: &str) -> Option<String> {
    upstream_compare_url_with_hosts(source, old_commit, new_commit, &BTreeMap::new())
}

/// Like [`upstream_compare_url`], but consults `compare_urls` for self-hosted hosts first.
/// Values can be `github`, `gitlab`, or a template using `{host}`, `{repo}`, `{old}`, `{new}`.
pub fn upstream_compare_url_with_hosts(
    source: &str,
    old_commit: &str,
    new_commit: &str,
    compare_urls: &BTreeMap<String, String>,
) -> Option<String> {
    let old = old_commit.trim();
    let new = new_commit.trim();
    if old.is_empty()
        || new.is_empty()
        || !old.chars().all(|c| c.is_ascii_hexdigit())
        || !new.chars().all(|c| c.is_ascii_hexdigit())
    {
        return None;
    }
    let parsed = parse_source_shorthand(source);
    let normalized = GitClient::normalize_source_url(&parsed.source);
    // Strip embedded credentials (`https://user:pass@host/...`) before host matching.
    let stripped = if let Some(scheme_end) = normalized.find("://") {
        let after_scheme = &normalized[scheme_end + 3..];
        let host_slash = after_scheme.find('/').unwrap_or(after_scheme.len());
        let authority = &after_scheme[..host_slash];
        if let Some(at) = authority.rfind('@') {
            format!(
                "{}{}",
                &normalized[..scheme_end + 3],
                &after_scheme[at + 1..]
            )
        } else {
            normalized
        }
    } else {
        normalized
    };
    let raw = stripped.trim().trim_end_matches('/');

    if let Some(url) = custom_compare_url(raw, old, new, compare_urls) {
        return Some(url);
    }

    // Normalize common GitHub/GitLab forms.
    if let Some(rest) = raw
        .strip_prefix("https://github.com/")
        .or_else(|| raw.strip_prefix("http://github.com/"))
        .or_else(|| raw.strip_prefix("https://www.github.com/"))
        .or_else(|| raw.strip_prefix("http://www.github.com/"))
        .or_else(|| raw.strip_prefix("git@github.com:"))
        .or_else(|| raw.strip_prefix("ssh://github.com/"))
    {
        let repo = rest.trim_end_matches(".git").trim_matches('/');
        let mut segs = repo.split('/');
        let (Some(owner), Some(name), None) = (segs.next(), segs.next(), segs.next()) else {
            return None;
        };
        if is_valid_repo_segment(owner) && is_valid_repo_segment(name) {
            return Some(format!(
                "https://github.com/{owner}/{name}/compare/{old}..{new}"
            ));
        }
        return None;
    }

    if let Some(rest) = raw
        .strip_prefix("https://gitlab.com/")
        .or_else(|| raw.strip_prefix("http://gitlab.com/"))
        .or_else(|| raw.strip_prefix("https://www.gitlab.com/"))
        .or_else(|| raw.strip_prefix("http://www.gitlab.com/"))
        .or_else(|| raw.strip_prefix("git@gitlab.com:"))
        .or_else(|| raw.strip_prefix("ssh://gitlab.com/"))
    {
        // Strip GitLab web tree/blob suffixes (`/-/tree/...`, `/-/blob/...`).
        let base = rest.split_once("/-/").map(|(lhs, _)| lhs).unwrap_or(rest);
        let repo = base.trim_end_matches(".git").trim_matches('/');
        let segs: Vec<&str> = repo.split('/').collect();
        if segs.len() >= 2 && segs.iter().all(|s| is_valid_repo_segment(s)) {
            return Some(format!("https://gitlab.com/{repo}/-/compare/{old}...{new}"));
        }
        return None;
    }

    None
}

struct RemoteRepo {
    scheme: Option<String>,
    host: String,
    repo: String,
}

fn custom_compare_url(
    raw: &str,
    old: &str,
    new: &str,
    compare_urls: &BTreeMap<String, String>,
) -> Option<String> {
    if compare_urls.is_empty() {
        return None;
    }
    let remote = split_remote_host_repo(raw)?;
    let template = lookup_compare_template(compare_urls, &remote.host)?;
    let template = template.trim();
    if template.is_empty() {
        return None;
    }
    let scheme = if remote.scheme.as_deref() == Some("http") {
        "http"
    } else {
        "https"
    };
    if template.eq_ignore_ascii_case("github") {
        if remote.repo.split('/').count() != 2 {
            return None;
        }
        return Some(format!(
            "{scheme}://{}/{}/compare/{old}..{new}",
            remote.host, remote.repo
        ));
    }
    if template.eq_ignore_ascii_case("gitlab") {
        return Some(format!(
            "{scheme}://{}/{}/-/compare/{old}...{new}",
            remote.host, remote.repo
        ));
    }
    if !template.contains("{old}") || !template.contains("{new}") {
        return None;
    }
    Some(
        template
            .replace("{host}", &remote.host)
            .replace("{repo}", &remote.repo)
            .replace("{old}", old)
            .replace("{new}", new),
    )
}

fn strip_port(authority: &str) -> String {
    if let Some((host, port)) = authority.rsplit_once(':')
        && !host.contains(':')
        && !port.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
    {
        return host.to_string();
    }
    authority.to_string()
}

fn split_remote_host_repo(raw: &str) -> Option<RemoteRepo> {
    let (scheme, authority, path) = if let Some(scheme_end) = raw.find("://") {
        let scheme = raw[..scheme_end].to_ascii_lowercase();
        let after = &raw[scheme_end + 3..];
        let (authority, path) = after.split_once('/')?;
        (Some(scheme), authority, path)
    } else {
        let (left, right) = raw.split_once(':')?;
        let host = left.rsplit('@').next().unwrap_or(left);
        // Avoid treating a Windows drive letter (C:\...) as a host.
        if host.len() == 1 && host.chars().all(|c| c.is_ascii_alphabetic()) {
            return None;
        }
        (None, host, right)
    };
    let authority = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .trim()
        .to_string();
    if authority.is_empty() {
        return None;
    }
    // SSH URLs often use a custom port; web compare links should not reuse it.
    let host = match scheme.as_deref() {
        Some("http") | Some("https") | None => authority,
        Some(_) => strip_port(&authority),
    };
    let mut repo_path = path.trim_matches('/').to_string();
    if let Some((lhs, _)) = repo_path.split_once("/-/") {
        repo_path = lhs.to_string();
    }
    let repo = repo_path
        .trim_end_matches(".git")
        .trim_matches('/')
        .to_string();
    if repo.is_empty() {
        return None;
    }
    let segs: Vec<&str> = repo.split('/').collect();
    if segs.len() < 2 || !segs.iter().all(|s| is_valid_repo_segment(s)) {
        return None;
    }
    Some(RemoteRepo { scheme, host, repo })
}

fn lookup_compare_template<'a>(
    compare_urls: &'a BTreeMap<String, String>,
    authority: &str,
) -> Option<&'a str> {
    if let Some((_, value)) = compare_urls
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(authority))
    {
        return Some(value.as_str());
    }
    if let Some((host, _port)) = authority.rsplit_once(':')
        && let Some((_, value)) = compare_urls
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(host))
    {
        return Some(value.as_str());
    }
    None
}

fn is_valid_repo_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn clean_tree_subpath(raw: &str, is_blob: bool) -> Option<String> {
    let trimmed = raw.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if is_blob {
        if trimmed.eq_ignore_ascii_case("SKILL.md") {
            return None;
        }
        if let Some(prefix) = trimmed.strip_suffix("/SKILL.md") {
            let p = prefix.trim_matches('/');
            return if p.is_empty() {
                None
            } else {
                Some(p.to_string())
            };
        }
    }
    Some(trimmed.to_string())
}

/// Parses human-friendly Git source inputs such as:
/// - `owner/repo` or `owner/repo@ref`
/// - `github:owner/repo@ref` or `gitlab:owner/repo@ref`
/// - `https://github.com/owner/repo/tree/<ref>/<subpath>` (or `/blob/.../SKILL.md`)
/// - `https://gitlab.com/owner/repo/-/tree/<ref>/<subpath>`
///
/// Leaves local paths, SSH URLs, and arbitrary Git URLs untouched.
pub fn parse_source_shorthand(raw: &str) -> ParsedSource {
    let trimmed = raw.trim().trim_end_matches('/');

    // GitHub web URL: https://github.com/<owner>/<repo>[/(tree|blob)/<ref>[/<subpath>]]
    if let Some(rest) = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
    {
        let rest = rest
            .split(['?', '#'])
            .next()
            .unwrap_or(rest)
            .trim_end_matches('/');
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() >= 4
            && is_valid_repo_segment(parts[0])
            && is_valid_repo_segment(parts[1])
            && matches!(parts[2], "tree" | "blob")
            && !parts[3].is_empty()
        {
            let owner = parts[0];
            let repo = parts[1].trim_end_matches(".git");
            let ref_name = parts[3].to_string();
            let subpath = if parts.len() > 4 {
                clean_tree_subpath(&parts[4..].join("/"), parts[2] == "blob")
            } else {
                None
            };
            return ParsedSource {
                source: format!("github:{owner}/{repo}"),
                ref_name: Some(ref_name),
                subpath,
            };
        }
        if parts.len() == 2 && is_valid_repo_segment(parts[0]) && is_valid_repo_segment(parts[1]) {
            let owner = parts[0];
            let repo = parts[1].trim_end_matches(".git");
            return ParsedSource {
                source: format!("github:{owner}/{repo}"),
                ref_name: None,
                subpath: None,
            };
        }
    }

    // GitLab web URL: https://gitlab.com/<owner>/<repo>/-/(tree|blob)/<ref>[/<subpath>]
    if let Some(rest) = trimmed
        .strip_prefix("https://gitlab.com/")
        .or_else(|| trimmed.strip_prefix("http://gitlab.com/"))
    {
        let rest = rest
            .split(['?', '#'])
            .next()
            .unwrap_or(rest)
            .trim_end_matches('/');
        if let Some((repo_part, tail)) = rest.split_once("/-/") {
            let tail_parts: Vec<&str> = tail.split('/').collect();
            if tail_parts.len() >= 2
                && matches!(tail_parts[0], "tree" | "blob")
                && !tail_parts[1].is_empty()
                && repo_part.split('/').all(is_valid_repo_segment)
            {
                let repo_clean = repo_part.trim_end_matches(".git");
                let ref_name = tail_parts[1].to_string();
                let subpath = if tail_parts.len() > 2 {
                    clean_tree_subpath(&tail_parts[2..].join("/"), tail_parts[0] == "blob")
                } else {
                    None
                };
                return ParsedSource {
                    source: format!("gitlab:{repo_clean}"),
                    ref_name: Some(ref_name),
                    subpath,
                };
            }
        }
    }

    // github:owner/repo[@ref] or gitlab:owner/repo[@ref]
    for prefix in ["github:", "gitlab:"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            if let Some((repo_part, ref_part)) = rest.split_once('@')
                && !repo_part.is_empty()
                && !ref_part.is_empty()
            {
                return ParsedSource {
                    source: format!("{prefix}{}", repo_part.trim_end_matches(".git")),
                    ref_name: Some(ref_part.to_string()),
                    subpath: None,
                };
            }
            return ParsedSource {
                source: trimmed.to_string(),
                ref_name: None,
                subpath: None,
            };
        }
    }

    // Bare GitHub shorthand: owner/repo or owner/repo@ref
    if !trimmed.starts_with('.')
        && !trimmed.starts_with('/')
        && !trimmed.starts_with('~')
        && !trimmed.contains("://")
        && !trimmed.contains(':')
        && !trimmed.contains('\\')
        && !trimmed.chars().any(char::is_whitespace)
    {
        let (repo_spec, ref_opt) = match trimmed.split_once('@') {
            Some((r, ref_part)) if !ref_part.is_empty() => (r, Some(ref_part.to_string())),
            _ => (trimmed, None),
        };
        let parts: Vec<&str> = repo_spec.split('/').collect();
        if parts.len() == 2 && is_valid_repo_segment(parts[0]) && is_valid_repo_segment(parts[1]) {
            let repo = parts[1].trim_end_matches(".git");
            return ParsedSource {
                source: format!("github:{}/{repo}", parts[0]),
                ref_name: ref_opt,
                subpath: None,
            };
        }
    }

    ParsedSource {
        source: trimmed.to_string(),
        ref_name: None,
        subpath: None,
    }
}

#[derive(Debug, Clone)]
pub struct GitCheckoutResult {
    pub canonical_url: String,
    pub resolved_commit: String,
}

#[derive(Debug, Clone)]
pub struct GitClient {
    pub cache_dir: PathBuf,
    pub github_hosts: BTreeSet<String>,
}

/// Builds the set of hosts allowed to receive `GITHUB_TOKEN`/`GH_TOKEN` for Git HTTPS
/// fetches: `github.com`/`www.github.com` plus hosts configured as `"github"` in
/// `[updates.compare_urls]`.
pub fn configured_github_hosts(compare_urls: &BTreeMap<String, String>) -> BTreeSet<String> {
    let mut hosts = BTreeSet::from(["github.com".to_string(), "www.github.com".to_string()]);
    for (host, style) in compare_urls {
        if !style.trim().eq_ignore_ascii_case("github") {
            continue;
        }
        let trimmed = host.trim();
        let without_scheme = trimmed
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(trimmed);
        let authority = without_scheme
            .split('/')
            .next()
            .unwrap_or("")
            .rsplit('@')
            .next()
            .unwrap_or("");
        let host_only = strip_port(authority).trim().to_ascii_lowercase();
        if !host_only.is_empty() {
            hosts.insert(host_only);
        }
    }
    hosts
}

fn git_github_token_from_values(
    primary: Option<String>,
    fallback: Option<String>,
) -> Option<String> {
    let clean = |value: Option<String>| {
        value
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty() && !v.chars().any(char::is_control))
    };
    clean(primary).or_else(|| clean(fallback))
}

fn git_github_token() -> Option<String> {
    git_github_token_from_values(
        std::env::var("GITHUB_TOKEN").ok(),
        std::env::var("GH_TOKEN").ok(),
    )
}

fn https_github_host(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = strip_port(authority).trim().to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn url_has_embedded_credentials(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.contains('@')
}

fn credential_helper_applies_to_github_hosts(keys: &str, hosts: &BTreeSet<String>) -> bool {
    keys.lines().any(|line| {
        let key = line.trim().to_ascii_lowercase();
        let Some(rest) = key.strip_prefix("credential.") else {
            return false;
        };
        if rest == "helper" {
            return true;
        }
        let Some(scope) = rest.strip_suffix(".helper") else {
            return false;
        };
        hosts.iter().any(|host| {
            let base = format!("https://{}", host.to_ascii_lowercase());
            scope == base || scope.starts_with(&format!("{base}/"))
        })
    })
}

fn git_has_existing_https_auth(
    bare_dir: &Path,
    canonical_url: &str,
    github_hosts: &BTreeSet<String>,
    askpass: Option<&str>,
    extra_envs: &[(&str, &str)],
) -> bool {
    if url_has_embedded_credentials(canonical_url) {
        return true;
    }
    if askpass.is_some_and(|value| !value.trim().is_empty()) {
        return true;
    }
    let bare_str = bare_dir.to_string_lossy();
    let helper_keys = run_git(
        &[
            "--git-dir",
            bare_str.as_ref(),
            "config",
            "--name-only",
            "--get-regexp",
            "^credential.*helper$",
        ],
        None,
        extra_envs,
    )
    .unwrap_or_default();
    if credential_helper_applies_to_github_hosts(&helper_keys, github_hosts) {
        return true;
    }
    run_git(
        &[
            "--git-dir",
            bare_str.as_ref(),
            "config",
            "--get-regexp",
            "^http.*extraheader$",
        ],
        None,
        extra_envs,
    )
    .is_ok_and(|out| !out.trim().is_empty())
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn git_authorization_header(token: &str) -> String {
    let encoded = base64_encode(format!("x-access-token:{token}").as_bytes());
    format!("Authorization: Basic {encoded}")
}

fn git_header_config_env(host: &str, header: &str) -> Vec<(String, String)> {
    let count = match std::env::var("GIT_CONFIG_COUNT") {
        Ok(raw) => match raw.trim().parse::<usize>() {
            Ok(count) => count,
            Err(_) => return Vec::new(),
        },
        Err(_) => 0,
    };
    vec![
        ("GIT_CONFIG_COUNT".to_string(), (count + 1).to_string()),
        (
            format!("GIT_CONFIG_KEY_{count}"),
            format!("http.https://{host}/.extraHeader"),
        ),
        (format!("GIT_CONFIG_VALUE_{count}"), header.to_string()),
    ]
}

fn github_auth_env_for_with(
    bare_dir: &Path,
    canonical_url: &str,
    github_hosts: &BTreeSet<String>,
    token: Option<&str>,
    askpass: Option<&str>,
    extra_envs: &[(&str, &str)],
) -> Vec<(String, String)> {
    let Some(host) = https_github_host(canonical_url) else {
        return Vec::new();
    };
    if !github_hosts.contains(&host) {
        return Vec::new();
    }
    let Some(token) = token
        .map(str::trim)
        .filter(|token| !token.is_empty() && !token.chars().any(char::is_control))
    else {
        return Vec::new();
    };
    if git_has_existing_https_auth(bare_dir, canonical_url, github_hosts, askpass, extra_envs) {
        return Vec::new();
    }
    git_header_config_env(&host, &git_authorization_header(token))
}

fn github_auth_env_for(
    bare_dir: &Path,
    canonical_url: &str,
    github_hosts: &BTreeSet<String>,
    token: Option<&str>,
) -> Vec<(String, String)> {
    let askpass = std::env::var("GIT_ASKPASS").ok();
    github_auth_env_for_with(
        bare_dir,
        canonical_url,
        github_hosts,
        token,
        askpass.as_deref(),
        &[],
    )
}

fn env_refs(envs: &[(String, String)]) -> Vec<(&str, &str)> {
    envs.iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect()
}

impl GitClient {
    pub fn new(cache_dir: PathBuf) -> Self {
        Self {
            cache_dir,
            github_hosts: BTreeSet::from(["github.com".to_string(), "www.github.com".to_string()]),
        }
    }

    pub fn with_github_hosts(mut self, hosts: impl IntoIterator<Item = String>) -> Self {
        self.github_hosts = hosts
            .into_iter()
            .map(|host| host.trim().to_ascii_lowercase())
            .filter(|host| !host.is_empty())
            .collect();
        self
    }

    fn github_auth_env(&self, bare_dir: &Path, canonical_url: &str) -> Vec<(String, String)> {
        github_auth_env_for(
            bare_dir,
            canonical_url,
            &self.github_hosts,
            git_github_token().as_deref(),
        )
    }

    /// Expands shorthands like `github:owner/repo` or `owner/repo` into canonical Git remote URLs.
    pub fn normalize_source_url(source: &str) -> String {
        if let Some(rest) = source.strip_prefix("github:") {
            let trimmed = rest.trim_end_matches(".git");
            return format!("https://github.com/{trimmed}.git");
        }
        if let Some(rest) = source.strip_prefix("gitlab:") {
            let trimmed = rest.trim_end_matches(".git");
            return format!("https://gitlab.com/{trimmed}.git");
        }
        if !Path::new(source).exists() {
            let parsed = parse_source_shorthand(source);
            if let Some(rest) = parsed.source.strip_prefix("github:") {
                let trimmed = rest.trim_end_matches(".git");
                return format!("https://github.com/{trimmed}.git");
            }
            if let Some(rest) = parsed.source.strip_prefix("gitlab:") {
                let trimmed = rest.trim_end_matches(".git");
                return format!("https://gitlab.com/{trimmed}.git");
            }
        }
        source.to_string()
    }

    pub fn cache_repo_path(&self, canonical_url: &str) -> PathBuf {
        let hash = blake3::hash(canonical_url.as_bytes()).to_hex();
        self.cache_dir.join(&hash[..16])
    }

    /// Returns true if the shared bare cache repo for `canonical_url` is a partial clone
    /// configured with a promisor remote.
    pub fn is_promisor_repo(&self, canonical_url: &str) -> bool {
        is_promisor_bare_dir(&self.cache_repo_path(canonical_url))
    }

    /// Returns true if `sha` is already present as a commit in the local bare cache.
    pub fn has_commit(&self, canonical_url: &str, sha: &str) -> bool {
        let bare_dir = self.cache_repo_path(canonical_url);
        bare_dir.exists() && commit_exists(&bare_dir, sha)
    }

    /// Ensures the shared bare cache repo for `canonical_url` has `target` fetched,
    /// returning the resolved 40-char commit SHA.
    pub fn ensure_commit(
        &self,
        raw_source: &str,
        ref_name: Option<&str>,
        pinned_commit: Option<&str>,
        force_fetch: bool,
    ) -> Result<GitCheckoutResult> {
        let canonical_url = Self::normalize_source_url(raw_source);
        validate_git_source(&canonical_url)?;
        if let Some(r) = ref_name {
            validate_git_ref(r)?;
        }
        if let Some(sha) = pinned_commit {
            validate_git_ref(sha)?;
        }
        let bare_dir = self.cache_repo_path(&canonical_url);

        if !bare_dir.exists() {
            std::fs::create_dir_all(&bare_dir)?;
            run_git(
                &[
                    "init",
                    "--bare",
                    "--quiet",
                    "--",
                    bare_dir.to_string_lossy().as_ref(),
                ],
                None,
                &[],
            )?;
            run_git(
                &[
                    "--git-dir",
                    bare_dir.to_string_lossy().as_ref(),
                    "remote",
                    "add",
                    "--",
                    "origin",
                    &canonical_url,
                ],
                None,
                &[],
            )?;
        }

        // Fast-path: pinned commit already present locally and no forced refresh
        if let Some(sha) = pinned_commit
            && !force_fetch
            && commit_exists(&bare_dir, sha)
        {
            return Ok(GitCheckoutResult {
                canonical_url,
                resolved_commit: sha.to_string(),
            });
        }

        let auth_env = self.github_auth_env(&bare_dir, &canonical_url);
        let auth_env_refs = env_refs(&auth_env);

        if let Some(sha) = pinned_commit {
            // Try direct SHA fetch (shallow + blobless first, then plain)
            if fetch_ref(&bare_dir, sha, &auth_env_refs).is_ok() && commit_exists(&bare_dir, sha) {
                return Ok(GitCheckoutResult {
                    canonical_url,
                    resolved_commit: sha.to_string(),
                });
            }
            // Fallback: fetch declared ref (or HEAD) in case remote disallows unadvertised SHA wants
            let fallback_ref = ref_name.unwrap_or("HEAD");
            fetch_full_ref(&bare_dir, fallback_ref, &auth_env_refs)?;
            if commit_exists(&bare_dir, sha) {
                return Ok(GitCheckoutResult {
                    canonical_url,
                    resolved_commit: sha.to_string(),
                });
            }
            return Err(SkmError::Git(format!(
                "pinned commit {sha} could not be fetched from {canonical_url}"
            )));
        }

        // Unpinned: fetch requested ref (or HEAD)
        let target_ref = ref_name.unwrap_or("HEAD");
        fetch_ref(&bare_dir, target_ref, &auth_env_refs)?;
        let resolved_commit = run_git(
            &[
                "--git-dir",
                bare_dir.to_string_lossy().as_ref(),
                "rev-parse",
                "FETCH_HEAD^{commit}",
            ],
            None,
            &[],
        )?
        .trim()
        .to_string();

        Ok(GitCheckoutResult {
            canonical_url,
            resolved_commit,
        })
    }

    /// Lists object IDs referenced by `subpaths` at `commit` that are currently missing
    /// from a promisor bare cache, without triggering any lazy network fetches.
    pub fn missing_objects_for_trees(
        &self,
        canonical_url: &str,
        commit: &str,
        subpaths: &[Option<&str>],
    ) -> Result<Vec<String>> {
        validate_git_ref(commit)?;
        if subpaths.is_empty() {
            return Ok(Vec::new());
        }
        let bare_dir = self.cache_repo_path(canonical_url);
        if !bare_dir.exists() {
            return Err(SkmError::Git(format!(
                "cache repo missing for {canonical_url}"
            )));
        }
        if !is_promisor_bare_dir(&bare_dir) {
            return Ok(Vec::new());
        }

        let mut tree_specs = Vec::with_capacity(subpaths.len());
        for subpath in subpaths {
            let spec = tree_spec_for_subpath(commit, *subpath)?;
            if !tree_specs.contains(&spec) {
                tree_specs.push(spec);
            }
        }

        let bare_str = bare_dir.to_string_lossy().into_owned();
        let mut args: Vec<&str> = vec![
            "--git-dir",
            bare_str.as_str(),
            "rev-list",
            "--objects",
            "--missing=print",
        ];
        for spec in &tree_specs {
            args.push(spec.as_str());
        }

        let raw = run_git(&args, None, &[])?;
        let mut missing = Vec::new();
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix('?')
                && let Some(oid) = rest.split_whitespace().next()
                && !oid.is_empty()
            {
                missing.push(oid.to_string());
            }
        }
        missing.sort();
        missing.dedup();
        Ok(missing)
    }

    /// Batch-prefetches all missing blobs for `subpaths` at `commit` in a promisor cache.
    /// Returns the number of missing objects fetched.
    pub fn prefetch_trees(
        &self,
        canonical_url: &str,
        commit: &str,
        subpaths: &[Option<&str>],
    ) -> Result<usize> {
        let missing = self.missing_objects_for_trees(canonical_url, commit, subpaths)?;
        if missing.is_empty() {
            return Ok(0);
        }
        self.fetch_object_ids(canonical_url, &missing)?;
        Ok(missing.len())
    }

    /// Exports `commit` (optionally scoped to `subpath`) into `dest_dir` with `-c core.autocrlf=false`
    /// and zero mutation of the shared bare cache's HEAD or index.
    pub fn export_tree(
        &self,
        canonical_url: &str,
        commit: &str,
        subpath: Option<&str>,
        dest_dir: &Path,
    ) -> Result<()> {
        let tree_spec = tree_spec_for_subpath(commit, subpath)?;
        let bare_dir = self.cache_repo_path(canonical_url);
        if !bare_dir.exists() {
            return Err(SkmError::Git(format!(
                "cache repo missing for {canonical_url}"
            )));
        }
        std::fs::create_dir_all(dest_dir)?;

        // Batch-prefetch any missing promisor blobs up front with authenticated fetch env
        // so `checkout-index` does not spawn unauthenticated lazy `git fetch` per file.
        self.prefetch_trees(canonical_url, commit, &[subpath])?;

        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_index = bare_dir.join(format!("skm-index-{pid}-{nanos}-{seq}"));
        let idx_str = tmp_index.to_string_lossy().into_owned();
        let mut envs: Vec<(String, String)> = vec![("GIT_INDEX_FILE".to_string(), idx_str)];
        envs.extend(self.github_auth_env(&bare_dir, canonical_url));
        let env_refs = env_refs(&envs);

        let res = (|| -> Result<()> {
            run_git(
                &[
                    "--git-dir",
                    bare_dir.to_string_lossy().as_ref(),
                    "read-tree",
                    &tree_spec,
                ],
                None,
                &env_refs,
            )?;
            run_git(
                &[
                    "-c",
                    "core.autocrlf=false",
                    "--git-dir",
                    bare_dir.to_string_lossy().as_ref(),
                    "--work-tree",
                    dest_dir.to_string_lossy().as_ref(),
                    "checkout-index",
                    "-a",
                    "-f",
                ],
                None,
                &env_refs,
            )?;
            Ok(())
        })();

        let _ = std::fs::remove_file(&tmp_index);
        res
    }

    /// Fetches specific object IDs (e.g. SKILL.md or skill tree blobs) into the shared cache
    /// in bounded batches, preferring `git fetch --stdin` with `fetch.negotiationAlgorithm=noop`
    /// to avoid per-file round-trips and argv limits.
    pub fn fetch_object_ids(&self, canonical_url: &str, oids: &[String]) -> Result<()> {
        if oids.is_empty() {
            return Ok(());
        }
        let mut unique: Vec<&str> = Vec::with_capacity(oids.len());
        for oid in oids {
            validate_git_ref(oid)?;
            unique.push(oid.as_str());
        }
        unique.sort_unstable();
        unique.dedup();

        let bare_dir = self.cache_repo_path(canonical_url);
        if !bare_dir.exists() {
            return Err(SkmError::Git(format!(
                "cache repo missing for {canonical_url}"
            )));
        }

        let auth_env = self.github_auth_env(&bare_dir, canonical_url);
        let auth_env_refs = env_refs(&auth_env);
        if fetch_oids_via_stdin(&bare_dir, &unique, &auth_env_refs).is_ok() {
            return Ok(());
        }

        // Fallback for older Git versions without `fetch --stdin` or remotes needing `--depth 1`.
        let bare_str = bare_dir.to_string_lossy().into_owned();
        for chunk in unique.chunks(200) {
            let mut args: Vec<&str> = vec![
                "--git-dir",
                bare_str.as_str(),
                "fetch",
                "--quiet",
                "--no-tags",
                "--depth",
                "1",
                "--no-write-fetch-head",
                "--",
                "origin",
            ];
            for oid in chunk {
                args.push(oid);
            }
            run_git(&args, None, &auth_env_refs)?;
        }
        Ok(())
    }

    /// Reads multiple `path` files at `commit` using a single `git cat-file --batch` process.
    pub fn read_files_at_commit(
        &self,
        canonical_url: &str,
        commit: &str,
        paths: &[String],
    ) -> Result<Vec<String>> {
        let bare_dir = self.cache_repo_path(canonical_url);
        if !bare_dir.exists() {
            return Err(SkmError::Git(format!(
                "cache repo missing for {canonical_url}"
            )));
        }
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        validate_git_ref(commit)?;
        for p in paths {
            if p.contains('\n') || p.contains('\r') || p.contains('\0') {
                return Err(SkmError::UnsafePath {
                    value: p.clone(),
                    reason: "git file path contains control characters".into(),
                });
            }
        }

        use std::io::Write;
        use std::process::Stdio;
        let auth_env = self.github_auth_env(&bare_dir, canonical_url);
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .arg("--git-dir")
            .arg(&bare_dir)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in &auth_env {
            cmd.env(key, value);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| map_git_spawn_error(e, None, "cat-file --batch"))?;

        let input: String = paths.iter().map(|p| format!("{commit}:{p}\n")).collect();
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| SkmError::Git("failed to open git cat-file stdin".into()))?;
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
        let output = child
            .wait_with_output()
            .map_err(|e| SkmError::Git(format!("failed to read git cat-file output: {e}")))?;
        let _ = writer.join();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SkmError::Git(format_git_failure(
                &["cat-file", "--batch"],
                output.status,
                &stderr,
            )));
        }

        let mut buf = output.stdout.as_slice();
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            let Some(nl) = buf.iter().position(|&b| b == b'\n') else {
                return Err(SkmError::Git(format!(
                    "invalid git cat-file output for {commit}:{path}"
                )));
            };
            let header = String::from_utf8_lossy(&buf[..nl]).into_owned();
            buf = &buf[nl + 1..];
            if header.is_empty()
                || header.ends_with(" missing")
                || header.ends_with(" ambiguous")
                || header.ends_with(" excluded")
            {
                return Err(SkmError::Git(format!(
                    "git object unavailable for {commit}:{path}: {header}"
                )));
            }
            let size: usize = header
                .rsplit(' ')
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| SkmError::Git(format!("invalid git cat-file header: {header}")))?;
            if buf.len() < size {
                return Err(SkmError::Git(format!(
                    "truncated git cat-file content for {commit}:{path}"
                )));
            }
            out.push(String::from_utf8_lossy(&buf[..size]).into_owned());
            buf = &buf[size..];
            if buf.first() == Some(&b'\n') {
                buf = &buf[1..];
            }
        }
        Ok(out)
    }

    /// Reads multiple `path` files at `commit` using `git cat-file --batch`, returning
    /// `None` for individual missing/ambiguous/excluded entries without aborting the batch.
    pub fn read_files_at_commit_best_effort(
        &self,
        canonical_url: &str,
        commit: &str,
        paths: &[String],
    ) -> Result<Vec<Option<String>>> {
        let bare_dir = self.cache_repo_path(canonical_url);
        if !bare_dir.exists() {
            return Err(SkmError::Git(format!(
                "cache repo missing for {canonical_url}"
            )));
        }
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        validate_git_ref(commit)?;
        for p in paths {
            if p.contains('\n') || p.contains('\r') || p.contains('\0') {
                return Err(SkmError::UnsafePath {
                    value: p.clone(),
                    reason: "git file path contains control characters".into(),
                });
            }
        }

        use std::io::Write;
        use std::process::Stdio;
        let auth_env = self.github_auth_env(&bare_dir, canonical_url);
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .arg("--git-dir")
            .arg(&bare_dir)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in &auth_env {
            cmd.env(key, value);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| map_git_spawn_error(e, None, "cat-file --batch"))?;

        let input: String = paths.iter().map(|p| format!("{commit}:{p}\n")).collect();
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| SkmError::Git("failed to open git cat-file stdin".into()))?;
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
        let output = child
            .wait_with_output()
            .map_err(|e| SkmError::Git(format!("failed to read git cat-file output: {e}")))?;
        let _ = writer.join();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SkmError::Git(format_git_failure(
                &["cat-file", "--batch"],
                output.status,
                &stderr,
            )));
        }

        let mut buf = output.stdout.as_slice();
        let mut out = Vec::with_capacity(paths.len());
        for path in paths {
            let Some(nl) = buf.iter().position(|&b| b == b'\n') else {
                return Err(SkmError::Git(format!(
                    "invalid git cat-file output for {commit}:{path}"
                )));
            };
            let header = String::from_utf8_lossy(&buf[..nl]).into_owned();
            buf = &buf[nl + 1..];
            if header.is_empty()
                || header.ends_with(" missing")
                || header.ends_with(" ambiguous")
                || header.ends_with(" excluded")
            {
                out.push(None);
                continue;
            }
            let size: usize = header
                .rsplit(' ')
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| SkmError::Git(format!("invalid git cat-file header: {header}")))?;
            if buf.len() < size {
                return Err(SkmError::Git(format!(
                    "truncated git cat-file content for {commit}:{path}"
                )));
            }
            out.push(Some(String::from_utf8_lossy(&buf[..size]).into_owned()));
            buf = &buf[size..];
            if buf.first() == Some(&b'\n') {
                buf = &buf[1..];
            }
        }
        Ok(out)
    }

    /// Reads at most `max_bytes` from `commit:path` via `git cat-file blob`, stopping early
    /// so oversized scripts are partially inspectable without buffering huge blobs in memory.
    pub fn read_file_prefix_at_commit_best_effort(
        &self,
        canonical_url: &str,
        commit: &str,
        path: &str,
        max_bytes: usize,
    ) -> Result<Option<String>> {
        let bare_dir = self.cache_repo_path(canonical_url);
        if !bare_dir.exists() {
            return Err(SkmError::Git(format!(
                "cache repo missing for {canonical_url}"
            )));
        }
        validate_git_ref(commit)?;
        if path.contains('\n') || path.contains('\r') || path.contains('\0') {
            return Err(SkmError::UnsafePath {
                value: path.to_string(),
                reason: "git file path contains control characters".into(),
            });
        }

        use std::io::Read;
        use std::process::Stdio;
        let auth_env = self.github_auth_env(&bare_dir, canonical_url);
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .arg("--git-dir")
            .arg(&bare_dir)
            .args(["cat-file", "blob", &format!("{commit}:{path}")])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (key, value) in &auth_env {
            cmd.env(key, value);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| map_git_spawn_error(e, None, "cat-file blob"))?;
        let mut buf = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            let mut limited = stdout.take((max_bytes as u64).saturating_add(1));
            let _ = limited.read_to_end(&mut buf);
        }
        let truncated = buf.len() > max_bytes;
        if truncated {
            buf.truncate(max_bytes);
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        let status = child
            .wait()
            .map_err(|e| SkmError::Git(format!("failed to wait on git cat-file blob: {e}")))?;
        if !status.success() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
    }

    /// Reads up to `max_bytes` of added lines from `git diff -U0 <old> <new> -- <file_path>`,
    /// returning the joined text and each line's 1-based line number in the new file.
    /// Used to inspect additions inside oversized modified scripts with bounded memory.
    pub fn read_diff_added_lines_at_commit(
        &self,
        canonical_url: &str,
        old_commit: &str,
        new_commit: &str,
        file_path: &str,
        max_bytes: usize,
    ) -> Result<Option<DiffAddedLines>> {
        validate_git_ref(old_commit)?;
        validate_git_ref(new_commit)?;
        let clean = validate_subpath(file_path)?;
        let rel_slash = clean
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if rel_slash.is_empty() {
            return Ok(None);
        }

        let bare_dir = self.cache_repo_path(canonical_url);
        if !bare_dir.exists() {
            return Err(SkmError::Git(format!(
                "cache repo missing for {canonical_url}"
            )));
        }

        use std::io::{BufRead, BufReader};
        let auth_env = self.github_auth_env(&bare_dir, canonical_url);
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "-c",
                "core.quotePath=false",
                "-c",
                "diff.suppressBlankEmpty=false",
                "--literal-pathspecs",
            ])
            .arg("--git-dir")
            .arg(&bare_dir)
            .args([
                "diff",
                "--text",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--inter-hunk-context=0",
                "-U0",
                old_commit,
                new_commit,
                "--",
                &rel_slash,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (key, value) in &auth_env {
            cmd.env(key, value);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| map_git_spawn_error(e, None, "diff -U0"))?;
        let mut added = String::new();
        let mut line_numbers = Vec::new();
        let mut hit_limit = false;
        if let Some(stdout) = child.stdout.take() {
            let mut reader = BufReader::new(stdout);
            let line_cap = max_bytes.saturating_add(64).max(1024);
            let max_stdout_bytes = max_bytes.saturating_mul(64).max(4 * 1024 * 1024);
            let mut total_read = 0usize;
            let mut raw_line = Vec::new();
            let mut in_hunk = false;
            let mut current_new_line = 0usize;

            loop {
                if total_read >= max_stdout_bytes {
                    hit_limit = true;
                    break;
                }
                raw_line.clear();
                let n = (&mut reader)
                    .take(line_cap as u64)
                    .read_until(b'\n', &mut raw_line)
                    .unwrap_or(0);
                if n == 0 {
                    break;
                }
                total_read = total_read.saturating_add(n);
                let truncated_line = n == line_cap && !raw_line.ends_with(b"\n");

                let line = String::from_utf8_lossy(&raw_line);
                if line.starts_with("diff --git ") {
                    in_hunk = false;
                } else if line.starts_with("@@ ") {
                    if let Some(start) = parse_hunk_new_start(&line) {
                        current_new_line = start;
                        in_hunk = true;
                    } else {
                        in_hunk = false;
                    }
                } else if in_hunk {
                    if let Some(rest) = line.strip_prefix('+') {
                        if added.len() >= max_bytes {
                            hit_limit = true;
                            break;
                        }
                        if !added.is_empty() && !added.ends_with('\n') {
                            added.push('\n');
                        }
                        if added.len() + rest.len() > max_bytes {
                            let remain = max_bytes.saturating_sub(added.len());
                            if remain > 0 {
                                let cut = rest.floor_char_boundary(remain);
                                if cut > 0 {
                                    added.push_str(&rest[..cut]);
                                    line_numbers.push(current_new_line);
                                }
                            }
                            hit_limit = true;
                            break;
                        }
                        added.push_str(rest);
                        line_numbers.push(current_new_line);
                        current_new_line = current_new_line.saturating_add(1);
                        if truncated_line {
                            hit_limit = true;
                            break;
                        }
                    } else if line.starts_with(' ') {
                        current_new_line = current_new_line.saturating_add(1);
                    } else if !line.starts_with('-') && !line.starts_with('\\') {
                        in_hunk = false;
                    }
                }

                // Drain the remainder of an overlong non-added line without allocating.
                if truncated_line {
                    loop {
                        if total_read >= max_stdout_bytes {
                            hit_limit = true;
                            break;
                        }
                        let Ok(buf) = reader.fill_buf() else {
                            break;
                        };
                        if buf.is_empty() {
                            break;
                        }
                        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                            let consume = pos + 1;
                            reader.consume(consume);
                            total_read = total_read.saturating_add(consume);
                            break;
                        }
                        let consume = buf.len();
                        reader.consume(consume);
                        total_read = total_read.saturating_add(consume);
                    }
                    if hit_limit {
                        break;
                    }
                }
            }
        }
        if hit_limit {
            let _ = child.kill();
            let _ = child.wait();
        } else {
            let status = child
                .wait()
                .map_err(|e| SkmError::Git(format!("failed to wait on git diff -U0: {e}")))?;
            if !status.success() {
                return Ok(None);
            }
        }
        Ok((!added.is_empty()).then_some(DiffAddedLines {
            text: added,
            line_numbers,
        }))
    }

    /// Lists tree entries (mode, type, byte size, unquoted path) under `subpath` (or repo root)
    /// at `commit` using `git ls-tree -r -z --long --full-tree`.
    pub fn list_tree_entries(
        &self,
        canonical_url: &str,
        commit: &str,
        subpath: Option<&str>,
    ) -> Result<Vec<TreeEntry>> {
        validate_git_ref(commit)?;
        let bare_dir = self.cache_repo_path(canonical_url);
        if !bare_dir.exists() {
            return Err(SkmError::Git(format!(
                "cache repo missing for {canonical_url}"
            )));
        }
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .arg("--git-dir")
            .arg(&bare_dir)
            .args(["ls-tree", "-r", "-z", "--long", "--full-tree", commit]);
        if let Some(sub) = subpath
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != ".")
        {
            let clean = validate_subpath(sub)?;
            let rel_slash = clean
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if !rel_slash.is_empty() {
                cmd.arg("--").arg(rel_slash);
            }
        }
        let output = cmd
            .output()
            .map_err(|e| map_git_spawn_error(e, None, "ls-tree -r -z --long --full-tree"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SkmError::Git(format_git_failure(
                &["ls-tree", "-r", "-z", "--long", "--full-tree"],
                output.status,
                &stderr,
            )));
        }

        let mut entries = Vec::new();
        for record in output.stdout.split(|&b| b == 0) {
            if record.is_empty() {
                continue;
            }
            let Some(tab_pos) = record.iter().position(|&b| b == b'\t') else {
                continue;
            };
            let meta = String::from_utf8_lossy(&record[..tab_pos]);
            let path = String::from_utf8_lossy(&record[tab_pos + 1..]).into_owned();
            let mut parts = meta.split_whitespace();
            let Some(mode) = parts.next() else {
                continue;
            };
            let Some(entry_type) = parts.next() else {
                continue;
            };
            let _oid = parts.next();
            let size = parts.next().and_then(|s| s.parse::<u64>().ok());
            entries.push(TreeEntry {
                mode: mode.to_string(),
                entry_type: entry_type.to_string(),
                size,
                path,
            });
        }
        Ok(entries)
    }

    /// Lists file paths under `subpath` (or the repo root) at `commit` using `git ls-tree -z`.
    pub fn list_tree_files(
        &self,
        canonical_url: &str,
        commit: &str,
        subpath: Option<&str>,
    ) -> Result<Vec<String>> {
        Ok(self
            .list_tree_entries(canonical_url, commit, subpath)?
            .into_iter()
            .map(|e| e.path)
            .collect())
    }

    /// Computes added, modified, and removed file paths between `old_commit` and `new_commit`
    /// under `subpath` (or the repository root) using `git diff-tree -r -z --no-renames --name-status`.
    pub fn diff_tree_status(
        &self,
        canonical_url: &str,
        old_commit: &str,
        new_commit: &str,
        subpath: Option<&str>,
    ) -> Result<Vec<FileChange>> {
        validate_git_ref(old_commit)?;
        validate_git_ref(new_commit)?;
        let bare_dir = self.cache_repo_path(canonical_url);
        if !bare_dir.exists() {
            return Err(SkmError::Git(format!(
                "cache repo missing for {canonical_url}"
            )));
        }
        let auth_env = self.github_auth_env(&bare_dir, canonical_url);
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .arg("--git-dir")
            .arg(&bare_dir)
            .args([
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--name-status",
                old_commit,
                new_commit,
            ]);
        for (key, value) in &auth_env {
            cmd.env(key, value);
        }
        if let Some(sub) = subpath
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != ".")
        {
            let clean = validate_subpath(sub)?;
            let rel_slash = clean
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if !rel_slash.is_empty() {
                cmd.arg("--").arg(rel_slash);
            }
        }
        let output = cmd.output().map_err(|e| {
            map_git_spawn_error(e, None, "diff-tree -r -z --no-renames --name-status")
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SkmError::Git(format_git_failure(
                &["diff-tree", "-r", "-z", "--no-renames", "--name-status"],
                output.status,
                &stderr,
            )));
        }

        let mut tokens = output.stdout.split(|&b| b == 0).filter(|s| !s.is_empty());
        let mut changes = Vec::new();
        while let (Some(status_bytes), Some(path_bytes)) = (tokens.next(), tokens.next()) {
            let status = status_bytes.first().copied().unwrap_or(b'M');
            let kind = match status {
                b'A' => FileChangeKind::Added,
                b'D' => FileChangeKind::Removed,
                _ => FileChangeKind::Modified,
            };
            let path = String::from_utf8_lossy(path_bytes).into_owned();
            changes.push(FileChange { path, kind });
        }
        Ok(changes)
    }

    /// Computes a bounded unified diff (`-U3 --no-color`) for a single `file_path` between
    /// `old_commit` and `new_commit`, returning `(diff_text, was_truncated)`.
    pub fn diff_file_between_commits(
        &self,
        canonical_url: &str,
        old_commit: &str,
        new_commit: &str,
        file_path: &str,
    ) -> Result<(String, bool)> {
        const MAX_DIFF_LINES: usize = 80;
        const MAX_DIFF_CHARS: usize = 8_000;

        validate_git_ref(old_commit)?;
        validate_git_ref(new_commit)?;
        let clean = validate_subpath(file_path)?;
        let rel_slash = clean
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if rel_slash.is_empty() {
            return Ok((String::new(), false));
        }

        let bare_dir = self.cache_repo_path(canonical_url);
        if !bare_dir.exists() {
            return Err(SkmError::Git(format!(
                "cache repo missing for {canonical_url}"
            )));
        }
        let auth_env = self.github_auth_env(&bare_dir, canonical_url);
        let mut cmd = Command::new("git");
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .args(["-c", "core.quotePath=false"])
            .arg("--git-dir")
            .arg(&bare_dir)
            .args([
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "-U3",
                old_commit,
                new_commit,
                "--",
                &rel_slash,
            ]);
        for (key, value) in &auth_env {
            cmd.env(key, value);
        }
        let output = cmd
            .output()
            .map_err(|e| map_git_spawn_error(e, None, "diff --no-color -U3"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SkmError::Git(format_git_failure(
                &["diff", "--no-color", "-U3"],
                output.status,
                &stderr,
            )));
        }

        let raw = String::from_utf8_lossy(&output.stdout);
        let mut out = String::new();
        let mut line_count = 0usize;
        let mut char_count = 0usize;
        let mut truncated = false;

        for line in raw.lines() {
            // Skip verbose header metadata lines that add clutter in terminal/TUI modals.
            if line.starts_with("diff --git ")
                || line.starts_with("index ")
                || line.starts_with("old mode ")
                || line.starts_with("new mode ")
                || line.starts_with("new file mode ")
                || line.starts_with("deleted file mode ")
            {
                continue;
            }
            if line_count >= MAX_DIFF_LINES {
                truncated = true;
                break;
            }
            let sep = usize::from(!out.is_empty());
            let lchars = line.chars().count();
            if char_count + sep + lchars > MAX_DIFF_CHARS {
                let rem = MAX_DIFF_CHARS.saturating_sub(char_count + sep);
                if rem > 0 {
                    if sep > 0 {
                        out.push('\n');
                    }
                    let clipped: String = line.chars().take(rem).collect();
                    out.push_str(&clipped);
                }
                truncated = true;
                break;
            }
            if sep > 0 {
                out.push('\n');
                char_count += 1;
            }
            out.push_str(line);
            char_count += lchars;
            line_count += 1;
        }
        Ok((out, truncated))
    }

    /// Reads a single file (e.g. `preset.toml`) at `commit:file_path` from the shared bare cache.
    pub fn show_file(&self, canonical_url: &str, commit: &str, file_path: &str) -> Result<String> {
        validate_git_ref(commit)?;
        let bare_dir = self.cache_repo_path(canonical_url);
        let clean = validate_subpath(file_path)?;
        let rel_slash = clean
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let auth_env = self.github_auth_env(&bare_dir, canonical_url);
        let auth_env_refs = env_refs(&auth_env);
        run_git(
            &[
                "--git-dir",
                bare_dir.to_string_lossy().as_ref(),
                "show",
                &format!("{commit}:{rel_slash}"),
            ],
            None,
            &auth_env_refs,
        )
    }
}

fn is_promisor_bare_dir(bare_dir: &Path) -> bool {
    std::fs::read_to_string(bare_dir.join("config"))
        .map(|cfg| cfg.contains("promisor = true"))
        .unwrap_or(false)
}

fn tree_spec_for_subpath(commit: &str, subpath: Option<&str>) -> Result<String> {
    validate_git_ref(commit)?;
    let clean_sub = match subpath {
        Some(s) if !s.trim().is_empty() && s.trim() != "." => Some(validate_subpath(s)?),
        _ => None,
    };
    Ok(match &clean_sub {
        Some(rel) => {
            let rel_slash = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if rel_slash.is_empty() {
                format!("{commit}^{{tree}}")
            } else {
                format!("{commit}:{rel_slash}")
            }
        }
        None => format!("{commit}^{{tree}}"),
    })
}

fn fetch_oids_via_stdin(bare_dir: &Path, oids: &[&str], extra_envs: &[(&str, &str)]) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;

    let bare_str = bare_dir.to_string_lossy();
    let args = [
        "-c",
        "core.autocrlf=false",
        "-c",
        "fetch.negotiationAlgorithm=noop",
        "--git-dir",
        bare_str.as_ref(),
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--recurse-submodules=no",
        "--stdin",
        "--",
        "origin",
    ];
    for chunk in oids.chunks(2000) {
        let mut child = Command::new("git");
        child
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_envs {
            child.env(k, v);
        }
        let mut child = child
            .spawn()
            .map_err(|e| map_git_spawn_error(e, None, "fetch --stdin"))?;

        let mut input = String::with_capacity(chunk.len() * 41);
        for oid in chunk {
            input.push_str(oid);
            input.push('\n');
        }
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| SkmError::Git("failed to open git fetch stdin".into()))?;
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
        let output = child
            .wait_with_output()
            .map_err(|e| SkmError::Git(format!("failed to wait for git fetch --stdin: {e}")))?;
        let _ = writer.join();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SkmError::Git(format_git_failure(
                &args,
                output.status,
                &stderr,
            )));
        }
    }
    Ok(())
}

fn commit_exists(bare_dir: &Path, sha: &str) -> bool {
    run_git(
        &[
            "--git-dir",
            bare_dir.to_string_lossy().as_ref(),
            "cat-file",
            "-e",
            &format!("{sha}^{{commit}}"),
        ],
        None,
        &[],
    )
    .is_ok()
}

fn fetch_ref(bare_dir: &Path, ref_spec: &str, extra_envs: &[(&str, &str)]) -> Result<()> {
    validate_git_ref(ref_spec)?;
    // Try treeless shallow fetch first; fall back to standard shallow fetch if remote doesn't support partial clone
    let bare_str = bare_dir.to_string_lossy();
    let fast = run_git_inner(
        &[
            "-c",
            "core.autocrlf=false",
            "--git-dir",
            bare_str.as_ref(),
            "fetch",
            "--quiet",
            "--depth",
            "1",
            "--filter=blob:none",
            "--",
            "origin",
            ref_spec,
        ],
        None,
        extra_envs,
        true,
    );
    if fast.is_ok() {
        return Ok(());
    }
    run_git(
        &[
            "-c",
            "core.autocrlf=false",
            "--git-dir",
            bare_str.as_ref(),
            "fetch",
            "--quiet",
            "--depth",
            "1",
            "--",
            "origin",
            ref_spec,
        ],
        None,
        extra_envs,
    )?;
    Ok(())
}

fn fetch_full_ref(bare_dir: &Path, ref_spec: &str, extra_envs: &[(&str, &str)]) -> Result<()> {
    validate_git_ref(ref_spec)?;
    let bare_str = bare_dir.to_string_lossy();
    run_git(
        &[
            "-c",
            "core.autocrlf=false",
            "--git-dir",
            bare_str.as_ref(),
            "fetch",
            "--quiet",
            "--",
            "origin",
            ref_spec,
        ],
        None,
        extra_envs,
    )?;
    Ok(())
}

/// Returns an OS-appropriate plain-language hint for installing Git.
pub fn git_install_guidance() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Install Git with: `xcode-select --install` (or `brew install git`)."
    }
    #[cfg(target_os = "windows")]
    {
        "Install Git with: `winget install Git.Git` (or download from https://git-scm.com/downloads)."
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "Install Git using your package manager (for example `sudo apt install git`, `sudo dnf install git`, or `sudo pacman -S git`)."
    }
}

/// Returns the byte index of the `@` terminating embedded userinfo in the portion of a URL
/// immediately following `scheme://` (up to the end of the URL token).
///
/// Handles both standard RFC 3986 userinfo and passwords containing unescaped `/`, `?`, or `#`
/// (e.g. `bot:ab/cd@git.example.com/org/repo.git`), while preserving non-credential `@` in
/// paths or `@ref` suffixes (e.g. `github.com/org/repo@main`, `example.com/@scope/repo`).
fn find_url_userinfo_at(url_span: &str) -> Option<usize> {
    let first_delim = url_span.find(['/', '?', '#']).unwrap_or(url_span.len());
    let prefix = &url_span[..first_delim];

    let prefix_has_colon = prefix.find(':').is_some_and(|colon| {
        let before = &prefix[..colon];
        let after = &prefix[colon + 1..];
        let after_is_port = !after.is_empty() && after.chars().all(|c| c.is_ascii_digit());
        let before_is_host =
            before.contains('.') || before == "localhost" || before.starts_with('[');
        !(after_is_port && before_is_host)
    });

    if prefix_has_colon {
        // Prefer the rightmost `@` followed by a host+path segment (handles passwords with `@`,
        // `/`, `?`, or `#` without swallowing a trailing `@ref` on the repo path).
        let with_path = url_span
            .match_indices('@')
            .rfind(|(idx, _)| {
                let after = &url_span[idx + 1..];
                !after.is_empty() && !after.starts_with('/') && after.contains('/')
            })
            .map(|(idx, _)| idx);
        if with_path.is_some() {
            return with_path;
        }
        if let Some(at) = url_span.rfind('@') {
            let after = &url_span[at + 1..];
            if !after.is_empty() && !after.starts_with('/') {
                return Some(at);
            }
        }
    }

    if let Some(at) = prefix.rfind('@') {
        return Some(at);
    }

    // `first.last:12/34@host/...` reads as `host:port/path` up to the first `/`, so the check
    // above lets it through. Still redact when a later `@` is preceded by password text (not a
    // `/`) and followed by a host and path.
    if prefix.contains(':')
        && let Some((at, _)) = url_span.match_indices('@').rfind(|(idx, _)| {
            let before = &url_span[first_delim..*idx];
            let after = &url_span[idx + 1..];
            !before.ends_with('/')
                && after.split_once('/').is_some_and(|(host, _)| {
                    host.contains('.') || host == "localhost" || host.starts_with('[')
                })
        })
    {
        return Some(at);
    }

    // Bare token containing `/` without `:` (e.g. `tok/en@git.example.com/org/repo`)
    if !prefix.is_empty()
        && !prefix.contains('.')
        && prefix != "localhost"
        && !prefix.starts_with('[')
        && let Some(at) = url_span.rfind('@')
    {
        let after = &url_span[at + 1..];
        let host = after.split('/').next().unwrap_or("");
        if host.contains('.') || host == "localhost" {
            return Some(at);
        }
    }

    None
}

/// Strips scheme and embedded credentials from a single URL/source string for concise display
/// (e.g. `https://bot:ab/cd@git.example.com/org/repo.git` -> `git.example.com/org/repo`).
pub fn strip_url_scheme_and_credentials(source: &str) -> String {
    let without_scheme = if let Some(rest) = source
        .strip_prefix("https://")
        .or_else(|| source.strip_prefix("http://"))
        .or_else(|| source.strip_prefix("ssh://"))
    {
        if let Some(at_pos) = find_url_userinfo_at(rest) {
            &rest[at_pos + 1..]
        } else {
            rest
        }
    } else {
        source
    };
    without_scheme
        .strip_suffix(".git")
        .unwrap_or(without_scheme)
        .to_string()
}

/// Redacts embedded userinfo credentials from `scheme://user:pass@host/...` URLs
/// inside text so secrets are never echoed in error or progress output.
pub fn sanitize_git_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = scheme_pos + 3;
        out.push_str(&rest[..after_scheme]);
        rest = &rest[after_scheme..];

        let mut url_end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '<' | '>' | ')'))
            .unwrap_or(rest.len());
        // Stop before a second `scheme://` in the same token (e.g. comma-joined URLs) so the
        // next loop iteration redacts it on its own.
        if let Some(next_scheme) = rest[..url_end].find("://") {
            let scheme_start = rest[..next_scheme]
                .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
                .map_or(0, |i| i + 1);
            if scheme_start > 0 {
                url_end = scheme_start;
            }
        }
        let url_span = &rest[..url_end];
        if let Some(at_pos) = find_url_userinfo_at(url_span) {
            out.push_str("***@");
            out.push_str(&url_span[at_pos + 1..]);
        } else {
            out.push_str(url_span);
        }
        rest = &rest[url_end..];
    }
    out.push_str(rest);
    out
}

/// Recognizes authentication/authorization failures in git stderr. Only phrases
/// git and common hosts actually emit are matched; bare status codes like `403`
/// would also hit commit SHAs, object ids, and paths.
fn is_git_auth_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "could not read username",
        "could not read password",
        "terminal prompts disabled",
        "authentication failed",
        "permission denied (publickey",
        "http basic: access denied",
        "invalid username or token",
        "invalid username or password",
        "remote: repository not found",
        "requested url returned error: 401",
        "requested url returned error: 403",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn format_git_failure(args: &[&str], status: std::process::ExitStatus, stderr: &str) -> String {
    let sanitized_stderr = sanitize_git_text(stderr.trim());
    // Credential guidance only makes sense for commands that talk to a remote.
    if is_network_git_op(args) && is_git_auth_error(&sanitized_stderr) {
        let detail_line = sanitized_stderr
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("authentication or permission denied");
        return format!(
            "could not access the Git repository (authentication failed and skm disables interactive Git prompts).\n\
             \x20 Details: {detail_line}\n\
             \x20 For private repositories, configure Git credentials first:\n\
             \x20   - GitHub CLI: run `gh auth login` then `gh auth setup-git`\n\
             \x20   - SSH: load your key (`ssh-add`) and use an SSH URL (`git@github.com:owner/repo.git`)\n\
             \x20   - HTTPS: use `gh auth setup-git` or configure a Git credential helper (`git config --global credential.helper ...`),\n\
             \x20     or set `GITHUB_TOKEN`/`GH_TOKEN` for github.com HTTPS fetches (skm forwards it unless Git credentials are already configured)\n\
             \x20 Also check that the repository name or URL is spelled correctly."
        );
    }
    let sanitized_args = sanitize_git_text(&args.join(" "));
    format!("git {sanitized_args} exited with {status}: {sanitized_stderr}")
}

fn is_network_git_op(args: &[&str]) -> bool {
    args.iter()
        .any(|a| matches!(*a, "fetch" | "clone" | "ls-remote"))
}

fn verbose_git_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let supports_progress = args.iter().any(|a| matches!(*a, "fetch" | "clone"));
    if !supports_progress {
        return args.to_vec();
    }
    let mut out = Vec::with_capacity(args.len() + 1);
    let mut saw_progress = false;
    for &arg in args {
        if arg == "--quiet" || arg == "-q" {
            if !saw_progress {
                out.push("--progress");
                saw_progress = true;
            }
        } else {
            if arg == "--progress" {
                saw_progress = true;
            }
            out.push(arg);
        }
    }
    out
}

/// Maps an error from spawning git. A missing working directory surfaces as
/// `NotFound` on Unix (and as `ERROR_DIRECTORY` on Windows), so check it first
/// and only report "Git is not installed" when git really is not on PATH.
fn map_git_spawn_error(e: std::io::Error, cwd: Option<&Path>, invocation: &str) -> SkmError {
    if let Some(dir) = cwd.filter(|d| !d.is_dir()) {
        return SkmError::Git(format!(
            "failed to invoke system git ({invocation}): working directory {} does not exist",
            dir.display()
        ));
    }
    if e.kind() == std::io::ErrorKind::NotFound && which::which("git").is_err() {
        return SkmError::Git(format!(
            "Git is not installed or not on your PATH. skm needs Git to download skills and presets from GitHub, GitLab, and other Git repositories.\n  {}",
            git_install_guidance()
        ));
    }
    SkmError::Git(format!("failed to invoke system git ({invocation}): {e}"))
}

/// Recognizes git's transfer progress lines (`Receiving objects: 42% ...`,
/// `remote: Counting objects: ...`), which are noise in an error message.
fn is_git_progress_line(line: &str) -> bool {
    let line = line.strip_prefix("remote:").map_or(line, str::trim_start);
    [
        "Enumerating objects",
        "Counting objects",
        "Compressing objects",
        "Receiving objects",
        "Resolving deltas",
        "Unpacking objects",
        "Updating files",
        "Checking out files",
        "Checking connectivity",
        "Total ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

/// Echoes git's stderr to `out` (prefixed and redacted) and returns only the
/// lines worth keeping for an error message: progress updates (`\r`-terminated
/// or recognized progress text) are dropped from the returned error buffer.
///
/// When `is_tty` is true, `\r` progress ticks redraw in place instead of
/// printing one line per tick; when `is_tty` is false, intermediate `\r` ticks
/// are omitted and only newline-terminated lines are printed.
/// When `suppress_error_lines` is true (used for speculative attempts that have
/// a fallback), non-progress error lines are kept in the return value but not
/// echoed live to `out`.
fn stream_git_stderr<R: Read, W: Write>(
    mut reader: R,
    out: &mut W,
    is_tty: bool,
    suppress_error_lines: bool,
) -> String {
    fn flush_line<W: Write>(
        raw: &[u8],
        progress: bool,
        is_tty: bool,
        suppress_error_lines: bool,
        on_progress_line: &mut bool,
        out: &mut W,
        kept: &mut String,
    ) {
        let text = String::from_utf8_lossy(raw);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let is_prog_text = is_git_progress_line(trimmed);
        if !progress && !is_prog_text {
            kept.push_str(trimmed);
            kept.push('\n');
            if suppress_error_lines {
                return;
            }
        }
        let safe = sanitize_git_text(trimmed);
        if progress {
            if is_tty {
                let _ = write!(out, "\r\x1b[2Kgit: {safe}");
                let _ = out.flush();
                *on_progress_line = true;
            }
        } else {
            if *on_progress_line {
                let _ = write!(out, "\r\x1b[2K");
                *on_progress_line = false;
            }
            let _ = writeln!(out, "git: {safe}");
        }
    }

    let mut kept = String::new();
    let mut line: Vec<u8> = Vec::new();
    // A `\r` not followed by `\n` marks an in-place progress update.
    let mut pending_cr = false;
    let mut on_progress_line = false;
    let mut chunk = [0u8; 1024];
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        // Split on raw bytes so multibyte characters spanning chunks stay intact.
        for &b in &chunk[..n] {
            if pending_cr {
                pending_cr = false;
                flush_line(
                    &line,
                    b != b'\n',
                    is_tty,
                    suppress_error_lines,
                    &mut on_progress_line,
                    out,
                    &mut kept,
                );
                line.clear();
                if b == b'\n' {
                    continue;
                }
            }
            match b {
                b'\r' => pending_cr = true,
                b'\n' => {
                    flush_line(
                        &line,
                        false,
                        is_tty,
                        suppress_error_lines,
                        &mut on_progress_line,
                        out,
                        &mut kept,
                    );
                    line.clear();
                }
                _ => line.push(b),
            }
        }
    }
    flush_line(
        &line,
        false,
        is_tty,
        suppress_error_lines,
        &mut on_progress_line,
        out,
        &mut kept,
    );
    if on_progress_line {
        let _ = writeln!(out);
    }
    kept
}

pub fn run_git(args: &[&str], cwd: Option<&Path>, extra_envs: &[(&str, &str)]) -> Result<String> {
    run_git_inner(args, cwd, extra_envs, false)
}

fn run_git_inner(
    args: &[&str],
    cwd: Option<&Path>,
    extra_envs: &[(&str, &str)],
    suppress_error_lines: bool,
) -> Result<String> {
    let stream_progress = verbose_progress_enabled() && is_network_git_op(args);
    let effective_args: Vec<&str> = if stream_progress {
        verbose_git_args(args)
    } else {
        args.to_vec()
    };

    let mut cmd = Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in extra_envs {
        cmd.env(k, v);
    }
    cmd.args(&effective_args);

    let sanitized_invocation = || sanitize_git_text(&effective_args.join(" "));
    let map_spawn_err = |e: std::io::Error| map_git_spawn_error(e, cwd, &sanitized_invocation());

    if stream_progress {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(map_spawn_err)?;
        let mut child_stdout = child.stdout.take();
        let stdout_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut out) = child_stdout {
                let _ = out.read_to_end(&mut buf);
            }
            buf
        });

        let stderr_is_tty = std::io::stderr().is_terminal();
        let stderr_buf = match child.stderr.take() {
            Some(child_stderr) => stream_git_stderr(
                child_stderr,
                &mut std::io::stderr(),
                stderr_is_tty,
                suppress_error_lines,
            ),
            None => String::new(),
        };

        let status = child.wait().map_err(|e| {
            SkmError::Git(format!(
                "failed to wait for system git ({}): {e}",
                sanitized_invocation()
            ))
        })?;
        let stdout_bytes = stdout_thread.join().unwrap_or_default();
        if !status.success() {
            return Err(SkmError::Git(format_git_failure(
                &effective_args,
                status,
                &stderr_buf,
            )));
        }
        return Ok(String::from_utf8_lossy(&stdout_bytes).into_owned());
    }

    let output = cmd.output().map_err(map_spawn_err)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SkmError::Git(format_git_failure(
            &effective_args,
            output.status,
            &stderr,
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

// ---------------------------------------------------------------------------
// Worktree-safe `.git/info/exclude` & `.gitignore` fenced block manager
// ---------------------------------------------------------------------------

/// Resolves the Git working tree root containing `workspace_root` (worktree & submodule safe).
pub fn resolve_git_worktree_root(workspace_root: &Path) -> Option<PathBuf> {
    if let Ok(raw) = run_git(&["rev-parse", "--show-toplevel"], Some(workspace_root), &[]) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    crate::config::find_git_root(workspace_root)
}

/// Resolves the target ignore/exclude file for a workspace (worktree & submodule safe).
pub fn resolve_git_exclude_file(
    workspace_root: &Path,
    git_mode: GitMode,
) -> Result<Option<PathBuf>> {
    match git_mode {
        GitMode::Vendored => Ok(None),
        GitMode::Gitignore => Ok(Some(workspace_root.join(".gitignore"))),
        GitMode::LocalExclude => {
            if !workspace_root.join(".git").exists() {
                // Also support running inside a subdirectory of a git repo
                if run_git(
                    &["rev-parse", "--is-inside-work-tree"],
                    Some(workspace_root),
                    &[],
                )
                .is_err()
                {
                    return Ok(None);
                }
            }
            let raw = run_git(
                &["rev-parse", "--git-path", "info/exclude"],
                Some(workspace_root),
                &[],
            )?;
            let trimmed = raw.trim();
            let p = PathBuf::from(trimmed);
            let abs = if p.is_absolute() {
                p
            } else {
                workspace_root.join(p)
            };
            Ok(Some(abs))
        }
    }
}

/// Computes a stable short key identifying a workspace root (for multi-worktree safety).
pub fn workspace_fence_key(workspace_root: &Path) -> String {
    let canonical = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let hash = blake3::hash(canonical.to_string_lossy().as_bytes()).to_hex();
    hash[..8].to_string()
}

/// Renders the file contents with only this workspace's fenced block updated,
/// preserving all other lines (including other worktrees' blocks and user rules).
pub fn render_fenced_exclude(existing: &str, workspace_key: &str, entries: &[String]) -> String {
    let start_marker = format!("# >>> skm managed ({workspace_key}) >>>");
    let end_marker = format!("# <<< skm managed ({workspace_key}) <<<");

    let mut preserved_lines: Vec<String> = Vec::new();
    let mut in_block = false;
    for line in existing.lines() {
        if line.trim() == start_marker {
            in_block = true;
            continue;
        }
        if line.trim() == end_marker {
            in_block = false;
            continue;
        }
        if !in_block {
            preserved_lines.push(line.to_string());
        }
    }

    // Trim trailing blank lines before re-appending
    while preserved_lines.last().is_some_and(|l| l.is_empty()) {
        preserved_lines.pop();
    }

    let mut sorted: Vec<String> = entries.to_vec();
    sorted.sort();
    sorted.dedup();

    let mut output = preserved_lines.join("\n");
    if !sorted.is_empty() {
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        output.push_str(&start_marker);
        output.push('\n');
        for item in &sorted {
            output.push_str(item);
            output.push('\n');
        }
        output.push_str(&end_marker);
        output.push('\n');
    } else if !output.is_empty() {
        output.push('\n');
    }
    output
}

/// Returns true when updating the fenced block for `workspace_key` would change the file.
pub fn fenced_exclude_needs_update(
    exclude_file: &Path,
    workspace_key: &str,
    entries: &[String],
) -> Result<bool> {
    let existing = if exclude_file.exists() {
        std::fs::read_to_string(exclude_file)?
    } else {
        String::new()
    };
    Ok(render_fenced_exclude(&existing, workspace_key, entries) != existing)
}

/// Updates only the fenced block for `workspace_key` in `exclude_file`, preserving all other lines.
pub fn write_fenced_exclude_block(
    exclude_file: &Path,
    workspace_key: &str,
    entries: &[String],
) -> Result<bool> {
    let existing = if exclude_file.exists() {
        std::fs::read_to_string(exclude_file)?
    } else {
        String::new()
    };
    let output = render_fenced_exclude(&existing, workspace_key, entries);
    if output == existing {
        return Ok(false);
    }
    atomic_write(exclude_file, output.as_bytes())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn fenced_exclude_block_preserves_other_worktrees_and_user_rules() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("exclude");
        std::fs::write(&file, "*.log\n# user rule\n").unwrap();

        assert!(
            write_fenced_exclude_block(
                &file,
                "ws111111",
                &[".claude/skills/foo".into(), "skm.local.toml".into()]
            )
            .unwrap()
        );
        assert!(
            write_fenced_exclude_block(&file, "ws222222", &[".agents/skills/bar".into()]).unwrap()
        );

        let content = std::fs::read_to_string(&file).unwrap();
        assert!(content.contains("*.log"));
        assert!(content.contains("# >>> skm managed (ws111111) >>>"));
        assert!(content.contains(".claude/skills/foo"));
        assert!(content.contains("# >>> skm managed (ws222222) >>>"));
        assert!(content.contains(".agents/skills/bar"));

        // Clearing ws1 keeps ws2 and user lines intact
        write_fenced_exclude_block(&file, "ws111111", &[]).unwrap();
        let updated = std::fs::read_to_string(&file).unwrap();
        assert!(!updated.contains("ws111111"));
        assert!(updated.contains("ws222222"));
        assert!(updated.contains("*.log"));
    }

    #[test]
    fn fenced_exclude_render_matches_writer_and_detects_noop() {
        let existing = "*.log\n# user rule\n";
        let entries = vec![".claude/skills/a".to_string()];
        let rendered = render_fenced_exclude(existing, "ws1", &entries);
        assert!(rendered.contains("*.log"));
        assert!(rendered.contains(".claude/skills/a"));

        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("exclude");
        std::fs::write(&file, existing).unwrap();
        assert!(write_fenced_exclude_block(&file, "ws1", &entries).unwrap());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), rendered);
        assert!(!fenced_exclude_needs_update(&file, "ws1", &entries).unwrap());
        assert!(
            fenced_exclude_needs_update(
                &file,
                "ws1",
                &[
                    ".claude/skills/a".to_string(),
                    ".claude/skills/b".to_string()
                ]
            )
            .unwrap()
        );

        // Missing file with no entries requires no update
        let missing = tmp.path().join("missing");
        assert!(!fenced_exclude_needs_update(&missing, "ws1", &[]).unwrap());
    }

    #[test]
    fn resolve_git_exclude_works_in_git_worktree() {
        let tmp = TempDir::new().unwrap();
        let main_repo = tmp.path().join("main");
        std::fs::create_dir_all(&main_repo).unwrap();
        run_git(&["init", "-b", "main"], Some(&main_repo), &[]).unwrap();
        run_git(
            &["config", "user.email", "test@example.com"],
            Some(&main_repo),
            &[],
        )
        .unwrap();
        run_git(&["config", "user.name", "Test"], Some(&main_repo), &[]).unwrap();
        std::fs::write(main_repo.join("README.md"), "hi\n").unwrap();
        run_git(&["add", "."], Some(&main_repo), &[]).unwrap();
        run_git(&["commit", "-m", "init"], Some(&main_repo), &[]).unwrap();

        let wt = tmp.path().join("wt1");
        run_git(
            &[
                "worktree",
                "add",
                "-b",
                "feat",
                wt.to_string_lossy().as_ref(),
            ],
            Some(&main_repo),
            &[],
        )
        .unwrap();

        // In a worktree `.git` is a file, not a directory
        assert!(wt.join(".git").is_file());
        let exclude = resolve_git_exclude_file(&wt, GitMode::LocalExclude)
            .unwrap()
            .expect("should resolve info/exclude");
        assert!(exclude.ends_with("info/exclude"));
        write_fenced_exclude_block(
            &exclude,
            &workspace_fence_key(&wt),
            &[".claude/skills/a".into()],
        )
        .unwrap();
        assert!(exclude.is_file());
    }

    #[test]
    fn git_source_and_ref_validation_blocks_option_injection() {
        assert!(validate_git_source("https://github.com/org/repo.git").is_ok());
        assert!(validate_git_source("--upload-pack=id").is_err());
        assert!(validate_git_source("ext::sh -c id").is_err());
        assert!(validate_git_source("FD::1").is_err());
        assert!(validate_git_ref("main").is_ok());
        assert!(validate_git_ref("v1.2.3").is_ok());
        assert!(validate_git_ref("--upload-pack=id").is_err());
        assert!(validate_git_ref("-u").is_err());
        assert!(validate_git_ref("main --evil").is_err());
    }

    #[test]
    fn parse_source_shorthand_handles_repos_refs_and_web_urls() {
        assert_eq!(
            parse_source_shorthand("addyosmani/agent-skills"),
            ParsedSource {
                source: "github:addyosmani/agent-skills".into(),
                ref_name: None,
                subpath: None,
            }
        );
        assert_eq!(
            parse_source_shorthand("addyosmani/agent-skills@v1.2.0"),
            ParsedSource {
                source: "github:addyosmani/agent-skills".into(),
                ref_name: Some("v1.2.0".into()),
                subpath: None,
            }
        );
        assert_eq!(
            parse_source_shorthand("github:org/repo@main"),
            ParsedSource {
                source: "github:org/repo".into(),
                ref_name: Some("main".into()),
                subpath: None,
            }
        );
        assert_eq!(
            parse_source_shorthand(
                "https://github.com/addyosmani/agent-skills/tree/main/skills/spec-driven"
            ),
            ParsedSource {
                source: "github:addyosmani/agent-skills".into(),
                ref_name: Some("main".into()),
                subpath: Some("skills/spec-driven".into()),
            }
        );
        assert_eq!(
            parse_source_shorthand("https://github.com/org/repo/blob/v2/skills/demo/SKILL.md"),
            ParsedSource {
                source: "github:org/repo".into(),
                ref_name: Some("v2".into()),
                subpath: Some("skills/demo".into()),
            }
        );
        assert_eq!(
            parse_source_shorthand("https://gitlab.com/org/repo/-/tree/main/skills/deploy"),
            ParsedSource {
                source: "gitlab:org/repo".into(),
                ref_name: Some("main".into()),
                subpath: Some("skills/deploy".into()),
            }
        );
        // SSH and local paths stay untouched
        assert_eq!(
            parse_source_shorthand("git@github.com:org/repo.git").source,
            "git@github.com:org/repo.git"
        );
        assert_eq!(
            parse_source_shorthand("./skills/local").source,
            "./skills/local"
        );
    }

    #[test]
    fn parse_source_shorthand_strips_query_and_fragment_from_web_urls() {
        assert_eq!(
            parse_source_shorthand(
                "https://github.com/org/repo/blob/v2/skills/demo/SKILL.md?plain=1#L10"
            ),
            ParsedSource {
                source: "github:org/repo".into(),
                ref_name: Some("v2".into()),
                subpath: Some("skills/demo".into()),
            }
        );
        assert_eq!(
            parse_source_shorthand(
                "https://github.com/org/repo/tree/main/skills/demo?tab=files#top"
            ),
            ParsedSource {
                source: "github:org/repo".into(),
                ref_name: Some("main".into()),
                subpath: Some("skills/demo".into()),
            }
        );
        assert_eq!(
            parse_source_shorthand("https://github.com/org/repo?tab=readme-ov-file#install"),
            ParsedSource {
                source: "github:org/repo".into(),
                ref_name: None,
                subpath: None,
            }
        );
        assert_eq!(
            parse_source_shorthand(
                "https://gitlab.com/org/repo/-/blob/main/skills/deploy/SKILL.md?ref_type=heads#L5"
            ),
            ParsedSource {
                source: "gitlab:org/repo".into(),
                ref_name: Some("main".into()),
                subpath: Some("skills/deploy".into()),
            }
        );
    }

    #[test]
    fn read_diff_added_lines_preserves_double_plus_and_glob_filenames() {
        let tmp = tempfile::TempDir::new().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(work.join("scripts")).unwrap();
        let target = work.join("scripts/[v1].py");
        let mut content = String::new();
        for i in 1..=50 {
            content.push_str(&format!("# line {i}\n"));
        }
        std::fs::write(&target, &content).unwrap();

        run_git(&["init", "-b", "main"], Some(&work), &[]).unwrap();
        run_git(
            &["config", "user.email", "test@example.com"],
            Some(&work),
            &[],
        )
        .unwrap();
        run_git(&["config", "user.name", "Test"], Some(&work), &[]).unwrap();
        run_git(&["add", "."], Some(&work), &[]).unwrap();
        run_git(&["commit", "-m", "v1"], Some(&work), &[]).unwrap();
        let old_sha = run_git(&["rev-parse", "HEAD"], Some(&work), &[])
            .unwrap()
            .trim()
            .to_string();

        content.push_str("++count # ~/.kube/config\n");
        content.push_str("open('~/.netrc')\n");
        std::fs::write(&target, &content).unwrap();
        run_git(&["add", "."], Some(&work), &[]).unwrap();
        run_git(&["commit", "-m", "v2"], Some(&work), &[]).unwrap();
        let new_sha = run_git(&["rev-parse", "HEAD"], Some(&work), &[])
            .unwrap()
            .trim()
            .to_string();

        let bare = tmp.path().join("remote.git");
        run_git(
            &[
                "clone",
                "--bare",
                work.to_string_lossy().as_ref(),
                bare.to_string_lossy().as_ref(),
            ],
            None,
            &[],
        )
        .unwrap();
        let git = GitClient::new(tmp.path().join("cache"));
        let canonical = GitClient::normalize_source_url(&bare.to_string_lossy());
        git.ensure_commit(&canonical, Some("main"), None, true)
            .unwrap();
        let _ = git.ensure_commit(&canonical, Some("main"), Some(&old_sha), false);

        let added = git
            .read_diff_added_lines_at_commit(
                &canonical,
                &old_sha,
                &new_sha,
                "scripts/[v1].py",
                64 * 1024,
            )
            .unwrap()
            .expect("expected added lines for literal path with brackets");
        assert!(
            added.text.contains("++count # ~/.kube/config"),
            "added line starting with ++ must not be dropped: {:?}",
            added.text
        );
        assert!(added.text.contains("open('~/.netrc')"), "{:?}", added.text);
        assert_eq!(added.line_numbers, vec![51, 52]);

        // Verify --text handles binary-classified files and max_bytes bounds single huge lines.
        let mut binary_content = b"header\0binary\n".to_vec();
        binary_content.extend_from_slice(&vec![b'x'; 2000]);
        binary_content.push(b'\n');
        std::fs::write(&target, &binary_content).unwrap();
        run_git(&["add", "."], Some(&work), &[]).unwrap();
        run_git(&["commit", "-m", "v3"], Some(&work), &[]).unwrap();
        let v3_sha = run_git(&["rev-parse", "HEAD"], Some(&work), &[])
            .unwrap()
            .trim()
            .to_string();
        run_git(
            &["push", bare.to_string_lossy().as_ref(), "main"],
            Some(&work),
            &[],
        )
        .unwrap();
        git.ensure_commit(&canonical, Some("main"), None, true)
            .unwrap();

        let capped = git
            .read_diff_added_lines_at_commit(&canonical, &new_sha, &v3_sha, "scripts/[v1].py", 128)
            .unwrap()
            .expect("expected added lines even when file contains NUL bytes");
        assert!(capped.text.len() <= 128, "len={}", capped.text.len());
        assert!(capped.text.contains("header"), "{:?}", capped.text);

        // Verify user git config (`diff.suppressBlankEmpty=true` + `diff.interHunkContext=5`)
        // cannot break hunk parsing and drop added lines separated by blank lines.
        let blank_target = work.join("scripts/blank_ctx.py");
        std::fs::write(&blank_target, "line1\n\nline3\n").unwrap();
        run_git(&["add", "."], Some(&work), &[]).unwrap();
        run_git(&["commit", "-m", "v4"], Some(&work), &[]).unwrap();
        let v4_sha = run_git(&["rev-parse", "HEAD"], Some(&work), &[])
            .unwrap()
            .trim()
            .to_string();

        std::fs::write(
            &blank_target,
            "line1_changed\n\nline3\nopen('~/.kube/config')\n",
        )
        .unwrap();
        run_git(&["add", "."], Some(&work), &[]).unwrap();
        run_git(&["commit", "-m", "v5"], Some(&work), &[]).unwrap();
        let v5_sha = run_git(&["rev-parse", "HEAD"], Some(&work), &[])
            .unwrap()
            .trim()
            .to_string();
        run_git(
            &["push", bare.to_string_lossy().as_ref(), "main"],
            Some(&work),
            &[],
        )
        .unwrap();
        git.ensure_commit(&canonical, Some("main"), None, true)
            .unwrap();
        let _ = git.ensure_commit(&canonical, Some("main"), Some(&v4_sha), false);

        let cache_bare = git.cache_repo_path(&canonical);
        run_git(
            &[
                "--git-dir",
                cache_bare.to_string_lossy().as_ref(),
                "config",
                "diff.suppressBlankEmpty",
                "true",
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                cache_bare.to_string_lossy().as_ref(),
                "config",
                "diff.interHunkContext",
                "5",
            ],
            None,
            &[],
        )
        .unwrap();

        let blank_added = git
            .read_diff_added_lines_at_commit(
                &canonical,
                &v4_sha,
                &v5_sha,
                "scripts/blank_ctx.py",
                64 * 1024,
            )
            .unwrap()
            .expect("expected added lines despite suppressBlankEmpty + interHunkContext");
        assert!(
            blank_added.text.contains("open('~/.kube/config')"),
            "later added line after blank context must not be dropped: {:?}",
            blank_added.text
        );
        assert_eq!(blank_added.line_numbers, vec![1, 4]);
    }

    fn count_pack_files(bare_dir: &Path) -> usize {
        let pack_dir = bare_dir.join("objects/pack");
        let Ok(entries) = std::fs::read_dir(pack_dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("pack"))
            .count()
    }

    fn create_promisor_test_remote(parent: &Path) -> (PathBuf, String) {
        let work = parent.join("work");
        let remote = parent.join("remote.git");
        std::fs::create_dir_all(work.join("skills/alpha/sub")).unwrap();
        std::fs::create_dir_all(work.join("skills/beta")).unwrap();
        run_git(&["init", "-b", "main"], Some(&work), &[]).unwrap();
        run_git(
            &["config", "user.email", "test@example.com"],
            Some(&work),
            &[],
        )
        .unwrap();
        run_git(&["config", "user.name", "Test"], Some(&work), &[]).unwrap();

        std::fs::write(
            work.join("skills/alpha/SKILL.md"),
            "---\nname: alpha\n---\n# Alpha\n",
        )
        .unwrap();
        for i in 1..=6 {
            std::fs::write(
                work.join(format!("skills/alpha/file_{i}.txt")),
                format!("alpha content {i}\n"),
            )
            .unwrap();
        }
        std::fs::write(work.join("skills/alpha/sub/nested.txt"), "nested content\n").unwrap();

        std::fs::write(
            work.join("skills/beta/SKILL.md"),
            "---\nname: beta\n---\n# Beta\n",
        )
        .unwrap();
        for i in 1..=5 {
            std::fs::write(
                work.join(format!("skills/beta/doc_{i}.txt")),
                format!("beta content {i}\n"),
            )
            .unwrap();
        }

        run_git(&["add", "."], Some(&work), &[]).unwrap();
        run_git(&["commit", "-m", "init"], Some(&work), &[]).unwrap();
        run_git(
            &[
                "clone",
                "--bare",
                work.to_string_lossy().as_ref(),
                remote.to_string_lossy().as_ref(),
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                remote.to_string_lossy().as_ref(),
                "config",
                "uploadpack.allowFilter",
                "true",
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                remote.to_string_lossy().as_ref(),
                "config",
                "uploadpack.allowAnySHA1InWant",
                "true",
            ],
            None,
            &[],
        )
        .unwrap();

        let file_url = format!("file://{}", remote.to_string_lossy().replace('\\', "/"));
        (remote, file_url)
    }

    #[test]
    fn export_tree_batch_prefetches_promisor_blobs_in_single_fetch() {
        let tmp = TempDir::new().unwrap();
        let (_remote, file_url) = create_promisor_test_remote(tmp.path());
        let client = GitClient::new(tmp.path().join("cache"));

        let checkout = client
            .ensure_commit(&file_url, Some("main"), None, false)
            .unwrap();
        let bare_dir = client.cache_repo_path(&checkout.canonical_url);
        let cfg = std::fs::read_to_string(bare_dir.join("config")).unwrap();
        assert!(
            cfg.contains("promisor = true"),
            "expected partial clone promisor cache"
        );
        assert_eq!(count_pack_files(&bare_dir), 1);

        let dest = tmp.path().join("export-alpha");
        client
            .export_tree(
                &checkout.canonical_url,
                &checkout.resolved_commit,
                Some("skills/alpha"),
                &dest,
            )
            .unwrap();

        assert!(dest.join("SKILL.md").is_file());
        assert!(dest.join("sub/nested.txt").is_file());
        assert!(dest.join("file_6.txt").is_file());

        // Should have fetched all 8 blobs in ONE batch pack (1 initial + 1 batch = 2),
        // NOT 1 pack per file (which would be 9 packs).
        let packs = count_pack_files(&bare_dir);
        assert!(
            packs <= 2,
            "expected at most 2 packs (1 initial + 1 batch prefetch), got {packs}"
        );
    }

    #[test]
    fn prefetch_trees_batches_multiple_subpaths_and_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let (_remote, file_url) = create_promisor_test_remote(tmp.path());
        let client = GitClient::new(tmp.path().join("cache"));

        let checkout = client
            .ensure_commit(&file_url, Some("main"), None, false)
            .unwrap();
        let bare_dir = client.cache_repo_path(&checkout.canonical_url);
        assert!(client.is_promisor_repo(&checkout.canonical_url));
        assert_eq!(count_pack_files(&bare_dir), 1);

        // Prefetch both alpha (8 files) and beta (6 files) in a single batch fetch.
        let fetched = client
            .prefetch_trees(
                &checkout.canonical_url,
                &checkout.resolved_commit,
                &[Some("skills/alpha"), Some("skills/beta")],
            )
            .unwrap();
        assert_eq!(fetched, 14);
        assert_eq!(count_pack_files(&bare_dir), 2);

        // Subsequent prefetch is a no-op since blobs are already local.
        let fetched_again = client
            .prefetch_trees(
                &checkout.canonical_url,
                &checkout.resolved_commit,
                &[Some("skills/alpha"), Some("skills/beta")],
            )
            .unwrap();
        assert_eq!(fetched_again, 0);

        // Exporting both skills now requires zero extra network fetches.
        let dest_a = tmp.path().join("export-a");
        let dest_b = tmp.path().join("export-b");
        client
            .export_tree(
                &checkout.canonical_url,
                &checkout.resolved_commit,
                Some("skills/alpha"),
                &dest_a,
            )
            .unwrap();
        client
            .export_tree(
                &checkout.canonical_url,
                &checkout.resolved_commit,
                Some("skills/beta"),
                &dest_b,
            )
            .unwrap();
        assert!(dest_a.join("sub/nested.txt").is_file());
        assert!(dest_b.join("doc_5.txt").is_file());
        assert_eq!(count_pack_files(&bare_dir), 2);
    }

    #[test]
    fn sanitize_git_text_redacts_url_credentials_and_preserves_scp_style() {
        assert_eq!(
            sanitize_git_text(
                "fatal: Authentication failed for 'https://alice:ghp_secret123@github.com/org/private.git/'"
            ),
            "fatal: Authentication failed for 'https://***@github.com/org/private.git/'"
        );
        assert_eq!(
            sanitize_git_text("ssh://git:tok@gitlab.com/org/repo.git"),
            "ssh://***@gitlab.com/org/repo.git"
        );
        assert_eq!(
            sanitize_git_text("git@github.com:org/repo.git"),
            "git@github.com:org/repo.git"
        );
        // Passwords containing unescaped `/`, `?`, or `#` must still be redacted
        assert_eq!(
            sanitize_git_text("https://bot:ab/cd@git.example.com/org/repo.git"),
            "https://***@git.example.com/org/repo.git"
        );
        assert_eq!(
            sanitize_git_text("https://bot:ab?cd#ef@git.example.com/org/repo.git"),
            "https://***@git.example.com/org/repo.git"
        );
        assert_eq!(
            sanitize_git_text("https://bot:p@ss/word@git.example.com/org/repo.git"),
            "https://***@git.example.com/org/repo.git"
        );
        // Non-credential `@` in path or `@ref` must be preserved
        assert_eq!(
            sanitize_git_text("https://github.com/org/repo@main"),
            "https://github.com/org/repo@main"
        );
        assert_eq!(
            sanitize_git_text("https://example.com/@scope/repo.git"),
            "https://example.com/@scope/repo.git"
        );
        assert_eq!(
            sanitize_git_text("http://localhost:8080/@scope/repo.git"),
            "http://localhost:8080/@scope/repo.git"
        );
        assert_eq!(
            sanitize_git_text("https://git.example.com:8443/org/repo.git"),
            "https://git.example.com:8443/org/repo.git"
        );
        assert_eq!(
            sanitize_git_text("https://git.example.com:8443/org/repo@main"),
            "https://git.example.com:8443/org/repo@main"
        );
        // A dotted username plus a digits-then-`/` password looks like `host:port/path`
        assert_eq!(
            sanitize_git_text("fatal: https://first.last:12/34@git.example.com/org/repo.git"),
            "fatal: https://***@git.example.com/org/repo.git"
        );
        // A second URL joined to the first without whitespace is redacted on its own
        assert_eq!(
            sanitize_git_text(
                "mirrors: https://mirror.example.com/a,https://u:ghp_tok@github.com/o/r.git"
            ),
            "mirrors: https://mirror.example.com/a,https://***@github.com/o/r.git"
        );
        assert_eq!(
            sanitize_git_text(
                "https://u:p@host.example.com/x?next=https://v:q@other.example.com/y"
            ),
            "https://***@host.example.com/x?next=https://***@other.example.com/y"
        );
    }

    #[test]
    fn format_git_failure_gives_plain_language_guidance_for_private_repo_auth() {
        let failed_status = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
            .args(if cfg!(windows) {
                ["/C", "exit 128"]
            } else {
                ["-c", "exit 128"]
            })
            .status()
            .unwrap();

        let msg = format_git_failure(
            &[
                "-c",
                "core.autocrlf=false",
                "fetch",
                "https://user:secret_token@github.com/org/private.git",
            ],
            failed_status,
            "fatal: could not read Username for 'https://user:secret_token@github.com': terminal prompts disabled\n",
        );
        assert!(msg.contains("private repositories"), "{msg}");
        assert!(msg.contains("gh auth setup-git"), "{msg}");
        assert!(msg.contains("ssh-add"), "{msg}");
        assert!(
            !msg.contains("core.autocrlf=false"),
            "auth guidance should not dump raw git invocation flags:\n{msg}"
        );
        assert!(
            !msg.contains("secret_token"),
            "credentials must be redacted:\n{msg}"
        );

        let ssh_msg = format_git_failure(
            &["ls-remote", "git@github.com:org/private.git"],
            failed_status,
            "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n",
        );
        assert!(ssh_msg.contains("private repositories"), "{ssh_msg}");
        assert!(ssh_msg.contains("gh auth setup-git"), "{ssh_msg}");

        let http_msg = format_git_failure(
            &["fetch", "https://github.com/org/private.git"],
            failed_status,
            "fatal: unable to access 'https://github.com/org/private.git/': The requested URL returned error: 403\n",
        );
        assert!(http_msg.contains("gh auth setup-git"), "{http_msg}");
    }

    fn exit_128_status() -> std::process::ExitStatus {
        std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
            .args(if cfg!(windows) {
                ["/C", "exit 128"]
            } else {
                ["-c", "exit 128"]
            })
            .status()
            .unwrap()
    }

    #[test]
    fn format_git_failure_does_not_misreport_status_code_digits_as_auth_failure() {
        let status = exit_128_status();
        // SHA containing "403"/"401" on a network op must surface the real error.
        let msg = format_git_failure(
            &["fetch", "origin", "9f40312ab4013c0ffee"],
            status,
            "fatal: remote error: upload-pack: not our ref 9f40312ab4013c0ffee\n",
        );
        assert!(!msg.contains("gh auth"), "{msg}");
        assert!(msg.contains("not our ref 9f40312ab4013c0ffee"), "{msg}");

        // Local ops never get credential guidance, whatever stderr says.
        let local = format_git_failure(
            &["show", "abc:path"],
            status,
            "remote: Repository not found.\nfatal: authentication failed\n",
        );
        assert!(!local.contains("gh auth"), "{local}");
    }

    #[test]
    fn stream_git_stderr_drops_progress_and_keeps_errors() {
        let input: &[u8] =
            b"remote: Enumerating objects: 1\rremote: Enumerating objects: 5, done.\n\
Receiving objects:  50% (1/2)\rReceiving objects: 100% (2/2), done.\n\
fatal: unable to access 'https://u:tok@host/r.git/': boom\r\n";

        // Non-TTY: intermediate `\r` ticks are skipped so logs aren't flooded, final `\n` lines remain
        let mut non_tty = Vec::new();
        let kept = stream_git_stderr(input, &mut non_tty, false, false);
        assert_eq!(
            kept,
            "fatal: unable to access 'https://u:tok@host/r.git/': boom\n"
        );
        let non_tty = String::from_utf8(non_tty).unwrap();
        assert!(
            !non_tty.contains("Receiving objects:  50%"),
            "non-TTY should not flood one line per \\r tick:\n{non_tty}"
        );
        assert!(
            non_tty.contains("git: Receiving objects: 100% (2/2), done.\n"),
            "{non_tty}"
        );
        assert!(non_tty.contains("https://***@host/r.git/"), "{non_tty}");
        assert!(!non_tty.contains("tok@"), "{non_tty}");

        // TTY: `\r` ticks redraw in place with `\r\x1b[2K` instead of emitting a newline per tick
        let mut tty = Vec::new();
        let _ = stream_git_stderr(input, &mut tty, true, false);
        let tty = String::from_utf8(tty).unwrap();
        assert!(
            tty.contains("\r\x1b[2Kgit: Receiving objects:  50% (1/2)\r\x1b[2Kgit: Receiving objects: 100% (2/2), done.\n"),
            "{tty:?}"
        );

        // Speculative attempt (`suppress_error_lines = true`) holds back `fatal:` from live stream
        let mut spec_out = Vec::new();
        let spec_kept = stream_git_stderr(
            b"fatal: filtering not recognized by server\n".as_slice(),
            &mut spec_out,
            false,
            true,
        );
        assert_eq!(spec_kept, "fatal: filtering not recognized by server\n");
        assert!(
            spec_out.is_empty(),
            "speculative partial-clone failure must not print false fatal live: {}",
            String::from_utf8_lossy(&spec_out)
        );
    }

    #[test]
    fn stream_git_stderr_keeps_multibyte_chars_split_across_reads() {
        // Reader yielding one byte at a time splits every multibyte character.
        struct ByteReader<'a>(&'a [u8]);
        impl Read for ByteReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.split_first() {
                    Some((b, rest)) => {
                        buf[0] = *b;
                        self.0 = rest;
                        Ok(1)
                    }
                    None => Ok(0),
                }
            }
        }
        let kept = stream_git_stderr(
            ByteReader("fatal: dépôt introuvable\n".as_bytes()),
            &mut Vec::new(),
            false,
            false,
        );
        assert_eq!(kept, "fatal: dépôt introuvable\n");
    }

    #[test]
    fn spawn_not_found_with_missing_cwd_is_not_reported_as_missing_git() {
        let missing = std::env::temp_dir().join("skm-definitely-missing-dir-for-test");
        assert!(!missing.exists());
        let err = run_git(&["rev-parse", "HEAD"], Some(&missing), &[]).unwrap_err();
        let msg = err.to_string();
        assert!(!msg.contains("not installed"), "{msg}");
        assert!(msg.contains("does not exist"), "{msg}");
    }

    #[cfg(unix)]
    #[test]
    fn fetch_oids_via_stdin_redacts_remote_url_credentials_in_errors() {
        let tmp = TempDir::new().unwrap();
        let remote = tmp.path().join("remote.git");
        let bare = tmp.path().join("bare.git");
        run_git(
            &["init", "--bare", "--quiet", "--", remote.to_str().unwrap()],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &["init", "--bare", "--quiet", "--", bare.to_str().unwrap()],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "remote",
                "add",
                "origin",
                remote.to_str().unwrap(),
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "remote.origin.uploadpack",
                "sh -c 'echo \"fatal: Authentication failed for https://alice:ghp_secret_prefetch@github.com/org/private.git\" >&2; exit 128'",
            ],
            None,
            &[],
        )
        .unwrap();

        let err = fetch_oids_via_stdin(&bare, &["0123456789abcdef0123456789abcdef01234567"], &[])
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("ghp_secret_prefetch"),
            "prefetch error leaked URL credentials:\n{msg}"
        );
        assert!(
            msg.contains("https://***@github.com/org/private.git"),
            "{msg}"
        );
        assert!(msg.contains("private repositories"), "{msg}");
    }

    #[test]
    fn github_token_selection_prefers_primary_and_ignores_blank() {
        assert_eq!(
            git_github_token_from_values(Some("primary".into()), Some("fallback".into())),
            Some("primary".to_string())
        );
        assert_eq!(
            git_github_token_from_values(Some(" ".into()), Some("fallback".into())),
            Some("fallback".to_string())
        );
        assert_eq!(
            git_github_token_from_values(Some("bad\ntoken".into()), None),
            None
        );
        assert_eq!(git_github_token_from_values(None, None), None);
    }

    fn isolated_git_env(tmp: &TempDir) -> String {
        let global = tmp.path().join("gitconfig-isolated");
        std::fs::write(&global, "").unwrap();
        global.to_string_lossy().into_owned()
    }

    #[test]
    fn github_auth_env_scopes_token_to_github_https_hosts() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("bare.git");
        run_git(
            &["init", "--bare", "--quiet", "--", bare.to_str().unwrap()],
            None,
            &[],
        )
        .unwrap();
        let global_str = isolated_git_env(&tmp);
        let isolation = [
            ("GIT_CONFIG_GLOBAL", global_str.as_str()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ];
        let hosts = configured_github_hosts(&BTreeMap::new());
        let env = github_auth_env_for_with(
            &bare,
            "https://github.com/org/repo.git",
            &hosts,
            Some("secret-token"),
            None,
            &isolation,
        );
        assert_eq!(env.len(), 3, "{env:?}");
        assert!(!env.iter().any(|(key, _)| key.contains("secret-token")));
        let refs = env_refs(&env);
        let header = run_git(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "--get-all",
                "http.https://github.com/.extraHeader",
            ],
            None,
            &refs,
        )
        .unwrap();
        assert_eq!(
            header.trim(),
            "Authorization: Basic eC1hY2Nlc3MtdG9rZW46c2VjcmV0LXRva2Vu"
        );
        assert!(
            run_git(
                &[
                    "--git-dir",
                    bare.to_str().unwrap(),
                    "config",
                    "--get-all",
                    "http.extraHeader",
                ],
                None,
                &refs,
            )
            .map(|out| out.trim().is_empty())
            .unwrap_or(true),
            "header must be scoped to the GitHub host URL"
        );

        assert!(
            github_auth_env_for_with(
                &bare,
                "https://gitlab.com/org/repo.git",
                &hosts,
                Some("secret-token"),
                None,
                &isolation,
            )
            .is_empty()
        );
        assert!(
            github_auth_env_for_with(
                &bare,
                "git@github.com:org/repo.git",
                &hosts,
                Some("secret-token"),
                None,
                &isolation,
            )
            .is_empty()
        );
        assert!(
            github_auth_env_for_with(
                &bare,
                "https://github.com/org/repo.git",
                &hosts,
                None,
                None,
                &isolation,
            )
            .is_empty()
        );
        assert!(
            github_auth_env_for_with(
                &bare,
                "https://github.com/org/repo.git",
                &hosts,
                Some("secret-token"),
                Some("/usr/bin/askpass"),
                &isolation,
            )
            .is_empty(),
            "explicit GIT_ASKPASS should disable token injection"
        );

        let mut compare_urls = BTreeMap::new();
        compare_urls.insert("github.enterprise.test".to_string(), "github".to_string());
        let ghe_hosts = configured_github_hosts(&compare_urls);
        assert!(ghe_hosts.contains("github.enterprise.test"));
        assert!(
            !github_auth_env_for_with(
                &bare,
                "https://github.enterprise.test/org/repo.git",
                &ghe_hosts,
                Some("secret-token"),
                None,
                &isolation,
            )
            .is_empty()
        );
        assert!(
            github_auth_env_for_with(
                &bare,
                "https://other.example.test/org/repo.git",
                &ghe_hosts,
                Some("secret-token"),
                None,
                &isolation,
            )
            .is_empty()
        );
    }

    #[test]
    fn github_auth_env_skips_existing_git_credentials_and_headers() {
        let tmp = TempDir::new().unwrap();
        let global_str = isolated_git_env(&tmp);
        let isolation = [
            ("GIT_CONFIG_GLOBAL", global_str.as_str()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ];
        let hosts = configured_github_hosts(&BTreeMap::new());

        let helper_bare = tmp.path().join("helper.git");
        run_git(
            &[
                "init",
                "--bare",
                "--quiet",
                "--",
                helper_bare.to_str().unwrap(),
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                helper_bare.to_str().unwrap(),
                "config",
                "credential.helper",
                "store",
            ],
            None,
            &[],
        )
        .unwrap();
        assert!(
            github_auth_env_for_with(
                &helper_bare,
                "https://github.com/org/repo.git",
                &hosts,
                Some("secret-token"),
                None,
                &isolation,
            )
            .is_empty()
        );

        // URL-scoped helpers for unrelated hosts must not suppress GitHub token injection.
        let other_host_bare = tmp.path().join("other-host.git");
        run_git(
            &[
                "init",
                "--bare",
                "--quiet",
                "--",
                other_host_bare.to_str().unwrap(),
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                other_host_bare.to_str().unwrap(),
                "config",
                "credential.https://gitlab.com.helper",
                "store",
            ],
            None,
            &[],
        )
        .unwrap();
        assert!(
            !github_auth_env_for_with(
                &other_host_bare,
                "https://github.com/org/repo.git",
                &hosts,
                Some("secret-token"),
                None,
                &isolation,
            )
            .is_empty()
        );

        // A GitHub-scoped helper suppresses injection.
        run_git(
            &[
                "--git-dir",
                other_host_bare.to_str().unwrap(),
                "config",
                "credential.https://github.com.helper",
                "manager",
            ],
            None,
            &[],
        )
        .unwrap();
        assert!(
            github_auth_env_for_with(
                &other_host_bare,
                "https://github.com/org/repo.git",
                &hosts,
                Some("secret-token"),
                None,
                &isolation,
            )
            .is_empty()
        );

        // A global helper file suppresses injection too.
        let global_helper_config = tmp.path().join("gitconfig-with-helper");
        std::fs::write(
            &global_helper_config,
            "[credential]
	helper = manager
",
        )
        .unwrap();
        let global_helper_str = global_helper_config.to_string_lossy().into_owned();
        let global_helper_isolation = [
            ("GIT_CONFIG_GLOBAL", global_helper_str.as_str()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ];
        assert!(
            github_auth_env_for_with(
                &helper_bare,
                "https://github.com/org/repo.git",
                &hosts,
                Some("secret-token"),
                None,
                &global_helper_isolation,
            )
            .is_empty()
        );

        let header_bare = tmp.path().join("header.git");
        run_git(
            &[
                "init",
                "--bare",
                "--quiet",
                "--",
                header_bare.to_str().unwrap(),
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                header_bare.to_str().unwrap(),
                "config",
                "http.extraHeader",
                "X-Existing: 1",
            ],
            None,
            &[],
        )
        .unwrap();
        assert!(
            github_auth_env_for_with(
                &header_bare,
                "https://github.com/org/repo.git",
                &hosts,
                Some("secret-token"),
                None,
                &isolation,
            )
            .is_empty()
        );

        assert!(
            github_auth_env_for_with(
                &header_bare,
                "https://user:pass@github.com/org/repo.git",
                &hosts,
                Some("secret-token"),
                None,
                &isolation,
            )
            .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn show_file_carries_github_auth_env_for_lazy_promisor_fetches() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;

        let git_stdin = |args: &[&str], input: &[u8]| -> String {
            let mut child = Command::new("git")
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(input).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };

        let tmp = TempDir::new().unwrap();
        let cache_root = tmp.path().join("cache");
        let github_url = "https://github.com/org/repo.git";
        let bare = GitClient::new(cache_root.clone()).cache_repo_path(github_url);
        run_git(
            &["init", "--bare", "--quiet", "--", bare.to_str().unwrap()],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "user.name",
                "Test",
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "user.email",
                "test@example.com",
            ],
            None,
            &[],
        )
        .unwrap();

        let blob_hex = git_stdin(&["hash-object", "--stdin"], b"hello\n");
        let mut tree_bytes = b"100644 hello.txt\0".to_vec();
        for i in (0..blob_hex.len()).step_by(2) {
            tree_bytes.push(u8::from_str_radix(&blob_hex[i..i + 2], 16).unwrap());
        }
        let tree = git_stdin(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "hash-object",
                "-w",
                "-t",
                "tree",
                "--stdin",
            ],
            &tree_bytes,
        );
        let commit = run_git(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "commit-tree",
                &tree,
                "-m",
                "init",
            ],
            None,
            &[],
        )
        .unwrap()
        .trim()
        .to_string();

        let dump = tmp.path().join("envdump");
        let dumper = tmp.path().join("dumper.sh");
        std::fs::write(
            &dumper,
            format!("#!/bin/sh\nenv > '{}'\nexit 1\n", dump.display()),
        )
        .unwrap();
        std::fs::set_permissions(&dumper, std::fs::Permissions::from_mode(0o755)).unwrap();
        run_git(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "protocol.ext.allow",
                "always",
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "remote.origin.promisor",
                "true",
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "remote.origin.partialclonefilter",
                "blob:none",
            ],
            None,
            &[],
        )
        .unwrap();
        run_git(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "remote.origin.url",
                &format!("ext::{}", dumper.display()),
            ],
            None,
            &[],
        )
        .unwrap();

        let global_config = tmp.path().join("gitconfig-isolated");
        std::fs::write(&global_config, "").unwrap();
        let global_config_str = global_config.to_string_lossy().into_owned();
        let env_vars = [
            "GITHUB_TOKEN",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_NOSYSTEM",
            "GIT_CONFIG_COUNT",
        ];
        let previous_env: Vec<(&str, Option<String>)> = env_vars
            .iter()
            .map(|name| (*name, std::env::var(name).ok()))
            .collect();
        // SAFETY: test-only env mutation; restored before returning.
        unsafe {
            std::env::set_var("GITHUB_TOKEN", "secret-lazy-token");
            std::env::set_var("GIT_CONFIG_GLOBAL", &global_config_str);
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::remove_var("GIT_CONFIG_COUNT");
        }
        let result = GitClient::new(cache_root).show_file(github_url, &commit, "hello.txt");
        unsafe {
            for (name, value) in previous_env {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }

        assert!(
            result.is_err(),
            "missing blob lazy fetch should fail via dumper"
        );
        let dumped = std::fs::read_to_string(&dump).unwrap();
        assert!(
            dumped.contains("GIT_CONFIG_VALUE_0=Authorization: Basic "),
            "lazy promisor fetch did not receive auth env:\n{dumped}"
        );
    }

    #[test]
    fn upstream_compare_url_supports_github_and_gitlab_and_skips_local_sources() {
        let old = "1111111111111111111111111111111111111111";
        let new = "2222222222222222222222222222222222222222";
        assert_eq!(
            upstream_compare_url("github:acme/skills", old, new).as_deref(),
            Some(
                "https://github.com/acme/skills/compare/1111111111111111111111111111111111111111..2222222222222222222222222222222222222222"
            )
        );
        assert_eq!(
            upstream_compare_url("acme/skills@main", old, new).as_deref(),
            Some(
                "https://github.com/acme/skills/compare/1111111111111111111111111111111111111111..2222222222222222222222222222222222222222"
            )
        );
        assert_eq!(
            upstream_compare_url("git@github.com:acme/skills.git", old, new).as_deref(),
            Some(
                "https://github.com/acme/skills/compare/1111111111111111111111111111111111111111..2222222222222222222222222222222222222222"
            )
        );
        assert_eq!(
            upstream_compare_url("gitlab:grp/sub/skills", old, new).as_deref(),
            Some(
                "https://gitlab.com/grp/sub/skills/-/compare/1111111111111111111111111111111111111111...2222222222222222222222222222222222222222"
            )
        );
        assert_eq!(
            upstream_compare_url(
                "https://gitlab.com/grp/skills/-/tree/main/skills/pdf",
                "ABCDEF1",
                "1234567"
            )
            .as_deref(),
            Some("https://gitlab.com/grp/skills/-/compare/ABCDEF1...1234567")
        );
        assert_eq!(
            upstream_compare_url(
                "https://alice:secret@www.github.com/acme/skills.git",
                "aaaa111",
                "bbbb222"
            )
            .as_deref(),
            Some("https://github.com/acme/skills/compare/aaaa111..bbbb222")
        );
        assert_eq!(
            upstream_compare_url("ssh://git@github.com/acme/skills.git", "aaaa111", "bbbb222")
                .as_deref(),
            Some("https://github.com/acme/skills/compare/aaaa111..bbbb222")
        );
        assert_eq!(
            upstream_compare_url("file:///tmp/local-repo", old, new),
            None
        );
        assert_eq!(
            upstream_compare_url("https://git.internal.corp/team/skills.git", old, new),
            None
        );
    }

    #[test]
    fn upstream_compare_url_with_hosts_supports_enterprise_kinds_and_templates() {
        let old = "1111111111111111111111111111111111111111";
        let new = "2222222222222222222222222222222222222222";
        let mut hosts = BTreeMap::new();
        hosts.insert("github.enterprise.test".to_string(), "github".to_string());
        hosts.insert("gitlab.internal.test".to_string(), "gitlab".to_string());
        hosts.insert(
            "git.custom.test".to_string(),
            "https://code.custom.test/{repo}/diff/{old}..{new}?host={host}".to_string(),
        );

        assert_eq!(
            upstream_compare_url_with_hosts(
                "https://github.enterprise.test/acme/skills.git",
                old,
                new,
                &hosts,
            )
            .as_deref(),
            Some(
                "https://github.enterprise.test/acme/skills/compare/1111111111111111111111111111111111111111..2222222222222222222222222222222222222222"
            )
        );
        assert_eq!(
            upstream_compare_url_with_hosts(
                "git@gitlab.internal.test:grp/sub/skills.git",
                old,
                new,
                &hosts,
            )
            .as_deref(),
            Some(
                "https://gitlab.internal.test/grp/sub/skills/-/compare/1111111111111111111111111111111111111111...2222222222222222222222222222222222222222"
            )
        );
        assert_eq!(
            upstream_compare_url_with_hosts(
                "ssh://git@git.custom.test/team/skills.git",
                old,
                new,
                &hosts,
            )
            .as_deref(),
            Some(
                "https://code.custom.test/team/skills/diff/1111111111111111111111111111111111111111..2222222222222222222222222222222222222222?host=git.custom.test"
            )
        );
        // Case-insensitive host match and host:port fallback.
        hosts.insert("GIT.PORT.TEST".to_string(), "github".to_string());
        assert_eq!(
            upstream_compare_url_with_hosts(
                "https://git.port.test:8443/team/skills",
                "aaaa111",
                "bbbb222",
                &hosts,
            )
            .as_deref(),
            Some("https://git.port.test:8443/team/skills/compare/aaaa111..bbbb222")
        );
        // Invalid templates are ignored rather than producing broken links.
        hosts.insert(
            "bad.test".to_string(),
            "https://bad.test/{repo}".to_string(),
        );
        assert_eq!(
            upstream_compare_url_with_hosts("https://bad.test/team/skills", old, new, &hosts),
            None
        );
        // SSH ports are dropped from web links; plain http keeps its scheme.
        assert_eq!(
            upstream_compare_url_with_hosts(
                "ssh://git@gitlab.internal.test:2222/grp/sub/skills.git",
                old,
                new,
                &hosts,
            )
            .as_deref(),
            Some(
                "https://gitlab.internal.test/grp/sub/skills/-/compare/1111111111111111111111111111111111111111...2222222222222222222222222222222222222222"
            )
        );
        assert_eq!(
            upstream_compare_url_with_hosts(
                "http://github.enterprise.test/acme/skills.git",
                old,
                new,
                &hosts,
            )
            .as_deref(),
            Some(
                "http://github.enterprise.test/acme/skills/compare/1111111111111111111111111111111111111111..2222222222222222222222222222222222222222"
            )
        );
        // GitHub-style hosts require exactly owner/repo.
        assert_eq!(
            upstream_compare_url_with_hosts(
                "https://github.enterprise.test/acme/skills/tree/main/sub",
                old,
                new,
                &hosts,
            ),
            None
        );
    }
}
