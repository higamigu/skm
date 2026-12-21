use skm_core::error::{Result, SkmError};
use std::cmp::Ordering;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

// Environment overrides mirror install.sh and are intended for testing or internal mirrors.
fn repo() -> String {
    std::env::var("SKM_REPO")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "higamigu/skm".to_string())
}

fn github_base() -> String {
    std::env::var("SKM_GITHUB_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://github.com".to_string())
}

fn api_base() -> String {
    std::env::var("SKM_API_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://api.github.com".to_string())
}

fn github_token_from_values(primary: Option<String>, fallback: Option<String>) -> Option<String> {
    let clean = |value: Option<String>| {
        value
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty() && !v.chars().any(char::is_control))
    };
    clean(primary).or_else(|| clean(fallback))
}

fn github_token() -> Option<String> {
    github_token_from_values(
        std::env::var("GITHUB_TOKEN").ok(),
        std::env::var("GH_TOKEN").ok(),
    )
}

fn is_trusted_github_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    parsed.host_str().is_some_and(|host| {
        matches!(
            host.to_ascii_lowercase().as_str(),
            "api.github.com" | "github.com" | "www.github.com"
        )
    })
}

fn github_get(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Result<reqwest::RequestBuilder> {
    let mut req = client.get(url);
    if let Some(token) = token
        && is_trusted_github_url(url)
    {
        let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|e| {
                SkmError::InvalidArgument(format!("invalid GITHUB_TOKEN/GH_TOKEN: {e}"))
            })?;
        value.set_sensitive(true);
        req = req.header(reqwest::header::AUTHORIZATION, value);
    }
    Ok(req)
}

fn http_status_error(
    action: &str,
    url: &str,
    status: reqwest::StatusCode,
    authenticated: bool,
) -> SkmError {
    let hint = if matches!(
        status,
        reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS
    ) {
        if authenticated {
            " (check GITHUB_TOKEN/GH_TOKEN permissions or wait for the rate limit reset)"
        } else {
            " (the request was unauthenticated; set GITHUB_TOKEN or GH_TOKEN, or wait for the rate limit reset)"
        }
    } else {
        ""
    };
    SkmError::Other(anyhow::anyhow!("{action}: {url} returned {status}{hint}"))
}

fn target_triple() -> Result<&'static str> {
    let arch = std::env::consts::ARCH;
    #[cfg(target_os = "linux")]
    {
        match arch {
            "x86_64" => Ok("x86_64-unknown-linux-gnu"),
            "aarch64" => Ok("aarch64-unknown-linux-gnu"),
            _ => Err(SkmError::InvalidArgument(format!(
                "self-update does not support Linux architecture '{arch}'"
            ))),
        }
    }
    #[cfg(target_os = "macos")]
    {
        match arch {
            "x86_64" => Ok("x86_64-apple-darwin"),
            "aarch64" => Ok("aarch64-apple-darwin"),
            _ => Err(SkmError::InvalidArgument(format!(
                "self-update does not support macOS architecture '{arch}'"
            ))),
        }
    }
    #[cfg(target_os = "windows")]
    {
        match arch {
            "x86_64" => Ok("x86_64-pc-windows-msvc"),
            "aarch64" => Ok("aarch64-pc-windows-msvc"),
            _ => Err(SkmError::InvalidArgument(format!(
                "self-update does not support Windows architecture '{arch}'"
            ))),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = arch;
        Err(SkmError::InvalidArgument(
            "self-update is not supported on this operating system".into(),
        ))
    }
}

fn asset_name(version: &str, triple: &str) -> String {
    let ext = if triple.contains("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("skm-{version}-{triple}.{ext}")
}

fn compare_versions(a: &str, b: &str) -> Ordering {
    fn split(v: &str) -> (&str, Option<&str>) {
        let v = v.trim_start_matches('v');
        let core = v.split(['-', '+']).next().unwrap_or("");
        let pre = v
            .split_once('-')
            .map(|(_, p)| p.split('+').next().unwrap_or(p));
        (core, pre)
    }
    fn parts(core: &str) -> Vec<u64> {
        core.split('.')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    }
    let (ac, ap) = split(a);
    let (bc, bp) = split(b);
    let (a, b) = (parts(ac), parts(bc));
    for i in 0..a.len().max(b.len()) {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        match av.cmp(&bv) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    match (ap, bp) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            let a_parts: Vec<&str> = a.split('.').collect();
            let b_parts: Vec<&str> = b.split('.').collect();
            for i in 0..a_parts.len().max(b_parts.len()) {
                let av = a_parts.get(i).copied().unwrap_or("");
                let bv = b_parts.get(i).copied().unwrap_or("");
                let ord = match (av.parse::<u64>(), bv.parse::<u64>()) {
                    (Ok(an), Ok(bn)) => an.cmp(&bn),
                    _ => av.cmp(bv),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        }
    }
}

fn package_manager_hint(path: &Path) -> Option<&'static str> {
    let path = path.to_string_lossy().replace('\\', "/");
    if path.contains("/Cellar/") || path.contains("/homebrew/") || path.contains("/linuxbrew/") {
        Some("Homebrew")
    } else if path.contains("/scoop/apps/") || path.contains("/scoop/shims/") {
        Some("Scoop")
    } else if path.contains("/WinGet/Packages/") {
        Some("Winget")
    } else {
        None
    }
}

fn display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        return stripped.to_string();
    }
    raw.into_owned()
}

#[cfg(windows)]
fn cleanup_stale_old_binary(current: &Path) {
    if let Some(name) = current.file_name().and_then(|n| n.to_str()) {
        let old = current.with_file_name(format!("{name}.old"));
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(not(windows))]
fn cleanup_stale_old_binary(_current: &Path) {}

async fn fetch_latest_version(
    client: &reqwest::Client,
    repo: &str,
    token: Option<&str>,
) -> Result<String> {
    let url = format!("{}/repos/{repo}/releases/latest", api_base());
    let resp = github_get(client, &url, token)?
        .send()
        .await
        .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to check latest release: {e}")))?;
    if !resp.status().is_success() {
        return Err(http_status_error(
            "failed to check latest release",
            &url,
            resp.status(),
            token.is_some() && is_trusted_github_url(&url),
        ));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to read release response: {e}")))?;
    let value: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
        SkmError::Other(anyhow::anyhow!(
            "could not parse latest release response: {e}"
        ))
    })?;
    let tag = value
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            SkmError::Other(anyhow::anyhow!(
                "latest release response did not include tag_name"
            ))
        })?;
    Ok(tag.trim_start_matches('v').to_string())
}

fn sha256_file(path: &Path) -> Result<Option<String>> {
    #[cfg(unix)]
    {
        for (bin, args) in [
            ("sha256sum", vec![path.as_os_str()]),
            (
                "shasum",
                vec![
                    std::ffi::OsStr::new("-a"),
                    std::ffi::OsStr::new("256"),
                    path.as_os_str(),
                ],
            ),
        ] {
            if let Ok(out) = Command::new(bin).args(&args).output()
                && out.status.success()
            {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(hash) = text.split_whitespace().next() {
                    return Ok(Some(hash.to_ascii_lowercase()));
                }
            }
        }
        Ok(None)
    }
    #[cfg(windows)]
    {
        let escaped = path.to_string_lossy().replace('\'', "''");
        let script = format!("(Get-FileHash -Algorithm SHA256 -LiteralPath '{escaped}').Hash");
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output();
        match out {
            Ok(out) if out.status.success() => {
                let hash = String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .to_ascii_lowercase();
                Ok((!hash.is_empty()).then_some(hash))
            }
            _ => Ok(None),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(None)
    }
}

fn extract_archive(archive: &Path, dest: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let script = format!(
            "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
            archive.to_string_lossy().replace('\'', "''"),
            dest.to_string_lossy().replace('\'', "''")
        );
        let status = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .status()
            .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to run Expand-Archive: {e}")))?;
        if !status.success() {
            return Err(SkmError::Other(anyhow::anyhow!(
                "failed to extract {}",
                archive.display()
            )));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let status = Command::new("tar")
            .arg("-xzf")
            .arg(archive)
            .arg("-C")
            .arg(dest)
            .status()
            .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to run tar: {e}")))?;
        if !status.success() {
            return Err(SkmError::Other(anyhow::anyhow!(
                "failed to extract {}",
                archive.display()
            )));
        }
        Ok(())
    }
}

fn replace_binary(current: &Path, new_bin: &Path) -> Result<()> {
    let file_name = current
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| SkmError::InvalidArgument("current executable has no file name".into()))?;
    let staged = current.with_file_name(format!("{file_name}.new"));
    std::fs::copy(new_bin, &staged)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&staged)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&staged, perms)?;
    }
    #[cfg(windows)]
    {
        let old = current.with_file_name(format!("{file_name}.old"));
        let _ = std::fs::remove_file(&old);
        std::fs::rename(current, &old)?;
        if let Err(err) = std::fs::rename(&staged, current) {
            let _ = std::fs::rename(&old, current);
            let _ = std::fs::remove_file(&staged);
            return Err(err.into());
        }
        let _ = std::fs::remove_file(&old);
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(&staged, current)?;
    }
    Ok(())
}

fn run_gh_attestation_verify(
    gh: &Path,
    archive: &Path,
    repo: &str,
    source_ref: Option<&str>,
) -> Result<()> {
    let signer_workflow = format!("{repo}/.github/workflows/release.yml");
    let mut cmd = Command::new(gh);
    cmd.args([
        "attestation",
        "verify",
        "--repo",
        repo,
        "--signer-workflow",
        &signer_workflow,
        "--hostname",
        "github.com",
    ]);
    if let Some(source_ref) = source_ref {
        cmd.args(["--source-ref", source_ref]);
    }
    cmd.arg("--").arg(archive);
    let output = cmd.output().map_err(|e| {
        SkmError::Other(anyhow::anyhow!(
            "failed to run `gh attestation verify`: {e}"
        ))
    })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = [stderr.trim(), stdout.trim()]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or("gh attestation verify failed");
    let lower = detail.to_ascii_lowercase();
    let auth_related = [
        "auth",
        "login",
        "token",
        "401",
        "403",
        "permission",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    let hint = if auth_related {
        "Ensure `gh` is authenticated (`gh auth login`) or GITHUB_TOKEN/GH_TOKEN is set."
    } else {
        "Ensure `gh` is up to date and supports --signer-workflow/--source-ref/--hostname."
    };
    Err(SkmError::Other(anyhow::anyhow!(
        "GitHub artifact attestation verification failed for {}: {detail}. {hint}",
        archive.display()
    )))
}

fn verify_release_artifact_attestation(
    archive: &Path,
    repo: &str,
    source_ref: Option<&str>,
) -> Result<()> {
    let asset = archive
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("release artifact");
    if github_base() != "https://github.com" || api_base() != "https://api.github.com" {
        eprintln!(
            "Warning: skipping GitHub artifact attestation verification for {asset} (non-default release host). Checksum verification was still attempted."
        );
        return Ok(());
    }
    let gh = match which::which("gh") {
        Ok(path) => path,
        Err(_) => {
            eprintln!(
                "Warning: GitHub CLI (`gh`) not found; skipping GitHub artifact attestation verification for {asset}. Install `gh` to verify release build provenance (checksum verification was still attempted)."
            );
            return Ok(());
        }
    };
    run_gh_attestation_verify(&gh, archive, repo, source_ref)?;
    println!("Verified GitHub artifact attestation for {asset}");
    Ok(())
}

pub async fn run_self_update(check: bool, version: Option<String>) -> Result<i32> {
    let current = env!("CARGO_PKG_VERSION");
    let repo = repo();
    let client = reqwest::Client::builder()
        .user_agent(format!("skm/{current}"))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to build HTTP client: {e}")))?;
    let token = github_token();
    let target_version = match version.as_ref() {
        Some(v) => v.trim().trim_start_matches('v').to_string(),
        None => fetch_latest_version(&client, &repo, token.as_deref()).await?,
    };
    if target_version.is_empty() {
        return Err(SkmError::InvalidArgument(
            "release version cannot be empty".into(),
        ));
    }
    let cmp = compare_versions(&target_version, current);
    if check {
        let label = if version.is_some() {
            "requested release"
        } else {
            "latest release"
        };
        println!("skm {current} ({label}: v{target_version})");
        if cmp == Ordering::Greater {
            println!("Update available: run `skm self-update`.");
        } else {
            println!("skm is up to date.");
        }
        return Ok(0);
    }
    if cmp == Ordering::Equal || (version.is_none() && cmp == Ordering::Less) {
        println!("skm is already up to date (v{current}).");
        return Ok(0);
    }
    let current_exe = std::env::current_exe()?;
    let resolved_exe = std::fs::canonicalize(&current_exe).unwrap_or_else(|_| current_exe.clone());
    cleanup_stale_old_binary(&resolved_exe);
    if let Some(manager) = package_manager_hint(&resolved_exe) {
        let resolved_note = if resolved_exe != current_exe {
            format!(" (resolves to {})", display_path(&resolved_exe))
        } else {
            String::new()
        };
        return Err(SkmError::InvalidArgument(format!(
            "skm at {}{resolved_note} appears to be managed by {manager}; update it with {manager} instead of `skm self-update`.",
            display_path(&current_exe)
        )));
    }

    let triple = target_triple()?;
    let asset = asset_name(&target_version, triple);
    let base_url = format!(
        "{}/{repo}/releases/download/v{target_version}",
        github_base()
    );
    let tmp = tempfile::Builder::new()
        .prefix("skm-self-update-")
        .tempdir()?;
    let archive = tmp.path().join(&asset);
    println!("Downloading {asset} (v{target_version})...");
    let asset_url = format!("{base_url}/{asset}");
    let resp = github_get(&client, &asset_url, token.as_deref())?
        .send()
        .await
        .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to download {asset}: {e}")))?;
    if !resp.status().is_success() {
        return Err(http_status_error(
            &format!("failed to download {asset}"),
            &asset_url,
            resp.status(),
            token.is_some() && is_trusted_github_url(&asset_url),
        ));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to read {asset}: {e}")))?;
    std::fs::write(&archive, &bytes)?;

    let sums_url = format!("{base_url}/SHA256SUMS");
    if let Ok(sums_resp) = github_get(&client, &sums_url, token.as_deref())?
        .send()
        .await
        && sums_resp.status().is_success()
        && let Ok(sums_text) = sums_resp.text().await
    {
        let expected = sums_text.lines().find_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            let name = parts.next()?.trim_start_matches('*');
            (name == asset).then(|| hash.to_ascii_lowercase())
        });
        if let Some(expected) = expected {
            if let Some(actual) = sha256_file(&archive)? {
                if actual != expected {
                    return Err(SkmError::Other(anyhow::anyhow!(
                        "checksum verification failed for {asset}"
                    )));
                }
            } else {
                eprintln!(
                    "Warning: no SHA-256 tool found; skipping checksum verification for {asset}."
                );
            }
        } else {
            eprintln!("Warning: SHA256SUMS did not list {asset}; skipping checksum verification.");
        }
    } else {
        eprintln!("Warning: SHA256SUMS not available; skipping checksum verification.");
    }

    verify_release_artifact_attestation(
        &archive,
        &repo,
        Some(&format!("refs/tags/v{target_version}")),
    )?;

    extract_archive(&archive, tmp.path())?;
    let binary_name = if cfg!(windows) { "skm.exe" } else { "skm" };
    let new_bin = tmp.path().join(binary_name);
    if !new_bin.is_file() {
        return Err(SkmError::Other(anyhow::anyhow!(
            "downloaded archive did not contain {binary_name}"
        )));
    }
    if let Err(err) = replace_binary(&resolved_exe, &new_bin) {
        let hint = if matches!(&err, SkmError::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied)
        {
            " (permission denied: re-run with sudo or reinstall with SKM_INSTALL_DIR pointing to a writable directory)"
        } else {
            ""
        };
        return Err(SkmError::Other(anyhow::anyhow!(
            "failed to replace {}: {err}{hint}",
            display_path(&resolved_exe)
        )));
    }
    println!(
        "Updated skm {current} -> v{target_version} ({})",
        display_path(&resolved_exe)
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_versions_handles_padding_and_v_prefix() {
        assert_eq!(compare_versions("v0.6.0", "0.5.0"), Ordering::Greater);
        assert_eq!(compare_versions("0.5.0", "0.5"), Ordering::Equal);
        assert_eq!(compare_versions("0.4.9", "0.5.0"), Ordering::Less);
        assert_eq!(compare_versions("0.6.0-rc.1", "0.6.0"), Ordering::Less);
        assert_eq!(compare_versions("0.6.0", "0.6.0-rc.1"), Ordering::Greater);
        assert_eq!(compare_versions("0.6.0-rc.1", "0.6.0-rc.2"), Ordering::Less);
        assert_eq!(
            compare_versions("0.6.0-rc.10", "0.6.0-rc.2"),
            Ordering::Greater
        );
    }

    #[test]
    fn package_manager_paths_are_detected() {
        assert_eq!(
            package_manager_hint(Path::new("/opt/homebrew/Cellar/skm/0.5.0/bin/skm")),
            Some("Homebrew")
        );
        assert_eq!(
            package_manager_hint(Path::new(
                "C:\\Users\\me\\scoop\\apps\\skm\\current\\skm.exe"
            )),
            Some("Scoop")
        );
        assert_eq!(package_manager_hint(Path::new("/usr/local/bin/skm")), None);
    }

    #[test]
    fn asset_name_uses_platform_archive_extension() {
        assert_eq!(
            asset_name("0.6.0", "x86_64-unknown-linux-gnu"),
            "skm-0.6.0-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            asset_name("0.6.0", "aarch64-pc-windows-msvc"),
            "skm-0.6.0-aarch64-pc-windows-msvc.zip"
        );
    }

    #[test]
    fn github_token_prefers_github_token_and_ignores_blank_values() {
        assert_eq!(
            github_token_from_values(Some("primary".into()), Some("fallback".into())),
            Some("primary".to_string())
        );
        assert_eq!(
            github_token_from_values(Some("  ".into()), Some(" fallback ".into())),
            Some("fallback".to_string())
        );
        assert_eq!(
            github_token_from_values(Some("bad\ntoken".into()), None),
            None
        );
        assert_eq!(github_token_from_values(None, None), None);
    }

    #[test]
    fn github_get_attaches_bearer_only_to_trusted_github_https_hosts() {
        let client = reqwest::Client::new();
        for url in [
            "https://api.github.com/repos/higamigu/skm/releases/latest",
            "https://github.com/higamigu/skm/releases/download/v1.0.0/skm.tar.gz",
        ] {
            let req = github_get(&client, url, Some("secret-token"))
                .unwrap()
                .build()
                .unwrap();
            assert_eq!(
                req.headers()
                    .get(reqwest::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok()),
                Some("Bearer secret-token"),
                "{url}"
            );
        }

        for url in [
            "https://mirror.example.com/repos/higamigu/skm/releases/latest",
            "http://api.github.com/repos/higamigu/skm/releases/latest",
        ] {
            let req = github_get(&client, url, Some("secret-token"))
                .unwrap()
                .build()
                .unwrap();
            assert!(
                req.headers().get(reqwest::header::AUTHORIZATION).is_none(),
                "token must not be sent to {url}"
            );
        }

        let req = github_get(
            &client,
            "https://api.github.com/repos/higamigu/skm/releases/latest",
            None,
        )
        .unwrap()
        .build()
        .unwrap();
        assert!(
            req.headers().get(reqwest::header::AUTHORIZATION).is_none(),
            "no token configured means no Authorization header"
        );
    }

    #[test]
    fn forbidden_error_mentions_unauthenticated_token_hint() {
        let err = http_status_error(
            "failed to check latest release",
            "https://api.github.com/repos/higamigu/skm/releases/latest",
            reqwest::StatusCode::FORBIDDEN,
            false,
        )
        .to_string();
        assert!(err.contains("403"), "{err}");
        assert!(err.contains("unauthenticated"), "{err}");
        assert!(err.contains("GITHUB_TOKEN"), "{err}");
        let rate_limit = http_status_error(
            "failed to check latest release",
            "https://api.github.com/repos/higamigu/skm/releases/latest",
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            true,
        )
        .to_string();
        assert!(rate_limit.contains("429"), "{rate_limit}");
        assert!(rate_limit.contains("GITHUB_TOKEN"), "{rate_limit}");
    }

    #[cfg(unix)]
    #[test]
    fn gh_attestation_verification_pins_repo_workflow_host_and_source_ref() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let args_out = tmp.path().join("args.txt");
        let gh = tmp.path().join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n",
                args_out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let archive = tmp.path().join("skm-1.2.3-x86_64-unknown-linux-gnu.tar.gz");
        std::fs::write(&archive, b"archive").unwrap();

        run_gh_attestation_verify(&gh, &archive, "owner/repo", Some("refs/tags/v1.2.3")).unwrap();

        let args = std::fs::read_to_string(&args_out).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(args[0], "attestation");
        assert_eq!(args[1], "verify");
        assert!(args.windows(2).any(|w| w == ["--repo", "owner/repo"]));
        assert!(args.contains(&"--signer-workflow"));
        assert!(args.contains(&"owner/repo/.github/workflows/release.yml"));
        assert!(args.windows(2).any(|w| w == ["--hostname", "github.com"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--source-ref", "refs/tags/v1.2.3"])
        );
        assert_eq!(args.last(), Some(&archive.to_string_lossy().as_ref()));

        std::fs::write(&gh, "#!/bin/sh\necho 'authentication failed' >&2\nexit 1\n").unwrap();
        let err = run_gh_attestation_verify(&gh, &archive, "owner/repo", None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("GitHub artifact attestation verification failed"),
            "{err}"
        );
        assert!(err.contains("authentication failed"), "{err}");
        assert!(err.contains("gh auth login"), "{err}");

        std::fs::write(
            &gh,
            "#!/bin/sh\necho 'unknown flag: --source-ref' >&2\nexit 1\n",
        )
        .unwrap();
        let err = run_gh_attestation_verify(&gh, &archive, "owner/repo", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("up to date"), "{err}");
        assert!(!err.contains("gh auth login"), "{err}");
    }

    #[test]
    fn replace_binary_swaps_in_new_binary() {
        let tmp = tempfile::TempDir::new().unwrap();
        let current = tmp
            .path()
            .join(if cfg!(windows) { "skm.exe" } else { "skm" });
        let new_bin = tmp
            .path()
            .join(if cfg!(windows) { "new.exe" } else { "new" });
        std::fs::write(&current, b"old").unwrap();
        std::fs::write(&new_bin, b"new").unwrap();
        replace_binary(&current, &new_bin).unwrap();
        assert_eq!(std::fs::read(&current).unwrap(), b"new");
    }
}
