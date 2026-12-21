use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSourceConflict {
    pub skill_id: String,
    pub existing_source: String,
    pub new_source: String,
}

#[derive(Debug, Error)]
pub enum SkmError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("{0}")]
    SelectionRequired(String),

    #[error("unknown agent id: {0}")]
    UnknownAgent(String),

    #[error("unknown skill id: {0}")]
    UnknownSkill(String),

    #[error("unknown subagent id: {0}")]
    UnknownSubagent(String),

    #[error("unknown MCP server id: {0}")]
    UnknownMcp(String),

    #[error("unknown hook id: {0}")]
    UnknownHook(String),

    #[error("unknown recipe id: {0}")]
    UnknownRecipe(String),

    #[error("{}", format_secret_literal_error(.artifact_id, .field, .reason))]
    SecretLiteral {
        artifact_id: String,
        field: String,
        reason: String,
    },

    #[error("unsafe path or identifier '{value}': {reason}")]
    UnsafePath { value: String, reason: String },

    #[error(
        "preset collision for skill '{skill_id}' between presets '{first}' and '{second}'; add an explicit [skills.{skill_id}] override in skm.toml"
    )]
    PresetCollision {
        skill_id: String,
        first: String,
        second: String,
    },

    #[error("integrity mismatch for skill '{skill_id}': lockfile expects {expected}, got {actual}")]
    IntegrityMismatch {
        skill_id: String,
        expected: String,
        actual: String,
    },

    #[error("git command failed: {0}")]
    Git(String),

    #[error("registry error: {0}")]
    Registry(String),

    #[error("manifest error in {path}: {message}")]
    Manifest { path: PathBuf, message: String },

    #[error("{path}: {message}")]
    SkillMd { path: PathBuf, message: String },

    #[error("{path}: {message}")]
    SubagentMd { path: PathBuf, message: String },

    #[error("{}", format_skill_id_conflict(.conflicts))]
    SkillIdConflict { conflicts: Vec<SkillSourceConflict> },

    #[error("{}", format_subagent_id_conflict(.conflicts))]
    SubagentIdConflict { conflicts: Vec<SkillSourceConflict> },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

pub type Result<T> = std::result::Result<T, SkmError>;

impl SkmError {
    /// Maps domain errors to the CLI exit code contract:
    /// 1 = runtime / IO / integrity / git / manifest error
    /// 3 = invalid CLI argument / unknown agent or skill ID / selection required
    /// 4 = refused: skill ID already defined from a different source (nothing written)
    ///
    /// Exit code 2 is reserved for runs that completed but left conflicts or issues
    /// (sync conflicts, `doctor` findings, `update --check`), which is returned as a
    /// successful result rather than an error.
    pub fn exit_code(&self) -> i32 {
        match self {
            SkmError::SkillIdConflict { .. } | SkmError::SubagentIdConflict { .. } => 4,
            SkmError::InvalidArgument(_)
            | SkmError::SelectionRequired(_)
            | SkmError::UnknownAgent(_)
            | SkmError::UnknownSkill(_)
            | SkmError::UnknownSubagent(_)
            | SkmError::UnknownMcp(_)
            | SkmError::UnknownHook(_)
            | SkmError::UnknownRecipe(_)
            | SkmError::UnsafePath { .. } => 3,
            _ => 1,
        }
    }
}

fn format_skill_id_conflict(conflicts: &[SkillSourceConflict]) -> String {
    if conflicts.len() == 1 {
        let c = &conflicts[0];
        format!(
            "skill '{}' already exists from a different source:\n  current: {}\n  new:     {}\n\nRe-run with `--replace` to use the new source instead, or keep both by renaming one skill in the manifest (for example `[skills.{}-2]`).",
            c.skill_id, c.existing_source, c.new_source, c.skill_id
        )
    } else {
        let mut out = format!(
            "{} skill(s) already exist from different sources:",
            conflicts.len()
        );
        for c in conflicts {
            out.push_str(&format!(
                "\n  - '{}':\n      current: {}\n      new:     {}",
                c.skill_id, c.existing_source, c.new_source
            ));
        }
        out.push_str("\n\nRe-run with `--replace` to use the new sources instead, or keep both by renaming the colliding IDs in the manifest.");
        out
    }
}

fn format_subagent_id_conflict(conflicts: &[SkillSourceConflict]) -> String {
    if conflicts.len() == 1 {
        let c = &conflicts[0];
        format!(
            "subagent '{}' already exists from a different source:\n  current: {}\n  new:     {}\n\nRe-run with `--replace` to use the new source instead, or keep both by renaming one subagent in the manifest (for example `[subagents.{}-2]`).",
            c.skill_id, c.existing_source, c.new_source, c.skill_id
        )
    } else {
        let mut out = format!(
            "{} subagent(s) already exist from different sources:",
            conflicts.len()
        );
        for c in conflicts {
            out.push_str(&format!(
                "\n  - '{}':\n      current: {}\n      new:     {}",
                c.skill_id, c.existing_source, c.new_source
            ));
        }
        out.push_str("\n\nRe-run with `--replace` to use the new sources instead, or keep both by renaming the colliding IDs in the manifest.");
        out
    }
}

fn suggest_env_var_name(raw: &str) -> String {
    if raw.eq_ignore_ascii_case("authorization") {
        return "API_TOKEN".to_string();
    }
    let mut out = String::new();
    let mut prev_underscore = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_end_matches('_');
    if trimmed.is_empty() {
        "MCP_SECRET".to_string()
    } else {
        trimmed.to_string()
    }
}

fn format_secret_literal_error(artifact_id: &str, field: &str, reason: &str) -> String {
    let (usage_hint, env_var) = if let Some(var) = field.strip_prefix("env.") {
        (format!("-e '{var}=${{{var}}}'"), var.to_string())
    } else if let Some(header) = field.strip_prefix("headers.") {
        let var = suggest_env_var_name(header);
        let example = if reason.contains(" Basic ") {
            format!("-H '{header}=Basic ${{{var}}}'")
        } else if header.eq_ignore_ascii_case("authorization") || reason.contains(" Bearer ") {
            format!("-H '{header}=Bearer ${{{var}}}'")
        } else {
            format!("-H '{header}=${{{var}}}'")
        };
        (example, var)
    } else if field == "url" {
        (
            "'https://user:${MCP_PASSWORD}@host/...'".to_string(),
            "MCP_PASSWORD".to_string(),
        )
    } else {
        ("${ENV_VAR}".to_string(), "ENV_VAR".to_string())
    };

    // Indents are written after an escape on purpose: a trailing `\` in a string literal
    // also strips the next line's leading whitespace, which would flatten the hint block.
    format!(
        "secret literal detected in '{artifact_id}' ({field}): {reason}. Don't store raw secrets in skm.toml.\n\
         \n  Use an environment variable reference instead (single-quoted so your shell doesn't expand it):\n\
         \x20   {usage_hint}\n\
         \n  Then provide the real value where your agent can read it (pick one):\n\
         \x20   - project-local for one stdio MCP server: add `env_file = \".env.local\"` to [mcp.<id>] and put the variable in that gitignored file (skm launches it via `skm mcp exec <id>`)\n\
         \x20   - direnv: put `export {env_var}=<your-secret>` in a project `.envrc`\n\
         \x20   - secret manager wrapper: e.g. `op run --env-file=.env.local -- <command>`\n\
         \x20   - project-local wrapper script that loads a gitignored secret file and execs the command\n\
         \x20   - or globally in your shell profile (e.g. ~/.zshrc or ~/.bashrc), then restart your agent:\n\
         \x20       export {env_var}=<your-secret>\n\
         \n  Run `skm doctor` to verify the variable is available."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_literal_error_guides_env_header_and_url_references() {
        let env_err = SkmError::SecretLiteral {
            artifact_id: "gh".into(),
            field: "env.GITHUB_TOKEN".into(),
            reason: "value appears to contain a raw secret token ('ghp_...')".into(),
        }
        .to_string();
        assert!(env_err.contains("secret literal detected in 'gh' (env.GITHUB_TOKEN)"));
        assert!(
            env_err.contains("-e 'GITHUB_TOKEN=${GITHUB_TOKEN}'"),
            "{env_err}"
        );
        assert!(
            env_err.contains("export GITHUB_TOKEN=<your-secret>"),
            "{env_err}"
        );
        assert!(env_err.contains("skm doctor"), "{env_err}");
        assert!(env_err.contains("env_file = \".env.local\""), "{env_err}");
        assert!(env_err.contains("direnv"), "{env_err}");
        assert!(env_err.contains("op run"), "{env_err}");
        assert!(env_err.contains("wrapper script"), "{env_err}");
        assert!(
            env_err.contains("\n  Use an environment variable reference")
                && env_err.contains("\n    -e 'GITHUB_TOKEN=${GITHUB_TOKEN}'")
                && env_err.contains("\n        export GITHUB_TOKEN=<your-secret>"),
            "hint block should be indented: {env_err}"
        );

        let hdr_err = SkmError::SecretLiteral {
            artifact_id: "api".into(),
            field: "headers.Authorization".into(),
            reason: "header contains a raw bearer token".into(),
        }
        .to_string();
        assert!(
            hdr_err.contains("-H 'Authorization=Bearer ${API_TOKEN}'"),
            "{hdr_err}"
        );
        assert!(
            hdr_err.contains("export API_TOKEN=<your-secret>"),
            "{hdr_err}"
        );

        let basic_err = SkmError::SecretLiteral {
            artifact_id: "api".into(),
            field: "headers.Authorization".into(),
            reason: "authorization header contains a raw Basic credential literal".into(),
        }
        .to_string();
        assert!(
            basic_err.contains("-H 'Authorization=Basic ${API_TOKEN}'"),
            "{basic_err}"
        );

        let url_err = SkmError::SecretLiteral {
            artifact_id: "db".into(),
            field: "url".into(),
            reason: "URL contains a hardcoded password in userinfo".into(),
        }
        .to_string();
        assert!(url_err.contains("${MCP_PASSWORD}"), "{url_err}");
        assert!(
            url_err.contains("export MCP_PASSWORD=<your-secret>"),
            "{url_err}"
        );
    }
}
