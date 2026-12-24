use crate::agents::SubagentFormat;
use crate::discovery::{ParsedSubagent, SubagentFrontmatter};
use crate::error::Result;
use crate::store::validate_skill_id;
use serde::{Deserialize, Serialize};
use toml_edit::DocumentMut;

/// Bumped whenever any renderer output changes, so the next sync re-renders and re-deploys.
/// Subagent ledger entries store this version in `LedgerEntry.managed_value_json`; Doctor's
/// stale-render check and the SubagentAdapter both compare against that marker.
pub const RENDERER_VERSION: u32 = 2;

/// Formats with a renderer implemented in the current release. All five descriptor formats
/// are implemented; this hook still lets future formats report `unsupported_format` notices
/// instead of failing a whole sync.
pub fn is_format_implemented(_format: SubagentFormat) -> bool {
    true
}

pub const NOTICE_RESTRICTION_DROPPED: &str = "restriction_dropped";
pub const NOTICE_MODEL_DROPPED: &str = "model_dropped";
pub const NOTICE_COLOR_DROPPED: &str = "color_dropped";
pub const NOTICE_TOOL_UNMAPPED: &str = "tool_unmapped";
pub const NOTICE_RESERVED_BUILTIN_NAME: &str = "reserved_builtin_name";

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

const READ_ONLY_TOOLS: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "LS",
    "WebFetch",
    "WebSearch",
    "NotebookRead",
    "TodoRead",
    "TodoWrite",
];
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
            let read_only = tools
                .iter()
                .all(|tool| READ_ONLY_TOOLS.iter().any(|ro_tool| tool == ro_tool));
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
        SubagentFormat::CodexToml => render_codex_toml(parsed, id, &mut notices),
        SubagentFormat::AgyMd => render_agy_md(parsed, id, &mut notices),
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

fn render_codex_toml(parsed: &ParsedSubagent, id: &str, notices: &mut Vec<RenderNotice>) -> String {
    let fm = &parsed.frontmatter;
    let mut doc = DocumentMut::new();
    doc["name"] = toml_edit::value(id);
    doc["description"] = toml_edit::value(fm.description.as_str());
    doc["developer_instructions"] = toml_edit::value(parsed.body.as_str());
    match analyze_tool_restriction(fm) {
        ToolRestriction::Unrestricted => {}
        ToolRestriction::Restricted { read_only: true } => {
            doc["sandbox_mode"] = toml_edit::value("read-only");
            notices.push(RenderNotice {
                code: NOTICE_RESTRICTION_DROPPED.into(),
                message: "codex_toml: Codex subagents inherit the parent session's sandbox; read-only cannot be enforced".into(),
            });
        }
        ToolRestriction::Restricted { read_only: false } => {
            notices.push(RenderNotice {
                code: NOTICE_RESTRICTION_DROPPED.into(),
                message: "codex_toml: Codex cannot express a writable tool allowlist; installed with the parent session's sandbox permissions".into(),
            });
        }
    }
    if fm.model.is_some() {
        notices.push(RenderNotice {
            code: NOTICE_MODEL_DROPPED.into(),
            message:
                "codex_toml: model is dropped because Claude model aliases are not Codex models"
                    .into(),
        });
    }
    doc.to_string()
}

const AGY_TOOL_ORDER: &[&str] = &[
    "read_file",
    "edit_file",
    "write_file",
    "run_command",
    "manage_task",
    "search_web",
];
const AGY_RESERVED_BUILTINS: &[&str] =
    &["default", "self", "research", "browser", "image-generator"];

fn render_agy_md(parsed: &ParsedSubagent, id: &str, notices: &mut Vec<RenderNotice>) -> String {
    let fm = &parsed.frontmatter;
    let mut fields = vec![
        format!("name: {}", yaml_scalar(id)),
        format!("description: {}", yaml_scalar(&fm.description)),
        "subagent: true".to_string(),
        "mainAgent: false".to_string(),
    ];
    if let Some(tools) = &fm.tools {
        let (mapped, unmapped) = map_agy_tools(tools);
        if mapped.is_empty() {
            notices.push(RenderNotice {
                code: NOTICE_RESTRICTION_DROPPED.into(),
                message: if unmapped.is_empty() {
                    "agy_md: source has an empty tools allowlist with no Antigravity equivalent; tool restriction dropped".into()
                } else {
                    format!(
                        "agy_md: source tools {} have no Antigravity equivalent; tool restriction dropped",
                        unmapped.join(", ")
                    )
                },
            });
        } else {
            fields.push("tools:".to_string());
            for tool in mapped {
                fields.push(format!("  - {tool}"));
            }
            if !unmapped.is_empty() {
                notices.push(RenderNotice {
                    code: NOTICE_TOOL_UNMAPPED.into(),
                    message: format!(
                        "agy_md: dropped unmapped source tool(s): {}",
                        unmapped.join(", ")
                    ),
                });
            }
        }
    }
    if let Some(model) = &fm.model {
        notices.push(RenderNotice {
            code: NOTICE_MODEL_DROPPED.into(),
            message: format!(
                "agy_md: model '{model}' is not an Antigravity model tier (inherit, flash, pro); dropped"
            ),
        });
    }
    if AGY_RESERVED_BUILTINS.contains(&id) {
        notices.push(RenderNotice {
            code: NOTICE_RESERVED_BUILTIN_NAME.into(),
            message: format!(
                "agy_md: '{id}' matches an Antigravity built-in subagent name and will shadow it"
            ),
        });
    }
    markdown_document(&fields, &parsed.body)
}

fn map_agy_tools(tools: &[String]) -> (Vec<&'static str>, Vec<String>) {
    let mut mapped: Vec<&'static str> = Vec::new();
    let mut unmapped: Vec<String> = Vec::new();
    for tool in tools {
        let targets: &[&str] = match tool.as_str() {
            "Read" | "Glob" | "Grep" => &["read_file"],
            "Edit" | "MultiEdit" => &["edit_file"],
            "Write" => &["write_file"],
            "Bash" => &["run_command", "manage_task"],
            "WebSearch" | "WebFetch" => &["search_web"],
            _ => &[],
        };
        if targets.is_empty() {
            if !unmapped.contains(tool) {
                unmapped.push(tool.clone());
            }
        } else {
            for target in targets {
                if !mapped.contains(target) {
                    mapped.push(target);
                }
            }
        }
    }
    mapped.sort_by_key(|tool| {
        AGY_TOOL_ORDER
            .iter()
            .position(|item| item == tool)
            .unwrap_or(usize::MAX)
    });
    (mapped, unmapped)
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
        "amber" => "#ffbf00",
        "emerald" => "#10b981",
        "sky" => "#0ea5e9",
        "rose" => "#f43f5e",
        "slate" => "#64748b",
        "zinc" => "#71717a",
        "neutral" => "#737373",
        "stone" => "#78716c",
        "fuchsia" => "#ff00ff",
        "coral" => "#ff7f50",
        "crimson" => "#dc143c",
        "lavender" => "#e6e6fa",
        "mint" => "#98ff98",
        "peach" => "#ffdab9",
        "plum" => "#dda0dd",
        "salmon" => "#fa8072",
        "turquoise" => "#40e0d0",
        "bronze" => "#cd7f32",
        "copper" => "#b87333",
        "charcoal" => "#36454f",
        "ivory" => "#fffff0",
        "beige" => "#f5f5dc",
        "khaki" => "#f0e68c",
        "tan" => "#d2b48c",
        "burgundy" => "#800020",
        "scarlet" => "#ff2400",
        "cobalt" => "#0047ab",
        "lilac" => "#c8a2c8",
        "mauve" => "#e0b0ff",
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
            "all-unmapped" => "all-unmapped",
            "model-color" => "model-color",
            "codex-escape" => "codex-escape",
            "codex-no-newline" => "codex-no-newline",
            other => panic!("unknown fixture {other}"),
        }
    }

    fn assert_format_goldens(format: SubagentFormat, cases: &[(&str, &[&str])]) {
        for (name, expected_notices) in cases {
            let id = case_id(name);
            let rendered = render(&fixture(name), id, format).unwrap();
            assert_eq!(rendered.files.len(), 1, "{format:?}/{name}");
            assert_eq!(
                rendered.files[0].file_name,
                format!("{id}.{}", format_extension(format))
            );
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
                ("unmapped-tool", &["restriction_dropped"]),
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
    fn renders_codex_toml_goldens_and_notices() {
        assert_format_goldens(
            SubagentFormat::CodexToml,
            &[
                ("unrestricted", &[]),
                ("read-only", &["restriction_dropped"]),
                ("restricted-writable", &["restriction_dropped"]),
                ("colors", &[]),
                ("hex-color", &[]),
                ("unknown-color", &[]),
                ("model", &["model_dropped"]),
                ("body-frontmatter", &[]),
                ("special-description", &[]),
                ("unmapped-tool", &["restriction_dropped"]),
                ("all-unmapped", &["restriction_dropped"]),
                ("model-color", &["model_dropped"]),
                ("codex-escape", &[]),
            ],
        );
    }

    #[test]
    fn codex_toml_output_round_trips_through_toml_parser() {
        for (name, _) in [
            ("unrestricted", ()),
            ("read-only", ()),
            ("restricted-writable", ()),
            ("body-frontmatter", ()),
            ("special-description", ()),
            ("codex-escape", ()),
            ("codex-no-newline", ()),
        ] {
            let parsed = fixture(name);
            let id = case_id(name);
            let rendered = render(&parsed, id, SubagentFormat::CodexToml).unwrap();
            let doc: toml::Value = toml::from_str(&rendered.files[0].contents)
                .unwrap_or_else(|e| panic!("{name} did not parse: {e}"));
            assert_eq!(doc["name"].as_str(), Some(id), "{name}");
            assert_eq!(
                doc["description"].as_str(),
                Some(parsed.frontmatter.description.as_str()),
                "{name}"
            );
            assert_eq!(
                doc["developer_instructions"].as_str(),
                Some(parsed.body.as_str()),
                "{name}"
            );
        }
    }

    #[test]
    fn renders_agy_md_goldens_and_reserved_builtin_notice() {
        assert_format_goldens(
            SubagentFormat::AgyMd,
            &[
                ("unrestricted", &[]),
                ("read-only", &[]),
                ("restricted-writable", &[]),
                ("colors", &[]),
                ("hex-color", &[]),
                ("unknown-color", &[]),
                ("model", &["model_dropped"]),
                ("body-frontmatter", &[]),
                ("special-description", &[]),
                ("unmapped-tool", &["tool_unmapped"]),
                ("all-unmapped", &["restriction_dropped"]),
                ("model-color", &["model_dropped"]),
                ("codex-escape", &[]),
            ],
        );
        let parsed = fixture("unrestricted");
        let reserved = render(&parsed, "research", SubagentFormat::AgyMd).unwrap();
        assert_eq!(
            reserved.files[0].contents,
            golden(SubagentFormat::AgyMd, "reserved-builtin")
        );
        assert_eq!(
            reserved
                .notices
                .iter()
                .map(|notice| notice.code.as_str())
                .collect::<Vec<_>>(),
            vec!["reserved_builtin_name"]
        );
    }

    #[test]
    fn render_rejects_invalid_id() {
        let parsed = fixture("unrestricted");
        assert!(render(&parsed, "../evil", SubagentFormat::ClaudeMd).is_err());
        for format in SubagentFormat::ALL {
            assert!(is_format_implemented(format));
        }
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

    #[test]
    fn opencode_color_hex_maps_amber_and_common_named_colors() {
        assert_eq!(opencode_color_hex("amber").as_deref(), Some("#ffbf00"));
        assert_eq!(opencode_color_hex("AMBER").as_deref(), Some("#ffbf00"));
        for name in [
            "amber",
            "emerald",
            "sky",
            "rose",
            "slate",
            "zinc",
            "neutral",
            "stone",
            "fuchsia",
            "coral",
            "crimson",
            "lavender",
            "mint",
            "peach",
            "plum",
            "salmon",
            "turquoise",
            "bronze",
            "copper",
            "charcoal",
            "ivory",
            "beige",
            "khaki",
            "tan",
            "burgundy",
            "scarlet",
            "cobalt",
            "lilac",
            "mauve",
        ] {
            let hex = opencode_color_hex(name).unwrap_or_else(|| panic!("missing color {name}"));
            assert!(
                hex.starts_with('#')
                    && hex.len() == 7
                    && hex[1..].chars().all(|c| c.is_ascii_hexdigit()),
                "invalid hex for {name}: {hex}"
            );
        }
        assert_eq!(opencode_color_hex("chartreuse"), None);
        assert_eq!(opencode_color_hex("not-a-color"), None);

        let mut parsed = fixture("colors");
        parsed.frontmatter.color = Some("amber".into());
        let rendered = render(&parsed, "db-optimizer", SubagentFormat::OpencodeMd).unwrap();
        assert!(rendered.files[0].contents.contains("color: \"#ffbf00\""));
        assert!(rendered.notices.is_empty(), "{:?}", rendered.notices);
    }

    #[test]
    fn analyze_tool_restriction_treats_unknown_and_mcp_tools_as_potentially_writable() {
        let make_fm = |tools: Option<Vec<&str>>| SubagentFrontmatter {
            name: "Tester".into(),
            description: "Tests tool restriction".into(),
            tools: tools.map(|list| list.into_iter().map(str::to_string).collect()),
            model: None,
            color: None,
            extra: Default::default(),
        };

        assert_eq!(
            analyze_tool_restriction(&make_fm(None)),
            ToolRestriction::Unrestricted
        );
        assert_eq!(
            analyze_tool_restriction(&make_fm(Some(vec![]))),
            ToolRestriction::Restricted { read_only: true }
        );
        assert_eq!(
            analyze_tool_restriction(&make_fm(Some(vec![
                "Read",
                "Glob",
                "Grep",
                "LS",
                "WebFetch",
                "WebSearch",
                "NotebookRead",
                "TodoRead",
                "TodoWrite",
            ]))),
            ToolRestriction::Restricted { read_only: true }
        );
        for non_readonly in [
            vec!["Read", "Write"],
            vec!["Read", "Edit"],
            vec!["Read", "Bash"],
            vec!["Read", "CustomWidget"],
            vec!["Read", "mcp__server__write_file"],
            vec!["mcp__filesystem__read_file"],
            vec!["Read", "Task"],
            vec!["Read", "Agent"],
            vec!["Read", "Skill"],
        ] {
            assert_eq!(
                analyze_tool_restriction(&make_fm(Some(non_readonly.clone()))),
                ToolRestriction::Restricted { read_only: false },
                "expected potentially writable for {non_readonly:?}"
            );
        }
    }
}
