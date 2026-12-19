use crate::config::AppPaths;
use crate::error::{Result, SkmError};
use crate::ledger::LedgerScope;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const BUILTIN_RECIPES: &[(&str, &str)] = &[("rtk", include_str!("../../../recipes/rtk.toml"))];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecipeAgentCommands {
    #[serde(default)]
    pub install_cmd: Vec<String>,
    #[serde(default)]
    pub global_install_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub project_install_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub uninstall_cmd: Vec<String>,
    #[serde(default)]
    pub global_uninstall_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub project_uninstall_cmd: Option<Vec<String>>,
    /// Substring expected in `status_cmd` output when this agent's hook is installed.
    #[serde(default)]
    pub status_ok_contains: Option<String>,
}

impl RecipeAgentCommands {
    pub fn install_command_for(&self, scope: LedgerScope) -> Vec<String> {
        match scope {
            LedgerScope::Global => self
                .global_install_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.install_cmd.clone()),
            LedgerScope::Project => self
                .project_install_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.install_cmd.clone()),
        }
    }

    pub fn uninstall_command_for(&self, scope: LedgerScope) -> Vec<String> {
        match scope {
            LedgerScope::Global => self
                .global_uninstall_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.uninstall_cmd.clone()),
            LedgerScope::Project => self
                .project_uninstall_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.uninstall_cmd.clone()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecipeDescriptor {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    pub binary: String,
    #[serde(default)]
    pub min_version: Option<String>,
    #[serde(default = "default_version_args")]
    pub version_args: Vec<String>,
    #[serde(default)]
    pub install_cmd: Vec<String>,
    #[serde(default)]
    pub global_install_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub project_install_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub uninstall_cmd: Vec<String>,
    #[serde(default)]
    pub global_uninstall_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub project_uninstall_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub status_cmd: Vec<String>,
    /// Status command for global installs; falls back to `status_cmd` when unset or empty.
    #[serde(default)]
    pub global_status_cmd: Option<Vec<String>>,
    /// Status command for project installs (run from the workspace root); falls back to
    /// `status_cmd` when unset or empty.
    #[serde(default)]
    pub project_status_cmd: Option<Vec<String>>,
    /// Optional command whose output reports the tool's own version, for tools run through a
    /// runtime (`binary = "node"`). Display only: `min_version` still applies to `binary`.
    #[serde(default)]
    pub tool_version_cmd: Option<Vec<String>>,
    /// Optional text marking the output line that holds the tool's version: the first version
    /// on the first line containing it is used. Without `tool_version_cmd`, skm reads it from
    /// the status command's output, so no extra process runs.
    #[serde(default)]
    pub tool_version_marker: Option<String>,
    /// Optional substrings where at least one must appear in `status_cmd` output for health to pass.
    #[serde(default)]
    pub status_ok_patterns: Vec<String>,
    /// Optional substrings that mark `status_cmd` output as unhealthy even when it exits 0.
    #[serde(default)]
    pub status_fail_patterns: Vec<String>,
    #[serde(default)]
    pub supported_agents: Vec<String>,
    /// Optional per-agent command overrides keyed by agent ID.
    #[serde(default)]
    pub agents: BTreeMap<String, RecipeAgentCommands>,
}

fn default_schema_version() -> u32 {
    1
}

fn default_version_args() -> Vec<String> {
    vec!["--version".to_string()]
}

impl RecipeDescriptor {
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    pub fn supports_agent(&self, agent_id: &str) -> bool {
        if !self.supported_agents.is_empty() {
            self.supported_agents.iter().any(|a| a == agent_id)
        } else if !self.agents.is_empty() {
            self.agents.contains_key(agent_id)
        } else {
            true
        }
    }

    pub fn uses_per_agent_commands(&self) -> bool {
        !self.agents.is_empty()
    }

    pub fn install_command_for(&self, scope: LedgerScope) -> Vec<String> {
        match scope {
            LedgerScope::Global => self
                .global_install_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.install_cmd.clone()),
            LedgerScope::Project => self
                .project_install_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.install_cmd.clone()),
        }
    }

    pub fn install_command_for_agent(&self, scope: LedgerScope, agent_id: &str) -> Vec<String> {
        if let Some(cfg) = self.agents.get(agent_id) {
            let cmd = cfg.install_command_for(scope);
            if !cmd.is_empty() {
                return cmd;
            }
        }
        self.install_command_for(scope)
    }

    pub fn uninstall_command_for(&self, scope: LedgerScope) -> Vec<String> {
        match scope {
            LedgerScope::Global => self
                .global_uninstall_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.uninstall_cmd.clone()),
            LedgerScope::Project => self
                .project_uninstall_cmd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| self.uninstall_cmd.clone()),
        }
    }

    pub fn uninstall_command_for_agent(&self, scope: LedgerScope, agent_id: &str) -> Vec<String> {
        if let Some(cfg) = self.agents.get(agent_id) {
            let cmd = cfg.uninstall_command_for(scope);
            if !cmd.is_empty() {
                return cmd;
            }
        }
        self.uninstall_command_for(scope)
    }

    pub fn status_command_for(&self, scope: LedgerScope) -> Vec<String> {
        let scoped = match scope {
            LedgerScope::Global => &self.global_status_cmd,
            LedgerScope::Project => &self.project_status_cmd,
        };
        scoped
            .clone()
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| self.status_cmd.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedRecipe {
    pub descriptor: RecipeDescriptor,
    pub binary_path: Option<PathBuf>,
    pub is_custom: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeHealth {
    pub recipe_id: String,
    pub binary_found: bool,
    pub binary_path: Option<PathBuf>,
    /// Version of `binary` (the runtime for tools like `node`), checked against `min_version`.
    pub detected_version: Option<String>,
    /// The tool's own version from `tool_version_cmd` / `tool_version_marker`, when configured.
    #[serde(default)]
    pub tool_version: Option<String>,
    pub version_ok: bool,
    pub status_ok: Option<bool>,
    pub status_output: Option<String>,
}

/// Loads embedded built-in hook recipes merged with user overrides in `<config>/recipes/*.toml`.
pub fn load_recipes(paths: &AppPaths) -> Result<Vec<(RecipeDescriptor, bool)>> {
    let mut map: BTreeMap<String, (RecipeDescriptor, bool)> = BTreeMap::new();

    for (name, raw) in BUILTIN_RECIPES {
        let desc: RecipeDescriptor = toml::from_str(raw).map_err(|e| SkmError::Manifest {
            path: PathBuf::from(format!("builtin:recipes/{name}.toml")),
            message: e.to_string(),
        })?;
        map.insert(desc.id.clone(), (desc, false));
    }

    let user_dir = paths.user_recipes_dir();
    if user_dir.is_dir() {
        for entry in std::fs::read_dir(&user_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let raw = std::fs::read_to_string(&path)?;
            let desc: RecipeDescriptor = toml::from_str(&raw).map_err(|e| SkmError::Manifest {
                path: path.clone(),
                message: e.to_string(),
            })?;
            crate::store::validate_skill_id(&desc.id)?;
            map.insert(desc.id.clone(), (desc, true));
        }
    }

    Ok(map.into_values().collect())
}

/// Zero-fork detection of all available recipes (uses `which` only).
pub fn probe_recipes(paths: &AppPaths) -> Result<Vec<ResolvedRecipe>> {
    let loaded = load_recipes(paths)?;
    let mut out = Vec::with_capacity(loaded.len());
    for (descriptor, is_custom) in loaded {
        let binary_path = which::which(&descriptor.binary).ok();
        out.push(ResolvedRecipe {
            descriptor,
            binary_path,
            is_custom,
        });
    }
    Ok(out)
}

/// Runs version and status checks for a recipe (used by `skm doctor` and `skm hooks recipes`).
pub fn check_recipe_health(
    recipe: &ResolvedRecipe,
    scope: LedgerScope,
    working_dir: Option<&Path>,
) -> RecipeHealth {
    check_recipe_health_for_agents(recipe, scope, working_dir, &[])
}

/// Runs version and status checks for a recipe, optionally verifying per-agent status markers
/// for the specific agents that skm installed.
pub fn check_recipe_health_for_agents(
    recipe: &ResolvedRecipe,
    scope: LedgerScope,
    working_dir: Option<&Path>,
    installed_agents: &[String],
) -> RecipeHealth {
    let binary_found = recipe.binary_path.is_some();
    if !binary_found {
        return RecipeHealth {
            recipe_id: recipe.descriptor.id.clone(),
            binary_found: false,
            binary_path: None,
            detected_version: None,
            tool_version: None,
            version_ok: false,
            status_ok: None,
            status_output: None,
        };
    }

    let detected_version =
        probe_binary_version(&recipe.descriptor.binary, &recipe.descriptor.version_args);
    let version_ok = match (&recipe.descriptor.min_version, &detected_version) {
        (Some(req), Some(found)) => compare_semver(found, req)
            .map(|ord| ord != std::cmp::Ordering::Less)
            .unwrap_or(true),
        (Some(_), None) => true,
        (None, _) => true,
    };

    let desc = &recipe.descriptor;
    let status_cmd = desc.status_command_for(scope);
    let mut raw_status_output = None;
    let (status_ok, status_output) = if status_cmd.is_empty() {
        (None, None)
    } else {
        match run_recipe_command(&status_cmd, working_dir) {
            Ok(out) => {
                raw_status_output = Some(out.clone());
                evaluate_recipe_status_output(desc, installed_agents, out)
            }
            Err(err) => (Some(false), Some(err.to_string())),
        }
    };

    let marker = desc
        .tool_version_marker
        .as_deref()
        .filter(|m| !m.is_empty());
    let tool_version = match desc.tool_version_cmd.as_deref().filter(|c| !c.is_empty()) {
        Some(cmd) => run_recipe_command(cmd, working_dir)
            .ok()
            .and_then(|out| extract_tool_version(&out, marker)),
        None => marker
            .zip(raw_status_output.as_deref())
            .and_then(|(m, out)| extract_tool_version(out, Some(m))),
    };

    RecipeHealth {
        recipe_id: recipe.descriptor.id.clone(),
        binary_found: true,
        binary_path: recipe.binary_path.clone(),
        detected_version,
        tool_version,
        version_ok,
        status_ok,
        status_output,
    }
}

fn evaluate_recipe_status_output(
    desc: &RecipeDescriptor,
    installed_agents: &[String],
    out: String,
) -> (Option<bool>, Option<String>) {
    // If specific installed agents define `status_ok_contains`, verify every one of them.
    let mut missing_agents = Vec::new();
    let mut checked_per_agent = false;
    for agent_id in installed_agents {
        if let Some(marker) = desc
            .agents
            .get(agent_id)
            .and_then(|cfg| cfg.status_ok_contains.as_deref())
            .filter(|m| !m.is_empty())
        {
            checked_per_agent = true;
            if !out.contains(marker) {
                missing_agents.push(agent_id.as_str());
            }
        }
    }
    if checked_per_agent {
        if !missing_agents.is_empty() {
            let detail = if out.is_empty() {
                format!(
                    "hook not verified as installed for {}",
                    missing_agents.join(", ")
                )
            } else {
                format!(
                    "hook not verified as installed for {}:\n{out}",
                    missing_agents.join(", ")
                )
            };
            return (Some(false), Some(detail));
        }
        return (Some(true), if out.is_empty() { None } else { Some(out) });
    }

    if desc
        .status_fail_patterns
        .iter()
        .any(|p| !p.is_empty() && out.contains(p))
    {
        return (Some(false), if out.is_empty() { None } else { Some(out) });
    }
    let has_per_agent_markers = desc.agents.values().any(|cfg| {
        cfg.status_ok_contains
            .as_deref()
            .is_some_and(|m| !m.is_empty())
    });
    if !installed_agents.is_empty() && has_per_agent_markers {
        // Installed agents all omit `status_ok_contains` on a recipe whose `status_cmd` only
        // emits markers for a subset of agents (e.g. `rtk init --show` does not report agy/pi).
        // Avoid failing against other agents' `status_ok_patterns`.
        return (None, if out.is_empty() { None } else { Some(out) });
    }
    if !desc.status_ok_patterns.is_empty()
        && !desc
            .status_ok_patterns
            .iter()
            .any(|p| !p.is_empty() && out.contains(p))
    {
        return (Some(false), if out.is_empty() { None } else { Some(out) });
    }
    (Some(true), if out.is_empty() { None } else { Some(out) })
}

pub fn probe_binary_version(binary: &str, version_args: &[String]) -> Option<String> {
    let args = if version_args.is_empty() {
        vec!["--version".to_string()]
    } else {
        version_args.to_vec()
    };
    let output = Command::new(binary).args(&args).output().ok()?;
    // A failing version command (e.g. a broken shim) prints someone else's error text; any
    // version in it is not this binary's.
    if !output.status.success() {
        return None;
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    extract_semver(&combined)
}

pub fn run_recipe_command(cmd: &[String], working_dir: Option<&Path>) -> Result<String> {
    let Some((prog, args)) = cmd.split_first() else {
        return Err(SkmError::InvalidArgument("empty recipe command".into()));
    };
    let mut command = Command::new(prog);
    command.args(args);
    if let Some(dir) = working_dir {
        command.current_dir(dir);
    }
    let output = command.output().map_err(|e| {
        SkmError::Other(anyhow::anyhow!(
            "failed to run recipe command '{}': {e}",
            cmd.join(" ")
        ))
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            output.status.to_string()
        };
        return Err(SkmError::Other(anyhow::anyhow!(
            "recipe command '{}' failed: {detail}",
            cmd.join(" ")
        )));
    }
    Ok(match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => format!("{stdout}\n{stderr}"),
        (false, true) => stdout,
        (true, false) => stderr,
        (true, true) => String::new(),
    })
}

/// Extracts a tool version from command output: with a marker, from the first line containing
/// it; otherwise the first version anywhere in the output.
pub fn extract_tool_version(text: &str, marker: Option<&str>) -> Option<String> {
    match marker.filter(|m| !m.is_empty()) {
        Some(m) => text
            .lines()
            .find(|line| line.contains(m))
            .and_then(extract_semver),
        None => extract_semver(text),
    }
}

/// Extracts the first `MAJOR.MINOR.PATCH` (or `MAJOR.MINOR`) version token from output text.
pub fn extract_semver(text: &str) -> Option<String> {
    for token in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-') {
        let trimmed = token.trim_start_matches('v').trim_start_matches('V');
        let core = trimmed.split('-').next().unwrap_or(trimmed);
        let parts: Vec<&str> = core.split('.').collect();
        if (parts.len() == 2 || parts.len() == 3)
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        {
            return Some(if parts.len() == 2 {
                format!("{}.{}.0", parts[0], parts[1])
            } else {
                core.to_string()
            });
        }
    }
    None
}

pub fn compare_semver(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let parse = |s: &str| -> Option<(u64, u64, u64)> {
        let core = s.trim_start_matches('v').split('-').next()?;
        let parts: Vec<u64> = core
            .split('.')
            .map(|p| p.parse::<u64>().ok())
            .collect::<Option<Vec<_>>>()?;
        match parts.as_slice() {
            [maj, min] => Some((*maj, *min, 0)),
            [maj, min, pat] => Some((*maj, *min, *pat)),
            _ => None,
        }
    };
    Some(parse(a)?.cmp(&parse(b)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn loads_builtin_rtk_recipe_and_allows_user_override() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let recipes = load_recipes(&paths).unwrap();
        assert!(recipes.iter().any(|(r, custom)| r.id == "rtk" && !custom));

        std::fs::create_dir_all(paths.user_recipes_dir()).unwrap();
        std::fs::write(
            paths.user_recipes_dir().join("custom-tool.toml"),
            r#"
schema_version = 1
id = "custom-tool"
name = "Custom Tool"
binary = "custom-tool"
install_cmd = ["custom-tool", "install"]
uninstall_cmd = ["custom-tool", "uninstall"]
status_cmd = ["custom-tool", "status"]
"#,
        )
        .unwrap();
        let recipes2 = load_recipes(&paths).unwrap();
        assert!(
            recipes2
                .iter()
                .any(|(r, custom)| r.id == "custom-tool" && *custom)
        );
    }

    #[cfg(unix)]
    #[test]
    fn failing_recipe_command_without_output_reports_exit_status_once() {
        let cmd = vec!["sh".to_string(), "-c".to_string(), "exit 3".to_string()];
        let err = run_recipe_command(&cmd, None).unwrap_err().to_string();
        assert!(err.contains("exit status: 3"), "{err}");
        assert!(!err.contains("exit status exit status"), "{err}");
    }

    fn sh_recipe(extra: &str) -> ResolvedRecipe {
        let descriptor: RecipeDescriptor = toml::from_str(&format!(
            r#"
id = "shtool"
binary = "sh"
version_args = ["-c", "echo runtime 26.1.0"]
install_cmd = ["sh", "-c", "true"]
{extra}
"#
        ))
        .unwrap();
        ResolvedRecipe {
            binary_path: which::which("sh").ok(),
            descriptor,
            is_custom: true,
        }
    }

    #[test]
    fn status_command_for_prefers_scoped_and_falls_back_to_status_cmd() {
        let desc = sh_recipe(
            r#"
status_cmd = ["tool", "status"]
project_status_cmd = ["tool", "status", "--project", "."]
global_status_cmd = []
"#,
        )
        .descriptor;
        assert_eq!(
            desc.status_command_for(LedgerScope::Project),
            vec!["tool", "status", "--project", "."]
        );
        // An empty scoped command falls back, like install/uninstall.
        assert_eq!(
            desc.status_command_for(LedgerScope::Global),
            vec!["tool", "status"]
        );
    }

    #[test]
    fn extract_tool_version_uses_first_line_with_marker() {
        let text =
            "agy-fast health check:\n  - Node.js     : v26.14.0 (OK)\n  - Version     : v0.4.0\n";
        assert_eq!(
            extract_tool_version(text, Some("- Version")),
            Some("0.4.0".into())
        );
        let json = "{\n  \"nodeVersion\": \"26.14.0\",\n  \"version\": \"0.4.0\",\n}";
        assert_eq!(
            extract_tool_version(json, Some("\"version\":")),
            Some("0.4.0".into())
        );
        assert_eq!(extract_tool_version(json, None), Some("26.14.0".into()));
        assert_eq!(extract_tool_version(text, Some("no such line")), None);
    }

    #[cfg(unix)]
    #[test]
    fn health_reads_tool_version_from_status_output_with_marker() {
        let rec = sh_recipe(
            r#"
status_cmd = ["sh", "-c", "printf 'Node : v26.1.0\n- Version : v0.4.0\n'"]
tool_version_marker = "- Version"
"#,
        );
        let h = check_recipe_health(&rec, LedgerScope::Global, None);
        assert_eq!(h.detected_version.as_deref(), Some("26.1.0"));
        assert_eq!(h.tool_version.as_deref(), Some("0.4.0"));
        assert_eq!(h.status_ok, Some(true));
    }

    #[cfg(unix)]
    #[test]
    fn health_reads_tool_version_from_tool_version_cmd() {
        let rec = sh_recipe(
            r#"
tool_version_cmd = ["sh", "-c", "echo '{\"nodeVersion\": \"26.1.0\",'; echo '\"version\": \"0.4.0\"}'"]
tool_version_marker = "\"version\":"
"#,
        );
        let h = check_recipe_health(&rec, LedgerScope::Global, None);
        assert_eq!(h.tool_version.as_deref(), Some("0.4.0"));
        assert_eq!(h.status_ok, None);

        let no_marker = sh_recipe(r#"tool_version_cmd = ["sh", "-c", "echo tool 1.2.3"]"#);
        let h = check_recipe_health(&no_marker, LedgerScope::Global, None);
        assert_eq!(h.tool_version.as_deref(), Some("1.2.3"));
    }

    #[cfg(unix)]
    #[test]
    fn health_has_no_tool_version_without_tool_version_fields() {
        let rec = sh_recipe(r#"status_cmd = ["sh", "-c", "echo tool 9.9.9"]"#);
        let h = check_recipe_health(&rec, LedgerScope::Global, None);
        assert_eq!(h.detected_version.as_deref(), Some("26.1.0"));
        assert_eq!(h.tool_version, None);
    }

    #[cfg(unix)]
    #[test]
    fn health_runs_the_status_command_for_the_given_scope() {
        let rec = sh_recipe(
            r#"
status_cmd = ["sh", "-c", "exit 0"]
project_status_cmd = ["sh", "-c", "echo 'not installed in project'; exit 1"]
"#,
        );
        let global = check_recipe_health(&rec, LedgerScope::Global, None);
        assert_eq!(global.status_ok, Some(true));
        let project = check_recipe_health(&rec, LedgerScope::Project, None);
        assert_eq!(project.status_ok, Some(false));
        assert!(
            project
                .status_output
                .unwrap()
                .contains("not installed in project")
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_binary_version_ignores_failed_version_command() {
        let fail = vec![
            "-c".to_string(),
            "echo 'Version: 9.9.9'; exit 1".to_string(),
        ];
        assert_eq!(probe_binary_version("sh", &fail), None);
        let ok = vec!["-c".to_string(), "echo 'tool 1.2.3'".to_string()];
        assert_eq!(probe_binary_version("sh", &ok), Some("1.2.3".into()));
    }

    #[test]
    fn semver_extraction_and_comparison() {
        assert_eq!(extract_semver("rtk 0.23.4 (abc123)"), Some("0.23.4".into()));
        assert_eq!(extract_semver("tool v1.2"), Some("1.2.0".into()));
        assert_eq!(
            compare_semver("0.23.4", "0.1.0"),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            compare_semver("0.1.0", "0.2.0"),
            Some(std::cmp::Ordering::Less)
        );
    }

    #[test]
    fn rtk_recipe_enforces_supported_agents_per_agent_cmds_and_status_markers() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("cfg"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let rtk = load_recipes(&paths)
            .unwrap()
            .into_iter()
            .find(|(r, _)| r.id == "rtk")
            .unwrap()
            .0;

        assert!(rtk.supports_agent("claude"));
        assert!(rtk.supports_agent("opencode"));
        assert!(rtk.supports_agent("cursor"));
        assert!(rtk.supports_agent("codex"));
        assert!(rtk.supports_agent("pi"));
        assert!(rtk.supports_agent("agy"));
        assert!(!rtk.supports_agent("unknown"));

        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Global, "claude"),
            vec!["rtk", "init", "--global", "--auto-patch"]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Global, "opencode"),
            vec!["rtk", "init", "--global", "--opencode", "--auto-patch"]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Global, "agy"),
            vec!["rtk", "init", "--global", "--agent", "antigravity"]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Project, "agy"),
            vec!["rtk", "init", "--agent", "antigravity"]
        );
        assert_eq!(
            rtk.uninstall_command_for_agent(LedgerScope::Global, "agy"),
            vec![
                "rtk",
                "init",
                "--global",
                "--agent",
                "antigravity",
                "--uninstall"
            ]
        );
        assert_eq!(
            rtk.uninstall_command_for_agent(LedgerScope::Project, "agy"),
            vec!["rtk", "init", "--agent", "antigravity", "--uninstall"]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Global, "pi"),
            vec!["rtk", "init", "--global", "--agent", "pi"]
        );
        assert_eq!(
            rtk.install_command_for_agent(LedgerScope::Project, "pi"),
            vec!["rtk", "init", "--agent", "pi"]
        );
        assert_eq!(
            rtk.uninstall_command_for_agent(LedgerScope::Global, "pi"),
            vec![
                "rtk",
                "init",
                "--global",
                "--agent",
                "pi",
                "--uninstall",
                "--auto-patch"
            ]
        );
        assert_eq!(
            rtk.uninstall_command_for_agent(LedgerScope::Project, "pi"),
            vec![
                "rtk",
                "init",
                "--agent",
                "pi",
                "--uninstall",
                "--auto-patch"
            ]
        );

        // Exact issue #19 repro output: exits 0 with RTK.md ok, but Hook: not found
        let partial_out = "[--] Hook: not found\n[ok] RTK.md: ~/.claude/RTK.md (slim mode)\n[--] OpenCode: plugin not found\n".to_string();
        let (ok, _) = evaluate_recipe_status_output(&rtk, &[], partial_out.clone());
        assert_eq!(ok, Some(false));
        let (ok_claude, detail) =
            evaluate_recipe_status_output(&rtk, &["claude".into()], partial_out);
        assert_eq!(ok_claude, Some(false));
        assert!(detail.unwrap().contains("claude"));

        // Healthy output for Claude passes
        let healthy_claude =
            "[ok] Hook: ~/.claude/hooks/rtk-rewrite.sh\n[ok] RTK.md: ~/.claude/RTK.md\n"
                .to_string();
        let (ok_good, _) = evaluate_recipe_status_output(&rtk, &["claude".into()], healthy_claude);
        assert_eq!(ok_good, Some(true));

        // Agents without per-agent `status_ok_contains` markers (agy, pi, codex) are not reported
        // by `rtk init --show`, so doctor must not fail them against Claude/OpenCode/Cursor
        // `status_ok_patterns` when only those agents are installed.
        let no_claude_out =
            "[--] Hook: not found\n[--] OpenCode: plugin not found\n[--] Cursor hook: not found\n"
                .to_string();
        let (ok_agy_pi, _) = evaluate_recipe_status_output(
            &rtk,
            &["agy".into(), "pi".into()],
            no_claude_out.clone(),
        );
        assert_eq!(ok_agy_pi, None);
        let (ok_codex, _) =
            evaluate_recipe_status_output(&rtk, &["codex".into()], no_claude_out);
        assert_eq!(ok_codex, None);
    }
}
