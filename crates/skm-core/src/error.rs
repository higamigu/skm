use std::path::PathBuf;
use thiserror::Error;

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

    #[error("unknown MCP server id: {0}")]
    UnknownMcp(String),

    #[error("unknown hook id: {0}")]
    UnknownHook(String),

    #[error("secret literal detected in '{artifact_id}' ({field}): {reason}; use ${{ENV_VAR}} indirection instead")]
    SecretLiteral {
        artifact_id: String,
        field: String,
        reason: String,
    },

    #[error("unsafe path or identifier '{value}': {reason}")]
    UnsafePath { value: String, reason: String },

    #[error("preset collision for skill '{skill_id}' between presets '{first}' and '{second}'; add an explicit [skills.{skill_id}] override in skm.toml")]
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
    pub fn exit_code(&self) -> i32 {
        match self {
            SkmError::InvalidArgument(_)
            | SkmError::SelectionRequired(_)
            | SkmError::UnknownAgent(_)
            | SkmError::UnknownSkill(_)
            | SkmError::UnknownMcp(_)
            | SkmError::UnknownHook(_)
            | SkmError::UnsafePath { .. } => 3,
            _ => 1,
        }
    }
}
