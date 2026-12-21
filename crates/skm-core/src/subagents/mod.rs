use crate::agents::SubagentFormat;
use crate::discovery::{ParsedSubagent, SubagentFrontmatter};
use crate::error::{Result, SkmError};
use crate::store::validate_skill_id;
use serde::{Deserialize, Serialize};

/// Bumped whenever any renderer output changes, so the next sync re-renders and re-deploys.
/// Subagent ledger entries store this version in `LedgerEntry.managed_value_json`; Doctor's
/// stale-render check and the SubagentAdapter both compare against that marker.
pub const RENDERER_VERSION: u32 = 1;

/// Formats with a renderer implemented in the current release. Formats not yet implemented
/// (for example Codex/Antigravity before their renderers land) are reported as
/// `unsupported_format` notices instead of failing a whole sync.
pub fn is_format_implemented(format: SubagentFormat) -> bool {
    matches!(
        format,
        SubagentFormat::ClaudeMd | SubagentFormat::CursorMd | SubagentFormat::OpencodeMd
    )
}

pub const NOTICE_RESTRICTION_DROPPED: &str = "restriction_dropped";
pub const NOTICE_MODEL_DROPPED: &str = "model_dropped";
pub const NOTICE_COLOR_DROPPED: &str = "color_dropped";
pub const NOTICE_TOOL_UNMAPPED: &str = "tool_unmapped";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderNotice {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedFile {
    pub file_name: String,
    pub contents: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedSubagent {
    pub files: Vec<RenderedFile>,
    pub notices: Vec<RenderNotice>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRestriction {
    Unrestricted,
    Restricted { read_only: bool },
}

const WRITE_TOOLS: &[&str] = &["Write", "Edit", "MultiEdit", "NotebookEdit", "Bash"];
const OPENCODE_ACTIONS: &[&str] = &[
    "read",
    "glob",
    "grep",
    "edit",
    "shell",
    "webfetch",
    "websearch",
    "subagent",
    "skill",
];

pub fn analyze_tool_restriction(frontmatter: &SubagentFrontmatter) -> ToolRestriction {
    match &frontmatter.tools {
        None => ToolRestriction::Unrestricted,
        Some(tools) => {
            let read_only = !tools
                .iter()
                .any(|tool| WRITE_TOOLS.iter().any(|write_tool| tool == write_tool));
            ToolRestriction::Restricted { read_only }
        }
    }
}

/// Returns the extension used by a format's deployed file.
pub fn format_extension(format: SubagentFormat) -> &'static str {
    match format {
        SubagentFormat::CodexToml => "toml",
        SubagentFormat::ClaudeMd
        | SubagentFormat::CursorMd
        | SubagentFormat::OpencodeMd
        | SubagentFormat::AgyMd => "md",
    }
}

/// Cache key for a rendered blob, scoped to source content, subagent ID, target format,
/// and renderer version so a renderer bump forces a re-render.
pub fn render_cache_key(
    source_hash: &str,
    id: &str,
    format: SubagentFormat,
    renderer_version: u32,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(source_hash.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(id.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(format.as_str().as_bytes());
    hasher.update(&[0u8]);
    hasher.update(&renderer_version.to_le_bytes());
    hasher.finalize().to_hex().to_string()
}

pub fn render(
    parsed: &ParsedSubagent,
    id: &str,
    format: SubagentFormat,
) -> Result<RenderedSubagent> {
    validate_skill_id(id)?;
    let file_name = format!("{id}.{}", format_extension(format));
    let mut notices = Vec::new();
    let contents = match format {
        SubagentFormat::ClaudeMd => render_claude_md(parsed, id),
        SubagentFormat::CursorMd => render_cursor_md(parsed, id, &mut notices),
        SubagentFormat::OpencodeMd => render_opencode_md(parsed, &mut notices),
        SubagentFormat::CodexToml | SubagentFormat::AgyMd => {
            return Err(SkmError::InvalidArgument(format!(
                "subagent format '{}' is not implemented yet",
                format.as_str()
            )));
        }
    };
    Ok(RenderedSubagent {
        files: vec![RenderedFile {
            file_name,
            contents,
        }],
        notices,
    })
}

fn render_claude_md(parsed: &ParsedSubagent, id: &str) -> String {
    let fm = &parsed.frontmatter;
    let mut fields = vec![
        format!("name: {}", yaml_scalar(id)),
        format!("description: {}", yaml_scalar(&fm.description)),
    ];
    if let Some(tools) = &fm.tools {
        fields.push(format!("tools: {}", yaml_scalar(&tools.join(", "))));
    }
    if let Some(model) = &fm.model {
        fields.push(format!("model: {}", yaml_scalar(model)));
    }
    if let Some(color) = &fm.color {
        fields.push(format!("color: {}", yaml_scalar(color)));
    }
    markdown_document(&fields, &parsed.body)
}

fn render_cursor_md(parsed: &ParsedSubagent, id: &str, notices: &mut Vec<RenderNotice>) -> String {
    let fm = &parsed.frontmatter;
    let restriction = analyze_tool_restriction(fm);
    let mut fields = vec![
        format!("name: {}", yaml_scalar(id)),
        format!("description: {}", yaml_scalar(&fm.description)),
    ];
    if let Some(model) = &fm.model {
        if cursor_accepts_model(model) {
            fields.push(format!("model: {}", yaml_scalar(model)));
        } else {
            notices.push(RenderNotice {
                code: NOTICE_MODEL_DROPPED.into(),
                message: format!(
                    "cursor_md: model '{model}' is not a Cursor model ID or 'inherit'; dropped"
                ),
            });
        }
    }
    match restriction {
        ToolRestriction::Unrestricted => {}
        ToolRestriction::Restricted { read_only: true } => {
            fields.push("readonly: true".into());
        }
        ToolRestriction::Restricted { read_only: false } => {
            notices.push(RenderNotice {
                code: NOTICE_RESTRICTION_DROPPED.into(),
                message: "cursor_md: Cursor cannot express a writable tool allowlist; installed with full tool access".into(),
            });
        }
    }
    markdown_document(&fields, &parsed.body)
}

fn render_opencode_md(parsed: &ParsedSubagent, notices: &mut Vec<RenderNotice>) -> String {
    let fm = &parsed.frontmatter;
    let mut fields = vec![
        format!("description: {}", yaml_scalar(&fm.description)),
        "mode: subagent".to_string(),
    ];
    if let Some(model) = &fm.model {
        let model = model.trim();
        if model.contains('/') {
            fields.push(format!("model: {}", yaml_scalar(model)));
        } else {
            notices.push(RenderNotice {
                code: NOTICE_MODEL_DROPPED.into(),
                message: format!(
                    "opencode_md: model '{model}' is not an OpenCode provider/model ID; dropped"
                ),
            });
        }
    }
    if let Some(color) = &fm.color {
        match opencode_color_hex(color) {
            Some(hex) => fields.push(format!("color: {}", yaml_scalar(&hex))),
            None => notices.push(RenderNotice {
                code: NOTICE_COLOR_DROPPED.into(),
                message: format!(
                    "opencode_md: color '{color}' is not a known color name or #RRGGBB; dropped"
                ),
            }),
        }
    }
    if let Some(tools) = &fm.tools {
        let (mut allowed_actions, unmapped) = map_opencode_actions(tools);
        if !unmapped.is_empty() {
            notices.push(RenderNotice {
                code: NOTICE_TOOL_UNMAPPED.into(),
                message: format!(
                    "opencode_md: source tool(s) {} have no OpenCode equivalent and are denied",
                    unmapped.join(", ")
                ),
            });
        }
        fields.push("permissions:".into());
        fields.push("  - action: \"*\"".into());
        fields.push("    resource: \"*\"".into());
        fields.push("    effect: deny".into());
        for action in OPENCODE_ACTIONS {
            if allowed_actions.iter().any(|allowed| allowed == action) {
                fields.push(format!("  - action: {action}"));
                fields.push("    resource: \"*\"".into());
                fields.push("    effect: allow".into());
            }
        }
        allowed_actions.clear();
    }
    markdown_document(&fields, &parsed.body)
}

fn map_opencode_actions(tools: &[String]) -> (Vec<&'static str>, Vec<String>) {
    let mut allowed: Vec<&'static str> = Vec::new();
    let mut unmapped = Vec::new();
    for tool in tools {
        let mapped: &[&str] = match tool.as_str() {
            "Read" => &["read"],
            "Glob" => &["glob"],
            "Grep" => &["grep"],
            "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => &["edit"],
            "Bash" => &["shell"],
            "WebFetch" => &["webfetch"],
            "WebSearch" => &["websearch"],
            "Task" | "Agent" => &["subagent"],
            "Skill" => &["skill"],
            _ => &[],
        };
        if mapped.is_empty() {
            if !unmapped.contains(tool) {
                unmapped.push(tool.clone());
            }
            continue;
        }
        for action in mapped {
            if !allowed.contains(action) {
                allowed.push(action);
            }
        }
    }
    (allowed, unmapped)
}

/// Cursor accepts `inherit`, `fast`, or a concrete model ID (optionally with `[k=v,...]`
/// options). Source files commonly use Claude aliases like `sonnet`/`opus`; those are not
/// Cursor model IDs and are dropped with a notice. Concrete IDs are recognized heuristically
/// by containing a hyphen (for example `composer-2.5` or `claude-opus-5[effort=high]`).
pub fn cursor_accepts_model(model: &str) -> bool {
    let model = model.trim();
    model == "inherit"
        || model == "fast"
        || (model.contains('-')
            && model.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(c, '-' | '_' | '.' | '[' | ']' | '=' | ',' | '/')
            }))
}

pub fn opencode_color_hex(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if let Some(hex) = raw.strip_prefix('#') {
        if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(format!("#{}", hex.to_ascii_lowercase()));
        }
        return None;
    }
    let hex = match raw.to_ascii_lowercase().as_str() {
        "red" => "#ff0000",
        "green" => "#008000",
        "blue" => "#0000ff",
        "yellow" => "#ffff00",
        "purple" => "#800080",
        "orange" => "#ffa500",
        "pink" => "#ffc0cb",
        "cyan" | "aqua" => "#00ffff",
        "magenta" => "#ff00ff",
        "white" => "#ffffff",
        "black" => "#000000",
        "gray" | "grey" => "#808080",
        "brown" => "#a52a2a",
        "teal" => "#008080",
        "navy" => "#000080",
        "olive" => "#808000",
        "maroon" => "#800000",
        "lime" => "#00ff00",
        "silver" => "#c0c0c0",
        "indigo" => "#4b0082",
        "violet" => "#ee82ee",
        "gold" => "#ffd700",
        _ => return None,
    };
    Some(hex.to_string())
}

fn yaml_scalar(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let plain = !raw.is_empty()
        && raw.trim() == raw
        && raw.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && raw.chars().any(|c| c.is_ascii_alphabetic())
        && raw.parse::<f64>().is_err()
        && !matches!(
            lower.as_str(),
            "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off"
        )
        && raw.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '/' | '+' | '(' | ')')
        });
    if plain {
        raw.to_string()
    } else {
        serde_json::to_string(raw).unwrap_or_else(|_| format!("\"{}\"", raw.replace('"', "\\\"")))
    }
}

fn markdown_document(fields: &[String], body: &str) -> String {
    let mut out = String::from("---\n");
    for field in fields {
        out.push_str(field);
        out.push('\n');
    }
    out.push_str("---\n");
    out.push_str(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::SubagentFormat;
    use crate::discovery::{ParsedSubagent, parse_subagent_md};
    use std::path::PathBuf;

    fn fixture_dir(kind: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/subagents")
            .join(kind)
    }

    fn fixture(name: &str) -> ParsedSubagent {
        let path = fixture_dir("source").join(format!("{name}.md"));
        parse_subagent_md(&path).unwrap()
    }

    fn golden(format: SubagentFormat, name: &str) -> String {
        std::fs::read_to_string(
            fixture_dir("golden")
                .join(format.as_str())
                .join(format!("{name}.expected")),
        )
        .unwrap()
        .replace("\r\n", "\n")
    }

    fn case_id(name: &str) -> &'static str {
        match name {
            "unrestricted" => "growth-hacker",
            "read-only" => "code-reviewer",
            "restricted-writable" => "implementer",
            "colors" => "palette",
            "hex-color" => "hex-color",
            "unknown-color" => "unknown-color",
            "model" => "model-persona",
            "body-frontmatter" => "frontmatter-body",
            "special-description" => "special-description",
            "unmapped-tool" => "unmapped-tool",
            other => panic!("unknown fixture {other}"),
        }
    }

    fn assert_format_goldens(format: SubagentFormat, cases: &[(&str, &[&str])]) {
        for (name, expected_notices) in cases {
            let id = case_id(name);
            let rendered = render(&fixture(name), id, format).unwrap();
            assert_eq!(rendered.files.len(), 1, "{format:?}/{name}");
            assert_eq!(rendered.files[0].file_name, format!("{id}.md"));
            assert_eq!(
                rendered.files[0].contents,
                golden(format, name),
                "{format:?}/{name}"
            );
            let notices: Vec<&str> = rendered
                .notices
                .iter()
                .map(|notice| notice.code.as_str())
                .collect();
            assert_eq!(notices, *expected_notices, "{format:?}/{name}");
        }
    }

    #[test]
    fn renders_claude_md_goldens_without_loss_notes() {
        assert_format_goldens(
            SubagentFormat::ClaudeMd,
            &[
                ("unrestricted", &[]),
                ("read-only", &[]),
                ("restricted-writable", &[]),
                ("colors", &[]),
                ("hex-color", &[]),
                ("unknown-color", &[]),
                ("model", &[]),
                ("body-frontmatter", &[]),
                ("special-description", &[]),
                ("unmapped-tool", &[]),
            ],
        );
    }

    #[test]
    fn renders_cursor_md_goldens_and_notices() {
        assert_format_goldens(
            SubagentFormat::CursorMd,
            &[
                ("unrestricted", &[]),
                ("read-only", &[]),
                ("restricted-writable", &["restriction_dropped"]),
                ("colors", &[]),
                ("hex-color", &[]),
                ("unknown-color", &[]),
                ("model", &["model_dropped"]),
                ("body-frontmatter", &[]),
                ("special-description", &[]),
                ("unmapped-tool", &[]),
            ],
        );
    }

    #[test]
    fn renders_opencode_md_goldens_and_notices() {
        assert_format_goldens(
            SubagentFormat::OpencodeMd,
            &[
                ("unrestricted", &[]),
                ("read-only", &[]),
                ("restricted-writable", &[]),
                ("colors", &[]),
                ("hex-color", &[]),
                ("unknown-color", &["color_dropped"]),
                ("model", &["model_dropped"]),
                ("body-frontmatter", &[]),
                ("special-description", &[]),
                ("unmapped-tool", &["tool_unmapped"]),
            ],
        );
    }

    #[test]
    fn render_rejects_invalid_id() {
        let parsed = fixture("unrestricted");
        assert!(render(&parsed, "../evil", SubagentFormat::ClaudeMd).is_err());
        assert!(!is_format_implemented(SubagentFormat::CodexToml));
        assert!(is_format_implemented(SubagentFormat::ClaudeMd));
    }

    #[test]
    fn yaml_scalar_quotes_unsafe_values_and_model_checks_cover_cursor_forms() {
        for unsafe_value in [
            "[Beta] reviews code",
            "- item",
            "2024",
            "1.0",
            "true",
            "a: b",
            "Read, Write",
            "#ff0000",
            "0x1F",
            "0o17",
        ] {
            let quoted = yaml_scalar(unsafe_value);
            assert!(quoted.starts_with('"'), "{unsafe_value} -> {quoted}");
        }
        assert_eq!(
            yaml_scalar("Data-driven strategist."),
            "Data-driven strategist."
        );
        assert!(cursor_accepts_model("inherit"));
        assert!(cursor_accepts_model("fast"));
        assert!(cursor_accepts_model("claude-opus-5[effort=high]"));
        assert!(!cursor_accepts_model("sonnet"));
    }

    #[test]
    fn render_cache_key_changes_with_version_and_format() {
        let base = render_cache_key(
            "blake3:abc",
            "reviewer",
            SubagentFormat::ClaudeMd,
            RENDERER_VERSION,
        );
        assert_ne!(
            base,
            render_cache_key(
                "blake3:abc",
                "reviewer",
                SubagentFormat::ClaudeMd,
                RENDERER_VERSION + 1
            )
        );
        assert_ne!(
            base,
            render_cache_key(
                "blake3:abc",
                "reviewer",
                SubagentFormat::CursorMd,
                RENDERER_VERSION
            )
        );
        assert_ne!(
            base,
            render_cache_key(
                "blake3:def",
                "reviewer",
                SubagentFormat::ClaudeMd,
                RENDERER_VERSION
            )
        );
    }
}
