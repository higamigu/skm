use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use skm_core::adapters::PatchOp;
use skm_core::adapters::mcp::{
    collect_mcp_env_refs, mcp_command_on_path_in, redact_mcp_command_line, redact_mcp_url,
    validate_mcp_spec,
};
use skm_core::adapters::patcher::{ConfigFormat, patcher_for_format};
use skm_core::agents::{AgentState, ResolvedAgent, probe_agents};
use skm_core::config::{
    AppPaths, GlobalConfig, RegistrySourceConfig, find_git_root, find_workspace_root,
    validate_registry_provider,
};
use skm_core::engine::plan::{RecipeAction, SyncOp};
use skm_core::engine::{
    AddSourceOptions, AddSubagentOptions, CellStatus, DiagnosticSeverity, DiscoveredInitSkill,
    Engine, HookCellStatus, InitProjectPreview, McpCellStatus, PresetAddPreview, PresetHookPreview,
    PresetMcpPreview, PresetSubagentPreview, SkillAgentUpdate, SkillInspection,
    SourceSubagentCandidate, SubagentCellStatus, SyncOptions, SyncProgress,
    detect_uninitialized_project_dir,
};
use skm_core::error::{Result, SkmError};
use skm_core::import::{
    ImportPreview, ImportReport, ImportSelection, apply_import, filter_import_preview,
    import_sync_resolutions, preview_import,
};
use skm_core::ledger::{ArtifactKind, DeployedStrategy, LedgerScope, OwnershipLedger};
use skm_core::manifest::{
    AgentSelection, GitMode, HookEvent, HookKind, HookSpec, LocalLinkMode, Manifest, McpServerSpec,
    McpTransport, PresetSpec, RecipeSpec, SkillSpec, derive_preset_id, remove_preset_from_manifest,
    set_skill_pinned_in_manifest, set_skill_ref_in_manifest, upsert_skill_in_manifest,
};
use skm_core::mcp_health::{
    McpHealthReport, clear_stale_mcp_health_entries, record_mcp_health_result,
};
use skm_core::recipes::{check_recipe_health, probe_recipes};
use skm_core::registry::{RegistryManager, RegistryResolveOutcome, sanitize_terminal_multiline};

mod self_update;
use skm_core::security::{RiskSeverity, SkillInstallPreview};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

struct Ansi(bool);

impl Ansi {
    fn stdout() -> Self {
        Self(std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none())
    }

    fn stderr() -> Self {
        Self(std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none())
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.0 {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
    fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }
    fn yellow(&self, s: &str) -> String {
        self.paint("33", s)
    }
    fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }
    fn cyan(&self, s: &str) -> String {
        self.paint("36", s)
    }
}

struct ProgressState {
    message: Option<String>,
    stopped: bool,
}

struct ProgressLine {
    enabled: bool,
    ansi: Ansi,
    shared: std::sync::Arc<(std::sync::Mutex<ProgressState>, std::sync::Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
    active: bool,
}

impl ProgressLine {
    fn stderr(enabled: bool) -> Self {
        let is_tty = std::io::stderr().is_terminal();
        let active_enabled = enabled && is_tty && !skm_core::git::verbose_progress_enabled();
        Self {
            enabled: active_enabled,
            ansi: Ansi(is_tty && std::env::var_os("NO_COLOR").is_none()),
            shared: std::sync::Arc::new((
                std::sync::Mutex::new(ProgressState {
                    message: None,
                    stopped: false,
                }),
                std::sync::Condvar::new(),
            )),
            handle: None,
            active: false,
        }
    }

    fn update(&mut self, msg: &str) {
        if !self.enabled {
            return;
        }
        let safe = skm_core::git::sanitize_git_text(msg);
        let clipped = truncate_progress(&safe, 76);
        {
            let (lock, cvar) = &*self.shared;
            if let Ok(mut state) = lock.lock() {
                state.message = Some(clipped);
                state.stopped = false;
                cvar.notify_one();
            }
        }
        self.active = true;
        if self.handle.is_none() {
            let shared = std::sync::Arc::clone(&self.shared);
            let ansi = Ansi(self.ansi.0);
            self.handle = Some(std::thread::spawn(move || {
                const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let mut tick = 0usize;
                let (lock, cvar) = &*shared;
                let mut state = match lock.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                while !state.stopped {
                    if let Some(ref msg) = state.message {
                        let frame = FRAMES[tick % FRAMES.len()];
                        tick = tick.wrapping_add(1);
                        let line = format!("{frame} {msg}");
                        let mut err = std::io::stderr();
                        let _ = write!(err, "\r\x1b[2K{}", ansi.dim(&line));
                        let _ = err.flush();
                    }
                    let (next, _) =
                        match cvar.wait_timeout(state, std::time::Duration::from_millis(100)) {
                            Ok(res) => res,
                            Err(_) => return,
                        };
                    state = next;
                }
            }));
        }
    }

    fn clear(&mut self) {
        if let Some(handle) = self.handle.take() {
            let (lock, cvar) = &*self.shared;
            if let Ok(mut state) = lock.lock() {
                state.stopped = true;
                cvar.notify_one();
            }
            let _ = handle.join();
        }
        if !self.active {
            return;
        }
        let mut err = std::io::stderr();
        let _ = write!(err, "\r\x1b[2K");
        let _ = err.flush();
        self.active = false;
    }
}

impl Drop for ProgressLine {
    fn drop(&mut self) {
        self.clear();
    }
}

fn detect_terminal_width() -> Option<usize> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    if let Ok(cols) = std::env::var("COLUMNS")
        && let Ok(parsed) = cols.trim().parse::<usize>()
        && parsed >= 20
    {
        return Some(parsed);
    }
    if let Ok((cols, _)) = crossterm::terminal::size()
        && cols >= 20
    {
        return Some(cols as usize);
    }
    None
}

fn display_width(s: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(s)
}

fn pad_to_width(s: &str, width: usize, right_align: bool) -> String {
    let w = display_width(s);
    if w >= width {
        return s.to_string();
    }
    let pad = " ".repeat(width - w);
    if right_align {
        format!("{pad}{s}")
    } else {
        format!("{s}{pad}")
    }
}

fn truncate_ellipsis(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(s) <= max_width {
        return s.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let budget = max_width - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > budget {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

/// Truncates a long skill ID from the middle so the owner prefix and distinguishing leaf survive.
fn truncate_id_middle(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(s) <= max_width {
        return s.to_string();
    }
    if max_width <= 6 {
        return truncate_ellipsis(s, max_width);
    }
    let chars: Vec<char> = s.chars().collect();
    let leaf_start = s
        .rfind('/')
        .map(|byte_idx| s[..byte_idx].chars().count())
        .unwrap_or(chars.len().saturating_sub(max_width / 2));
    let tail_budget = (max_width - 1).saturating_sub(2);
    let mut tail_rev = Vec::new();
    let mut tail_w = 0usize;
    for &ch in chars[leaf_start..].iter().rev() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if tail_w + cw > tail_budget {
            break;
        }
        tail_rev.push(ch);
        tail_w += cw;
    }
    let head_budget = (max_width - 1).saturating_sub(tail_w);
    let mut head = String::new();
    let mut head_w = 0usize;
    for &ch in &chars[..leaf_start] {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if head_w + cw > head_budget {
            break;
        }
        head.push(ch);
        head_w += cw;
    }
    let tail: String = tail_rev.into_iter().rev().collect();
    format!("{head}…{tail}")
}

fn format_search_table(
    hits: &[skm_core::registry::RegistrySearchHit],
    term_width: Option<usize>,
) -> String {
    use skm_core::registry::{format_install_count, sanitize_remote_text};
    use std::fmt::Write;

    let rows: Vec<(String, String, String, String, String, String)> = hits
        .iter()
        .map(|hit| {
            let e = &hit.entry;
            let provider = sanitize_remote_text(&hit.provider_id);
            let author = e
                .display_author()
                .map(|a| sanitize_remote_text(&a))
                .unwrap_or_else(|| "-".to_string());
            let kind = e.kind.as_str().to_string();
            let id = sanitize_remote_text(&e.id);
            let installs = e
                .installs
                .map(format_install_count)
                .unwrap_or_else(|| "-".to_string());
            let leaf = e.id.rsplit('/').next().unwrap_or(&e.id);
            let marker = e
                .trust_marker()
                .map(|m| format!("[{m}] "))
                .unwrap_or_default();
            let desc = match e
                .description
                .as_deref()
                .map(sanitize_remote_text)
                .filter(|s| !s.is_empty())
            {
                Some(d) => format!("{marker}{d}"),
                None if !e.name.trim().is_empty() && !e.name.eq_ignore_ascii_case(leaf) => {
                    format!("{marker}{}", sanitize_remote_text(&e.name))
                }
                None if !marker.is_empty() => marker.trim_end().to_string(),
                None => "-".to_string(),
            };
            (provider, author, kind, id, installs, desc)
        })
        .collect();

    let mut w_provider = display_width("PROVIDER");
    let mut w_author = display_width("AUTHOR");
    let mut w_kind = display_width("KIND");
    let mut w_id = display_width("SKILL ID");
    let mut w_installs = display_width("INSTALLS");
    for (p, a, kind, id, inst, _) in &rows {
        w_provider = w_provider.max(display_width(p));
        w_author = w_author.max(display_width(a));
        w_kind = w_kind.max(display_width(kind));
        w_id = w_id.max(display_width(id));
        w_installs = w_installs.max(display_width(inst));
    }

    // Never truncate columns when output is piped (`term_width == None`).
    let mut show_author = true;
    let mut show_kind = true;
    let gap = 2usize;
    let fixed_with = |show_author: bool, show_kind: bool, w_author: usize, w_id: usize| {
        let cols = 3 + usize::from(show_author) + usize::from(show_kind);
        w_provider
            + if show_author { w_author } else { 0 }
            + if show_kind { w_kind } else { 0 }
            + w_id
            + w_installs
            + gap * cols
    };
    let max_desc = if let Some(tw) = term_width {
        let min_desc = 18usize;
        let needed_with_author = fixed_with(true, true, w_author, w_id) + min_desc;
        if needed_with_author > tw {
            // Shrink AUTHOR first (community IDs already begin with `<owner>/`).
            let over = needed_with_author - tw;
            let author_room = w_author.saturating_sub(display_width("AUTHOR").min(10));
            if over <= author_room {
                w_author -= over;
            } else {
                // Still too tight: hide AUTHOR to keep SKILL ID whole and DESCRIPTION readable.
                show_author = false;
            }
        }
        if fixed_with(show_author, true, w_author, w_id) + 6 > tw {
            // Narrow terminals drop the KIND column before truncating IDs.
            show_kind = false;
        }
        if fixed_with(show_author, show_kind, w_author, w_id) + 6 > tw {
            // Last resort on very narrow terminals: middle-truncate SKILL ID so leaves stay distinct.
            let over = (fixed_with(show_author, show_kind, w_author, w_id) + 6) - tw;
            w_id = w_id.saturating_sub(over).max(16.min(w_id));
        }
        Some(tw.saturating_sub(fixed_with(show_author, show_kind, w_author, w_id)))
    } else {
        None
    };

    let show_desc = max_desc.is_none_or(|d| d > 0);
    let mut out = String::new();
    let header_desc = if show_desc {
        match max_desc {
            Some(limit) => format!("  {}", truncate_ellipsis("DESCRIPTION", limit)),
            None => "  DESCRIPTION".to_string(),
        }
    } else {
        String::new()
    };
    let mut header_cols = vec![pad_to_width("PROVIDER", w_provider, false)];
    if show_author {
        header_cols.push(pad_to_width("AUTHOR", w_author, false));
    }
    if show_kind {
        header_cols.push(pad_to_width("KIND", w_kind, false));
    }
    header_cols.push(pad_to_width("SKILL ID", w_id, false));
    header_cols.push(pad_to_width("INSTALLS", w_installs, true));
    let _ = writeln!(out, "{}{header_desc}", header_cols.join("  "));

    for (p, a, kind, id, inst, desc) in &rows {
        let p_cell = pad_to_width(&truncate_ellipsis(p, w_provider), w_provider, false);
        let id_str = if term_width.is_some() {
            truncate_id_middle(id, w_id)
        } else {
            id.clone()
        };
        let id_cell = pad_to_width(&id_str, w_id, false);
        let inst_cell = pad_to_width(inst, w_installs, true);
        let desc_suffix = if show_desc {
            match max_desc {
                Some(limit) => format!("  {}", truncate_ellipsis(desc, limit)),
                None => format!("  {desc}"),
            }
        } else {
            String::new()
        };
        let mut cells = vec![p_cell];
        if show_author {
            cells.push(pad_to_width(
                &truncate_ellipsis(a, w_author),
                w_author,
                false,
            ));
        }
        if show_kind {
            cells.push(pad_to_width(kind, w_kind, false));
        }
        cells.push(id_cell);
        cells.push(inst_cell);
        let _ = writeln!(out, "{}{desc_suffix}", cells.join("  "));
    }
    out
}

fn shorten_source(source: &str) -> String {
    skm_core::git::strip_url_scheme_and_credentials(source)
}

fn truncate_progress(msg: &str, max_chars: usize) -> String {
    if msg.chars().count() <= max_chars {
        return msg.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = msg.chars().take(keep).collect();
    out.push_str("...");
    out
}

fn format_sync_progress(event: &SyncProgress) -> String {
    match event {
        SyncProgress::ResolvingPreset { preset_id, source } => {
            format!(
                "Resolving preset '{preset_id}' ({})...",
                shorten_source(source)
            )
        }
        SyncProgress::FetchingRepo { source } => {
            format!("Fetching {}...", shorten_source(source))
        }
        SyncProgress::PrefetchingBlobs { source, count } => {
            format!(
                "Downloading {count} file(s) from {}...",
                shorten_source(source)
            )
        }
        SyncProgress::MaterializingSkill {
            index,
            total,
            skill_id,
        } => format!("Materializing skills ({index}/{total}): {skill_id}..."),
        SyncProgress::MaterializingSubagent {
            index,
            total,
            subagent_id,
        } => format!("Materializing subagents ({index}/{total}): {subagent_id}..."),
        SyncProgress::ApplyingOps { total } => format!("Applying {total} change(s)..."),
    }
}

fn run_sync_with_progress(
    engine: &Engine,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    opts: &SyncOptions,
    show_progress: bool,
) -> Result<skm_core::engine::SyncExecutionReport> {
    let mut progress = ProgressLine::stderr(show_progress);
    let report = engine.sync_with_progress(scope, workspace_root, opts, |ev| {
        progress.update(&format_sync_progress(&ev));
    })?;
    progress.clear();
    Ok(report)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn is_local_path_outside_workspace(ws: &Path, raw_source: &str) -> bool {
    let expanded = skm_core::config::expand_path(raw_source);
    let resolved = if expanded.is_absolute() {
        expanded
    } else {
        ws.join(expanded)
    };
    if !resolved.is_dir() || resolved.join("HEAD").is_file() {
        return false;
    }
    skm_core::config::strip_workspace_prefix(ws, &resolved).is_none()
}

fn scope_desc(scope: LedgerScope, ws: Option<&Path>) -> String {
    match scope {
        LedgerScope::Global => "global scope".to_string(),
        LedgerScope::Project => match ws.and_then(|p| p.file_name()).and_then(|n| n.to_str()) {
            Some(name) => format!("project '{name}'"),
            None => "project scope".to_string(),
        },
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ScopeArg {
    Global,
    Project,
    All,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum GitModeArg {
    LocalExclude,
    Gitignore,
    Vendored,
}

impl From<GitModeArg> for GitMode {
    fn from(v: GitModeArg) -> Self {
        match v {
            GitModeArg::LocalExclude => GitMode::LocalExclude,
            GitModeArg::Gitignore => GitMode::Gitignore,
            GitModeArg::Vendored => GitMode::Vendored,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum McpTransportArg {
    Stdio,
    Http,
    Sse,
}

impl From<McpTransportArg> for McpTransport {
    fn from(v: McpTransportArg) -> Self {
        match v {
            McpTransportArg::Stdio => McpTransport::Stdio,
            McpTransportArg::Http => McpTransport::Http,
            McpTransportArg::Sse => McpTransport::Sse,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum HookEventArg {
    PreToolUse,
    PostToolUse,
    UserPromptSubmit,
    Stop,
    SessionStart,
}

impl From<HookEventArg> for HookEvent {
    fn from(v: HookEventArg) -> Self {
        match v {
            HookEventArg::PreToolUse => HookEvent::PreToolUse,
            HookEventArg::PostToolUse => HookEvent::PostToolUse,
            HookEventArg::UserPromptSubmit => HookEvent::UserPromptSubmit,
            HookEventArg::Stop => HookEvent::Stop,
            HookEventArg::SessionStart => HookEvent::SessionStart,
        }
    }
}

#[derive(Subcommand, Debug)]
enum McpCommands {
    /// List configured MCP servers and their per-agent status
    #[command(visible_alias = "ls")]
    List {
        /// Target scope (default: project if inside one, else global)
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Shortcut for --scope global
        #[arg(short, long, conflicts_with = "scope")]
        global: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Add or update an MCP server (supports `-- <cmd> [args...]` or a remote URL)
    Add {
        /// MCP server ID (e.g. postgres)
        id: String,
        /// Transport kind (auto-inferred as http when a URL is given, otherwise stdio)
        #[arg(long, value_enum)]
        transport: Option<McpTransportArg>,
        /// Command executable for stdio transport
        #[arg(long)]
        command: Option<String>,
        /// Command arguments for stdio transport (repeatable)
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Remote endpoint URL for http/sse transport
        #[arg(long)]
        url: Option<String>,
        /// Environment variable mapping KEY=VALUE (use ${ENV_VAR} for secrets)
        #[arg(long = "env", short = 'e')]
        env: Vec<String>,
        /// Project-local dotenv file loaded at launch by `skm mcp exec` (stdio servers only)
        #[arg(long = "env-file")]
        env_file: Option<String>,
        /// HTTP header mapping KEY=VALUE (use ${ENV_VAR} for secrets)
        #[arg(long = "header", short = 'H')]
        headers: Vec<String>,
        /// Target specific agent ID(s) (defaults to all)
        #[arg(long = "agent")]
        agents: Vec<String>,
        /// Write to global skm.toml
        #[arg(short, long)]
        global: bool,
        /// Write to gitignored skm.local.toml
        #[arg(short, long)]
        local: bool,
        /// Skip syncing after updating the manifest
        #[arg(long)]
        no_sync: bool,
        /// Skip interactive confirmation on a TTY before writing the server config
        #[arg(short = 'y', long)]
        yes: bool,
        /// Allow a stdio command that is not currently on PATH (for agents with a different environment)
        #[arg(long)]
        allow_missing_binary: bool,
        /// Shorthand: URL (https://...) or stdio command + args (e.g. `-- npx -y @pkg/server`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        target: Vec<String>,
    },
    /// Internal launcher used by generated agent configs for env_file stdio servers
    #[command(hide = true)]
    Exec {
        /// MCP server ID
        id: String,
        /// Resolve from global scope
        #[arg(short, long)]
        global: bool,
    },
    /// Probe configured MCP servers for startup/connectivity and report plain-language results
    Test {
        /// MCP server ID to test (default: all enabled servers in scope)
        id: Option<String>,
        /// Target scope (default: project if inside one, else global)
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Shortcut for --scope global
        #[arg(short, long, conflicts_with = "scope")]
        global: bool,
        /// Timeout in seconds for process startup / DNS / TCP connection
        #[arg(long, default_value_t = 5)]
        timeout: u64,
        /// Re-test and clear stale cached health results for the target scope(s)
        #[arg(long)]
        refresh: bool,
        /// Run stdio MCP commands without prompting
        #[arg(short = 'y', long)]
        yes: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove an MCP server definition from the manifest and agent configs
    #[command(visible_alias = "rm")]
    Remove {
        /// MCP server ID to remove
        id: String,
        /// Remove from global skm.toml
        #[arg(short, long)]
        global: bool,
        /// Remove from gitignored skm.local.toml
        #[arg(short, long)]
        local: bool,
        /// Skip syncing after updating the manifest
        #[arg(long)]
        no_sync: bool,
    },
}

#[derive(Subcommand, Debug)]
enum SubagentsCommands {
    /// List configured subagents and their per-agent status
    #[command(visible_alias = "ls")]
    List {
        /// Target scope (default: project if inside one, else global)
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Shortcut for --scope global
        #[arg(short, long, conflicts_with_all = ["scope", "project"])]
        global: bool,
        /// Shortcut for --scope project
        #[arg(long, conflicts_with = "scope")]
        project: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Add subagent file(s) from a Git source or local path
    Add {
        /// Source: owner/repo[@ref], GitHub/Git URL, or local file/directory path
        source: String,
        /// Select specific subagent ID(s) from a multi-subagent source (repeatable)
        #[arg(long = "subagent")]
        subagents: Vec<String>,
        /// Limit discovery to specific subfolder(s), e.g. agency-agents divisions (repeatable)
        #[arg(long = "subdir")]
        subdirs: Vec<String>,
        /// Add all discovered subagents from a multi-subagent source
        #[arg(short, long)]
        all: bool,
        /// Rename the single selected subagent ID
        #[arg(long = "as")]
        rename_as: Option<String>,
        /// Git branch, tag, or commit ref
        #[arg(long = "ref")]
        ref_name: Option<String>,
        /// Add to global skm.toml instead of project skm.toml
        #[arg(short, long)]
        global: bool,
        /// Write to gitignored skm.local.toml instead of skm.toml
        #[arg(short, long)]
        local: bool,
        /// Skip syncing after updating the manifest
        #[arg(long)]
        no_sync: bool,
        /// Replace an existing subagent entry if the same ID is defined from a different source
        #[arg(long)]
        replace: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove a subagent from the manifest and unlink managed files
    #[command(visible_alias = "rm")]
    Remove {
        /// Subagent ID to remove
        id: String,
        /// Remove from global skm.toml
        #[arg(short, long)]
        global: bool,
        /// Remove from gitignored skm.local.toml
        #[arg(short, long)]
        local: bool,
        /// Force removal even if managed copies have local edits
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(Subcommand, Debug)]
enum RegistryCommands {
    /// List configured registry sources and the public community index status
    #[command(visible_alias = "ls")]
    List {
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Add a registry source to config.toml
    Add {
        /// Registry source ID (e.g. company)
        id: String,
        /// Registry provider (skills_sh, static, static_git)
        #[arg(long)]
        provider: String,
        /// Catalog URL or local path
        #[arg(long)]
        url: String,
        /// Git ref for Git-backed catalogs
        #[arg(long = "ref")]
        ref_name: Option<String>,
        /// Add the source disabled
        #[arg(long)]
        disabled: bool,
    },
    /// Remove a registry source from config.toml
    #[command(visible_alias = "rm")]
    Remove {
        /// Registry source ID
        id: String,
    },
    /// Enable a registry source
    Enable {
        /// Registry source ID
        id: String,
    },
    /// Disable a registry source
    Disable {
        /// Registry source ID
        id: String,
    },
    /// Enable or disable the public community index (on|off)
    Public {
        /// on or off
        state: String,
    },
}

#[derive(Subcommand, Debug)]
enum PresetCommands {
    /// List installed preset bundles
    #[command(visible_alias = "ls")]
    List {
        /// Target scope (default: project if inside one, else global)
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Shortcut for --scope global
        #[arg(short, long, conflicts_with = "scope")]
        global: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove an installed preset bundle from the manifest and unlink its skills
    #[command(visible_alias = "rm")]
    Remove {
        /// Preset ID
        id: String,
        /// Remove from global skm.toml
        #[arg(short, long)]
        global: bool,
        /// Skip syncing after updating the manifest
        #[arg(long)]
        no_sync: bool,
    },
}

#[derive(Subcommand, Debug)]
enum HookCommands {
    /// List configured hooks (recipes and native command hooks)
    #[command(visible_alias = "ls")]
    List {
        /// Target scope (default: project if inside one, else global)
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Shortcut for --scope global
        #[arg(short, long, conflicts_with = "scope")]
        global: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Alias for `skm recipes available`
    Recipes {
        /// Check status with each recipe's project-scope command in the current workspace
        /// (default: global scope)
        #[arg(short, long)]
        project: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Enable a legacy external tool hook recipe (e.g. rtk); prefer `skm recipes enable`
    #[command(alias = "add-recipe")]
    Enable {
        /// Recipe ID (e.g. rtk)
        recipe: String,
        /// Optional custom hook ID in manifest (defaults to recipe ID)
        #[arg(long)]
        id: Option<String>,
        /// Write to global skm.toml
        #[arg(short, long)]
        global: bool,
        /// Write to gitignored skm.local.toml
        #[arg(short, long)]
        local: bool,
        /// Skip syncing after updating the manifest
        #[arg(long)]
        no_sync: bool,
        /// Skip interactive confirmation on a TTY before running the external recipe command
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Add a declarative native command hook
    Add {
        /// Hook ID
        id: String,
        /// Lifecycle event
        #[arg(long, short = 'e', value_enum)]
        event: HookEventArg,
        /// Shell command to execute (or pass after `--`)
        #[arg(long, short = 'c')]
        command: Option<String>,
        /// Optional tool matcher (e.g. Bash, Edit|Write)
        #[arg(long, short = 'm')]
        matcher: Option<String>,
        /// Optional timeout in seconds
        #[arg(long)]
        timeout_secs: Option<u64>,
        /// Target specific agent ID(s) (defaults to all)
        #[arg(long = "agent")]
        agents: Vec<String>,
        /// Write to global skm.toml
        #[arg(short, long)]
        global: bool,
        /// Write to gitignored skm.local.toml
        #[arg(short, long)]
        local: bool,
        /// Skip syncing after updating the manifest
        #[arg(long)]
        no_sync: bool,
        /// Shorthand command after `--` (e.g. `-- ./scripts/lint.sh`)
        #[arg(last = true)]
        exec: Vec<String>,
    },
    /// Remove a hook from the manifest and agent configs
    #[command(visible_aliases = ["rm", "disable"])]
    Remove {
        /// Hook ID to remove
        id: String,
        /// Remove from global skm.toml
        #[arg(short, long)]
        global: bool,
        /// Remove from gitignored skm.local.toml
        #[arg(short, long)]
        local: bool,
        /// Skip syncing after updating the manifest
        #[arg(long)]
        no_sync: bool,
        /// Skip interactive confirmation on a TTY before running an external recipe uninstall command
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Parser, Debug)]
#[command(name = "skm", version, about = "Agent-agnostic skills manager")]
struct Cli {
    /// Scope when launching TUI or fallback status
    #[arg(long, value_enum)]
    scope: Option<ScopeArg>,

    /// Show verbose progress (including Git transfer output) and diagnostic details
    #[arg(short = 'v', long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum UpdateKindArg {
    Skill,
    Subagent,
}

#[derive(clap::Args, Debug)]
struct UpdateArgs {
    /// Optional specific skill or subagent ID to update
    id: Option<String>,
    /// Disambiguate an ID that exists as both a skill and a subagent
    #[arg(long, value_enum, requires = "id")]
    kind: Option<UpdateKindArg>,
    /// Target scope (default: project if inside one, else global)
    #[arg(long, value_enum)]
    scope: Option<ScopeArg>,
    /// Shortcut for --scope global
    #[arg(short, long, conflicts_with = "scope")]
    global: bool,
    /// Check for upstream updates without modifying lockfile or disk
    #[arg(long)]
    check: bool,
    /// Show readable SKILL.md and supporting file diffs for available updates
    #[arg(short = 'd', long)]
    diff: bool,
    /// Switch the specified skill to another Git ref before updating
    #[arg(long = "ref")]
    ref_name: Option<String>,
    /// Preview update plan without applying
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// Skip interactive confirmation and allow applying updates with security warnings
    #[arg(short = 'y', long)]
    yes: bool,
    /// Output structured JSON
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args, Debug)]
struct AddArgs {
    /// Source: owner/repo[@ref], GitHub/Git URL, local directory, or registry skill ID
    source: String,
    /// Select specific skill(s) from a multi-skill source (repeatable)
    #[arg(short = 's', long = "skill")]
    skills: Vec<String>,
    /// Add all discovered skills from a multi-skill repository
    #[arg(short, long)]
    all: bool,
    /// Git branch, tag, or commit ref
    #[arg(long = "ref")]
    ref_name: Option<String>,
    /// Register source as a team preset instead of an individual skill
    #[arg(long)]
    preset: bool,
    /// Preset file path inside the repo (used with --preset)
    #[arg(long, default_value = "preset.toml")]
    preset_path: String,
    /// Add to global skm.toml instead of project skm.toml
    #[arg(short, long)]
    global: bool,
    /// Write to gitignored skm.local.toml instead of skm.toml
    #[arg(short, long)]
    local: bool,
    /// Skip syncing after updating the manifest
    #[arg(long)]
    no_sync: bool,
    /// Target specific agent ID(s) instead of all detected agents (repeatable)
    #[arg(long = "agent", conflicts_with = "preset")]
    agents: Vec<String>,
    /// Replace an existing skill entry if the same ID is already defined from a different source
    #[arg(long, conflicts_with = "preset")]
    replace: bool,
    /// Confirm installation without prompting (required non-interactively for public bare IDs, flagged risks, and bulk --all adds)
    #[arg(short = 'y', long = "yes")]
    yes: bool,
}

#[derive(clap::Args, Debug)]
struct EnableArgs {
    /// Skill ID to enable
    id: String,
    /// Agent ID(s) to enable the skill for (repeatable; omit for all agents)
    #[arg(long = "agent")]
    agents: Vec<String>,
    /// Enable for all agents (default when no --agent is provided)
    #[arg(short, long, conflicts_with = "agents")]
    all: bool,
    /// Edit global skm.toml
    #[arg(short, long)]
    global: bool,
    /// Write override to gitignored skm.local.toml
    #[arg(short, long)]
    local: bool,
    /// Skip syncing after updating the manifest
    #[arg(long)]
    no_sync: bool,
}

#[derive(clap::Args, Debug)]
struct DisableArgs {
    /// Skill ID to disable
    id: String,
    /// Agent ID(s) to disable the skill for (repeatable; omit to disable for all agents)
    #[arg(long = "agent")]
    agents: Vec<String>,
    /// Disable for all agents (default when no --agent is provided)
    #[arg(short, long, conflicts_with = "agents")]
    all: bool,
    /// Edit global skm.toml
    #[arg(short, long)]
    global: bool,
    /// Write override to gitignored skm.local.toml
    #[arg(short, long)]
    local: bool,
    /// Skip syncing after updating the manifest
    #[arg(long)]
    no_sync: bool,
}

#[derive(clap::Args, Debug)]
struct ShowArgs {
    /// Skill ID to inspect
    id: String,
    /// Inspect in global scope instead of checking project scope first
    #[arg(short, long)]
    global: bool,
    /// Show metadata and file list without printing SKILL.md contents
    #[arg(long)]
    no_content: bool,
    /// Output structured JSON
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args, Debug)]
struct OpenArgs {
    /// Skill ID to open
    id: String,
    /// Look up in global scope instead of checking project scope first
    #[arg(short, long)]
    global: bool,
}

#[derive(clap::Args, Debug)]
struct EditArgs {
    /// Skill ID to edit
    id: String,
    /// Look up in global scope instead of checking project scope first
    #[arg(short, long)]
    global: bool,
    /// Allow editing a skill stored in skm's shared content cache (not recommended)
    #[arg(short, long)]
    force: bool,
}

#[derive(clap::Args, Debug)]
struct ForkArgs {
    /// Skill ID to copy into a local editable folder
    id: String,
    /// Fork in global scope instead of the current project
    #[arg(short, long)]
    global: bool,
    /// Destination directory (default: ./skills/<id> in a project, local-skills/<id> globally)
    #[arg(long)]
    to: Option<std::path::PathBuf>,
    /// Write the manifest override to skm.local.toml
    #[arg(long)]
    local: bool,
    /// Update the manifest and copy files without syncing
    #[arg(long)]
    no_sync: bool,
}

#[derive(Subcommand, Debug)]
enum RecipeCommands {
    /// List configured recipes/integrations
    #[command(visible_alias = "ls")]
    List {
        /// Target scope (default: project if inside one, else global)
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Shortcut for --scope global
        #[arg(short, long, conflicts_with = "scope")]
        global: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// List available external recipes/integrations and their binary/health status
    Available {
        /// Check status with each recipe's project-scope command in the current workspace
        /// (default: global scope)
        #[arg(short, long)]
        project: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Enable an external recipe/integration (e.g. rtk) in [recipes.<id>]
    #[command(alias = "add-recipe")]
    Enable {
        /// Recipe ID (e.g. rtk)
        recipe: String,
        /// Optional custom recipe ID in manifest (defaults to recipe ID)
        #[arg(long)]
        id: Option<String>,
        /// Write to global skm.toml
        #[arg(short, long)]
        global: bool,
        /// Write to gitignored skm.local.toml
        #[arg(short, long)]
        local: bool,
        /// Skip syncing after updating the manifest
        #[arg(long)]
        no_sync: bool,
        /// Skip interactive confirmation on a TTY before running the external recipe command
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Remove a recipe/integration from the manifest and uninstall it
    #[command(visible_aliases = ["rm", "disable"])]
    Remove {
        /// Recipe ID
        id: String,
        /// Remove from global skm.toml
        #[arg(short, long)]
        global: bool,
        /// Remove from skm.local.toml
        #[arg(short, long)]
        local: bool,
        /// Skip syncing after updating the manifest
        #[arg(long)]
        no_sync: bool,
        /// Skip interactive confirmation on a TTY before running the external uninstall command
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Initialize a project skm.toml (previews existing agent skills before adopting them)
    Init {
        /// Adopt or import existing agent skills (modes: adopt | import)
        #[arg(long, num_args = 0..=1, default_missing_value = "adopt")]
        from_existing: Option<String>,
        /// Create an empty skm.toml without scanning for existing project skills
        #[arg(long, conflicts_with_all = ["from_existing", "skills"])]
        empty: bool,
        /// Adopt only the specified existing project skill(s) (repeatable)
        #[arg(long = "skill", conflicts_with = "empty")]
        skills: Vec<String>,
        /// Preview discovered skills and planned sync operations without writing skm.toml
        #[arg(long)]
        dry_run: bool,
        /// Confirm adopting and syncing discovered existing skills without prompting
        #[arg(short = 'y', long)]
        yes: bool,
        /// Project Git integration mode
        #[arg(long, value_enum, default_value = "local-exclude")]
        git_mode: GitModeArg,
        /// Skip syncing adopted skills after initialization
        #[arg(long)]
        no_sync: bool,
        /// Allow creating a nested skm.toml inside an existing parent project
        #[arg(long)]
        nested: bool,
    },
    /// Import existing unmanaged agent skills, MCP servers, and native command hooks
    Import {
        /// Scan Global scope (~ agent configs) instead of the current project
        #[arg(short, long)]
        global: bool,
        /// Preview discovered existing items without writing manifest changes
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Confirm importing the previewed items without prompting
        #[arg(short = 'y', long)]
        yes: bool,
        /// Import only specific skill ID(s); using any filter limits unspecified kinds to none
        #[arg(long = "skill")]
        skills: Vec<String>,
        /// Import only specific MCP server ID(s)
        #[arg(long = "mcp")]
        mcp: Vec<String>,
        /// Import only specific hook ID(s)
        #[arg(long = "hook")]
        hooks: Vec<String>,
        /// Skip syncing after writing the manifest
        #[arg(long)]
        no_sync: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Add skill(s) or a preset from owner/repo, GitHub URL, Git URL, local path, or registry
    #[command(visible_aliases = ["install", "i"])]
    Add(AddArgs),
    /// Enable a skill for specific agent(s) or all agents
    Enable(EnableArgs),
    /// Disable a skill for specific agent(s) or all agents without removing it
    Disable(DisableArgs),
    /// Remove a skill from the manifest and unlink managed targets
    #[command(visible_alias = "rm")]
    Remove {
        /// Skill ID to remove
        id: String,
        /// Remove from global skm.toml
        #[arg(short, long)]
        global: bool,
        /// Remove from skm.local.toml
        #[arg(short, long)]
        local: bool,
        /// Garbage-collect unreferenced store blobs after removal
        #[arg(long)]
        purge_store: bool,
        /// Force removal even if managed copies have local edits
        #[arg(short, long)]
        force: bool,
    },
    /// Inspect a skill's metadata, supporting files, and SKILL.md contents
    #[command(visible_alias = "info")]
    Show(ShowArgs),
    /// Open a skill's folder in the system file manager
    Open(OpenArgs),
    /// Open a skill's SKILL.md in $VISUAL or $EDITOR
    Edit(EditArgs),
    /// Copy a remote skill into a local folder and switch its manifest entry to that path
    Fork(ForkArgs),
    /// Update the skm binary itself from GitHub Releases
    SelfUpdate {
        /// Only report the latest available version without downloading
        #[arg(long)]
        check: bool,
        /// Install a specific version (defaults to the latest release)
        #[arg(long)]
        version: Option<String>,
    },
    /// Unlink skm-managed deployments and remove skm config/data/cache files
    Uninstall {
        /// Keep skm config/data/cache files after unlinking deployments
        #[arg(long)]
        keep_files: bool,
        /// Remove managed copies even if they have local edits
        #[arg(short, long)]
        force: bool,
        /// Confirm removal without prompting
        #[arg(short = 'y', long)]
        yes: bool,
        /// Preview what would be removed without changing files
        #[arg(long)]
        dry_run: bool,
    },
    /// Reconcile disk state against manifest + lockfile for detected agents
    Sync {
        /// Target scope (default: project if inside one, else global)
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Shortcut for --scope global
        #[arg(short, long, conflicts_with_all = ["scope", "all"])]
        global: bool,
        /// Compute and preview SyncPlan without modifying disk
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Limit sync to specific agent ID(s)
        #[arg(long = "agent")]
        agents: Vec<String>,
        /// Sync all scopes (alias for --scope all)
        #[arg(short, long)]
        all: bool,
        /// Adopt unmanaged existing paths instead of skipping as conflicts
        #[arg(long)]
        adopt: bool,
        /// Overwrite drifted managed copies and unmanaged existing paths
        #[arg(short, long)]
        force: bool,
        /// Run inline recipe hook commands (binary/install_cmd/uninstall_cmd) defined in the
        /// committed project skm.toml. Review them first: they run under your account.
        #[arg(long)]
        trust_recipes: bool,
        /// Confirm running newly configured external recipe installs without prompting
        #[arg(short = 'y', long)]
        yes: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Fetch upstream changes, update skm.lock, and re-sync
    #[command(visible_alias = "up")]
    Update(UpdateArgs),
    /// Show desired vs. actual Skills x Agents matrix and drift summary
    #[command(
        visible_aliases = ["ls", "list"],
        after_help = "Legend:\n  ● linked    Live link (symlink or junction) to the skill source/store\n  ◐ copy      Managed copy (doesn't auto-update on source edits; run `skm sync`)\n  ⫘ shared    Inherited through a shared folder such as .agents/skills\n  ◇ pending   Waiting to be deployed (run `skm sync`)\n  ⚠ conflict  Blocked by existing files or local edits\n  ○ off       Disabled for this agent"
    )]
    Status {
        /// Target scope (default: project if inside one, else global)
        #[arg(long, value_enum)]
        scope: Option<ScopeArg>,
        /// Shortcut for --scope global
        #[arg(short, long, conflicts_with = "scope")]
        global: bool,
        /// Include undetected agents visible via shared/project folders
        #[arg(short, long)]
        all: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Search enabled skill registries (or browse with --list / --tag)
    #[command(visible_alias = "find")]
    Search {
        /// Search query (skill id, name, description, or tag); omit with --list to browse
        query: Option<String>,
        /// Browse entries from enabled static catalogs (capped at --limit per catalog)
        #[arg(long, conflicts_with = "query")]
        list: bool,
        /// Filter results by static-catalog tag (community index entries have no tags)
        #[arg(long)]
        tag: Option<String>,
        /// Maximum results per registry/catalog
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// List supported agents, detection status, and manage pin/ignore overrides
    Agents {
        /// Show all agents including Not installed and Ignored
        #[arg(long)]
        all: bool,
        /// Always sync to this agent even if not detected on this machine
        #[arg(long, conflicts_with_all = ["ignore", "reset"])]
        pin: Option<String>,
        /// Exclude this agent from syncing even if installed
        #[arg(long, conflicts_with_all = ["pin", "reset"])]
        ignore: Option<String>,
        /// Remove pin/ignore override and restore automatic detection
        #[arg(long, conflicts_with_all = ["pin", "ignore"])]
        reset: Option<String>,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Audit links, copy drift, frontmatter validity, shadowing, and duplicate roots
    Doctor {
        /// Attempt safe automatic repairs
        #[arg(long)]
        fix: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Prune stale workspaces from state.json and delete unreferenced store blobs
    Gc {
        /// Preview what would be pruned without deleting
        #[arg(long)]
        dry_run: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage unified MCP server configurations
    Mcp {
        #[command(subcommand)]
        action: McpCommands,
    },
    /// Manage first-class subagents (personas) deployed to supported agents
    Subagents {
        #[command(subcommand)]
        action: SubagentsCommands,
    },
    /// Scaffold a new local skill with valid SKILL.md frontmatter
    New {
        /// Skill ID (folder name)
        name: String,
        /// Create under the global manifest/local-skills directory
        #[arg(short, long)]
        global: bool,
        /// Update the manifest and scaffold files without syncing
        #[arg(long)]
        no_sync: bool,
    },
    /// Manage skill registry sources in config.toml
    Registry {
        #[command(subcommand)]
        action: RegistryCommands,
    },
    /// Pin a skill so `skm update` skips it until unpinned
    Pin {
        /// Skill ID
        id: String,
        /// Pin in global skm.toml instead of the current project
        #[arg(short, long)]
        global: bool,
    },
    /// Unpin a skill so `skm update` tracks upstream again
    Unpin {
        /// Skill ID
        id: String,
        /// Unpin in global skm.toml instead of the current project
        #[arg(short, long)]
        global: bool,
    },
    /// List or remove installed preset bundles
    Preset {
        #[command(subcommand)]
        action: PresetCommands,
    },
    /// Manage declarative native command hooks and legacy hook recipes (prefer `skm recipes`)
    Hooks {
        #[command(subcommand)]
        action: HookCommands,
    },
    /// Manage external recipes/integrations ([recipes.<id>]) and legacy hook recipes
    Recipes {
        #[command(subcommand)]
        action: RecipeCommands,
    },
    /// Generate shell completion scripts
    Completions {
        /// Target shell to generate completions for
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { 3 } else { 0 };
            let _ = e.print();
            return ExitCode::from(code as u8);
        }
    };

    match Box::pin(run(cli)).await {
        Ok(code) => ExitCode::from(code as u8),
        Err(err) => {
            if matches!(err, SkmError::SelectionRequired(_)) {
                eprintln!("{err}");
            } else {
                eprintln!("error: {err}");
            }
            ExitCode::from(err.exit_code() as u8)
        }
    }
}

async fn run(cli: Cli) -> Result<i32> {
    skm_core::git::set_verbose_progress(cli.verbose);
    let verbose = cli.verbose;
    let cwd = std::env::current_dir()?;
    let paths = AppPaths::resolve()?;
    let workspace_root = find_workspace_root(&cwd);

    match cli.command {
        None => {
            if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() {
                let scope_str = cli.scope.map(|s| match s {
                    ScopeArg::Global => "global",
                    ScopeArg::Project => "project",
                    ScopeArg::All => "all",
                });
                Box::pin(skm_tui::run_tui(&paths, scope_str)).await?;
                Ok(0)
            } else {
                let engine = Engine::open(paths)?;
                cmd_status(&engine, cli.scope, workspace_root.as_deref(), false, false)
            }
        }
        Some(Commands::Add(args)) => {
            Box::pin(run_add_command(args, paths, cwd, workspace_root)).await
        }
        Some(Commands::Search {
            query,
            list,
            tag,
            limit,
            json,
        }) => Box::pin(run_search_command(paths, query, list, tag, limit, json)).await,
        Some(Commands::SelfUpdate { check, version }) => {
            self_update::run_self_update(check, version).await
        }
        Some(cmd) => Box::pin(run_sync_command(cmd, paths, cwd, workspace_root, verbose)).await,
    }
}

async fn run_search_command(
    paths: AppPaths,
    query: Option<String>,
    list: bool,
    tag: Option<String>,
    limit: usize,
    json: bool,
) -> Result<i32> {
    let engine = Engine::open(paths)?;
    let query = query.unwrap_or_default();
    let browse_mode = list || query.trim().is_empty();
    let mut progress = ProgressLine::stderr(!json);
    if browse_mode {
        progress.update("Browsing enabled static catalogs...");
    } else {
        progress.update(&format!("Searching registries for '{query}'..."));
    }
    let manager = RegistryManager::new(engine.paths.clone(), &engine.config);
    let tag_filter = tag.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let static_catalogs: Vec<&str> = manager
        .registries
        .sources
        .iter()
        .filter(|source| {
            manager.source_enabled(source)
                && skm_core::registry::classify_provider_kind(source)
                    == skm_core::registry::RegistryProviderKind::Static
        })
        .map(|source| source.id.as_str())
        .collect();
    let public_enabled = manager.registries.sources.iter().any(|source| {
        manager.source_enabled(source)
            && skm_core::registry::classify_provider_kind(source)
                == skm_core::registry::RegistryProviderKind::Community
    });
    let hits = manager
        .search_filtered(query.trim(), tag_filter, limit)
        .await?;
    progress.clear();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&hits).map_err(|e| SkmError::Other(e.into()))?
        );
    } else if hits.is_empty() {
        if browse_mode && static_catalogs.is_empty() {
            if public_enabled {
                println!(
                    "No catalogs to browse: the public community index requires a keyword of at least 2 characters; configure a static catalog to browse without one."
                );
            } else {
                println!("No enabled static catalogs to browse.");
            }
        } else if tag_filter.is_some() {
            println!(
                "No matching skills found (tag filters apply to static catalogs; the public community index has no tags)."
            );
        } else if !browse_mode && query.trim().chars().count() < 2 && public_enabled {
            println!(
                "No matching skills found (the public community index requires a keyword of at least 2 characters)."
            );
        } else {
            println!("No matching skills found.");
        }
    } else {
        if browse_mode {
            let mut details = vec![format!("up to {limit} per catalog")];
            if let Some(tag) = tag_filter {
                details.push(format!("tag '{tag}'"));
            }
            if public_enabled {
                details.push("public community index needs a keyword".to_string());
            }
            println!(
                "Browsing static catalogs: {} ({})",
                static_catalogs.join(", "),
                details.join("; ")
            );
        }
        let term_width = detect_terminal_width();
        print!("{}", format_search_table(&hits, term_width));
    }
    Ok(0)
}

async fn run_add_command(
    args: AddArgs,
    paths: AppPaths,
    cwd: std::path::PathBuf,
    workspace_root: Option<std::path::PathBuf>,
) -> Result<i32> {
    let AddArgs {
        source,
        skills,
        all,
        ref_name,
        preset,
        preset_path,
        global,
        local,
        no_sync,
        agents,
        replace,
        yes,
    } = args;

    let engine = Engine::open(paths)?;
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let Some((scope, ws)) = resolve_write_scope_guarded(
        &engine,
        global,
        workspace_root.as_deref(),
        &cwd,
        interactive,
        true,
        yes,
    )?
    else {
        println!("Cancelled.");
        return Ok(0);
    };
    let ws = ws.as_deref();
    let scope_label = scope_desc(scope, ws);
    let ansi = Ansi::stdout();

    let selected_agents = dedup_validated_agents(&engine, ws, &agents)?;
    let agent_selection = if selected_agents.is_empty() {
        None
    } else {
        Some(AgentSelection::Only(selected_agents.clone()))
    };
    let mut onboard_skill_ids: Vec<String> = Vec::new();

    if preset {
        let parsed = skm_core::git::parse_source_shorthand(&source);
        let effective_source = parsed.source;
        let effective_ref = ref_name.or(parsed.ref_name);
        let (base_path, local_path, _) = engine.manifest_paths(scope, ws)?;
        let target_manifest = if local { local_path } else { base_path };
        let preset_id = skills
            .first()
            .cloned()
            .unwrap_or_else(|| derive_preset_id(&effective_source));
        let preset_spec = PresetSpec {
            source: effective_source,
            ref_name: effective_ref,
            path: preset_path,
        };
        let mut progress = ProgressLine::stderr(true);
        progress.update(&format!(
            "Previewing preset '{preset_id}' from {}...",
            shorten_source(&preset_spec.source)
        ));
        let plan = engine.plan_preset_add(scope, ws, &preset_id, &preset_spec, local)?;
        progress.clear();
        if !confirm_preset_install(plan.preview(), &scope_label, interactive, yes)? {
            println!("Cancelled.");
            return Ok(0);
        }
        engine.apply_preset_add_plan(&plan)?;
        println!(
            "{} preset '{}' to {} ({})",
            ansi.green("Added"),
            preset_id,
            scope_label,
            target_manifest.display()
        );
    } else {
        let mut progress = ProgressLine::stderr(true);
        let display_source = shorten_source(&source);
        progress.update(&format!("Resolving {display_source}..."));
        let manager = RegistryManager::new(engine.paths.clone(), &engine.config);
        match manager
            .resolve_source_detailed_for(
                &source,
                Some(skm_core::registry::RegistryEntryKind::Skill),
            )
            .await?
        {
            Some(RegistryResolveOutcome::Ambiguous { query, matches }) => {
                progress.clear();
                let mut msg = format!(
                    "Multiple registry entries match '{query}':\n{}\nRe-run with a specific ID, e.g.:",
                    format_search_table(&matches, detect_terminal_width())
                );
                if let Some(first) = matches
                    .iter()
                    .find(|hit| hit.entry.kind == skm_core::registry::RegistryEntryKind::Skill)
                    .or_else(|| matches.first())
                {
                    let verb = match first.entry.kind {
                        skm_core::registry::RegistryEntryKind::Skill => "skm add",
                        skm_core::registry::RegistryEntryKind::Subagent => "skm subagents add",
                    };
                    msg.push_str(&format!(
                        "\n  {verb} registry:{}/{}",
                        first.provider_id, first.entry.id
                    ));
                }
                return Err(SkmError::SelectionRequired(msg));
            }
            Some(RegistryResolveOutcome::Single(mut resolved)) => {
                if let Some(requested) = skills.first().map(String::as_str)
                    && !requested.eq_ignore_ascii_case(&resolved.entry.id)
                    && !resolved
                        .entry
                        .id
                        .rsplit('/')
                        .next()
                        .is_some_and(|leaf| requested.eq_ignore_ascii_case(leaf))
                {
                    progress.clear();
                    return Err(SkmError::UnknownSkill(requested.to_string()));
                }
                if let Some(override_ref) = &ref_name {
                    resolved.entry.default_ref = Some(override_ref.clone());
                }
                progress.update(&format!(
                    "Fetching {}...",
                    shorten_source(&resolved.entry.source)
                ));
                let mut plan = engine.plan_add_registry_skill(
                    scope,
                    ws,
                    &resolved.provider_id,
                    &resolved.entry,
                    local,
                )?;
                if let Some(sel) = &agent_selection {
                    plan = plan.with_agents(sel.clone());
                }
                let previews = engine.preview_skill_add_plan(
                    &mut plan,
                    Some(&resolved.entry),
                    resolved.is_public,
                )?;
                progress.clear();
                let is_bare_public = resolved.is_public && resolved.from_bare_id;
                if !confirm_skill_install(
                    &previews,
                    &scope_label,
                    interactive,
                    yes,
                    is_bare_public,
                    false,
                )? {
                    println!("Cancelled.");
                    return Ok(0);
                }
                let added = match run_with_replace_confirm(interactive, replace, |allow_rep| {
                    engine.apply_skill_add_plan(&plan, allow_rep)
                })? {
                    Some(ids) => ids,
                    None => {
                        println!("Cancelled.");
                        return Ok(0);
                    }
                };
                println!(
                    "{} 1 skill to {scope_label}: {}",
                    ansi.green("Added"),
                    added.join(", ")
                );
                print_add_target_agents(&engine, ws, agent_selection.as_ref());
                onboard_skill_ids = added;
            }
            None if skills.is_empty() && !all && interactive => {
                let base_dir = match scope {
                    LedgerScope::Project => {
                        ws.map(Path::to_path_buf).unwrap_or_else(|| cwd.clone())
                    }
                    LedgerScope::Global => engine.paths.config_dir.clone(),
                };
                progress.update(&format!("Fetching {display_source}..."));
                let candidates = engine.discover_source(&base_dir, &source, ref_name.as_deref())?;
                progress.clear();
                if candidates.is_empty() {
                    return Err(SkmError::InvalidArgument(format!(
                        "no SKILL.md found in {source}"
                    )));
                }
                let chosen = if candidates.len() == 1 {
                    candidates
                } else {
                    match prompt_select_skills(&source, &candidates)? {
                        Some(sel) => sel,
                        None => {
                            println!("Cancelled.");
                            return Ok(0);
                        }
                    }
                };
                let mut plan = engine.plan_add_source_candidates(
                    scope,
                    ws,
                    &source,
                    ref_name.as_deref(),
                    &chosen,
                    local,
                )?;
                if let Some(sel) = &agent_selection {
                    plan = plan.with_agents(sel.clone());
                }
                let previews = engine.preview_skill_add_plan(&mut plan, None, false)?;
                if !confirm_skill_install(&previews, &scope_label, interactive, yes, false, false)?
                {
                    println!("Cancelled.");
                    return Ok(0);
                }
                let added = match run_with_replace_confirm(interactive, replace, |allow_rep| {
                    engine.apply_skill_add_plan(&plan, allow_rep)
                })? {
                    Some(ids) => ids,
                    None => {
                        println!("Cancelled.");
                        return Ok(0);
                    }
                };
                println!(
                    "{} {} skill(s) to {scope_label}: {}",
                    ansi.green("Added"),
                    added.len(),
                    added.join(", ")
                );
                print_add_target_agents(&engine, ws, agent_selection.as_ref());
                onboard_skill_ids = added.clone();
                warn_if_external_local_source(scope, local, ws, &source);
            }
            None => {
                progress.update(&format!("Fetching {display_source}..."));
                let mut plan = engine.plan_add_source(
                    scope,
                    ws,
                    &AddSourceOptions {
                        source: &source,
                        skill_filter: None,
                        skill_filters: &skills,
                        all_skills: all,
                        ref_name: ref_name.as_deref(),
                        local_override_file: local,
                        replace,
                    },
                )?;
                if let Some(sel) = &agent_selection {
                    plan = plan.with_agents(sel.clone());
                }
                let previews = engine.preview_skill_add_plan(&mut plan, None, false)?;
                progress.clear();
                let is_bulk_all = all && previews.len() > 1;
                if !confirm_skill_install(
                    &previews,
                    &scope_label,
                    interactive,
                    yes,
                    false,
                    is_bulk_all,
                )? {
                    println!("Cancelled.");
                    return Ok(0);
                }
                let added = match run_with_replace_confirm(interactive, replace, |allow_rep| {
                    engine.apply_skill_add_plan(&plan, allow_rep)
                })? {
                    Some(ids) => ids,
                    None => {
                        println!("Cancelled.");
                        return Ok(0);
                    }
                };
                println!(
                    "{} {} skill(s) to {scope_label}: {}",
                    ansi.green("Added"),
                    added.len(),
                    added.join(", ")
                );
                print_add_target_agents(&engine, ws, agent_selection.as_ref());
                onboard_skill_ids = added.clone();
                warn_if_external_local_source(scope, local, ws, &source);
            }
        }
    }

    let mut skipped_conflicts = 0;
    if !no_sync {
        let mut sync_opts = SyncOptions::default();
        if !confirm_new_recipe_installs(
            &engine,
            scope,
            ws,
            &mut sync_opts,
            interactive,
            yes,
            false,
            &[],
        )? {
            println!(
                "Manifest updated, but sync was cancelled before running pending recipe installs. Run `skm sync --yes` when ready."
            );
            return Ok(0);
        }
        let report = run_sync_with_progress(&engine, scope, ws, &sync_opts, true)?;
        print_sync_human(&report);
        skipped_conflicts = report.skipped_conflicts;
    }
    if !onboard_skill_ids.is_empty() {
        print_add_onboarding(
            &engine,
            scope,
            ws,
            &onboard_skill_ids,
            agent_selection.as_ref(),
            !no_sync && skipped_conflicts == 0,
        );
    }
    Ok(if skipped_conflicts > 0 { 2 } else { 0 })
}

async fn run_sync_command(
    command: Commands,
    paths: AppPaths,
    cwd: std::path::PathBuf,
    workspace_root: Option<std::path::PathBuf>,
    verbose: bool,
) -> Result<i32> {
    match command {
        Commands::Add { .. } | Commands::Search { .. } | Commands::SelfUpdate { .. } => {
            unreachable!("async commands are dispatched in run()")
        }
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            clap_complete::generate(shell, &mut cmd, "skm", &mut std::io::stdout());
            Ok(0)
        }
        Commands::Init {
            from_existing,
            empty,
            skills,
            dry_run,
            yes,
            git_mode,
            no_sync,
            nested,
        } => {
            if let Some(parent) = workspace_root.as_deref()
                && !same_dir(parent, &cwd)
                && !nested
            {
                return Err(SkmError::InvalidArgument(format!(
                    "already inside an skm project at {} (found {}). Use that project, or pass `--nested` to initialize a separate project in {}.",
                    parent.display(),
                    parent.join("skm.toml").display(),
                    cwd.display()
                )));
            }
            let engine = Engine::open(paths)?;
            let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            let ansi = Ansi::stdout();
            let preview = if empty {
                None
            } else {
                Some(engine.preview_init_project(&cwd)?)
            };

            let requested_skills: Option<Vec<String>> = match &preview {
                Some(p) if !skills.is_empty() => Some(resolve_requested_init_skills(p, &skills)?),
                _ => None,
            };
            if dry_run {
                match &preview {
                    Some(p) => {
                        let filtered;
                        let shown = if let Some(ids) = &requested_skills {
                            let mut f = p.clone();
                            f.discovered_skills.retain(|s| ids.contains(&s.skill_id));
                            f.planned_ops.retain(|op| ids.contains(&op.skill_id));
                            filtered = f;
                            &filtered
                        } else {
                            p
                        };
                        print!("{}", format_init_preview(shown, &ansi));
                    }
                    None => println!(
                        "{}",
                        ansi.dim(&format!(
                            "Dry run: would initialize {} without scanning existing project skills.",
                            cwd.join("skm.toml").display()
                        ))
                    ),
                }
                return Ok(0);
            }

            let mut skip_adoption = empty;
            let mut selected_skills: Vec<String> = Vec::new();
            if let Some(preview) = &preview {
                if !preview.discovered_skills.is_empty() || !skills.is_empty() {
                    print!("{}", format_init_preview(preview, &ansi));
                }
                if let Some(ids) = requested_skills {
                    selected_skills = ids;
                } else if !preview.discovered_skills.is_empty() {
                    let explicit_from_existing = from_existing.is_some();
                    if yes || explicit_from_existing {
                        // Explicit opt-in: adopt the exact set shown in the preview.
                        selected_skills = preview
                            .discovered_skills
                            .iter()
                            .map(|s| s.skill_id.clone())
                            .collect();
                    } else if interactive {
                        match prompt_init_adoption(preview, !no_sync)? {
                            InitAdoption::AdoptAll => {
                                selected_skills = preview
                                    .discovered_skills
                                    .iter()
                                    .map(|s| s.skill_id.clone())
                                    .collect();
                            }
                            InitAdoption::Adopt(ids) => selected_skills = ids,
                            InitAdoption::Empty => skip_adoption = true,
                            InitAdoption::Cancel => {
                                println!("Cancelled.");
                                return Ok(0);
                            }
                        }
                    } else {
                        return Err(SkmError::InvalidArgument(format!(
                            "found {} existing project skill(s) but stdin is not a terminal; confirmation is required before adopting and syncing them. Re-run with --yes to adopt all, --from-existing to opt in, --empty to initialize without adoption, or --dry-run to preview only.",
                            preview.discovered_skills.len()
                        )));
                    }
                }
            }

            let added = if skip_adoption {
                engine.init_project(&cwd, git_mode.into(), None)?
            } else {
                let mode = from_existing.as_deref().unwrap_or("adopt");
                engine.init_project_with_selection(
                    &cwd,
                    git_mode.into(),
                    Some(mode),
                    Some(&selected_skills),
                )?
            };
            println!(
                "{} {}",
                ansi.green("Initialized"),
                cwd.join("skm.toml").display()
            );
            match find_git_root(&cwd) {
                Some(git_root) if !same_dir(&git_root, &cwd) => {
                    println!(
                        "{}",
                        ansi.yellow(&format!(
                            "Note: initialized in subfolder '{}'; Git repository root is '{}'.",
                            cwd.display(),
                            git_root.display()
                        ))
                    );
                }
                None => {
                    println!(
                        "{}",
                        ansi.dim("Note: not a Git repository. Once you run `git init`, commit skm.toml/skm.lock and your local skill sources — not deployed agent skill folders (skm writes a .git/info/exclude block on the next sync).")
                    );
                }
                Some(_) => {}
            }
            // skm.toml is already written at this point, so a failed agent probe must not turn
            // a successful init into a non-zero exit; warn and skip the summary instead.
            let active_agents: Option<Vec<String>> = match probe_agents(
                &engine.paths,
                &engine.config,
                Some(&cwd),
            ) {
                Ok(probed) => Some(
                    probed
                        .into_iter()
                        .filter(|a| a.state.included_in_sync())
                        .map(|a| a.descriptor.name)
                        .collect(),
                ),
                Err(err) => {
                    eprintln!(
                            "{}",
                            Ansi::stderr().yellow(&format!(
                                "Warning: could not detect agents ({err}); run `skm agents --all` to check."
                            ))
                        );
                    None
                }
            };
            match active_agents {
                Some(agents) if agents.is_empty() => {
                    println!(
                        "{}",
                        ansi.dim("No supported agents detected yet (run `skm agents --all` to view or pin agents).")
                    );
                }
                Some(agents) => {
                    println!("Skills added here will sync to: {}", agents.join(", "));
                }
                None => {}
            }
            if !added.is_empty() {
                println!(
                    "Adopted {} existing skill(s): {}",
                    added.len(),
                    added.join(", ")
                );
                if !no_sync {
                    let mut sync_opts = SyncOptions {
                        adopt: true,
                        ..Default::default()
                    };
                    if !confirm_new_recipe_installs(
                        &engine,
                        LedgerScope::Project,
                        Some(&cwd),
                        &mut sync_opts,
                        interactive,
                        yes,
                        false,
                        &[],
                    )? {
                        println!("Cancelled.");
                        return Ok(0);
                    }
                    let report = run_sync_with_progress(
                        &engine,
                        LedgerScope::Project,
                        Some(&cwd),
                        &sync_opts,
                        true,
                    )?;
                    print_sync_human(&report);
                }
            } else {
                println!(
                    "{}",
                    ansi.dim("Next: run `skm add <owner/repo>` or `skm` to open the dashboard.")
                );
            }
            Ok(0)
        }
        Commands::Import {
            global,
            dry_run,
            yes,
            skills,
            mcp,
            hooks,
            no_sync,
            json,
        } => {
            if !global
                && workspace_root.is_none()
                && let Some(project_root) = detect_uninitialized_project_dir(&cwd, None)
            {
                return Err(SkmError::InvalidArgument(format!(
                    "no skm.toml found, but {} looks like a project; run `skm init` first or pass `--global` to scan global agent configs",
                    project_root.display()
                )));
            }
            let engine = Engine::open(paths)?;
            let (scope, ws_buf) = if global {
                (LedgerScope::Global, None)
            } else if let Some(ws) = workspace_root.as_deref() {
                (LedgerScope::Project, Some(ws.to_path_buf()))
            } else {
                (LedgerScope::Global, None)
            };
            let ws = ws_buf.as_deref();
            let has_filter = !skills.is_empty() || !mcp.is_empty() || !hooks.is_empty();
            let selection = if has_filter {
                ImportSelection {
                    skills: Some(skills),
                    mcp: Some(mcp),
                    hooks: Some(hooks),
                }
            } else {
                ImportSelection::all()
            };
            let preview = filter_import_preview(&preview_import(&engine, scope, ws)?, &selection)?;
            let ansi = Ansi::stdout();
            if dry_run {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&preview)
                            .map_err(|e| SkmError::Other(e.into()))?
                    );
                } else {
                    print!("{}", format_import_preview(&preview, &ansi));
                }
                return Ok(0);
            }
            if preview.total_items() == 0 {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&ImportReport::default())
                            .map_err(|e| SkmError::Other(e.into()))?
                    );
                } else {
                    print!("{}", format_import_preview(&preview, &ansi));
                    println!("Nothing to import.");
                }
                return Ok(0);
            }
            let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            if !yes && !interactive {
                return Err(SkmError::InvalidArgument(format!(
                    "found {} importable item(s) but stdin is not a terminal; confirmation required. Re-run with --yes to import, --skill/--mcp/--hook to select, or --dry-run to preview.",
                    preview.total_items()
                )));
            }
            if !yes {
                print!("{}", format_import_preview(&preview, &Ansi::stderr()));
                eprint!("Import these items into {}? [y/N]: ", scope_desc(scope, ws));
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                let answer = line.trim().to_ascii_lowercase();
                if answer != "y" && answer != "yes" {
                    if json {
                        eprintln!("Cancelled.");
                    } else {
                        println!("Cancelled.");
                    }
                    return Ok(0);
                }
            } else if !json {
                print!("{}", format_import_preview(&preview, &ansi));
            } else {
                eprint!("{}", format_import_preview(&preview, &Ansi::stderr()));
            }
            let report = apply_import(&engine, scope, ws, &preview, &ImportSelection::all())?;
            let mut skipped_conflicts = 0;
            if !no_sync && report.total() > 0 {
                let conflict_resolutions = import_sync_resolutions(&engine, scope, ws, &preview)?;
                let mut sync_opts = SyncOptions {
                    conflict_resolutions,
                    ..Default::default()
                };
                if !confirm_new_recipe_installs(
                    &engine,
                    scope,
                    ws,
                    &mut sync_opts,
                    interactive,
                    yes,
                    json,
                    &[],
                )? {
                    if json {
                        eprintln!("Cancelled.");
                    } else {
                        println!("Cancelled.");
                    }
                    return Ok(0);
                }
                let sync_report = run_sync_with_progress(&engine, scope, ws, &sync_opts, true)?;
                skipped_conflicts = sync_report.skipped_conflicts;
                if !json {
                    print_sync_human(&sync_report);
                }
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| SkmError::Other(e.into()))?
                );
            } else {
                println!(
                    "Imported {} skill(s), {} MCP server(s), {} hook(s) into {}",
                    report.skills.len(),
                    report.mcp.len(),
                    report.hooks.len(),
                    scope_desc(scope, ws)
                );
            }
            Ok(if skipped_conflicts > 0 { 2 } else { 0 })
        }
        Commands::Enable(EnableArgs {
            id,
            agents,
            all: _,
            global,
            local,
            no_sync,
        }) => {
            let engine = Engine::open(paths)?;
            let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            let Some((scope, ws)) = resolve_write_scope_guarded(
                &engine,
                global,
                workspace_root.as_deref(),
                &cwd,
                interactive,
                false,
                false,
            )?
            else {
                println!("Cancelled.");
                return Ok(0);
            };
            let ws = ws.as_deref();
            let scope_label = scope_desc(scope, ws);
            let validated = dedup_validated_agents(&engine, ws, &agents)?;
            let update = if validated.is_empty() {
                SkillAgentUpdate::EnableAll
            } else {
                SkillAgentUpdate::EnableAgents(validated.clone())
            };
            let next = match engine.set_skill_agents(scope, ws, &id, update, local) {
                Ok(sel) => sel,
                Err(err) => {
                    return Err(enrich_global_scope_miss(
                        &engine,
                        err,
                        ArtifactKind::Skill,
                        &id,
                        scope,
                        ws.or(workspace_root.as_deref()),
                        "skm enable",
                    ));
                }
            };
            println!(
                "Enabled skill '{id}' in {scope_label} (targets: {})",
                format_agent_selection(&next)
            );
            warn_if_inactive_agents(&engine, ws, &validated);
            if !no_sync {
                let mut sync_opts = SyncOptions::default();
                if !confirm_new_recipe_installs(
                    &engine,
                    scope,
                    ws,
                    &mut sync_opts,
                    interactive,
                    false,
                    false,
                    &[],
                )? {
                    println!("Cancelled.");
                    return Ok(0);
                }
                let report = run_sync_with_progress(&engine, scope, ws, &sync_opts, true)?;
                print_sync_human(&report);
                if report.skipped_conflicts > 0 {
                    return Ok(2);
                }
            }
            Ok(0)
        }
        Commands::Disable(DisableArgs {
            id,
            agents,
            all: _,
            global,
            local,
            no_sync,
        }) => {
            let engine = Engine::open(paths)?;
            let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            let Some((scope, ws)) = resolve_write_scope_guarded(
                &engine,
                global,
                workspace_root.as_deref(),
                &cwd,
                interactive,
                false,
                false,
            )?
            else {
                println!("Cancelled.");
                return Ok(0);
            };
            let ws = ws.as_deref();
            let scope_label = scope_desc(scope, ws);
            let validated = dedup_validated_agents(&engine, ws, &agents)?;
            let disable_all = validated.is_empty();
            let update = if disable_all {
                SkillAgentUpdate::DisableAll
            } else {
                SkillAgentUpdate::DisableAgents(validated)
            };
            let next = match engine.set_skill_agents(scope, ws, &id, update, local) {
                Ok(sel) => sel,
                Err(err) => {
                    return Err(enrich_global_scope_miss(
                        &engine,
                        err,
                        ArtifactKind::Skill,
                        &id,
                        scope,
                        ws.or(workspace_root.as_deref()),
                        "skm disable",
                    ));
                }
            };
            if disable_all {
                println!(
                    "Disabled skill '{id}' in {scope_label} (targets: none — skill remains in manifest; use `skm remove {id}` to remove it)"
                );
            } else {
                println!(
                    "Disabled skill '{id}' in {scope_label} (targets: {})",
                    format_agent_selection(&next)
                );
            }
            if !no_sync {
                let mut sync_opts = SyncOptions::default();
                if !confirm_new_recipe_installs(
                    &engine,
                    scope,
                    ws,
                    &mut sync_opts,
                    interactive,
                    false,
                    false,
                    &[],
                )? {
                    println!("Cancelled.");
                    return Ok(0);
                }
                let report = run_sync_with_progress(&engine, scope, ws, &sync_opts, true)?;
                print_sync_human(&report);
                if report.skipped_conflicts > 0 {
                    return Ok(2);
                }
            }
            Ok(0)
        }
        Commands::Remove {
            id,
            global,
            local,
            purge_store,
            force,
        } => {
            let engine = Engine::open(paths)?;
            let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            let Some((scope, ws)) = resolve_write_scope_guarded(
                &engine,
                global,
                workspace_root.as_deref(),
                &cwd,
                interactive,
                false,
                false,
            )?
            else {
                println!("Cancelled.");
                return Ok(0);
            };
            let ws = ws.as_deref();
            let scope_label = scope_desc(scope, ws);
            let unlinked =
                match engine.remove_skill_with_force(scope, ws, &id, local, purge_store, force) {
                    Ok(n) => n,
                    Err(err) => {
                        return Err(enrich_global_scope_miss(
                            &engine,
                            err,
                            ArtifactKind::Skill,
                            &id,
                            scope,
                            ws.or(workspace_root.as_deref()),
                            "skm remove",
                        ));
                    }
                };
            println!("Removed skill '{id}' from {scope_label} ({unlinked} target(s) unlinked)");
            print_other_scope_shadow_note(
                &engine,
                ArtifactKind::Skill,
                &id,
                scope,
                ws.or(workspace_root.as_deref()),
                "skm remove",
            );
            Ok(0)
        }
        Commands::Show(ShowArgs {
            id,
            global,
            no_content,
            json,
        }) => {
            let engine = Engine::open(paths)?;
            let inspected =
                inspect_skill_resolved(&engine, &id, global, workspace_root.as_deref())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&inspected)
                        .map_err(|e| SkmError::Other(e.into()))?
                );
            } else {
                let ansi = Ansi::stdout();
                print!(
                    "{}",
                    format_skill_inspection(&inspected, !no_content, &ansi)
                );
            }
            Ok(0)
        }
        Commands::Open(OpenArgs { id, global }) => {
            let engine = Engine::open(paths)?;
            let inspected =
                inspect_skill_resolved(&engine, &id, global, workspace_root.as_deref())?;
            let dir = inspected.materialized_dir.ok_or_else(|| {
                SkmError::InvalidArgument(format!(
                    "skill '{id}' is not materialized on disk yet — run `skm sync` first"
                ))
            })?;
            open_path_in_os(&dir)?;
            let fallback_note =
                if !global && workspace_root.is_some() && inspected.scope == LedgerScope::Global {
                    " (global)"
                } else {
                    ""
                };
            println!("Opened {}{fallback_note}", dir.display());
            Ok(0)
        }
        Commands::Edit(EditArgs { id, global, force }) => {
            let engine = Engine::open(paths)?;
            let inspected =
                inspect_skill_resolved(&engine, &id, global, workspace_root.as_deref())?;
            let dir = inspected.materialized_dir.ok_or_else(|| {
                SkmError::InvalidArgument(format!(
                    "skill '{id}' is not materialized on disk yet — run `skm sync` first"
                ))
            })?;
            let skill_md = dir.join("SKILL.md");
            if !skill_md.is_file() {
                return Err(SkmError::InvalidArgument(format!(
                    "SKILL.md not found at {}",
                    skill_md.display()
                )));
            }
            if inspected.is_store_copy {
                if !force {
                    return Err(SkmError::InvalidArgument(format!(
                        "skill '{id}' is stored in skm's shared content cache ({}); editing it in place affects every project sharing this blob and breaks its content hash. Copy it to a local directory with `skm fork {id}` and edit that copy, or re-run with `--force` to edit the cached copy anyway.",
                        dir.display()
                    )));
                }
                eprintln!(
                    "Warning: editing '{id}' directly in skm's shared content cache ({}); changes affect all projects using this blob and may be overwritten on update.",
                    dir.display()
                );
            }
            if !global && workspace_root.is_some() && inspected.scope == LedgerScope::Global {
                eprintln!("Opening global skill '{id}' (global)");
            }
            open_file_in_editor(&skill_md)?;
            Ok(0)
        }
        Commands::Uninstall {
            keep_files,
            force,
            yes,
            dry_run,
        } => run_uninstall_command(
            &paths,
            workspace_root.as_deref(),
            keep_files,
            force,
            yes,
            dry_run,
        ),
        Commands::Fork(ForkArgs {
            id,
            global,
            to,
            local,
            no_sync,
        }) => {
            let engine = Engine::open(paths)?;
            let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            let Some((scope, ws)) = resolve_write_scope_guarded(
                &engine,
                global,
                workspace_root.as_deref(),
                &cwd,
                interactive,
                false,
                false,
            )?
            else {
                println!("Cancelled.");
                return Ok(0);
            };
            let ws = ws.as_deref();
            let result = match engine.fork_skill(scope, ws, &id, to.as_deref(), local) {
                Ok(result) => result,
                Err(err) => {
                    return Err(enrich_global_scope_miss(
                        &engine,
                        err,
                        ArtifactKind::Skill,
                        &id,
                        scope,
                        ws.or(workspace_root.as_deref()),
                        "skm fork",
                    ));
                }
            };
            let ansi = Ansi::stdout();
            println!(
                "{} skill '{}' to {} ({})",
                ansi.green("Forked"),
                result.skill_id,
                result.destination.display(),
                result.manifest_path
            );
            if !no_sync {
                let mut sync_opts = SyncOptions::default();
                if !confirm_new_recipe_installs(
                    &engine,
                    scope,
                    ws,
                    &mut sync_opts,
                    interactive,
                    false,
                    false,
                    &[],
                )? {
                    println!("Cancelled.");
                    return Ok(0);
                }
                let report = run_sync_with_progress(&engine, scope, ws, &sync_opts, true)?;
                print_sync_human(&report);
                if report.skipped_conflicts > 0 {
                    return Ok(2);
                }
            }
            Ok(0)
        }
        Commands::Sync {
            scope,
            global,
            dry_run,
            agents,
            all,
            adopt,
            force,
            trust_recipes,
            yes,
            json,
        } => {
            let engine = Engine::open(paths)?;
            let effective_scope = if all {
                Some(ScopeArg::All)
            } else if global {
                Some(ScopeArg::Global)
            } else {
                scope
            };
            let scopes = resolve_target_scopes(effective_scope, workspace_root.as_deref())?;
            let mut opts = SyncOptions {
                dry_run,
                adopt,
                force,
                force_fetch: false,
                update_filter: None,
                update_kind: None,
                ref_override: None,
                agent_filter: if agents.is_empty() {
                    None
                } else {
                    Some(agents)
                },
                conflict_resolutions: Default::default(),
                trust_recipes,
                approved_recipe_installs: Default::default(),
                approved_recipe_uninstalls: Default::default(),
            };

            let mut reports = Vec::new();
            let mut has_conflicts = false;
            let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            for sc in scopes {
                let ws = if sc == LedgerScope::Project {
                    workspace_root.as_deref()
                } else {
                    None
                };
                if !dry_run
                    && !confirm_new_recipe_installs(
                        &engine,
                        sc,
                        ws,
                        &mut opts,
                        interactive,
                        yes,
                        json,
                        &[],
                    )?
                {
                    println!("Cancelled.");
                    return Ok(0);
                }
                let report = run_sync_with_progress(&engine, sc, ws, &opts, !json)?;
                if report.skipped_conflicts > 0 {
                    has_conflicts = true;
                }
                reports.push(report);
            }

            if json {
                if reports.len() == 1 {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&reports[0])
                            .map_err(|e| SkmError::Other(e.into()))?
                    );
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&reports)
                            .map_err(|e| SkmError::Other(e.into()))?
                    );
                }
            } else {
                for r in &reports {
                    print_sync_human(r);
                }
            }

            Ok(if has_conflicts { 2 } else { 0 })
        }
        Commands::Update(args) => run_update_command(paths, workspace_root, args),
        Commands::Status {
            scope,
            global,
            all,
            json,
        } => {
            let engine = Engine::open(paths)?;
            let effective_scope = if global {
                Some(ScopeArg::Global)
            } else {
                scope
            };
            cmd_status(
                &engine,
                effective_scope,
                workspace_root.as_deref(),
                all,
                json,
            )
        }
        Commands::Agents {
            all,
            pin,
            ignore,
            reset,
            json,
        } => {
            let mut config = GlobalConfig::load(&paths)?;
            let mut config_changed = false;

            if let Some(id) = pin {
                validate_known_agent(&paths, &config, workspace_root.as_deref(), &id)?;
                config.agents.overrides.ignored.retain(|a| a != &id);
                if !config.agents.overrides.pinned.contains(&id) {
                    config.agents.overrides.pinned.push(id);
                }
                config_changed = true;
            }
            if let Some(id) = ignore {
                validate_known_agent(&paths, &config, workspace_root.as_deref(), &id)?;
                config.agents.overrides.pinned.retain(|a| a != &id);
                if !config.agents.overrides.ignored.contains(&id) {
                    config.agents.overrides.ignored.push(id);
                }
                config_changed = true;
            }
            if let Some(id) = reset {
                validate_known_agent(&paths, &config, workspace_root.as_deref(), &id)?;
                config.agents.overrides.pinned.retain(|a| a != &id);
                config.agents.overrides.ignored.retain(|a| a != &id);
                config_changed = true;
            }

            if config_changed {
                config.save(&paths)?;
            }

            let agents = probe_agents(&paths, &config, workspace_root.as_deref())?;
            let shown: Vec<&ResolvedAgent> = agents
                .iter()
                .filter(|a| {
                    all || matches!(
                        a.state,
                        AgentState::Active
                            | AgentState::Pinned
                            | AgentState::ConfigOnly
                            | AgentState::ProjectVisible
                    )
                })
                .collect();

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&shown).map_err(|e| SkmError::Other(e.into()))?
                );
            } else {
                let ansi = Ansi::stdout();
                if verbose {
                    println!(
                        "{:<14} {:<20} {:<32} {:<12} {:<30} PROBE",
                        "ID", "NAME", "STATUS", "SUBAGENTS", "SKILLS FOLDER"
                    );
                    for a in &shown {
                        println!(
                            "{:<14} {:<20} {:<32} {:<12} {:<30} {}",
                            a.id(),
                            a.descriptor.name,
                            a.state.plain_label(),
                            a.descriptor
                                .subagents
                                .as_ref()
                                .map(|s| s.format.as_str())
                                .unwrap_or("—"),
                            a.resolved_global_skills_dir.display(),
                            a.matched_probe.as_deref().unwrap_or("-")
                        );
                    }
                } else {
                    println!(
                        "{:<14} {:<20} {:<32} {:<12} SKILLS FOLDER",
                        "ID", "NAME", "STATUS", "SUBAGENTS"
                    );
                    for a in &shown {
                        println!(
                            "{:<14} {:<20} {:<32} {:<12} {}",
                            a.id(),
                            a.descriptor.name,
                            a.state.plain_label(),
                            a.descriptor
                                .subagents
                                .as_ref()
                                .map(|s| s.format.as_str())
                                .unwrap_or("—"),
                            a.resolved_global_skills_dir.display(),
                        );
                    }
                }
                let needs_checked = |a: &&ResolvedAgent| {
                    a.state == AgentState::NotFound
                        || a.matched_probe
                            .as_deref()
                            .is_some_and(|p| p.starts_with("binary:"))
                };
                let print_checked = |list: &[&ResolvedAgent]| {
                    if list.is_empty() {
                        return;
                    }
                    println!("Where skm looked:");
                    for a in list {
                        let reason = if a.state == AgentState::NotFound {
                            "Not installed"
                        } else {
                            "Found on PATH"
                        };
                        let locations = if a.checked_locations.is_empty() {
                            "no probe locations configured".to_string()
                        } else {
                            a.checked_locations.join("; ")
                        };
                        println!("  {} ({reason}): {locations}", a.id());
                    }
                };
                if shown.is_empty() {
                    println!(
                        "No agents detected. Run `skm agents --all` to see all supported agents."
                    );
                    let checked: Vec<&ResolvedAgent> =
                        agents.iter().filter(needs_checked).collect();
                    print_checked(&checked);
                } else {
                    let checked: Vec<&ResolvedAgent> =
                        shown.iter().copied().filter(needs_checked).collect();
                    print_checked(&checked);
                    println!(
                        "{}",
                        ansi.dim(
                            "Overrides: --pin <id> always syncs an agent · --ignore <id> excludes it · --reset <id> restores auto-detection."
                        )
                    );
                    if !verbose {
                        println!(
                            "{}",
                            ansi.dim("Tip: pass `--verbose` to inspect detection probes.")
                        );
                    }
                    if !all && agents.iter().any(|a| a.state == AgentState::NotFound) {
                        println!(
                            "{}",
                            ansi.dim(
                                "Tip: pass `--all` to include undetected agents and their checked locations."
                            )
                        );
                    }
                    if shown.iter().any(|a| a.id() == "cursor") {
                        println!(
                            "{}",
                            ansi.dim(
                                "Note: Cursor's CLI and Cloud Agents ignore ~/.cursor/agents; global-scope subagents are read by the Cursor editor only. Use project .cursor/agents for CLI/Cloud Agents."
                            )
                        );
                    }
                }
            }
            Ok(0)
        }
        Commands::Doctor { fix, json } => {
            let engine = Engine::open(paths)?;
            let report = engine.doctor(workspace_root.as_deref(), fix)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| SkmError::Other(e.into()))?
                );
            } else if report.diagnostics.is_empty() {
                println!("Doctor: no issues found.");
            } else {
                let ansi = Ansi::stdout();
                for d in &report.diagnostics {
                    let sev = match d.severity {
                        DiagnosticSeverity::Error => ansi.red("ERROR"),
                        DiagnosticSeverity::Warning => ansi.yellow("WARN "),
                        DiagnosticSeverity::Info => ansi.cyan("INFO "),
                    };
                    let tag = if d.fixed {
                        format!(" {}", ansi.green("[FIXED]"))
                    } else {
                        String::new()
                    };
                    println!("[{sev}] {}{tag}", ansi.bold(d.plain_title()));
                    println!("        {}", d.message);
                    if let Some(action) = d.next_action() {
                        println!("        Next: {action}");
                    }
                    let details = match &d.path {
                        Some(p) => format!("{} [{}]", p.display(), d.code),
                        None => format!("[{}]", d.code),
                    };
                    println!("        {}", ansi.dim(&format!("Details: {details}")));
                }
                if !fix && report.has_fixable_issues() {
                    println!(
                        "{}",
                        ansi.dim(
                            "Tip: run `skm doctor --fix` to repair safe issues automatically."
                        )
                    );
                }
            }
            Ok(if report.has_issues() { 2 } else { 0 })
        }
        Commands::Gc { dry_run, json } => {
            let engine = Engine::open(paths)?;
            let report = engine.gc(dry_run)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| SkmError::Other(e.into()))?
                );
            } else {
                let prefix = if dry_run {
                    "[dry-run] Would prune"
                } else {
                    "Pruned"
                };
                println!(
                    "{prefix} {} stale workspace entry(s) and {} unreferenced store blob(s).",
                    report.pruned_workspaces,
                    report.removed_blobs.len()
                );
            }
            Ok(0)
        }
        Commands::Mcp { action } => {
            let engine = Engine::open(paths)?;
            match action {
                McpCommands::List {
                    scope,
                    global,
                    json,
                } => {
                    let effective_scope = if global {
                        Some(ScopeArg::Global)
                    } else {
                        scope
                    };
                    let scopes = resolve_target_scopes(effective_scope, workspace_root.as_deref())?;
                    let mut reports = Vec::new();
                    for sc in scopes {
                        let ws = if sc == LedgerScope::Project {
                            workspace_root.as_deref()
                        } else {
                            None
                        };
                        reports.push(engine.status(sc, ws)?);
                    }
                    if json {
                        let rows: Vec<_> =
                            reports.iter().flat_map(|r| r.mcp_rows.clone()).collect();
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&rows)
                                .map_err(|e| SkmError::Other(e.into()))?
                        );
                    } else {
                        for report in &reports {
                            print_mcp_section(report, false);
                        }
                        if reports.iter().any(|r| r.scope == LedgerScope::Project)
                            && !reports.iter().any(|r| r.scope == LedgerScope::Global)
                            && global_has_mcp_entries(&engine)
                        {
                            let ansi = Ansi::stderr();
                            eprintln!(
                                "{}",
                                ansi.dim(
                                    "Global MCP servers (if synced) stay active in agents' own config; project entries shadow global ones on name collisions. Run `skm mcp list --scope all` to include global servers."
                                )
                            );
                        }
                    }
                    Ok(0)
                }
                McpCommands::Exec { id, global } => {
                    run_mcp_exec(&engine, &id, global, workspace_root.as_deref())
                }
                McpCommands::Add {
                    id,
                    transport,
                    mut command,
                    mut args,
                    mut url,
                    env,
                    env_file,
                    headers,
                    agents,
                    global,
                    local,
                    no_sync,
                    yes,
                    allow_missing_binary,
                    target,
                } => {
                    let interactive =
                        std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                    let Some((scope, ws)) = resolve_write_scope_guarded(
                        &engine,
                        global,
                        workspace_root.as_deref(),
                        &cwd,
                        interactive,
                        true,
                        false,
                    )?
                    else {
                        println!("Cancelled.");
                        return Ok(0);
                    };
                    let ws = ws.as_deref();
                    let env_map = parse_kv_pairs(&env, "--env")?;
                    let header_map = parse_kv_pairs(&headers, "--header")?;

                    if !target.is_empty() {
                        if target.len() == 1
                            && url.is_none()
                            && command.is_none()
                            && (target[0].starts_with("http://")
                                || target[0].starts_with("https://")
                                || target[0].contains("://"))
                        {
                            url = Some(target[0].clone());
                        } else if command.is_none() {
                            command = Some(target[0].clone());
                            args.extend(target.into_iter().skip(1));
                        } else {
                            args.extend(target);
                        }
                    }

                    let resolved_transport = match transport {
                        Some(t) => t.into(),
                        None if url.is_some() => McpTransport::Http,
                        None => McpTransport::Stdio,
                    };

                    let selection = if agents.is_empty() {
                        AgentSelection::All
                    } else {
                        AgentSelection::Only(agents)
                    };
                    let spec = McpServerSpec {
                        transport: Some(resolved_transport),
                        command,
                        args: if args.is_empty() { None } else { Some(args) },
                        url,
                        headers: if header_map.is_empty() {
                            None
                        } else {
                            Some(header_map)
                        },
                        env: if env_map.is_empty() {
                            None
                        } else {
                            Some(env_map)
                        },
                        env_file: env_file.map(|value| value.trim().to_string()),
                        agents: Some(selection.clone()),
                        enabled: None,
                        allow_missing_binary,
                    };
                    validate_mcp_spec(&id, &spec)?;
                    for agent_id in selection.referenced_agents() {
                        validate_known_agent(&engine.paths, &engine.config, ws, agent_id)?;
                    }
                    let cmd_raw = spec.command.as_deref().unwrap_or_default().trim();
                    let unresolved_cmd_ref = cmd_raw.contains("${");
                    if !unresolved_cmd_ref
                        && mcp_command_on_path_in(&spec, ws.or(Some(cwd.as_path()))) == Some(false)
                        && !allow_missing_binary
                    {
                        return Err(SkmError::InvalidArgument(format!(
                            "MCP server '{id}' command '{cmd_raw}' was not found on PATH; install it, or pass `--allow-missing-binary` if agents will run it in a different environment"
                        )));
                    }
                    let preview = format_mcp_add_preview(
                        &engine,
                        scope,
                        ws,
                        &id,
                        &spec,
                        &selection,
                        allow_missing_binary,
                    );
                    if !confirm_mcp_add(&preview, interactive, yes)? {
                        println!("Cancelled.");
                        return Ok(0);
                    }
                    engine.add_mcp(scope, ws, &id, &spec, local)?;
                    println!(
                        "Added MCP server '{id}' to {} (config written; run `skm mcp test {id}` to verify it starts/connects)",
                        scope_desc(scope, ws)
                    );
                    if !no_sync {
                        let mut sync_opts = SyncOptions::default();
                        if !confirm_new_recipe_installs(
                            &engine,
                            scope,
                            ws,
                            &mut sync_opts,
                            interactive,
                            yes,
                            false,
                            &[],
                        )? {
                            println!(
                                "Manifest updated, but sync was cancelled before running pending recipe installs. Run `skm sync --yes` when ready."
                            );
                            return Ok(0);
                        }
                        let report = engine.sync(scope, ws, &sync_opts)?;
                        print_sync_human(&report);
                        if report.skipped_conflicts > 0 {
                            return Ok(2);
                        }
                    }
                    Ok(0)
                }
                McpCommands::Test {
                    id,
                    scope,
                    global,
                    timeout,
                    refresh,
                    yes,
                    json,
                } => {
                    let effective_scope = if global {
                        Some(ScopeArg::Global)
                    } else {
                        scope
                    };
                    let scopes = resolve_target_scopes(effective_scope, workspace_root.as_deref())?;
                    let timeout = Duration::from_secs(timeout.max(1));
                    let mut targets: Vec<(LedgerScope, String, McpServerSpec)> = Vec::new();
                    let mut available: Vec<String> = Vec::new();
                    let mut per_scope_specs: Vec<(LedgerScope, BTreeMap<String, McpServerSpec>)> =
                        Vec::new();
                    for sc in &scopes {
                        let ws = if *sc == LedgerScope::Project {
                            workspace_root.as_deref()
                        } else {
                            None
                        };
                        let specs = engine.resolved_mcp_specs(*sc, ws)?;
                        for (mcp_id, spec) in &specs {
                            available.push(mcp_id.clone());
                            if let Some(wanted) = &id
                                && mcp_id != wanted
                            {
                                continue;
                            }
                            targets.push((*sc, mcp_id.clone(), spec.clone()));
                        }
                        per_scope_specs.push((*sc, specs));
                    }
                    if let Some(wanted) = &id
                        && targets.is_empty()
                    {
                        if scopes.contains(&LedgerScope::Project)
                            && !scopes.contains(&LedgerScope::Global)
                            && workspace_root.is_some()
                            && engine
                                .resolved_mcp_specs(LedgerScope::Global, None)
                                .is_ok_and(|global| global.contains_key(wanted.as_str()))
                        {
                            return Err(SkmError::UnknownMcp(format!(
                                "'{wanted}' (not configured in this project, but found in Global scope — run `skm mcp test -g {wanted}`)"
                            )));
                        }
                        available.sort();
                        available.dedup();
                        let disabled_hint =
                            disabled_mcp_hint(&engine, &scopes, workspace_root.as_deref(), wanted);
                        let available_hint = if available.is_empty() {
                            String::new()
                        } else {
                            format!(" (available: {})", available.join(", "))
                        };
                        return Err(SkmError::UnknownMcp(format!(
                            "'{wanted}'{available_hint}{disabled_hint}"
                        )));
                    }
                    let stdio_ids: Vec<&str> = targets
                        .iter()
                        .filter(|(_, _, spec)| {
                            spec.transport.unwrap_or(McpTransport::Stdio) == McpTransport::Stdio
                        })
                        .map(|(_, mcp_id, _)| mcp_id.as_str())
                        .collect();
                    if !stdio_ids.is_empty() && !yes {
                        let interactive =
                            std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                        if interactive {
                            eprintln!(
                                "Testing MCP server(s) will start these stdio commands: {}",
                                stdio_ids.join(", ")
                            );
                            eprint!("Run these MCP commands? [y/N]: ");
                            let _ = std::io::stderr().flush();
                            let mut line = String::new();
                            std::io::stdin().read_line(&mut line)?;
                            let answer = line.trim().to_ascii_lowercase();
                            if answer != "y" && answer != "yes" {
                                if json {
                                    eprintln!("Cancelled.");
                                } else {
                                    println!("Cancelled.");
                                }
                                return Ok(0);
                            }
                        } else {
                            return Err(SkmError::InvalidArgument(format!(
                                "refusing to execute MCP command(s) ({}) without confirmation; pass `--yes` to run `skm mcp test` non-interactively",
                                stdio_ids.join(", ")
                            )));
                        }
                    }
                    if refresh {
                        let mut cleared = 0usize;
                        for (sc, specs) in &per_scope_specs {
                            let ws = if *sc == LedgerScope::Project {
                                workspace_root.as_deref()
                            } else {
                                None
                            };
                            cleared +=
                                clear_stale_mcp_health_entries(&engine.paths, *sc, ws, specs)?;
                        }
                        if cleared > 0 && !json {
                            eprintln!("Cleared {cleared} stale cached MCP test result(s).");
                        }
                    }
                    if targets.is_empty() {
                        if json {
                            println!("[]");
                        } else {
                            println!("No MCP servers configured.");
                        }
                        return Ok(0);
                    }
                    let mut results: Vec<(LedgerScope, McpServerSpec, McpHealthReport)> = targets
                        .into_iter()
                        .map(|(sc, mcp_id, spec)| {
                            let base = if sc == LedgerScope::Project {
                                workspace_root.as_deref()
                            } else {
                                None
                            };
                            let report = skm_core::mcp_health::check_mcp_server_health_in_scope(
                                &mcp_id,
                                &spec,
                                timeout,
                                base,
                                sc,
                                &engine.paths.config_dir,
                            );
                            (sc, spec, report)
                        })
                        .collect();
                    for (sc, spec, report) in &results {
                        let base = if *sc == LedgerScope::Project {
                            workspace_root.as_deref()
                        } else {
                            None
                        };
                        record_mcp_health_result(&engine.paths, *sc, base, spec, report)?;
                    }
                    if json {
                        let items: Vec<serde_json::Value> = results
                            .iter()
                            .map(|(sc, _spec, report)| {
                                serde_json::json!({
                                    "scope": match sc {
                                        LedgerScope::Global => "global",
                                        LedgerScope::Project => "project",
                                    },
                                    "mcp_id": report.mcp_id,
                                    "transport": report.transport.as_str(),
                                    "status": report.status,
                                    "summary": report.summary,
                                })
                            })
                            .collect();
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&items)
                                .map_err(|e| SkmError::Other(e.into()))?
                        );
                    } else {
                        results.sort_by(|a, b| {
                            (a.0 == LedgerScope::Project, &a.2.mcp_id)
                                .cmp(&(b.0 == LedgerScope::Project, &b.2.mcp_id))
                        });
                        println!("{:<24} {:<8} {:<8} DETAIL", "MCP SERVER", "STATUS", "SCOPE");
                        for (sc, _spec, report) in &results {
                            let scope_name = match sc {
                                LedgerScope::Global => "global",
                                LedgerScope::Project => "project",
                            };
                            println!(
                                "{:<24} {:<8} {:<8} {}",
                                sanitize_terminal_multiline(&report.mcp_id).replace('\n', " "),
                                report.status.label(),
                                scope_name,
                                sanitize_terminal_multiline(&report.summary).replace('\n', " ")
                            );
                        }
                    }
                    Ok(if results.iter().any(|(_, _, r)| !r.is_healthy()) {
                        2
                    } else {
                        0
                    })
                }
                McpCommands::Remove {
                    id,
                    global,
                    local,
                    no_sync,
                } => {
                    let interactive =
                        std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                    let Some((scope, ws)) = resolve_write_scope_guarded(
                        &engine,
                        global,
                        workspace_root.as_deref(),
                        &cwd,
                        interactive,
                        false,
                        false,
                    )?
                    else {
                        println!("Cancelled.");
                        return Ok(0);
                    };
                    let ws = ws.as_deref();
                    if let Err(err) = engine.remove_mcp(scope, ws, &id, local) {
                        return Err(enrich_global_scope_miss(
                            &engine,
                            err,
                            ArtifactKind::Mcp,
                            &id,
                            scope,
                            ws.or(workspace_root.as_deref()),
                            "skm mcp remove",
                        ));
                    }
                    println!("Removed MCP server '{id}' from {}", scope_desc(scope, ws));
                    print_other_scope_shadow_note(
                        &engine,
                        ArtifactKind::Mcp,
                        &id,
                        scope,
                        ws.or(workspace_root.as_deref()),
                        "skm mcp remove",
                    );
                    if !no_sync {
                        let mut sync_opts = SyncOptions::default();
                        if !confirm_new_recipe_installs(
                            &engine,
                            scope,
                            ws,
                            &mut sync_opts,
                            interactive,
                            false,
                            false,
                            &[],
                        )? {
                            println!("Cancelled.");
                            return Ok(0);
                        }
                        let report = engine.sync(scope, ws, &sync_opts)?;
                        print_sync_human(&report);
                        if report.skipped_conflicts > 0 {
                            return Ok(2);
                        }
                    }
                    Ok(0)
                }
            }
        }
        Commands::Subagents { action } => {
            let engine = Engine::open(paths)?;
            match action {
                SubagentsCommands::List {
                    scope,
                    global,
                    project,
                    json,
                } => {
                    let effective_scope = if global {
                        Some(ScopeArg::Global)
                    } else if project {
                        Some(ScopeArg::Project)
                    } else {
                        scope
                    };
                    let scopes = resolve_target_scopes(effective_scope, workspace_root.as_deref())?;
                    let mut reports = Vec::new();
                    for sc in scopes {
                        let ws = if sc == LedgerScope::Project {
                            workspace_root.as_deref()
                        } else {
                            None
                        };
                        reports.push(engine.status(sc, ws)?);
                    }
                    if json {
                        let rows: Vec<_> =
                            reports.iter().flat_map(|r| r.subagents.clone()).collect();
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&rows)
                                .map_err(|e| SkmError::Other(e.into()))?
                        );
                    } else {
                        for report in &reports {
                            print_subagents_section(report, false);
                        }
                    }
                    Ok(0)
                }
                SubagentsCommands::Add {
                    source,
                    subagents,
                    subdirs,
                    all,
                    rename_as,
                    ref_name,
                    global,
                    local,
                    no_sync,
                    replace,
                    json,
                } => {
                    let interactive =
                        std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                    let Some((scope, ws)) = resolve_write_scope_guarded(
                        &engine,
                        global,
                        workspace_root.as_deref(),
                        &cwd,
                        interactive,
                        true,
                        false,
                    )?
                    else {
                        println!("Cancelled.");
                        return Ok(0);
                    };
                    let ws = ws.as_deref();
                    let scope_label = scope_desc(scope, ws);
                    let base_dir = match scope {
                        LedgerScope::Project => {
                            ws.map(Path::to_path_buf).unwrap_or_else(|| cwd.clone())
                        }
                        LedgerScope::Global => engine.paths.config_dir.clone(),
                    };
                    let mut filters = subagents;
                    let mut progress = ProgressLine::stderr(!json);
                    progress.update(&format!("Resolving {}...", shorten_source(&source)));
                    let manager = RegistryManager::new(engine.paths.clone(), &engine.config);
                    let has_enabled_registry = manager
                        .registries
                        .sources
                        .iter()
                        .any(|registry_source| manager.source_enabled(registry_source));
                    let trimmed_source = source.trim();
                    let looks_explicit_registry = trimmed_source.starts_with("registry:");
                    let expanded_source = skm_core::config::expand_path(trimmed_source);
                    let local_candidate = if expanded_source.is_absolute() {
                        expanded_source
                    } else {
                        base_dir.join(expanded_source)
                    };
                    let source_is_existing_local = local_candidate.exists();
                    let registry_outcome = if !source_is_existing_local
                        && (looks_explicit_registry || has_enabled_registry)
                    {
                        manager
                            .resolve_source_detailed_for(
                                &source,
                                Some(skm_core::registry::RegistryEntryKind::Subagent),
                            )
                            .await?
                    } else {
                        None
                    };
                    let registry_plan = match registry_outcome {
                        Some(RegistryResolveOutcome::Ambiguous { query, matches }) => {
                            progress.clear();
                            let mut msg = format!(
                                "Multiple registry entries match '{query}':\n{}\nRe-run with a specific ID, e.g.:",
                                format_search_table(&matches, detect_terminal_width())
                            );
                            if let Some(first) = matches
                                .iter()
                                .find(|hit| {
                                    hit.entry.kind
                                        == skm_core::registry::RegistryEntryKind::Subagent
                                })
                                .or_else(|| matches.first())
                            {
                                let verb = match first.entry.kind {
                                    skm_core::registry::RegistryEntryKind::Skill => "skm add",
                                    skm_core::registry::RegistryEntryKind::Subagent => {
                                        "skm subagents add"
                                    }
                                };
                                msg.push_str(&format!(
                                    "\n  {verb} registry:{}/{}",
                                    first.provider_id, first.entry.id
                                ));
                            }
                            return Err(SkmError::SelectionRequired(msg));
                        }
                        Some(RegistryResolveOutcome::Single(mut resolved)) => {
                            if let Some(requested) = filters.first()
                                && !requested.eq_ignore_ascii_case(&resolved.entry.id)
                                && !resolved
                                    .entry
                                    .id
                                    .rsplit('/')
                                    .next()
                                    .is_some_and(|leaf| requested.eq_ignore_ascii_case(leaf))
                            {
                                progress.clear();
                                return Err(SkmError::UnknownSkill(requested.to_string()));
                            }
                            if let Some(override_ref) = &ref_name {
                                resolved.entry.default_ref = Some(override_ref.clone());
                            }
                            progress.update(&format!(
                                "Fetching {}...",
                                shorten_source(&resolved.entry.source)
                            ));
                            Some(engine.plan_add_registry_subagent(
                                scope,
                                ws,
                                &resolved.provider_id,
                                &resolved.entry,
                                local,
                                rename_as.as_deref(),
                            )?)
                        }
                        None => None,
                    };
                    let plan = if let Some(plan) = registry_plan {
                        plan
                    } else {
                        if filters.is_empty() && !all && interactive {
                            let candidates = engine.discover_subagent_source(
                                &base_dir,
                                &source,
                                ref_name.as_deref(),
                                &subdirs,
                            )?;
                            if candidates.is_empty() {
                                progress.clear();
                                return Err(SkmError::InvalidArgument(format!(
                                    "no subagent files found in {source}"
                                )));
                            }
                            if candidates.len() > 1 {
                                progress.clear();
                                match prompt_select_subagents(&source, &candidates)? {
                                    Some(selected) => {
                                        filters = selected.into_iter().map(|c| c.id).collect();
                                    }
                                    None => {
                                        println!("Cancelled.");
                                        return Ok(0);
                                    }
                                }
                                progress
                                    .update(&format!("Resolving {}...", shorten_source(&source)));
                            }
                        }
                        let opts = AddSubagentOptions {
                            source: &source,
                            subagent_filters: &filters,
                            subdirs: &subdirs,
                            all,
                            rename_as: rename_as.as_deref(),
                            ref_name: ref_name.as_deref(),
                            local_override_file: local,
                            replace,
                        };
                        engine.plan_add_subagents(scope, ws, &opts)?
                    };
                    progress.clear();
                    let skipped_json: Vec<serde_json::Value> = plan
                        .skipped()
                        .iter()
                        .map(|skipped| {
                            serde_json::json!({
                                "path": skipped.rel_path,
                                "reason": skipped.reason,
                            })
                        })
                        .collect();
                    let added = match run_with_replace_confirm(interactive, replace, |allow_rep| {
                        engine.apply_subagent_add_plan(&plan, allow_rep)
                    })? {
                        Some(added) => added,
                        None => {
                            println!("Cancelled.");
                            return Ok(0);
                        }
                    };
                    if !json {
                        let ansi = Ansi::stdout();
                        println!(
                            "{} {} subagent(s) to {scope_label}: {}",
                            ansi.green("Added"),
                            added.len(),
                            added.join(", ")
                        );
                        if verbose {
                            for skipped in plan.skipped() {
                                println!(
                                    "{} {} ({})",
                                    ansi.dim("skipped"),
                                    skipped.rel_path,
                                    skipped.reason
                                );
                            }
                        }
                        print_add_subagent_target_agents(&engine, ws);
                    }
                    let mut skipped_conflicts = 0usize;
                    let mut sync_report = None;
                    if !no_sync {
                        let mut sync_opts = SyncOptions::default();
                        if !confirm_new_recipe_installs(
                            &engine,
                            scope,
                            ws,
                            &mut sync_opts,
                            interactive,
                            false,
                            false,
                            &[],
                        )? {
                            println!(
                                "Manifest updated, but sync was cancelled before running pending recipe installs. Run `skm sync --yes` when ready."
                            );
                            return Ok(0);
                        }
                        let report = run_sync_with_progress(&engine, scope, ws, &sync_opts, !json)?;
                        skipped_conflicts = report.skipped_conflicts;
                        if !json {
                            print_sync_human(&report);
                        }
                        sync_report = Some(report);
                    }
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "scope": match scope {
                                    LedgerScope::Global => "global",
                                    LedgerScope::Project => "project",
                                },
                                "manifest": plan.target_manifest(),
                                "added": added,
                                "skipped": skipped_json,
                                "sync": sync_report,
                            }))
                            .map_err(|e| SkmError::Other(e.into()))?
                        );
                    }
                    Ok(if skipped_conflicts > 0 { 2 } else { 0 })
                }
                SubagentsCommands::Remove {
                    id,
                    global,
                    local,
                    force,
                } => {
                    let interactive =
                        std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                    let Some((scope, ws)) = resolve_write_scope_guarded(
                        &engine,
                        global,
                        workspace_root.as_deref(),
                        &cwd,
                        interactive,
                        false,
                        false,
                    )?
                    else {
                        println!("Cancelled.");
                        return Ok(0);
                    };
                    let ws = ws.as_deref();
                    let unlinked = match engine
                        .remove_subagent_with_force(scope, ws, &id, local, false, force)
                    {
                        Ok(count) => count,
                        Err(err) => {
                            return Err(enrich_global_scope_miss(
                                &engine,
                                err,
                                ArtifactKind::Subagent,
                                &id,
                                scope,
                                ws.or(workspace_root.as_deref()),
                                "skm subagents remove",
                            ));
                        }
                    };
                    println!(
                        "Removed subagent '{id}' from {} ({unlinked} target(s) unlinked)",
                        scope_desc(scope, ws)
                    );
                    print_other_scope_shadow_note(
                        &engine,
                        ArtifactKind::Subagent,
                        &id,
                        scope,
                        ws.or(workspace_root.as_deref()),
                        "skm subagents remove",
                    );
                    Ok(0)
                }
            }
        }
        Commands::New {
            name,
            global,
            no_sync,
        } => run_new_command(&paths, workspace_root.as_deref(), &name, global, no_sync),
        Commands::Registry { action } => run_registry_command(&paths, action),
        Commands::Preset { action } => {
            run_preset_command(&paths, workspace_root.as_deref(), action)
        }
        Commands::Pin { id, global } => {
            run_set_skill_pinned(&paths, workspace_root.as_deref(), &id, global, true)
        }
        Commands::Unpin { id, global } => {
            run_set_skill_pinned(&paths, workspace_root.as_deref(), &id, global, false)
        }
        Commands::Hooks { action } => {
            let engine = Engine::open(paths)?;
            match action {
                HookCommands::List {
                    scope,
                    global,
                    json,
                } => {
                    let effective_scope = if global {
                        Some(ScopeArg::Global)
                    } else {
                        scope
                    };
                    let scopes = resolve_target_scopes(effective_scope, workspace_root.as_deref())?;
                    let mut reports = Vec::new();
                    for sc in scopes {
                        let ws = if sc == LedgerScope::Project {
                            workspace_root.as_deref()
                        } else {
                            None
                        };
                        reports.push(engine.status(sc, ws)?);
                    }
                    if json {
                        let rows: Vec<_> =
                            reports.iter().flat_map(|r| r.hook_rows.clone()).collect();
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&rows)
                                .map_err(|e| SkmError::Other(e.into()))?
                        );
                    } else {
                        for report in &reports {
                            print_hooks_section(report, false);
                        }
                        if reports.iter().any(|r| r.scope == LedgerScope::Project)
                            && !reports.iter().any(|r| r.scope == LedgerScope::Global)
                            && global_has_hook_entries(&engine)
                        {
                            let ansi = Ansi::stderr();
                            eprintln!(
                                "{}",
                                ansi.dim(
                                    "Global hooks (if synced) stay active in agents' own config; project entries shadow global ones on ID collisions. Run `skm hooks list --scope all` to include global hooks."
                                )
                            );
                        }
                    }
                    Ok(0)
                }
                HookCommands::Recipes { project, json } => {
                    cmd_recipe_available(&engine, workspace_root.as_deref(), project, json)
                }
                HookCommands::Enable {
                    recipe,
                    id,
                    global,
                    local,
                    no_sync,
                    yes,
                } => {
                    let interactive =
                        std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                    let Some((scope, ws)) = resolve_write_scope_guarded(
                        &engine,
                        global,
                        workspace_root.as_deref(),
                        &cwd,
                        interactive,
                        true,
                        yes,
                    )?
                    else {
                        println!("Cancelled.");
                        return Ok(0);
                    };
                    let ws = ws.as_deref();
                    let hook_id = id.unwrap_or_else(|| recipe.clone());
                    if !no_sync {
                        let preview = engine.preview_recipe_action(
                            scope,
                            ws,
                            &recipe,
                            RecipeAction::Install,
                        )?;
                        if !confirm_recipe_action(&preview, interactive, yes)? {
                            println!("Cancelled enabling hook recipe '{hook_id}'.");
                            return Ok(0);
                        }
                    }
                    let spec = HookSpec {
                        kind: Some(HookKind::Recipe),
                        recipe: Some(recipe.clone()),
                        agents: Some(AgentSelection::All),
                        ..Default::default()
                    };
                    engine.add_hook(scope, ws, &hook_id, &spec, local)?;
                    println!(
                        "Enabled hook recipe '{hook_id}' in {}",
                        scope_desc(scope, ws)
                    );
                    eprintln!(
                        "Note: wrote legacy [hooks.{hook_id}] kind = \"recipe\"; prefer `skm recipes enable {recipe}` to write a first-class [recipes.<id>] entry."
                    );
                    if !no_sync {
                        let mut sync_opts = SyncOptions::default();
                        let preapproved = [(hook_id.clone(), recipe.clone())];
                        if !confirm_new_recipe_installs(
                            &engine,
                            scope,
                            ws,
                            &mut sync_opts,
                            interactive,
                            yes,
                            false,
                            &preapproved,
                        )? {
                            println!("Cancelled.");
                            return Ok(0);
                        }
                        let report = engine.sync(scope, ws, &sync_opts)?;
                        print_sync_human(&report);
                        if report.skipped_conflicts > 0 {
                            return Ok(2);
                        }
                    }
                    Ok(0)
                }
                HookCommands::Add {
                    id,
                    event,
                    command,
                    matcher,
                    timeout_secs,
                    agents,
                    global,
                    local,
                    no_sync,
                    exec,
                } => {
                    let resolved_command = match (command, exec.is_empty()) {
                        (Some(cmd), _) => cmd,
                        (None, false) => exec.join(" "),
                        (None, true) => {
                            return Err(SkmError::InvalidArgument(
                                "missing hook command: pass `--command <cmd>` or `-- <cmd...>`"
                                    .into(),
                            ));
                        }
                    };
                    let interactive =
                        std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                    let Some((scope, ws)) = resolve_write_scope_guarded(
                        &engine,
                        global,
                        workspace_root.as_deref(),
                        &cwd,
                        interactive,
                        true,
                        false,
                    )?
                    else {
                        println!("Cancelled.");
                        return Ok(0);
                    };
                    let ws = ws.as_deref();
                    let selection = if agents.is_empty() {
                        AgentSelection::All
                    } else {
                        AgentSelection::Only(agents)
                    };
                    let spec = HookSpec {
                        kind: Some(HookKind::Command),
                        event: Some(event.into()),
                        matcher,
                        command: Some(resolved_command),
                        timeout_secs,
                        agents: Some(selection),
                        ..Default::default()
                    };
                    engine.add_hook(scope, ws, &id, &spec, local)?;
                    println!("Added native hook '{id}' to {}", scope_desc(scope, ws));
                    if !no_sync {
                        let mut sync_opts = SyncOptions::default();
                        if !confirm_new_recipe_installs(
                            &engine,
                            scope,
                            ws,
                            &mut sync_opts,
                            interactive,
                            false,
                            false,
                            &[],
                        )? {
                            println!(
                                "Manifest updated, but sync was cancelled before running pending recipe installs. Run `skm sync --yes` when ready."
                            );
                            return Ok(0);
                        }
                        let report = engine.sync(scope, ws, &sync_opts)?;
                        print_sync_human(&report);
                        if report.skipped_conflicts > 0 {
                            return Ok(2);
                        }
                    }
                    Ok(0)
                }
                HookCommands::Remove {
                    id,
                    global,
                    local,
                    no_sync,
                    yes,
                } => {
                    let interactive =
                        std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                    let Some((scope, ws)) = resolve_write_scope_guarded(
                        &engine,
                        global,
                        workspace_root.as_deref(),
                        &cwd,
                        interactive,
                        false,
                        false,
                    )?
                    else {
                        println!("Cancelled.");
                        return Ok(0);
                    };
                    let ws = ws.as_deref();
                    let mut confirmed_uninstalls = Vec::new();
                    if !no_sync
                        && let Some(preview) = engine.preview_hook_recipe_removal(scope, ws, &id)?
                    {
                        if !confirm_recipe_action(&preview, interactive, yes)? {
                            println!("Cancelled removing hook recipe '{id}'.");
                            return Ok(0);
                        }
                        if yes || (interactive && !preview.steps.is_empty()) {
                            for step in &preview.steps {
                                if !step.command.is_empty() {
                                    confirmed_uninstalls.push((
                                        id.clone(),
                                        preview.recipe_id.clone(),
                                        step.command.clone(),
                                    ));
                                }
                            }
                        }
                    }
                    if let Err(err) = engine.remove_hook(scope, ws, &id, local) {
                        return Err(enrich_global_scope_miss(
                            &engine,
                            err,
                            ArtifactKind::Hook,
                            &id,
                            scope,
                            ws.or(workspace_root.as_deref()),
                            "skm hooks remove",
                        ));
                    }
                    println!("Removed hook '{id}' from {}", scope_desc(scope, ws));
                    print_other_scope_shadow_note(
                        &engine,
                        ArtifactKind::Hook,
                        &id,
                        scope,
                        ws.or(workspace_root.as_deref()),
                        "skm hooks remove",
                    );
                    if !no_sync {
                        let mut sync_opts = SyncOptions::default();
                        sync_opts
                            .approved_recipe_uninstalls
                            .extend(confirmed_uninstalls);
                        if !confirm_new_recipe_installs(
                            &engine,
                            scope,
                            ws,
                            &mut sync_opts,
                            interactive,
                            yes,
                            false,
                            &[],
                        )? {
                            println!("Cancelled.");
                            return Ok(0);
                        }
                        let report = engine.sync(scope, ws, &sync_opts)?;
                        print_sync_human(&report);
                        if report.skipped_conflicts > 0 {
                            return Ok(2);
                        }
                    }
                    Ok(0)
                }
            }
        }
        Commands::Recipes { action } => {
            let engine = Engine::open(paths)?;
            match action {
                RecipeCommands::List {
                    scope,
                    global,
                    json,
                } => {
                    let effective_scope = if global {
                        Some(ScopeArg::Global)
                    } else {
                        scope
                    };
                    let scopes = resolve_target_scopes(effective_scope, workspace_root.as_deref())?;
                    let mut reports = Vec::new();
                    for sc in scopes {
                        let ws = if sc == LedgerScope::Project {
                            workspace_root.as_deref()
                        } else {
                            None
                        };
                        reports.push(engine.status(sc, ws)?);
                    }
                    let rows: Vec<_> = reports
                        .iter()
                        .flat_map(|r| {
                            r.recipe_rows
                                .iter()
                                .chain(
                                    r.hook_rows
                                        .iter()
                                        .filter(|row| row.kind == HookKind::Recipe),
                                )
                                .cloned()
                        })
                        .collect();
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&rows)
                                .map_err(|e| SkmError::Other(e.into()))?
                        );
                    } else {
                        for report in &reports {
                            let report_rows: Vec<_> = report
                                .recipe_rows
                                .iter()
                                .chain(
                                    report
                                        .hook_rows
                                        .iter()
                                        .filter(|row| row.kind == HookKind::Recipe),
                                )
                                .cloned()
                                .collect();
                            print_recipe_rows_section(&report_rows, &report.agents, false);
                        }
                    }
                    Ok(0)
                }
                RecipeCommands::Available { project, json } => {
                    cmd_recipe_available(&engine, workspace_root.as_deref(), project, json)
                }
                RecipeCommands::Enable {
                    recipe,
                    id,
                    global,
                    local,
                    no_sync,
                    yes,
                } => {
                    let interactive =
                        std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                    let Some((scope, ws)) = resolve_write_scope_guarded(
                        &engine,
                        global,
                        workspace_root.as_deref(),
                        &cwd,
                        interactive,
                        true,
                        yes,
                    )?
                    else {
                        println!("Cancelled.");
                        return Ok(0);
                    };
                    let ws = ws.as_deref();
                    let recipe_id = id.unwrap_or_else(|| recipe.clone());
                    if !no_sync {
                        let preview = engine.preview_recipe_action(
                            scope,
                            ws,
                            &recipe,
                            RecipeAction::Install,
                        )?;
                        if !confirm_recipe_action(&preview, interactive, yes)? {
                            println!("Cancelled enabling recipe '{recipe_id}'.");
                            return Ok(0);
                        }
                    }
                    let spec = RecipeSpec {
                        recipe: Some(recipe.clone()),
                        ..Default::default()
                    };
                    let migrated_paths = engine.add_recipe(scope, ws, &recipe_id, &spec, local)?;
                    for path in &migrated_paths {
                        println!(
                            "Migrated legacy [hooks.{recipe_id}] -> [recipes.{recipe_id}] in {}",
                            path.display()
                        );
                    }
                    println!("Enabled recipe '{recipe_id}' in {}", scope_desc(scope, ws));
                    let (base_path, local_path, _) = engine.manifest_paths(scope, ws)?;
                    let entry_enabled = |path: &Path| -> Option<bool> {
                        Manifest::load(path).ok().and_then(|manifest| {
                            manifest
                                .recipes
                                .get(&recipe_id)
                                .and_then(|entry| entry.enabled)
                                .or_else(|| {
                                    manifest
                                        .hooks
                                        .get(&recipe_id)
                                        .and_then(|entry| entry.enabled)
                                })
                        })
                    };
                    let local_enabled = entry_enabled(&local_path);
                    let base_enabled = entry_enabled(&base_path);
                    if !local_enabled.or(base_enabled).unwrap_or(true) {
                        let disabled_path = if local_enabled == Some(false) {
                            &local_path
                        } else {
                            &base_path
                        };
                        eprintln!(
                            "Warning: recipe '{recipe_id}' is still disabled in {}",
                            disabled_path.display()
                        );
                    }
                    if !no_sync {
                        let mut sync_opts = SyncOptions::default();
                        let preapproved = [(recipe_id.clone(), recipe.clone())];
                        if !confirm_new_recipe_installs(
                            &engine,
                            scope,
                            ws,
                            &mut sync_opts,
                            interactive,
                            yes,
                            false,
                            &preapproved,
                        )? {
                            println!("Cancelled.");
                            return Ok(0);
                        }
                        let report = engine.sync(scope, ws, &sync_opts)?;
                        print_sync_human(&report);
                        if report.skipped_conflicts > 0 {
                            return Ok(2);
                        }
                    }
                    Ok(0)
                }
                RecipeCommands::Remove {
                    id,
                    global,
                    local,
                    no_sync,
                    yes,
                } => {
                    let interactive =
                        std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                    let Some((scope, ws)) = resolve_write_scope_guarded(
                        &engine,
                        global,
                        workspace_root.as_deref(),
                        &cwd,
                        interactive,
                        false,
                        false,
                    )?
                    else {
                        println!("Cancelled.");
                        return Ok(0);
                    };
                    let ws = ws.as_deref();
                    let mut confirmed_uninstalls = Vec::new();
                    if !no_sync
                        && let Some(preview) = engine.preview_recipe_removal(scope, ws, &id)?
                    {
                        if !confirm_recipe_action(&preview, interactive, yes)? {
                            println!("Cancelled removing recipe '{id}'.");
                            return Ok(0);
                        }
                        if yes || (interactive && !preview.steps.is_empty()) {
                            for step in &preview.steps {
                                if !step.command.is_empty() {
                                    confirmed_uninstalls.push((
                                        id.clone(),
                                        preview.recipe_id.clone(),
                                        step.command.clone(),
                                    ));
                                }
                            }
                        }
                    }
                    if let Err(err) = engine.remove_recipe(scope, ws, &id, local) {
                        return Err(enrich_global_scope_miss(
                            &engine,
                            err,
                            ArtifactKind::Recipe,
                            &id,
                            scope,
                            ws.or(workspace_root.as_deref()),
                            "skm recipes remove",
                        ));
                    }
                    println!("Removed recipe '{id}' from {}", scope_desc(scope, ws));
                    print_other_scope_shadow_note(
                        &engine,
                        ArtifactKind::Recipe,
                        &id,
                        scope,
                        ws.or(workspace_root.as_deref()),
                        "skm recipes remove",
                    );
                    if !no_sync {
                        let mut sync_opts = SyncOptions::default();
                        sync_opts
                            .approved_recipe_uninstalls
                            .extend(confirmed_uninstalls);
                        if !confirm_new_recipe_installs(
                            &engine,
                            scope,
                            ws,
                            &mut sync_opts,
                            interactive,
                            yes,
                            false,
                            &[],
                        )? {
                            println!("Cancelled.");
                            return Ok(0);
                        }
                        let report = engine.sync(scope, ws, &sync_opts)?;
                        print_sync_human(&report);
                        if report.skipped_conflicts > 0 {
                            return Ok(2);
                        }
                    }
                    Ok(0)
                }
            }
        }
    }
}

fn cmd_status(
    engine: &Engine,
    scope: Option<ScopeArg>,
    workspace_root: Option<&Path>,
    show_all_agents: bool,
    json: bool,
) -> Result<i32> {
    let implicit_global_fallback = scope.is_none() && workspace_root.is_none();
    let scopes = resolve_target_scopes(scope, workspace_root)?;
    let mut reports = Vec::new();
    for sc in scopes {
        let ws = if sc == LedgerScope::Project {
            workspace_root
        } else {
            None
        };
        reports.push(engine.status(sc, ws)?);
    }

    if json {
        if reports.len() == 1 {
            println!(
                "{}",
                serde_json::to_string_pretty(&reports[0]).map_err(|e| SkmError::Other(e.into()))?
            );
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(&reports).map_err(|e| SkmError::Other(e.into()))?
            );
        }
        return Ok(0);
    }

    let ansi = Ansi::stdout();
    let project_only = reports.iter().any(|r| r.scope == LedgerScope::Project)
        && !reports.iter().any(|r| r.scope == LedgerScope::Global);
    for report in &reports {
        let scope_label = match report.scope {
            LedgerScope::Global => "Global".to_string(),
            LedgerScope::Project => format!(
                "Project ({})",
                report
                    .workspace_root
                    .as_deref()
                    .unwrap_or(Path::new("."))
                    .display()
            ),
        };
        println!("{}", ansi.bold(&format!("== Scope: {scope_label} ==")));
        if report.scope == LedgerScope::Global && implicit_global_fallback {
            println!(
                "{}",
                ansi.dim(
                    "No project here; showing your global skills (apply to all projects). Run `skm init` to manage skills for this folder."
                )
            );
        }
        let project_only_agents: Vec<_> = report
            .agents
            .iter()
            .filter(|a| a.state == AgentState::ProjectVisible)
            .collect();
        let visible_agents: Vec<_> = report
            .agents
            .iter()
            .filter(|a| {
                if show_all_agents {
                    a.state.visible_in_matrix()
                } else {
                    a.state.included_in_sync()
                }
            })
            .collect();

        if report.rows.is_empty()
            && report.subagents.is_empty()
            && report.mcp_rows.is_empty()
            && report.hook_rows.is_empty()
            && report.recipe_rows.is_empty()
        {
            println!("  (no skills, subagents, MCP servers, or hooks configured)");
            if visible_agents.is_empty() {
                println!(
                    "  {}",
                    ansi.yellow("No supported agents detected yet (run `skm agents --all` to view or pin agents).")
                );
            }
            println!(
                "  {}\n",
                ansi.dim("Tip: run `skm add <owner/repo>` or `skm` to open the dashboard.")
            );
            continue;
        }

        if visible_agents.is_empty() {
            if !report.rows.is_empty() {
                println!(
                    "  Skills configured: {}",
                    report
                        .rows
                        .iter()
                        .map(|r| r.skill_id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            if !report.subagents.is_empty() {
                println!(
                    "  Subagents configured: {}",
                    report
                        .subagents
                        .iter()
                        .map(|r| r.subagent_id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            if !report.mcp_rows.is_empty() {
                println!(
                    "  MCP servers configured: {}",
                    report
                        .mcp_rows
                        .iter()
                        .map(|r| r.mcp_id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            if !report.hook_rows.is_empty() {
                println!(
                    "  Hooks configured: {}",
                    report
                        .hook_rows
                        .iter()
                        .map(|r| r.hook_id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            if !report.recipe_rows.is_empty() {
                println!(
                    "  Recipes configured: {}",
                    report
                        .recipe_rows
                        .iter()
                        .map(|r| r.hook_id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            let supported: Vec<String> = report
                .agents
                .iter()
                .map(|a| format!("{} ({})", a.descriptor.name, a.id()))
                .collect();
            println!(
                "  {}",
                ansi.yellow("Warning: no supported agents detected — configured items are saved in the manifest but not deployed.")
            );
            if !project_only_agents.is_empty() {
                let names: Vec<_> = project_only_agents.iter().map(|a| a.id()).collect();
                println!(
                    "  {}",
                    ansi.dim(&format!(
                        "Project folders found for undetected agent(s): {} (run `skm status --all` to inspect).",
                        names.join(", ")
                    ))
                );
            }
            if !supported.is_empty() {
                println!("  Supported agents: {}", supported.join(", "));
            }
            println!(
                "  {}",
                ansi.dim("Install a supported agent, or pin one with `skm agents --pin <id>` (run `skm agents --all` to inspect).")
            );
            print_status_summary(report, &ansi);
            println!();
            continue;
        }

        if !report.rows.is_empty() {
            print!("{:<28}", "SKILL");
            for a in &visible_agents {
                print!(" {:<10}", a.id());
            }
            println!(" SOURCE");

            let mut any_copied = false;
            let mut no_symlink_copy_agents: Vec<&str> = Vec::new();
            for row in &report.rows {
                print!("{:<28}", row.skill_id);
                for a in &visible_agents {
                    let cell = row.cells.get(a.id()).copied().unwrap_or(CellStatus::Off);
                    if cell == CellStatus::Copied {
                        any_copied = true;
                        if !a.descriptor.skills.supports_symlinks
                            && !no_symlink_copy_agents.contains(&a.id())
                        {
                            no_symlink_copy_agents.push(a.id());
                        }
                    }
                    let (raw, painted) = match cell {
                        CellStatus::Linked => ("● linked", ansi.green("● linked")),
                        CellStatus::Copied => ("◐ copy", ansi.cyan("◐ copy")),
                        CellStatus::InheritedShared => ("⫘ shared", ansi.yellow("⫘ shared")),
                        CellStatus::Conflict => ("⚠ conflict", ansi.red("⚠ conflict")),
                        CellStatus::Missing => ("◇ pending", ansi.yellow("◇ pending")),
                        CellStatus::Off => ("○ off", ansi.dim("○ off")),
                    };
                    let pad = 10usize.saturating_sub(raw.chars().count());
                    print!(" {painted}{}", " ".repeat(pad));
                }
                let src_label = format_status_provenance(row);
                println!(" {}", ansi.dim(&src_label));
            }
            println!(
                "{}",
                ansi.dim(
                    "Legend: ● linked (live link — symlink or junction) · ◐ copy (managed copy) · ⫘ shared (via .agents/skills) · ◇ pending · ⚠ conflict · ○ off"
                )
            );
            println!(
                "{}",
                ansi.dim(
                    "Tip: run `skm show <id>` for full provenance, files, and SKILL.md contents."
                )
            );
            if any_copied {
                if !no_symlink_copy_agents.is_empty() {
                    let (verb, neg) = if no_symlink_copy_agents.len() == 1 {
                        ("uses", "doesn't")
                    } else {
                        ("use", "don't")
                    };
                    println!(
                        "{}",
                        ansi.dim(&format!(
                            "Note: {} {verb} managed copies ({neg} support symlinks). Copies don't auto-update on source edits — run `skm sync` to refresh.",
                            no_symlink_copy_agents.join(", ")
                        ))
                    );
                } else {
                    println!(
                        "{}",
                        ansi.dim(
                            "Note: ◐ copy targets are managed copies and don't auto-update on source edits — run `skm sync` to refresh."
                        )
                    );
                }
            }
        }
        if !report.subagents.is_empty() {
            print_subagents_section(report, show_all_agents);
        }
        if !report.mcp_rows.is_empty() {
            print_mcp_section(report, show_all_agents);
        }
        if !report.hook_rows.is_empty() {
            print_hooks_section(report, show_all_agents);
        }
        if !report.recipe_rows.is_empty() {
            print_recipe_rows_section(&report.recipe_rows, &report.agents, show_all_agents);
        }
        if !show_all_agents && !project_only_agents.is_empty() {
            let desc: Vec<String> = project_only_agents
                .iter()
                .map(|a| {
                    if let Some(shared) = &a.descriptor.skills.shared_project_dir {
                        format!("{} (reads {shared})", a.id())
                    } else {
                        format!("{} (project folder)", a.id())
                    }
                })
                .collect();
            println!(
                "{}",
                ansi.dim(&format!(
                    "Note: hidden undetected agent(s): {}. Run `skm status --all` to show them.",
                    desc.join(", ")
                ))
            );
        } else if show_all_agents && !project_only_agents.is_empty() {
            for a in &project_only_agents {
                let via = a
                    .descriptor
                    .skills
                    .shared_project_dir
                    .as_deref()
                    .map(|s| format!("would inherit via {s}"))
                    .unwrap_or_else(|| "detected only via project folder".to_string());
                println!(
                    "{}",
                    ansi.dim(&format!(
                        "Note: {}: not installed ({via}; `skm sync` won't manage it unless pinned).",
                        a.id()
                    ))
                );
            }
        }
        print_status_summary(report, &ansi);
        if !visible_agents.iter().any(|a| a.state.included_in_sync()) {
            println!(
                "{}",
                ansi.yellow("Note: the agents shown are only visible in this project (not installed or pinned), so `skm sync` will not deploy to them. Pin one with `skm agents --pin <id>`.")
            );
        }
        println!();
    }
    if project_only && global_has_entries(engine) {
        eprintln!(
            "{}",
            Ansi::stderr().dim(
                "Note: project and global scopes are independent manifests. Global skills, subagents, MCP servers, and hooks (if synced) stay active in agents' own config; project entries shadow global ones on ID collisions. Run `skm status --scope all` to include global entries."
            )
        );
    }
    Ok(0)
}

fn global_has_entries(engine: &Engine) -> bool {
    engine
        .resolved_manifest_cached(LedgerScope::Global, None)
        .is_ok_and(|m| {
            !m.skills.is_empty()
                || !m.subagents.is_empty()
                || !m.mcp.is_empty()
                || !m.hooks.is_empty()
                || !m.recipes.is_empty()
        })
}

fn global_has_mcp_entries(engine: &Engine) -> bool {
    engine
        .resolved_manifest_cached(LedgerScope::Global, None)
        .is_ok_and(|m| !m.mcp.is_empty())
}

fn global_has_hook_entries(engine: &Engine) -> bool {
    engine
        .resolved_manifest_cached(LedgerScope::Global, None)
        .is_ok_and(|m| !m.hooks.is_empty())
}

fn print_status_summary(report: &skm_core::engine::StatusReport, ansi: &Ansi) {
    println!(
        "Summary: {} pending, {} conflict(s)",
        report.pending_ops, report.conflicts
    );
    if report.conflicts > 0 {
        println!(
            "{}",
            ansi.dim(
                "Tip: run `skm sync --adopt` to keep existing files and record them as managed, `skm sync --force` to overwrite them with skm's version, or `skm` to resolve interactively."
            )
        );
    } else if report.pending_ops > 0 {
        println!(
            "{}",
            ansi.dim("Tip: run `skm sync` to apply pending changes.")
        );
    }
}

fn print_subagents_section(report: &skm_core::engine::StatusReport, show_all_agents: bool) {
    let visible_agents: Vec<_> = report
        .agents
        .iter()
        .filter(|a| {
            if show_all_agents {
                a.state.visible_in_matrix()
            } else {
                a.state.included_in_sync()
            }
        })
        .collect();
    if report.subagents.is_empty() {
        println!("  (no subagents configured)");
        return;
    }
    print!("{:<28}", "SUBAGENT");
    for a in &visible_agents {
        print!(" {:<10}", a.id());
    }
    println!(" SOURCE");
    for row in &report.subagents {
        print!("{:<28}", row.subagent_id);
        for a in &visible_agents {
            let glyph = match row
                .cells
                .get(a.id())
                .copied()
                .unwrap_or(SubagentCellStatus::Off)
            {
                SubagentCellStatus::Linked => "● linked",
                SubagentCellStatus::Copied => "◐ copy",
                SubagentCellStatus::Pending => "◇ pending",
                SubagentCellStatus::Conflict => "⚠ conflict",
                SubagentCellStatus::Unsupported => "— n/a",
                SubagentCellStatus::Off => "○ off",
            };
            print!(" {:<10}", glyph);
        }
        let src = row.source.as_deref().unwrap_or("-");
        println!(" {}", skm_core::registry::sanitize_remote_text(src));
    }
    println!(
        "  Note: subagents are rendered per agent format; warnings from conversion appear in sync plans and `skm doctor`."
    );
}

fn print_mcp_section(report: &skm_core::engine::StatusReport, show_all_agents: bool) {
    let visible_agents: Vec<_> = report
        .agents
        .iter()
        .filter(|a| {
            if show_all_agents {
                a.state.visible_in_matrix()
            } else {
                a.state.included_in_sync()
            }
        })
        .collect();
    if report.mcp_rows.is_empty() {
        println!("  (no MCP servers configured)");
        return;
    }
    print!("{:<28}", "MCP SERVER");
    for a in &visible_agents {
        print!(" {:<10}", a.id());
    }
    println!();
    for row in &report.mcp_rows {
        print!("{:<28}", row.mcp_id);
        for a in &visible_agents {
            let glyph = match row.cells.get(a.id()).copied().unwrap_or(McpCellStatus::Off) {
                McpCellStatus::Synced => "● synced",
                McpCellStatus::Pending => "◇ pending",
                McpCellStatus::Conflict => "⚠ conflict",
                McpCellStatus::Unsupported => "— n/a",
                McpCellStatus::Off => "○ off",
            };
            print!(" {:<10}", glyph);
        }
        match &row.last_test {
            Some(test) => {
                let summary = test.summary.lines().next().unwrap_or("").trim();
                print!(
                    "  last test: {} — {}",
                    test.status.label(),
                    skm_core::registry::sanitize_remote_text(summary)
                );
            }
            None if row.last_test_stale => {
                let test_hint = if report.scope == LedgerScope::Global {
                    format!(
                        "skm mcp test -g {}",
                        skm_core::registry::sanitize_remote_text(&row.mcp_id)
                    )
                } else {
                    format!(
                        "skm mcp test {}",
                        skm_core::registry::sanitize_remote_text(&row.mcp_id)
                    )
                };
                print!("  last test: stale (MCP config changed) — run `{test_hint}`");
            }
            None => print!("  last test: not run (config only)"),
        }
        println!();
    }
    println!(
        "  Note: \"synced\" means the MCP config was written to the agent; it does not verify the server starts or is reachable. \"last test\" is the cached result of the last `skm mcp test` run; stale results from an older config are hidden until you re-test."
    );
}

fn cmd_recipe_available(
    engine: &Engine,
    workspace_root: Option<&Path>,
    project: bool,
    json: bool,
) -> Result<i32> {
    let scope = if project {
        if workspace_root.is_none() {
            return Err(SkmError::InvalidArgument(
                "`--project` needs a project workspace: run it inside one".into(),
            ));
        }
        LedgerScope::Project
    } else {
        LedgerScope::Global
    };
    let recipes = probe_recipes(&engine.paths)?;
    let health: Vec<_> = recipes
        .iter()
        .map(|r| check_recipe_health(r, scope, workspace_root))
        .collect();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&health).map_err(|e| SkmError::Other(e.into()))?
        );
    } else if recipes.is_empty() {
        println!("No recipes found.");
    } else {
        println!(
            "{:<14} {:<20} {:<10} {:<12} {:<12} {:<24} DESCRIPTION",
            "RECIPE", "BINARY", "STATUS", "VERSION", "KIND", "PROVIDES"
        );
        for (r, h) in recipes.iter().zip(health.iter()) {
            let st = if !h.binary_found {
                "missing"
            } else if !h.version_ok {
                "old"
            } else if h.status_ok == Some(false) {
                "warn"
            } else {
                "ready"
            };
            let binary = match &h.detected_version {
                Some(v) => format!("{} {v}", r.descriptor.binary),
                None => r.descriptor.binary.clone(),
            };
            let version = h
                .tool_version
                .as_deref()
                .or(h.detected_version.as_deref())
                .unwrap_or("-");
            let kind = skm_core::registry::sanitize_remote_text(&r.descriptor.kind_label());
            let provides = if r.descriptor.provides.is_empty() {
                "-".to_string()
            } else {
                skm_core::registry::sanitize_remote_text(&r.descriptor.provides.join(", "))
            };
            println!(
                "{:<14} {:<20} {:<10} {:<12} {:<12} {:<24} {}",
                r.descriptor.id,
                binary,
                st,
                version,
                kind,
                provides,
                r.descriptor.description.as_deref().unwrap_or("")
            );
        }
        for (r, h) in recipes.iter().zip(health.iter()) {
            if h.binary_found {
                continue;
            }
            if let Some(hint) = r
                .descriptor
                .install_hint
                .as_deref()
                .map(skm_core::registry::sanitize_remote_text)
                .filter(|hint| !hint.is_empty())
            {
                println!("  {} install: {hint}", r.descriptor.id);
            }
            if let Some(homepage) = r
                .descriptor
                .homepage
                .as_deref()
                .map(skm_core::registry::sanitize_remote_text)
                .filter(|url| !url.is_empty())
            {
                println!("  {} homepage: {homepage}", r.descriptor.id);
            }
        }
    }
    Ok(0)
}

fn print_hooks_section(report: &skm_core::engine::StatusReport, show_all_agents: bool) {
    print_hook_rows_section(
        &report.hook_rows,
        &report.agents,
        show_all_agents,
        "HOOK",
        "  (no hooks configured)",
    );
}

fn print_recipe_rows_section(
    rows: &[skm_core::engine::HookStatusRow],
    agents: &[ResolvedAgent],
    show_all_agents: bool,
) {
    print_hook_rows_section(
        rows,
        agents,
        show_all_agents,
        "RECIPE",
        "  (no recipes configured)",
    );
}

fn print_hook_rows_section(
    rows: &[skm_core::engine::HookStatusRow],
    agents: &[ResolvedAgent],
    show_all_agents: bool,
    header: &str,
    empty_message: &str,
) {
    let visible_agents: Vec<_> = agents
        .iter()
        .filter(|a| {
            if show_all_agents {
                a.state.visible_in_matrix()
            } else {
                a.state.included_in_sync()
            }
        })
        .collect();
    if rows.is_empty() {
        println!("{empty_message}");
        return;
    }
    print!("{:<28}", header);
    for a in &visible_agents {
        print!(" {:<10}", a.id());
    }
    println!();
    for row in rows {
        let label = match row.kind {
            HookKind::Recipe => {
                let kind = skm_core::recipes::recipe_kind_label(
                    row.recipe_category.as_deref(),
                    &row.recipe_provides,
                );
                if matches!(kind.as_str(), "hook" | "hook recipe") {
                    format!("{} [recipe]", row.hook_id)
                } else {
                    format!("{} [{}]", row.hook_id, kind)
                }
            }
            HookKind::Command => format!(
                "{} [{}]",
                row.hook_id,
                row.event.map(|e| e.as_str()).unwrap_or("cmd")
            ),
        };
        print!("{:<28}", label);
        for a in &visible_agents {
            let glyph = match row
                .cells
                .get(a.id())
                .copied()
                .unwrap_or(HookCellStatus::Off)
            {
                HookCellStatus::Synced => "● synced",
                HookCellStatus::Pending => "◇ pending",
                HookCellStatus::Conflict => "⚠ conflict",
                HookCellStatus::UnsupportedDriver => "⊘ unsup",
                HookCellStatus::Off => "○ off",
            };
            print!(" {:<10}", glyph);
        }
        println!();
    }
}

fn parse_kv_pairs(raw: &[String], flag: &str) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in raw {
        let Some((k, v)) = item.split_once('=') else {
            return Err(SkmError::InvalidArgument(format!(
                "invalid {flag} value '{item}', expected KEY=VALUE"
            )));
        };
        let key = k.trim();
        if key.is_empty() {
            return Err(SkmError::InvalidArgument(format!(
                "invalid {flag} value '{item}': key cannot be empty"
            )));
        }
        map.insert(key.to_string(), v.to_string());
    }
    Ok(map)
}

fn print_sync_human(report: &skm_core::engine::SyncExecutionReport) {
    let ansi = Ansi::stdout();
    let tag = if report.dry_run { " [dry-run]" } else { "" };
    println!("{}", ansi.bold(&format!("Sync ({:?}){tag}:", report.scope)));
    let no_agents_warning = report.active_agents.is_empty() && report.configured_artifacts > 0;
    if report.plan.ops.is_empty() {
        if no_agents_warning {
            print_no_agents_sync_warning(&ansi, report);
        } else {
            println!("  {}", ansi.green("Already in sync."));
        }
        return;
    }
    for op in &report.plan.ops {
        match op {
            SyncOp::Install {
                artifact_id,
                agent_ids,
                target,
                ..
            } => println!(
                "  {} {artifact_id} [{}] -> {}",
                ansi.green("+ install "),
                agent_ids.join(","),
                target.display()
            ),
            SyncOp::Update {
                artifact_id,
                agent_ids,
                target,
                ..
            } => println!(
                "  {} {artifact_id} [{}] -> {}",
                ansi.yellow("~ update  "),
                agent_ids.join(","),
                target.display()
            ),
            SyncOp::Adopt {
                artifact_id,
                agent_ids,
                target,
                ..
            } => println!(
                "  {} {artifact_id} [{}] -> {}",
                ansi.cyan("* adopt   "),
                agent_ids.join(","),
                target.display()
            ),
            SyncOp::Remove {
                artifact_id,
                target,
                ..
            } => println!(
                "  {} {artifact_id} -> {}",
                ansi.red("- remove  "),
                target.display()
            ),
            SyncOp::SkipConflict {
                artifact_id,
                target,
                reason,
                ..
            } => println!(
                "  {} {artifact_id} ({reason:?}) -> {}",
                ansi.red("! conflict"),
                target.display()
            ),
            SyncOp::UpdateGitExclude {
                exclude_file,
                entries,
                ..
            } => println!(
                "  {} {} ({} entry(s))",
                ansi.dim("# exclude "),
                exclude_file.display(),
                entries.len()
            ),
            SyncOp::PatchConfig {
                artifact_kind,
                artifact_ids,
                agent_ids,
                target,
                format,
                ..
            } => println!(
                "  {} [{artifact_kind:?}] {} [{}] -> {} ({format:?})",
                ansi.yellow("~ patch   "),
                artifact_ids.join(","),
                agent_ids.join(","),
                target.display()
            ),
            SyncOp::RunHookRecipe {
                hook_id,
                recipe_id,
                action,
                agent_ids,
                command,
                touches,
                ..
            } => {
                if command.is_empty() {
                    continue;
                }
                let verb = match action {
                    RecipeAction::Install => "install",
                    RecipeAction::Uninstall => "uninstall",
                };
                let agent_tag = if agent_ids.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", agent_ids.join(","))
                };
                println!(
                    "  {} {verb} {hook_id} ({recipe_id}){agent_tag}: {}",
                    ansi.cyan("> recipe  "),
                    command.join(" ")
                );
                if report.dry_run && !touches.is_empty() {
                    println!(
                        "    {}",
                        ansi.dim(&format!(
                            "may modify: {}",
                            touches
                                .iter()
                                .map(|t| skm_core::registry::sanitize_remote_text(t))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                    );
                }
            }
            SyncOp::Notice {
                artifact_id,
                agent_id,
                code,
                message,
                ..
            } => println!(
                "  {} {artifact_id} [{agent_id}] ({code}): {message}",
                ansi.dim("i notice  ")
            ),
        }
    }
    for rec in &report.recipe_outputs {
        let agent_tag = if rec.agent_ids.is_empty() {
            String::new()
        } else {
            format!(" [{}]", rec.agent_ids.join(","))
        };
        println!(
            "  {}",
            ansi.dim(&format!("Output from {}{agent_tag}:", rec.hook_id))
        );
        let clean = skm_core::registry::sanitize_terminal_multiline(&rec.output);
        for line in clean.lines() {
            let trimmed = line.trim_end();
            if !trimmed.is_empty() {
                println!("    | {trimmed}");
            }
        }
    }
    if report.skipped_conflicts > 0 {
        println!(
            "  {}",
            ansi.dim(
                "Tip: run `skm sync --adopt` to keep existing files, `skm sync --force` to overwrite, or `skm` to resolve interactively."
            )
        );
    }
    if no_agents_warning {
        print_no_agents_sync_warning(&ansi, report);
    }
}

fn print_no_agents_sync_warning(ansi: &Ansi, report: &skm_core::engine::SyncExecutionReport) {
    let pin_tip = "Install a supported agent, or pin one with `skm agents --pin <id>` (see `skm agents --all`).";
    if !report.detected_agents.is_empty() {
        // Agents are active, but the `--agent` filter excluded every one of them.
        println!(
            "  {}",
            ansi.yellow("Warning: none of the selected agents are installed or pinned — nothing was deployed.")
        );
        println!("  Active agents: {}", report.detected_agents.join(", "));
        println!(
            "  {}",
            ansi.dim("Drop `--agent` to sync every active agent, or pin the selected one with `skm agents --pin <id>`.")
        );
        return;
    }
    if !report.project_visible_agents.is_empty() {
        println!(
            "  {}",
            ansi.yellow("Warning: no installed or pinned agents — nothing was deployed.")
        );
        println!(
            "  Visible in this project only: {}",
            report.project_visible_agents.join(", ")
        );
        println!(
            "  {}",
            ansi.dim("Pin one with `skm agents --pin <id>` to deploy to it.")
        );
        return;
    }
    println!(
        "  {}",
        ansi.yellow("Warning: no supported agents detected — nothing was deployed.")
    );
    println!("  Items are configured in the manifest, but no agent folders were updated.");
    if !report.available_agents.is_empty() {
        println!("  Supported agents: {}", report.available_agents.join(", "));
    }
    println!("  {}", ansi.dim(pin_tip));
}

/// Warns when a local skill path outside the project is written to the committed skm.toml,
/// since that path will not resolve on other machines.
fn warn_if_external_local_source(scope: LedgerScope, local: bool, ws: Option<&Path>, source: &str) {
    if scope == LedgerScope::Project
        && !local
        && let Some(ws_root) = ws
        && is_local_path_outside_workspace(ws_root, source)
    {
        eprintln!(
            "{}",
            Ansi::stderr().yellow(&format!(
                "Warning: local path '{source}' is outside this project and may not work on other machines. Use `--local` (writes to gitignored skm.local.toml) or move the skill inside the project."
            ))
        );
    }
}

fn format_status_provenance(row: &skm_core::engine::SkillStatusRow) -> String {
    use skm_core::registry::sanitize_remote_text;
    let mut parts = Vec::new();
    if let Some(reg) = &row.registry {
        parts.push(format!("registry:{}", sanitize_remote_text(reg)));
    }
    if let Some(preset) = &row.from_preset {
        parts.push(format!("preset:{}", sanitize_remote_text(preset)));
    }
    if let Some(src) = &row.source {
        let shortened = if src.starts_with("./")
            || src.starts_with("../")
            || src.starts_with('/')
            || src.starts_with('~')
        {
            sanitize_remote_text(src)
        } else {
            sanitize_remote_text(&shorten_source(src))
        };
        parts.push(shortened);
    }
    if let Some(author) = &row.author {
        parts.push(format!("by {}", sanitize_remote_text(author)));
    }
    if let Some(commit) = &row.locked_commit {
        let short: String = commit.chars().take(7).collect();
        parts.push(format!("commit:{short}"));
    }
    if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join(" · ")
    }
}

fn format_install_previews(
    previews: &[SkillInstallPreview],
    scope_label: &str,
    ansi: &Ansi,
) -> String {
    use skm_core::registry::{
        format_install_count, sanitize_remote_text, sanitize_terminal_multiline,
    };
    use std::fmt::Write;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} ({} skill(s) → {scope_label}):",
        ansi.bold("Install preview"),
        previews.len()
    );
    for p in previews {
        let id = sanitize_remote_text(&p.skill_id);
        let marker = p
            .trust_marker()
            .map(|m| format!(" [{m}]"))
            .unwrap_or_default();
        let title = match p
            .name
            .as_deref()
            .map(sanitize_remote_text)
            .filter(|n| !n.is_empty() && n != &id)
        {
            Some(name) => format!("{name} ({id}){marker}"),
            None => format!("{id}{marker}"),
        };
        let _ = writeln!(out, "\n  Skill:  {}", ansi.bold(&title));
        if let Some(author) = p.author.as_deref().map(sanitize_remote_text) {
            let mut line = format!("  Author: {author}");
            if let Some(n) = p.installs {
                line.push_str(&format!("  ({} installs)", format_install_count(n)));
            }
            let _ = writeln!(out, "{line}");
        }
        let mut src_parts = vec![sanitize_remote_text(&shorten_source(&p.source))];
        if let Some(reg) = &p.registry {
            let kind = if p.is_public_registry {
                "public registry"
            } else {
                "registry"
            };
            src_parts.push(format!("{kind}: {}", sanitize_remote_text(reg)));
        }
        if let Some(r) = &p.ref_name {
            src_parts.push(format!("ref: {}", sanitize_remote_text(r)));
        }
        if let Some(sub) = &p.subpath {
            src_parts.push(format!("subpath: {}", sanitize_remote_text(sub)));
        }
        if let Some(commit) = &p.resolved_commit {
            let short: String = commit.chars().take(10).collect();
            src_parts.push(format!("commit: {}", sanitize_remote_text(&short)));
        }
        let _ = writeln!(out, "  Source: {}", src_parts.join("  "));
        if let Some(desc) = p
            .description
            .as_deref()
            .map(sanitize_remote_text)
            .filter(|d| !d.is_empty())
        {
            let _ = writeln!(out, "  About:  {desc}");
        }
        if !p.supporting_files.is_empty() {
            let shown: Vec<String> = p
                .supporting_files
                .iter()
                .take(6)
                .map(|f| sanitize_remote_text(f))
                .collect();
            let extra = p.supporting_files.len().saturating_sub(shown.len()) + p.files_truncated;
            let suffix = if extra > 0 {
                if p.files_truncated_lower_bound {
                    format!(" (+at least {extra} more)")
                } else {
                    format!(" (+{extra} more)")
                }
            } else {
                String::new()
            };
            let _ = writeln!(out, "  Files:  {}{suffix}", shown.join(", "));
        }
        if !p.risks.is_empty() {
            let total_risks = p.risks.len() + p.risks_truncated;
            let _ = writeln!(
                out,
                "  {}",
                ansi.yellow(&format!("Security warnings ({total_risks}):"))
            );
            for risk in &p.risks {
                let badge = match risk.severity {
                    RiskSeverity::High => ansi.red("[HIGH]"),
                    RiskSeverity::Medium => ansi.yellow("[WARN]"),
                    RiskSeverity::Info => ansi.dim("[INFO]"),
                };
                let loc = match risk.line {
                    Some(l) => format!("{}:{l}", sanitize_remote_text(&risk.file)),
                    None => sanitize_remote_text(&risk.file),
                };
                let _ = writeln!(
                    out,
                    "    {badge} {} ({loc}): {}",
                    risk.category.label(),
                    sanitize_remote_text(&risk.summary)
                );
                if let Some(snip) = &risk.snippet {
                    let _ = writeln!(out, "      {}", ansi.dim(&sanitize_remote_text(snip)));
                }
            }
            if p.risks_truncated > 0 {
                let _ = writeln!(
                    out,
                    "    {}",
                    ansi.dim(&format!("… +{} more finding(s) omitted", p.risks_truncated))
                );
            }
        }
        // Show bounded SKILL.md preview for single-skill installs or any flagged skill.
        if (previews.len() == 1 || p.has_risks())
            && let Some(md) = &p.skill_md_preview
        {
            let _ = writeln!(out, "  {}", ansi.dim("--- SKILL.md preview ---"));
            for line in sanitize_terminal_multiline(md).lines() {
                let _ = writeln!(out, "  {line}");
            }
            if p.skill_md_truncated {
                let _ = writeln!(
                    out,
                    "  {}",
                    ansi.dim("… (truncated; run `skm show <id>` after install or inspect source)")
                );
            }
        }
    }
    out
}

fn append_risk_findings(
    out: &mut String,
    risks: &[skm_core::security::RiskFinding],
    ansi: &Ansi,
    indent: &str,
) {
    use skm_core::registry::sanitize_remote_text;
    use std::fmt::Write;

    if risks.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "{indent}{}",
        ansi.yellow(&format!("Security warnings ({}):", risks.len()))
    );
    for risk in risks {
        let badge = match risk.severity {
            RiskSeverity::High => ansi.red("[HIGH]"),
            RiskSeverity::Medium => ansi.yellow("[WARN]"),
            RiskSeverity::Info => ansi.dim("[INFO]"),
        };
        let loc = match risk.line {
            Some(l) => format!("{}:{l}", sanitize_remote_text(&risk.file)),
            None => sanitize_remote_text(&risk.file),
        };
        let _ = writeln!(
            out,
            "{indent}  {badge} {} ({loc}): {}",
            risk.category.label(),
            sanitize_remote_text(&risk.summary)
        );
        if let Some(snip) = &risk.snippet {
            let _ = writeln!(out, "{indent}    {}", ansi.dim(&sanitize_remote_text(snip)));
        }
    }
}

fn format_preset_hook_entry(h: &PresetHookPreview, ansi: &Ansi, indent: &str) -> String {
    use skm_core::registry::sanitize_remote_text;
    use std::fmt::Write;

    let mut out = String::new();
    let kind = h.kind.map(|k| k.as_str()).unwrap_or("invalid");
    let _ = writeln!(
        out,
        "{indent}{} [{kind}]",
        ansi.bold(&sanitize_remote_text(&h.hook_id))
    );
    let detail = format!("{indent}  ");
    if let Some(recipe) = &h.recipe_id {
        let _ = writeln!(out, "{detail}Recipe: {}", sanitize_remote_text(recipe));
    }
    if let Some(binary) = &h.binary {
        let _ = writeln!(out, "{detail}Program: {}", sanitize_remote_text(binary));
    }
    if !h.install_cmd.is_empty() {
        let _ = writeln!(
            out,
            "{detail}Install command: {}",
            sanitize_remote_text(&h.install_cmd.join(" "))
        );
    }
    if let Some(event) = h.event {
        let matcher = h
            .matcher
            .as_deref()
            .map(sanitize_remote_text)
            .map(|m| format!("  matcher: {m}"))
            .unwrap_or_default();
        let _ = writeln!(out, "{detail}Event: {}{matcher}", event.as_str());
    }
    if let Some(command) = &h.command {
        let _ = writeln!(out, "{detail}Command: {}", sanitize_remote_text(command));
    }
    append_risk_findings(&mut out, &h.risks, ansi, &detail);
    out
}

fn format_preset_mcp_entry(m: &PresetMcpPreview, ansi: &Ansi, indent: &str) -> String {
    use skm_core::registry::sanitize_remote_text;
    use std::fmt::Write;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{indent}{} [{}]",
        ansi.bold(&sanitize_remote_text(&m.mcp_id)),
        m.transport.as_str()
    );
    let detail = format!("{indent}  ");
    if !m.command_line.is_empty() {
        let _ = writeln!(
            out,
            "{detail}Command: {}",
            sanitize_remote_text(&m.command_line)
        );
    }
    if let Some(url) = &m.url {
        let _ = writeln!(out, "{detail}URL: {}", sanitize_remote_text(url));
    }
    if !m.env_vars.is_empty() {
        let _ = writeln!(
            out,
            "{detail}Env vars: {}",
            sanitize_remote_text(&m.env_vars.join(", "))
        );
    }
    if !m.headers.is_empty() {
        let _ = writeln!(
            out,
            "{detail}Headers: {}",
            sanitize_remote_text(&m.headers.join(", "))
        );
    }
    append_risk_findings(&mut out, &m.risks, ansi, &detail);
    out
}

fn format_preset_subagent_entry(s: &PresetSubagentPreview, ansi: &Ansi, indent: &str) -> String {
    use skm_core::registry::sanitize_remote_text;
    use std::fmt::Write;

    let mut out = String::new();
    let label = s
        .name
        .as_deref()
        .map(sanitize_remote_text)
        .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(&s.subagent_id))
        .map(|name| {
            format!(
                "{} ({})",
                ansi.bold(&sanitize_remote_text(&s.subagent_id)),
                name
            )
        })
        .unwrap_or_else(|| ansi.bold(&sanitize_remote_text(&s.subagent_id)));
    let _ = writeln!(out, "{indent}{label}");
    let detail = format!("{indent}  ");
    if let Some(desc) = s
        .description
        .as_deref()
        .map(sanitize_remote_text)
        .filter(|d| !d.is_empty())
    {
        let _ = writeln!(out, "{detail}{desc}");
    }
    let mut src_parts = vec![format!("source: {}", sanitize_remote_text(&s.source))];
    if let Some(subpath) = &s.subpath {
        src_parts.push(format!("subpath: {}", sanitize_remote_text(subpath)));
    }
    if let Some(r) = &s.ref_name {
        src_parts.push(format!("ref: {}", sanitize_remote_text(r)));
    }
    let _ = writeln!(out, "{detail}{}", src_parts.join("  "));
    out
}

fn format_preset_add_preview(preview: &PresetAddPreview, scope_label: &str, ansi: &Ansi) -> String {
    use skm_core::registry::sanitize_remote_text;
    use std::fmt::Write;

    let mut out = String::new();
    let id = sanitize_remote_text(&preview.preset_id);
    let title = match preview
        .name
        .as_deref()
        .map(sanitize_remote_text)
        .filter(|n| !n.is_empty() && n != &id)
    {
        Some(name) => format!("{name} ({id})"),
        None => id,
    };
    let _ = writeln!(
        out,
        "{} {} → {scope_label}:",
        ansi.bold("Preset preview"),
        ansi.bold(&title)
    );
    let short_commit: String = preview.resolved_commit.chars().take(10).collect();
    let mut src_parts = vec![format!("source: {}", sanitize_remote_text(&preview.source))];
    if let Some(r) = &preview.ref_name {
        src_parts.push(format!("ref: {}", sanitize_remote_text(r)));
    }
    src_parts.push(format!("path: {}", sanitize_remote_text(&preview.path)));
    src_parts.push(format!("commit: {}", sanitize_remote_text(&short_commit)));
    let _ = writeln!(out, "  {}", src_parts.join("  "));

    if preview.artifact_count() == 0 {
        let _ = writeln!(
            out,
            "\n  {}",
            ansi.dim("(no enabled skills, subagents, hooks, or MCP servers)")
        );
    }

    if !preview.skills.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            format_install_previews(&preview.skills, scope_label, ansi)
        );
    }
    if !preview.subagents.is_empty() {
        let _ = writeln!(
            out,
            "\n  {} ({}):",
            ansi.bold("Subagents"),
            preview.subagents.len()
        );
        for subagent in &preview.subagents {
            out.push_str(&format_preset_subagent_entry(subagent, ansi, "    "));
        }
    }
    if !preview.hooks.is_empty() {
        let _ = writeln!(out, "\n  {} ({}):", ansi.bold("Hooks"), preview.hooks.len());
        for hook in &preview.hooks {
            out.push_str(&format_preset_hook_entry(hook, ansi, "    "));
        }
    }
    if !preview.mcp.is_empty() {
        let _ = writeln!(
            out,
            "\n  {} ({}):",
            ansi.bold("MCP servers"),
            preview.mcp.len()
        );
        for server in &preview.mcp {
            out.push_str(&format_preset_mcp_entry(server, ansi, "    "));
        }
    }
    out
}

fn evaluate_preset_consent(
    preview: &PresetAddPreview,
    interactive: bool,
    yes: bool,
) -> InstallConsentDecision {
    if preview.artifact_count() == 0 {
        if interactive && !yes {
            return InstallConsentDecision::PromptInteractive {
                has_blocking_risks: false,
            };
        }
        return InstallConsentDecision::Proceed {
            show_preview: false,
        };
    }
    let blocking_risk_count = preview.blocking_risk_count();
    let has_blocking_risks = blocking_risk_count > 0;
    let is_bulk = preview.skills.len() > 1;
    let needs_consent = !yes && (interactive || has_blocking_risks || is_bulk);
    if !needs_consent {
        return InstallConsentDecision::Proceed {
            show_preview: has_blocking_risks,
        };
    }
    if interactive {
        return InstallConsentDecision::PromptInteractive { has_blocking_risks };
    }
    let mut reasons = Vec::new();
    if has_blocking_risks {
        reasons.push(format!(
            "preset content triggered {blocking_risk_count} security warning(s) (review the preview above and re-run with `--yes` to install)"
        ));
    }
    if is_bulk {
        reasons.push(format!(
            "bulk preset install adds {} skills at once (pass `--yes` to install the preset, or add individual skills without `--preset`)",
            preview.skills.len()
        ));
    }
    InstallConsentDecision::RequireYes(format!(
        "confirmation required before installing: {}",
        reasons.join("; ")
    ))
}

fn confirm_preset_install(
    preview: &PresetAddPreview,
    scope_label: &str,
    interactive: bool,
    yes: bool,
) -> Result<bool> {
    match evaluate_preset_consent(preview, interactive, yes) {
        InstallConsentDecision::Proceed { show_preview } => {
            if show_preview {
                let ansi = Ansi::stderr();
                eprint!("{}", format_preset_add_preview(preview, scope_label, &ansi));
            }
            Ok(true)
        }
        InstallConsentDecision::RequireYes(msg) => {
            let ansi = Ansi::stderr();
            eprint!("{}", format_preset_add_preview(preview, scope_label, &ansi));
            Err(SkmError::InvalidArgument(msg))
        }
        InstallConsentDecision::PromptInteractive { has_blocking_risks } => {
            let ansi = Ansi::stderr();
            eprint!("{}", format_preset_add_preview(preview, scope_label, &ansi));
            let prompt = if has_blocking_risks {
                "Review the warnings above. Install anyway? [y/N]: "
            } else {
                "Install? [y/N]: "
            };
            eprint!("\n{prompt}");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            let answer = line.trim().to_ascii_lowercase();
            Ok(answer == "y" || answer == "yes")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InstallConsentDecision {
    Proceed { show_preview: bool },
    PromptInteractive { has_blocking_risks: bool },
    RequireYes(String),
}

fn evaluate_install_consent(
    previews: &[SkillInstallPreview],
    interactive: bool,
    yes: bool,
    is_bare_public: bool,
    is_bulk_all: bool,
) -> InstallConsentDecision {
    if previews.is_empty() {
        return InstallConsentDecision::Proceed {
            show_preview: false,
        };
    }
    let blocking_risk_count: usize = previews
        .iter()
        .map(|p| {
            p.risks
                .iter()
                .filter(|r| matches!(r.severity, RiskSeverity::High | RiskSeverity::Medium))
                .count()
        })
        .sum();
    let has_blocking_risks = blocking_risk_count > 0;
    let is_public = previews.iter().any(|p| p.is_public_registry);
    let needs_consent =
        !yes && (interactive || is_bare_public || has_blocking_risks || is_bulk_all);

    if !needs_consent {
        return InstallConsentDecision::Proceed {
            show_preview: has_blocking_risks || is_public,
        };
    }
    if interactive {
        return InstallConsentDecision::PromptInteractive { has_blocking_risks };
    }

    let mut reasons = Vec::new();
    if is_bare_public {
        reasons.push(
            "bare skill ID resolved via a public registry (pass `--yes` or use the explicit `registry:community/<id>` form)"
                .to_string(),
        );
    }
    if has_blocking_risks {
        reasons.push(format!(
            "skill content triggered {blocking_risk_count} security warning(s) (review the preview above and re-run with `--yes` to install)"
        ));
    }
    if is_bulk_all {
        reasons.push(format!(
            "bulk `--all` install adds {} skills at once (pass `--yes` or select specific skills with `-s <skill>`)",
            previews.len()
        ));
    }
    InstallConsentDecision::RequireYes(format!(
        "confirmation required before installing: {}",
        reasons.join("; ")
    ))
}

fn confirm_skill_install(
    previews: &[SkillInstallPreview],
    scope_label: &str,
    interactive: bool,
    yes: bool,
    is_bare_public: bool,
    is_bulk_all: bool,
) -> Result<bool> {
    match evaluate_install_consent(previews, interactive, yes, is_bare_public, is_bulk_all) {
        InstallConsentDecision::Proceed { show_preview } => {
            if show_preview {
                let ansi = Ansi::stderr();
                eprint!("{}", format_install_previews(previews, scope_label, &ansi));
            }
            Ok(true)
        }
        InstallConsentDecision::RequireYes(msg) => {
            let ansi = Ansi::stderr();
            eprint!("{}", format_install_previews(previews, scope_label, &ansi));
            Err(SkmError::InvalidArgument(msg))
        }
        InstallConsentDecision::PromptInteractive { has_blocking_risks } => {
            let ansi = Ansi::stderr();
            eprint!("{}", format_install_previews(previews, scope_label, &ansi));
            let prompt = if has_blocking_risks {
                "Review the warnings above. Install anyway? [y/N]: "
            } else {
                "Install? [y/N]: "
            };
            eprint!("\n{prompt}");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            let answer = line.trim().to_ascii_lowercase();
            Ok(answer == "y" || answer == "yes")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateConsentDecision {
    Proceed,
    PromptInteractive { has_blocking_risks: bool },
    RequireYes(String),
}

fn evaluate_update_consent(
    diffs: &[skm_core::engine::SkillUpdateDiff],
    interactive: bool,
    yes: bool,
) -> UpdateConsentDecision {
    if diffs.is_empty() || yes {
        return UpdateConsentDecision::Proceed;
    }
    let blocking_count: usize = diffs.iter().map(|d| d.blocking_risk_count()).sum();
    let has_blocking_risks = blocking_count > 0;
    if interactive {
        UpdateConsentDecision::PromptInteractive { has_blocking_risks }
    } else if has_blocking_risks {
        UpdateConsentDecision::RequireYes(format!(
            "confirmation required before applying updates: upstream content triggered {blocking_count} security warning(s) (review the diff above and re-run with `--yes` to apply)"
        ))
    } else {
        UpdateConsentDecision::Proceed
    }
}

fn format_update_diffs(diffs: &[skm_core::engine::SkillUpdateDiff], ansi: &Ansi) -> String {
    use skm_core::git::FileChangeKind;
    use skm_core::registry::{sanitize_remote_text, sanitize_terminal_multiline};
    use std::fmt::Write;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} ({} item(s)):",
        ansi.bold("Available upstream updates"),
        diffs.len()
    );
    for d in diffs {
        let cur: String = d
            .current_commit
            .as_deref()
            .map(|s| s.chars().take(10).collect())
            .unwrap_or_else(|| "unlocked".to_string());
        let latest: String = d.latest_commit.chars().take(10).collect();
        let id = sanitize_remote_text(&d.skill_id);
        let _ = writeln!(
            out,
            "\n  {}  {} -> {}",
            ansi.bold(&id),
            ansi.dim(&cur),
            ansi.yellow(&latest)
        );
        let agents_str = if d.affected_agents.is_empty() {
            "none active".to_string()
        } else {
            d.affected_agents
                .iter()
                .map(|a| sanitize_remote_text(a))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(out, "  Agents:   {agents_str}");
        if d.is_preset && !d.preset_skills.is_empty() {
            let skills_str = d
                .preset_skills
                .iter()
                .map(|s| sanitize_remote_text(s))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "  Skills:   {skills_str}");
        }
        if !d.preset_hooks.is_empty() {
            let _ = writeln!(
                out,
                "  {} ({}):",
                ansi.bold("Hooks changed"),
                d.preset_hooks.len()
            );
            for hook in &d.preset_hooks {
                out.push_str(&format_preset_hook_entry(hook, ansi, "    "));
            }
        }
        if !d.preset_mcp.is_empty() {
            let _ = writeln!(
                out,
                "  {} ({}):",
                ansi.bold("MCP servers changed"),
                d.preset_mcp.len()
            );
            for server in &d.preset_mcp {
                out.push_str(&format_preset_mcp_entry(server, ansi, "    "));
            }
        }
        match &d.compare_url {
            Some(url) => {
                let _ = writeln!(out, "  Compare:  {}", sanitize_remote_text(url));
            }
            None => {
                let _ = writeln!(
                    out,
                    "  Compare:  {}",
                    ansi.dim("local comparison shown below (no web compare link for this source)")
                );
            }
        }
        if !d.file_changes.is_empty() {
            let _ = writeln!(out, "  Files changed:");
            for ch in d.file_changes.iter().take(15) {
                let colored = match ch.kind {
                    FileChangeKind::Added => ansi.green("+ added   "),
                    FileChangeKind::Modified => ansi.yellow("~ modified"),
                    FileChangeKind::Removed => ansi.red("- removed "),
                };
                let _ = writeln!(out, "    {colored} {}", sanitize_remote_text(&ch.path));
            }
            let extra = d.file_changes.len().saturating_sub(15) + d.file_changes_truncated;
            if extra > 0 {
                let _ = writeln!(out, "    {}", ansi.dim(&format!("… +{extra} more file(s)")));
            }
        }
        if !d.risks.is_empty() {
            let total = d.risks.len() + d.risks_truncated;
            let _ = writeln!(
                out,
                "  {}",
                ansi.yellow(&format!("Security warnings ({total}):"))
            );
            for risk in &d.risks {
                let badge = match risk.severity {
                    RiskSeverity::High => ansi.red("[HIGH]"),
                    RiskSeverity::Medium => ansi.yellow("[WARN]"),
                    RiskSeverity::Info => ansi.dim("[INFO]"),
                };
                let loc = match risk.line {
                    Some(l) => format!("{}:{l}", sanitize_remote_text(&risk.file)),
                    None => sanitize_remote_text(&risk.file),
                };
                let _ = writeln!(
                    out,
                    "    {badge} {} ({loc}): {}",
                    risk.category.label(),
                    sanitize_remote_text(&risk.summary)
                );
                if let Some(snip) = &risk.snippet {
                    let _ = writeln!(out, "      {}", ansi.dim(&sanitize_remote_text(snip)));
                }
            }
            if d.risks_truncated > 0 {
                let _ = writeln!(
                    out,
                    "    {}",
                    ansi.dim(&format!("… +{} more finding(s) omitted", d.risks_truncated))
                );
            }
        }
        let diff_label = if d.is_preset {
            "--- preset diff ---"
        } else {
            "--- SKILL.md diff ---"
        };
        if let Some(diff_text) = &d.skill_md_diff {
            let _ = writeln!(out, "  {}", ansi.dim(diff_label));
            for line in sanitize_terminal_multiline(diff_text).lines() {
                if line.starts_with("@@") {
                    let _ = writeln!(out, "  {}", ansi.cyan(line));
                } else if line.starts_with('+') && !line.starts_with("+++") {
                    let _ = writeln!(out, "  {}", ansi.green(line));
                } else if line.starts_with('-') && !line.starts_with("---") {
                    let _ = writeln!(out, "  {}", ansi.red(line));
                } else {
                    let _ = writeln!(out, "  {line}");
                }
            }
            if d.skill_md_diff_truncated {
                let _ = writeln!(
                    out,
                    "  {}",
                    ansi.dim("… (diff truncated; see upstream compare link or `skm show <id>`)")
                );
            }
        } else if let Some(err) = &d.local_diff_error {
            let _ = writeln!(
                out,
                "  {}",
                ansi.yellow(&format!(
                    "Local diff unavailable: {}",
                    sanitize_remote_text(err)
                ))
            );
        } else {
            let unchanged = if d.is_preset {
                "(preset manifest unchanged)"
            } else {
                "(SKILL.md unchanged)"
            };
            let _ = writeln!(out, "  {}", ansi.dim(unchanged));
        }
        let _ = writeln!(
            out,
            "  {}",
            ansi.dim(&sanitize_remote_text(&d.recovery_note))
        );
    }
    out
}

fn resolve_update_kind_for_id(
    engine: &Engine,
    scopes: &[LedgerScope],
    workspace_root: Option<&Path>,
    id: Option<&str>,
    kind: Option<UpdateKindArg>,
) -> Result<Option<ArtifactKind>> {
    let Some(id) = id else {
        return Ok(None);
    };
    let mut has_skill = false;
    let mut has_subagent = false;
    let preset_id = id.strip_prefix("preset:").unwrap_or(id);
    for sc in scopes {
        let ws = if *sc == LedgerScope::Project {
            workspace_root
        } else {
            None
        };
        let resolved = engine.resolved_manifest_cached(*sc, ws)?;
        has_skill |= resolved.skills.contains_key(id) || resolved.presets.contains_key(preset_id);
        has_subagent |= resolved.subagents.contains_key(id);
    }
    match kind {
        Some(UpdateKindArg::Skill) => Ok(Some(ArtifactKind::Skill)),
        Some(UpdateKindArg::Subagent) => Ok(Some(ArtifactKind::Subagent)),
        None if has_skill && has_subagent => Err(SkmError::InvalidArgument(format!(
            "'{id}' is defined as both a skill and a subagent; re-run with --kind skill or --kind subagent"
        ))),
        None if has_subagent => Ok(Some(ArtifactKind::Subagent)),
        None if has_skill => Ok(Some(ArtifactKind::Skill)),
        None => Ok(None),
    }
}

fn run_update_command(
    paths: AppPaths,
    workspace_root: Option<std::path::PathBuf>,
    args: UpdateArgs,
) -> Result<i32> {
    let engine = Engine::open(paths)?;
    let effective_scope = if args.global {
        Some(ScopeArg::Global)
    } else {
        args.scope
    };
    let scopes = resolve_target_scopes(effective_scope, workspace_root.as_deref())?;
    let multi_scope = scopes.len() > 1;
    let update_kind = resolve_update_kind_for_id(
        &engine,
        &scopes,
        workspace_root.as_deref(),
        args.id.as_deref(),
        args.kind,
    )?;
    let is_subagent_update = update_kind == Some(ArtifactKind::Subagent);

    let mut ref_override: Option<(String, String)> = None;
    let mut ref_change_target: Option<(PathBuf, String, String)> = None;
    if is_subagent_update && args.ref_name.is_some() {
        return Err(SkmError::InvalidArgument(
            "`--ref` only applies to skills, not subagents".into(),
        ));
    }
    if let Some(ref_name) = args.ref_name.as_deref() {
        let Some(target_id) = args.id.as_deref() else {
            return Err(SkmError::InvalidArgument(
                "`--ref` requires a skill ID: `skm update <id> --ref <ref>`".into(),
            ));
        };
        if args.check || args.dry_run {
            return Err(SkmError::InvalidArgument(
                "`--ref` cannot be combined with --check or --dry-run".into(),
            ));
        }
        if scopes.len() != 1 {
            return Err(SkmError::InvalidArgument(
                "`--ref` requires a single scope; pass --global or run inside a project".into(),
            ));
        }
        let scope = scopes[0];
        let (manifest_path, local_path) = match scope {
            LedgerScope::Global => (
                engine.paths.global_manifest_file(),
                engine.paths.global_local_manifest_file(),
            ),
            LedgerScope::Project => {
                let ws = workspace_root.as_ref().ok_or_else(|| {
                    SkmError::InvalidArgument("project scope requires a workspace".into())
                })?;
                (ws.join("skm.toml"), ws.join("skm.local.toml"))
            }
        };
        let manifest = Manifest::load(&manifest_path)?;
        let local_manifest = Manifest::load(&local_path).ok();
        let local_spec = local_manifest
            .as_ref()
            .and_then(|m| m.skills.get(target_id));
        let Some(spec) = manifest.skills.get(target_id) else {
            if local_spec.is_some() {
                return Err(SkmError::InvalidArgument(format!(
                    "skill '{target_id}' is defined in {}; edit the local manifest directly",
                    local_path.display()
                )));
            }
            return Err(SkmError::UnknownSkill(target_id.to_string()));
        };
        if spec.pinned == Some(true) || local_spec.and_then(|s| s.pinned) == Some(true) {
            return Err(SkmError::InvalidArgument(format!(
                "skill '{target_id}' is pinned; unpin it first"
            )));
        }
        if local_spec.and_then(|s| s.ref_name.as_ref()).is_some() {
            return Err(SkmError::InvalidArgument(format!(
                "skill '{target_id}' has a ref override in {}; edit the local manifest directly",
                local_path.display()
            )));
        }
        let Some(source) = spec.source.as_deref() else {
            return Err(SkmError::InvalidArgument(format!(
                "skill '{target_id}' is not Git-sourced; `--ref` only applies to Git skills"
            )));
        };
        // Validate/fetch the requested ref before mutating the manifest so a typo never
        // leaves the project with an unusable ref.
        engine
            .git
            .ensure_commit(source, Some(ref_name), None, true)?;
        ref_override = Some((target_id.to_string(), ref_name.to_string()));
        ref_change_target = Some((
            manifest_path.clone(),
            target_id.to_string(),
            ref_name.to_string(),
        ));
    }

    if args.check {
        if is_subagent_update && args.diff {
            return Err(SkmError::InvalidArgument(
                "`--diff` is not yet available for subagents (see #250); use `skm update --check <subagent-id>`"
                    .into(),
            ));
        }
        let mut progress = ProgressLine::stderr(!args.json);
        progress.update("Checking for upstream updates...");
        let mut matched_any = false;
        if args.diff {
            let mut all_diffs = Vec::new();
            for sc in &scopes {
                let ws = if *sc == LedgerScope::Project {
                    workspace_root.as_deref()
                } else {
                    None
                };
                match engine.preview_updates_with_ref_override(
                    *sc,
                    ws,
                    args.id.as_deref(),
                    ref_override
                        .as_ref()
                        .map(|(id, r)| (id.as_str(), r.as_str())),
                ) {
                    Ok(mut diffs) => {
                        matched_any = true;
                        all_diffs.append(&mut diffs);
                    }
                    Err(SkmError::UnknownSkill(_)) if multi_scope && args.id.is_some() => continue,
                    Err(e) => {
                        progress.clear();
                        if let Some(target_id) = args.id.as_deref() {
                            return Err(enrich_global_scope_miss(
                                &engine,
                                e,
                                ArtifactKind::Skill,
                                target_id,
                                *sc,
                                workspace_root.as_deref(),
                                "skm update --check --diff",
                            ));
                        }
                        return Err(e);
                    }
                }
            }
            progress.clear();
            if !matched_any && let Some(target_id) = args.id {
                return Err(SkmError::UnknownSkill(target_id));
            }
            let has_updates = !all_diffs.is_empty();
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&all_diffs)
                        .map_err(|e| SkmError::Other(e.into()))?
                );
            } else if all_diffs.is_empty() {
                println!("All Git-sourced skills are up to date.");
            } else {
                let ansi = Ansi::stdout();
                print!("{}", format_update_diffs(&all_diffs, &ansi));
                println!("\n{}", ansi.dim("Tip: run `skm update` to apply updates."));
            }
            return Ok(if has_updates { 2 } else { 0 });
        }

        let mut all_items = Vec::new();
        for sc in &scopes {
            let ws = if *sc == LedgerScope::Project {
                workspace_root.as_deref()
            } else {
                None
            };
            match engine.check_updates(*sc, ws, args.id.as_deref()) {
                Ok(mut items) => {
                    matched_any = true;
                    all_items.append(&mut items);
                }
                Err(SkmError::UnknownSkill(_)) if multi_scope && args.id.is_some() => continue,
                Err(e) => {
                    progress.clear();
                    if let Some(target_id) = args.id.as_deref() {
                        return Err(enrich_global_scope_miss(
                            &engine,
                            e,
                            ArtifactKind::Skill,
                            target_id,
                            *sc,
                            workspace_root.as_deref(),
                            "skm update --check",
                        ));
                    }
                    return Err(e);
                }
            }
        }
        progress.clear();
        if !matched_any && let Some(target_id) = args.id {
            return Err(SkmError::UnknownSkill(target_id));
        }
        if let Some(kind) = update_kind {
            all_items.retain(|item| item.kind == kind);
        }
        let has_updates = all_items.iter().any(|i| i.has_update);
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&all_items).map_err(|e| SkmError::Other(e.into()))?
            );
        } else if all_items.is_empty() {
            println!("No Git-sourced skills or subagents to check.");
        } else {
            let ansi = Ansi::stdout();
            for item in &all_items {
                let cur: String = item
                    .current_commit
                    .as_deref()
                    .map(|s| s.chars().take(7).collect())
                    .unwrap_or_else(|| "unlocked".to_string());
                let latest: String = item.latest_commit.chars().take(7).collect();
                let marker = if item.pinned {
                    ansi.cyan("pinned (skipped)")
                } else if item.has_update {
                    ansi.yellow("↑ update")
                } else {
                    ansi.green("up-to-date")
                };
                let kind_suffix = if item.kind == ArtifactKind::Subagent {
                    " [subagent]"
                } else {
                    ""
                };
                println!(
                    "{:<28} {} -> {} [{marker}]{kind_suffix}",
                    item.skill_id, cur, latest
                );
            }
            if has_updates {
                println!(
                    "{}",
                    ansi.dim(
                        "Tip: run `skm update --check --diff` to review content changes, or `skm update` to apply."
                    )
                );
            }
        }
        return Ok(if has_updates { 2 } else { 0 });
    }

    // Always preview updates before applying (even with `--json`) so security risk checks
    // cannot be bypassed. Skip human-readable stderr rendering when `--json` is set.
    if !is_subagent_update && (!args.dry_run || !args.json) {
        let mut all_diffs = Vec::new();
        for sc in &scopes {
            let ws = if *sc == LedgerScope::Project {
                workspace_root.as_deref()
            } else {
                None
            };
            match engine.preview_updates_with_ref_override(
                *sc,
                ws,
                args.id.as_deref(),
                ref_override
                    .as_ref()
                    .map(|(id, r)| (id.as_str(), r.as_str())),
            ) {
                Ok(mut diffs) => all_diffs.append(&mut diffs),
                Err(SkmError::UnknownSkill(_)) if multi_scope && args.id.is_some() => continue,
                Err(e) => {
                    if let Some(target_id) = args.id.as_deref() {
                        return Err(enrich_global_scope_miss(
                            &engine,
                            e,
                            ArtifactKind::Skill,
                            target_id,
                            *sc,
                            workspace_root.as_deref(),
                            "skm update",
                        ));
                    }
                    return Err(e);
                }
            }
        }
        if !all_diffs.is_empty() {
            let interactive =
                !args.json && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            let has_risks = all_diffs.iter().any(|d| d.has_blocking_risks());
            if !args.json && (args.dry_run || args.diff || interactive || has_risks) {
                let ansi = Ansi::stderr();
                eprint!("{}", format_update_diffs(&all_diffs, &ansi));
            }
            if !args.dry_run {
                match evaluate_update_consent(&all_diffs, interactive, args.yes) {
                    UpdateConsentDecision::Proceed => {}
                    UpdateConsentDecision::RequireYes(msg) => {
                        return Err(SkmError::InvalidArgument(msg));
                    }
                    UpdateConsentDecision::PromptInteractive { has_blocking_risks } => {
                        let prompt = if has_blocking_risks {
                            "Review the warnings above. Apply updates anyway? [y/N]: "
                        } else {
                            "Apply updates? [y/N]: "
                        };
                        eprint!("\n{prompt}");
                        let _ = std::io::stderr().flush();
                        let mut line = String::new();
                        std::io::stdin().read_line(&mut line)?;
                        let answer = line.trim().to_ascii_lowercase();
                        if answer != "y" && answer != "yes" {
                            println!("Update cancelled.");
                            return Ok(0);
                        }
                    }
                }
            }
        }
    }

    let mut opts = SyncOptions {
        dry_run: args.dry_run,
        force_fetch: true,
        update_filter: args.id.clone(),
        update_kind,
        ref_override: ref_override.clone(),
        ..Default::default()
    };
    let mut reports = Vec::new();
    let mut has_conflicts = false;
    for sc in scopes {
        let ws = if sc == LedgerScope::Project {
            workspace_root.as_deref()
        } else {
            None
        };
        if !args.dry_run {
            let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            let confirmed = match confirm_new_recipe_installs(
                &engine,
                sc,
                ws,
                &mut opts,
                interactive,
                args.yes,
                args.json,
                &[],
            ) {
                Ok(v) => v,
                Err(SkmError::UnknownSkill(_)) if multi_scope && args.id.is_some() => continue,
                Err(e) => {
                    if let Some(target_id) = args.id.as_deref() {
                        return Err(enrich_global_scope_miss(
                            &engine,
                            e,
                            ArtifactKind::Skill,
                            target_id,
                            sc,
                            workspace_root.as_deref(),
                            "skm update",
                        ));
                    }
                    return Err(e);
                }
            };
            if !confirmed {
                if args.json {
                    eprintln!("Update cancelled.");
                } else {
                    println!("Update cancelled.");
                }
                return Ok(0);
            }
        }
        match run_sync_with_progress(&engine, sc, ws, &opts, !args.json) {
            Ok(r) => {
                if r.skipped_conflicts > 0 {
                    has_conflicts = true;
                }
                reports.push(r);
            }
            Err(SkmError::UnknownSkill(_)) if multi_scope && args.id.is_some() => continue,
            Err(e) => {
                if let Some(target_id) = args.id.as_deref() {
                    return Err(enrich_global_scope_miss(
                        &engine,
                        e,
                        ArtifactKind::Skill,
                        target_id,
                        sc,
                        workspace_root.as_deref(),
                        "skm update",
                    ));
                }
                return Err(e);
            }
        }
    }
    if reports.is_empty()
        && let Some(target_id) = args.id
    {
        return Err(SkmError::UnknownSkill(target_id));
    }
    if args.json {
        if reports.len() == 1 {
            println!(
                "{}",
                serde_json::to_string_pretty(&reports[0]).map_err(|e| SkmError::Other(e.into()))?
            );
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(&reports).map_err(|e| SkmError::Other(e.into()))?
            );
        }
    } else {
        for r in &reports {
            print_sync_human(r);
        }
    }
    if let Some((manifest_path, target_id, ref_name)) = ref_change_target
        && !reports.is_empty()
    {
        set_skill_ref_in_manifest(&manifest_path, &target_id, &ref_name)?;
        let message = format!(
            "Set ref for '{target_id}' to '{ref_name}' in {}",
            manifest_path.display()
        );
        if args.json {
            eprintln!("{message}");
        } else {
            println!("{message}");
        }
        if has_conflicts {
            eprintln!(
                "Note: some targets had conflicts and were skipped; run `skm sync` after resolving them."
            );
        }
    }
    Ok(if has_conflicts { 2 } else { 0 })
}

/// Previews newly configured recipe installs that sync would execute and requires
/// confirmation before any external installer runs.
#[allow(clippy::too_many_arguments)]
fn confirm_new_recipe_installs(
    engine: &Engine,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    opts: &mut SyncOptions,
    interactive: bool,
    yes: bool,
    json: bool,
    preapproved_installs: &[(String, String)],
) -> Result<bool> {
    opts.approved_recipe_installs.clear();
    opts.approved_recipe_installs
        .extend(preapproved_installs.iter().cloned());
    let mut plan_opts = opts.clone();
    plan_opts.dry_run = true;
    // The real sync will fetch again if needed; avoid a duplicate network round-trip here.
    plan_opts.force_fetch = false;
    let plan_report = engine.sync(scope, workspace_root, &plan_opts)?;
    let ledger = OwnershipLedger::load(&engine.paths.ledger_file())?;
    let mut pending_installs = Vec::new();
    let mut pending_uninstalls = Vec::new();
    let mut previews = Vec::new();
    for op in &plan_report.plan.ops {
        let SyncOp::RunHookRecipe {
            hook_id,
            recipe_id,
            action,
            binary,
            command,
            agent_ids,
            touches,
            content_hash,
            managed_key,
            ..
        } = op
        else {
            continue;
        };
        if command.is_empty() {
            continue;
        }
        let entries: Vec<_> = [ArtifactKind::Hook, ArtifactKind::Recipe]
            .into_iter()
            .flat_map(|kind| ledger.entries_for_scope(scope, workspace_root, kind))
            .filter(|entry| {
                entry.strategy == DeployedStrategy::Recipe && entry.artifact_id == *hook_id
            })
            .collect();
        match action {
            RecipeAction::Install => {
                if opts
                    .approved_recipe_installs
                    .iter()
                    .any(|(approved_hook, approved_recipe)| {
                        approved_hook == hook_id && approved_recipe == recipe_id
                    })
                {
                    continue;
                }
                let legacy_hash = skm_core::adapters::hooks::recipe_content_hash_parts(
                    recipe_id, binary, command, scope, None,
                );
                if skm_core::engine::recipe_install_is_recorded(
                    &entries,
                    hook_id,
                    managed_key.as_deref(),
                    agent_ids,
                    content_hash,
                    &legacy_hash,
                ) {
                    continue;
                }
                pending_installs.push((hook_id.clone(), recipe_id.clone()));
                let mut preview = skm_core::engine::RecipeActionPreview {
                    recipe_id: recipe_id.clone(),
                    display_name: recipe_id.clone(),
                    binary: binary.clone(),
                    action: RecipeAction::Install,
                    scope,
                    steps: vec![skm_core::engine::RecipeStepPreview {
                        agent_ids: agent_ids.clone(),
                        command: command.clone(),
                        touches: touches.clone(),
                    }],
                    touches: touches.clone(),
                    category: None,
                    provides: Vec::new(),
                    dry_run_output: None,
                    undo_note: "Note: this external program edits agent config directly. Removing the recipe later (or pressing `u` in TUI Instant mode) runs its uninstall command, which may not revert manual edits.".to_string(),
                };
                if !yes
                    && let Ok(rich) = engine.preview_recipe_action(
                        scope,
                        workspace_root,
                        recipe_id,
                        RecipeAction::Install,
                    )
                {
                    preview.display_name = rich.display_name;
                    preview.category = rich.category;
                    preview.provides = rich.provides;
                    preview.dry_run_output = rich.dry_run_output;
                }
                previews.push(preview);
            }
            RecipeAction::Uninstall => {
                if opts.approved_recipe_uninstalls.iter().any(
                    |(approved_hook, approved_recipe, approved_cmd)| {
                        approved_hook == hook_id
                            && approved_recipe == recipe_id
                            && approved_cmd == command
                    },
                ) {
                    continue;
                }
                if skm_core::engine::recipe_uninstall_is_recorded(
                    &entries,
                    hook_id,
                    managed_key.as_deref(),
                    command,
                ) {
                    continue;
                }
                pending_uninstalls.push((hook_id.clone(), recipe_id.clone(), command.clone()));
                previews.push(skm_core::engine::RecipeActionPreview {
                    recipe_id: recipe_id.clone(),
                    display_name: recipe_id.clone(),
                    binary: binary.clone(),
                    action: RecipeAction::Uninstall,
                    scope,
                    steps: vec![skm_core::engine::RecipeStepPreview {
                        agent_ids: agent_ids.clone(),
                        command: command.clone(),
                        touches: touches.clone(),
                    }],
                    touches: touches.clone(),
                    category: None,
                    provides: Vec::new(),
                    dry_run_output: None,
                    undo_note: "Note: this uninstall command was not recorded in the ledger at install time and comes from the current recipe descriptor.".to_string(),
                });
            }
        }
    }
    if previews.is_empty() {
        return Ok(true);
    }
    let ansi = Ansi::stderr();
    if yes {
        for preview in &previews {
            if preview.action == RecipeAction::Uninstall {
                eprint!("{}", format_recipe_action_preview(preview, &ansi));
                eprintln!();
            }
        }
        opts.approved_recipe_installs.extend(pending_installs);
        opts.approved_recipe_uninstalls.extend(pending_uninstalls);
        return Ok(true);
    }
    for preview in &previews {
        eprint!("{}", format_recipe_action_preview(preview, &ansi));
        eprintln!();
    }
    let (err_noun, prompt_noun) = match (pending_installs.is_empty(), pending_uninstalls.is_empty())
    {
        (false, true) => (
            "newly configured or changed recipe install(s)",
            "recipe install(s)",
        ),
        (true, false) => (
            "unconfirmed fallback recipe uninstall(s)",
            "recipe uninstall(s)",
        ),
        _ => ("unconfirmed recipe action(s)", "recipe action(s)"),
    };
    if !interactive || json {
        return Err(SkmError::InvalidArgument(format!(
            "confirmation required before sync runs {} {err_noun}; review the preview above and re-run with `--yes` to allow them (if an earlier command already wrote your manifest, run `skm sync --yes` to apply it)",
            previews.len()
        )));
    }
    eprint!("Run {} external {prompt_noun}? [y/N]: ", previews.len());
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let answer = line.trim().to_ascii_lowercase();
    if answer == "y" || answer == "yes" {
        opts.approved_recipe_installs.extend(pending_installs);
        opts.approved_recipe_uninstalls.extend(pending_uninstalls);
        Ok(true)
    } else {
        Ok(false)
    }
}

fn format_recipe_action_preview(
    preview: &skm_core::engine::RecipeActionPreview,
    ansi: &Ansi,
) -> String {
    use skm_core::registry::sanitize_remote_text;
    use std::fmt::Write;

    let mut out = String::new();
    let verb = match preview.action {
        RecipeAction::Install => "Enable",
        RecipeAction::Uninstall => "Uninstall",
    };
    let scope_name = match preview.scope {
        LedgerScope::Global => "Global",
        LedgerScope::Project => "Project",
    };
    let kind_label =
        skm_core::recipes::recipe_kind_label(preview.category.as_deref(), &preview.provides);
    let noun = if matches!(kind_label.as_str(), "hook" | "hook recipe") {
        "external hook recipe".to_string()
    } else {
        format!("external {kind_label}")
    };
    let _ = writeln!(
        out,
        "{} ({scope_name} scope):",
        ansi.bold(&format!(
            "{verb} {noun} '{}'",
            sanitize_remote_text(&preview.display_name)
        ))
    );
    if !preview.provides.is_empty() {
        let _ = writeln!(
            out,
            "  Provides: {}",
            sanitize_remote_text(&preview.provides.join(", "))
        );
    }
    let _ = writeln!(out, "  Program: {}", sanitize_remote_text(&preview.binary));
    for step in &preview.steps {
        let agents = if step.agent_ids.is_empty() {
            String::new()
        } else {
            format!("[{}] ", step.agent_ids.join(", "))
        };
        let _ = writeln!(
            out,
            "  Command: {agents}{}",
            sanitize_remote_text(&step.command.join(" "))
        );
    }
    if preview.touches.is_empty() {
        let _ = writeln!(
            out,
            "  Files:   {}",
            ansi.dim("not declared by recipe — review the command above")
        );
    } else {
        let _ = writeln!(out, "  May modify:");
        for path in &preview.touches {
            let _ = writeln!(out, "    - {}", sanitize_remote_text(path));
        }
    }
    if let Some(output) = &preview.dry_run_output {
        let _ = writeln!(out, "  Dry-run output:");
        for line in skm_core::registry::sanitize_terminal_multiline(output).lines() {
            let _ = writeln!(out, "    {line}");
        }
    }
    let _ = writeln!(out, "  {}", ansi.dim(&preview.undo_note));
    out
}

fn confirm_recipe_action(
    preview: &skm_core::engine::RecipeActionPreview,
    interactive: bool,
    yes: bool,
) -> Result<bool> {
    if preview.steps.is_empty() {
        return Ok(true);
    }
    let ansi = Ansi::stderr();
    eprint!("{}", format_recipe_action_preview(preview, &ansi));
    if yes || !interactive {
        return Ok(true);
    }
    let prompt = match preview.action {
        RecipeAction::Install => "Run external recipe command and enable? [y/N]: ",
        RecipeAction::Uninstall => "Run external recipe uninstall command? [y/N]: ",
    };
    eprint!("\n{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

/// Runs `op(replace)`; on a skill ID conflict in an interactive session, asks before
/// running `op(true)`. `op` must only write an already-resolved plan, so the second
/// call writes what the prompt showed instead of re-resolving the source.
fn run_with_replace_confirm<T, F>(interactive: bool, replace: bool, mut op: F) -> Result<Option<T>>
where
    F: FnMut(bool) -> Result<T>,
{
    match op(replace) {
        Ok(val) => Ok(Some(val)),
        Err(SkmError::SkillIdConflict { conflicts }) if interactive && !replace => {
            if confirm_id_replacement(&conflicts, "Skill")? {
                Ok(Some(op(true)?))
            } else {
                Ok(None)
            }
        }
        Err(SkmError::SubagentIdConflict { conflicts }) if interactive && !replace => {
            if confirm_id_replacement(&conflicts, "Subagent")? {
                Ok(Some(op(true)?))
            } else {
                Ok(None)
            }
        }
        Err(err) => Err(err),
    }
}

fn confirm_id_replacement(
    conflicts: &[skm_core::error::SkillSourceConflict],
    label: &str,
) -> Result<bool> {
    let mut err = std::io::stderr();
    let lower = label.to_ascii_lowercase();
    if conflicts.len() == 1 {
        let c = &conflicts[0];
        writeln!(
            err,
            "{label} '{}' already exists from a different source:\n  current: {}\n  new:     {}",
            c.skill_id, c.existing_source, c.new_source
        )?;
    } else {
        writeln!(
            err,
            "{label}(s) already exist from different sources: {}",
            conflicts.len()
        )?;
        for c in conflicts {
            writeln!(
                err,
                "  - '{}':\n      current: {}\n      new:     {}",
                c.skill_id, c.existing_source, c.new_source
            )?;
        }
    }
    write!(err, "Replace existing {lower} entry? [y/N]: ")?;
    err.flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let trimmed = line.trim();
    Ok(trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes"))
}

fn prompt_select_subagents(
    source: &str,
    candidates: &[SourceSubagentCandidate],
) -> Result<Option<Vec<SourceSubagentCandidate>>> {
    let mut err = std::io::stderr();
    writeln!(err, "Found {} subagents in {source}:", candidates.len())?;
    for (idx, c) in candidates.iter().enumerate() {
        let folder = c
            .rel_subpath
            .rsplit_once('/')
            .map(|(dir, _)| dir)
            .unwrap_or(".");
        let desc = c
            .description
            .as_deref()
            .map(|d| d.chars().filter(|ch| !ch.is_control()).collect::<String>())
            .filter(|d| !d.trim().is_empty())
            .map(|d| format!(" — {d}"))
            .unwrap_or_default();
        writeln!(err, "  {:>2}. {} ({}){}", idx + 1, c.id, folder, desc)?;
    }
    write!(
        err,
        "Select subagents (numbers/IDs separated by commas, Enter for all, q to cancel): "
    )?;
    err.flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let trimmed = input.trim();
    if trimmed.eq_ignore_ascii_case("q")
        || trimmed.eq_ignore_ascii_case("quit")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return Ok(None);
    }
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") || trimmed == "*" {
        return Ok(Some(candidates.to_vec()));
    }
    let mut selected = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for token in trimmed.split([',', ' ']).filter(|s| !s.is_empty()) {
        if let Ok(num) = token.parse::<usize>() {
            if num == 0 || num > candidates.len() {
                return Err(SkmError::InvalidArgument(format!(
                    "selection '{token}' out of range (1..={})",
                    candidates.len()
                )));
            }
            if seen.insert(num - 1) {
                selected.push(candidates[num - 1].clone());
            }
        } else if let Some((idx, c)) = candidates
            .iter()
            .enumerate()
            .find(|(_, c)| c.id.eq_ignore_ascii_case(token) || c.rel_subpath == token)
        {
            if seen.insert(idx) {
                selected.push(c.clone());
            }
        } else {
            return Err(SkmError::UnknownSubagent(token.to_string()));
        }
    }
    if selected.is_empty() {
        Ok(None)
    } else {
        Ok(Some(selected))
    }
}

fn prompt_select_skills(
    source: &str,
    candidates: &[skm_core::engine::SourceSkillCandidate],
) -> Result<Option<Vec<skm_core::engine::SourceSkillCandidate>>> {
    let mut err = std::io::stderr();
    writeln!(err, "Found {} skills in {source}:", candidates.len())?;
    for (idx, c) in candidates.iter().enumerate() {
        let desc = c
            .description
            .as_deref()
            .map(|d| d.chars().filter(|ch| !ch.is_control()).collect::<String>())
            .filter(|d| !d.trim().is_empty())
            .map(|d| format!(" — {d}"))
            .unwrap_or_default();
        writeln!(err, "  {:>2}. {}{}", idx + 1, c.name, desc)?;
    }
    write!(
        err,
        "Select skills (numbers/names separated by commas, Enter for all, q to cancel): "
    )?;
    err.flush()?;

    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let trimmed = input.trim();
    if trimmed.eq_ignore_ascii_case("q")
        || trimmed.eq_ignore_ascii_case("quit")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return Ok(None);
    }
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") || trimmed == "*" {
        return Ok(Some(candidates.to_vec()));
    }

    let mut selected = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for token in trimmed.split([',', ' ']).filter(|s| !s.is_empty()) {
        if let Ok(num) = token.parse::<usize>() {
            if num == 0 || num > candidates.len() {
                return Err(SkmError::InvalidArgument(format!(
                    "selection '{token}' out of range (1..={})",
                    candidates.len()
                )));
            }
            if seen.insert(num - 1) {
                selected.push(candidates[num - 1].clone());
            }
        } else if let Some((idx, c)) = candidates
            .iter()
            .enumerate()
            .find(|(_, c)| c.name.eq_ignore_ascii_case(token) || c.rel_subpath == token)
        {
            if seen.insert(idx) {
                selected.push(c.clone());
            }
        } else {
            return Err(SkmError::UnknownSkill(token.to_string()));
        }
    }
    if selected.is_empty() {
        Ok(None)
    } else {
        Ok(Some(selected))
    }
}

fn resolve_target_scopes(
    scope: Option<ScopeArg>,
    workspace_root: Option<&Path>,
) -> Result<Vec<LedgerScope>> {
    match scope {
        Some(ScopeArg::Global) => Ok(vec![LedgerScope::Global]),
        Some(ScopeArg::Project) => {
            if workspace_root.is_none() {
                return Err(SkmError::InvalidArgument(
                    "no skm.toml found in current directory or ancestors (run `skm init` first)"
                        .into(),
                ));
            }
            Ok(vec![LedgerScope::Project])
        }
        Some(ScopeArg::All) => {
            let mut out = vec![LedgerScope::Global];
            if workspace_root.is_some() {
                out.push(LedgerScope::Project);
            }
            Ok(out)
        }
        None => {
            if workspace_root.is_some() {
                Ok(vec![LedgerScope::Project])
            } else {
                Ok(vec![LedgerScope::Global])
            }
        }
    }
}

fn inspect_skill_resolved(
    engine: &Engine,
    id: &str,
    global: bool,
    workspace_root: Option<&Path>,
) -> Result<SkillInspection> {
    if global || workspace_root.is_none() {
        return engine.inspect_skill(LedgerScope::Global, None, id);
    }
    match engine.inspect_skill(LedgerScope::Project, workspace_root, id) {
        Ok(found) => Ok(found),
        Err(SkmError::UnknownSkill(_)) => engine.inspect_skill(LedgerScope::Global, None, id),
        Err(err) => Err(err),
    }
}

fn format_skill_inspection(info: &SkillInspection, include_content: bool, ansi: &Ansi) -> String {
    use skm_core::registry::{sanitize_remote_text, sanitize_terminal_multiline};
    use std::fmt::Write;

    let mut out = String::new();
    let clean_id = sanitize_remote_text(&info.id);
    let heading = match info
        .name
        .as_deref()
        .map(sanitize_remote_text)
        .filter(|n| !n.is_empty())
    {
        Some(name) if name != clean_id => format!("{} ({clean_id})", ansi.bold(&name)),
        _ => ansi.bold(&clean_id),
    };
    let _ = writeln!(out, "Skill:       {heading}");

    if !info.enabled {
        let _ = writeln!(
            out,
            "Status:      disabled (`enabled = false`; run `skm enable {clean_id}` to re-enable)"
        );
    }

    if let Some(desc) = info
        .description
        .as_deref()
        .map(sanitize_remote_text)
        .filter(|d| !d.is_empty())
    {
        let _ = writeln!(out, "Description: {desc}");
    }

    let mut scope_text = scope_desc(info.scope, info.workspace_root.as_deref());
    if info.is_local_override {
        scope_text.push_str(" (skm.local.toml)");
    }
    let _ = writeln!(out, "Scope:       {scope_text}");

    let origin_text = match info.origin.as_str() {
        "registry" => match &info.registry {
            Some(reg) => format!("registry ({})", sanitize_remote_text(reg)),
            None => "registry".to_string(),
        },
        "preset" => match &info.from_preset {
            Some(preset) => format!("preset ({})", sanitize_remote_text(preset)),
            None => "preset".to_string(),
        },
        other => sanitize_remote_text(other),
    };
    let _ = writeln!(out, "Origin:      {origin_text}");

    if let Some(source) = &info.source {
        let readable = if info.origin == "local" {
            sanitize_remote_text(source)
        } else {
            sanitize_remote_text(&shorten_source(source))
        };
        let mut parts = vec![readable];
        if let Some(r) = &info.ref_name {
            parts.push(format!("ref: {}", sanitize_remote_text(r)));
        }
        if let Some(sub) = &info.subpath {
            parts.push(format!("subpath: {}", sanitize_remote_text(sub)));
        }
        if let Some(author) = &info.author {
            parts.push(format!("author: {}", sanitize_remote_text(author)));
        }
        if let Some(commit) = &info.locked_commit {
            let short: String = commit.chars().take(10).collect();
            parts.push(format!("commit: {}", sanitize_remote_text(&short)));
        }
        let _ = writeln!(out, "Source:      {}", parts.join("  "));
    }

    let mut agents_text = sanitize_remote_text(&format_agent_selection(&info.agents));
    if !info.active_agents.is_empty() {
        let clean_active: Vec<String> = info
            .active_agents
            .iter()
            .map(|a| sanitize_remote_text(a))
            .collect();
        agents_text.push_str(&format!(" (active: {})", clean_active.join(", ")));
    }
    let _ = writeln!(out, "Agents:      {agents_text}");

    if !info.files.is_empty() {
        let clean_files: Vec<String> = info.files.iter().map(|f| sanitize_remote_text(f)).collect();
        if clean_files.len() <= 3 && info.files_truncated == 0 {
            let _ = writeln!(out, "Files:       {}", clean_files.join(", "));
        } else {
            let total = clean_files.len() + info.files_truncated;
            let _ = writeln!(out, "Files ({total}):");
            for f in &clean_files {
                let _ = writeln!(out, "  - {f}");
            }
            if info.files_truncated > 0 {
                let _ = writeln!(out, "  … and {} more file(s)", info.files_truncated);
            }
        }
    }

    if let Some(err) = &info.parse_error {
        let _ = writeln!(
            out,
            "Warning:     frontmatter parse error: {}",
            sanitize_remote_text(err)
        );
    }

    if include_content {
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", ansi.dim("--- SKILL.md ---"));
        match &info.skill_md {
            Some(md) => {
                let sanitized = sanitize_terminal_multiline(md);
                out.push_str(&sanitized);
                if !sanitized.ends_with('\n') {
                    out.push('\n');
                }
            }
            None => {
                let _ = writeln!(
                    out,
                    "(SKILL.md not materialized yet — run `skm sync` to fetch)"
                );
            }
        }
    }
    out
}

fn validate_registry_source_id(id: &str) -> Result<()> {
    let id = id.trim();
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(SkmError::InvalidArgument(format!(
            "invalid registry source ID '{id}': use letters, digits, '-' or '_'"
        )));
    }
    Ok(())
}

fn set_registry_source_enabled(
    config: &mut GlobalConfig,
    paths: &AppPaths,
    id: &str,
    enable: bool,
) -> Result<()> {
    let id = id.trim();
    let Some(source) = config.registries.sources.iter_mut().find(|s| s.id == id) else {
        return Err(SkmError::InvalidArgument(format!(
            "unknown registry source '{id}'"
        )));
    };
    source.enabled = enable;
    config.save(paths)?;
    println!(
        "Registry source '{id}' {}.",
        if enable { "enabled" } else { "disabled" }
    );
    Ok(())
}

fn run_registry_command(paths: &AppPaths, action: RegistryCommands) -> Result<i32> {
    let mut config = GlobalConfig::load(paths)?;
    let config_path = paths.config_file();
    match action {
        RegistryCommands::List { json } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&config.registries)
                        .map_err(|e| SkmError::Other(e.into()))?
                );
            } else {
                println!(
                    "Public community index: {}",
                    if skm_core::registry::public_index_effective(&config.registries) {
                        "enabled"
                    } else if config.registries.enable_public {
                        "disabled (no enabled community source)"
                    } else {
                        "disabled"
                    }
                );
                println!(
                    "{:<16} {:<12} {:<8} {:<44} REF",
                    "ID", "PROVIDER", "ENABLED", "URL"
                );
                for source in &config.registries.sources {
                    println!(
                        "{:<16} {:<12} {:<8} {:<44} {}",
                        source.id,
                        source.provider,
                        if source.enabled { "yes" } else { "no" },
                        source.url,
                        source.ref_name.as_deref().unwrap_or("-")
                    );
                }
            }
        }
        RegistryCommands::Add {
            id,
            provider,
            url,
            ref_name,
            disabled,
        } => {
            let id = id.trim();
            validate_registry_source_id(id)?;
            if config.registries.sources.iter().any(|s| s.id == id) {
                return Err(SkmError::InvalidArgument(format!(
                    "registry source '{id}' already exists; use enable/disable or remove it first"
                )));
            }
            let provider = provider.trim();
            validate_registry_provider(provider, id, Some(&config_path))?;
            if ref_name.is_some()
                && !matches!(
                    provider.to_ascii_lowercase().as_str(),
                    "static_git" | "git" | "git_catalog"
                )
            {
                return Err(SkmError::InvalidArgument(
                    "--ref is only supported for Git-backed registry providers (static_git)".into(),
                ));
            }
            let url = url.trim();
            if url.is_empty() {
                return Err(SkmError::InvalidArgument(
                    "registry URL cannot be empty".into(),
                ));
            }
            config.registries.sources.push(RegistrySourceConfig {
                id: id.to_string(),
                provider: provider.to_string(),
                url: url.to_string(),
                ref_name: ref_name
                    .map(|r| r.trim().to_string())
                    .filter(|r| !r.is_empty()),
                enabled: !disabled,
            });
            config.save(paths)?;
            println!("Added registry source '{id}' ({provider}); run `skm search` to query it.");
        }
        RegistryCommands::Remove { id } => {
            let id = id.trim();
            let before = config.registries.sources.len();
            config.registries.sources.retain(|s| s.id != id);
            if config.registries.sources.len() == before {
                return Err(SkmError::InvalidArgument(format!(
                    "unknown registry source '{id}'"
                )));
            }
            config.save(paths)?;
            println!("Removed registry source '{id}'.");
        }
        RegistryCommands::Enable { id } => {
            set_registry_source_enabled(&mut config, paths, &id, true)?;
        }
        RegistryCommands::Disable { id } => {
            set_registry_source_enabled(&mut config, paths, &id, false)?;
        }
        RegistryCommands::Public { state } => {
            let value = state.trim().to_ascii_lowercase();
            let enabled = match value.as_str() {
                "on" | "true" | "1" | "enable" | "enabled" => true,
                "off" | "false" | "0" | "disable" | "disabled" => false,
                _ => {
                    return Err(SkmError::InvalidArgument(format!(
                        "invalid public index state '{state}': use 'on' or 'off'"
                    )));
                }
            };
            config.registries.enable_public = enabled;
            config.save(paths)?;
            println!(
                "Public community index {}.",
                if enabled { "enabled" } else { "disabled" }
            );
        }
    }
    Ok(0)
}

fn run_preset_command(
    paths: &AppPaths,
    workspace_root: Option<&Path>,
    action: PresetCommands,
) -> Result<i32> {
    match action {
        PresetCommands::List {
            scope,
            global,
            json,
        } => {
            let effective_scope = if global {
                Some(ScopeArg::Global)
            } else {
                scope
            };
            let scopes = resolve_target_scopes(effective_scope, workspace_root)?;
            let mut rows: Vec<serde_json::Value> = Vec::new();
            for sc in scopes {
                let (base_path, local_path) = match sc {
                    LedgerScope::Global => (
                        paths.global_manifest_file(),
                        Some(paths.global_local_manifest_file()),
                    ),
                    LedgerScope::Project => {
                        let ws = workspace_root.unwrap_or(Path::new("."));
                        (ws.join("skm.toml"), Some(ws.join("skm.local.toml")))
                    }
                };
                for (manifest_label, path) in [("base", Some(base_path)), ("local", local_path)] {
                    let Some(path) = path.filter(|p| p.is_file()) else {
                        continue;
                    };
                    let manifest = Manifest::load(&path)?;
                    for (id, spec) in manifest.presets {
                        rows.push(serde_json::json!({
                            "scope": match sc { LedgerScope::Global => "global", LedgerScope::Project => "project" },
                            "manifest": manifest_label,
                            "manifest_path": path.display().to_string(),
                            "id": id,
                            "source": spec.source,
                            "ref": spec.ref_name,
                            "path": spec.path,
                        }));
                    }
                }
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rows).map_err(|e| SkmError::Other(e.into()))?
                );
            } else if rows.is_empty() {
                println!("No presets installed in this scope.");
            } else {
                println!(
                    "{:<8} {:<7} {:<16} {:<44} {:<12} PATH",
                    "SCOPE", "FROM", "ID", "SOURCE", "REF"
                );
                for row in &rows {
                    println!(
                        "{:<8} {:<7} {:<16} {:<44} {:<12} {}",
                        row["scope"].as_str().unwrap_or(""),
                        row["manifest"].as_str().unwrap_or(""),
                        row["id"].as_str().unwrap_or(""),
                        row["source"].as_str().unwrap_or(""),
                        row["ref"].as_str().unwrap_or("-"),
                        row["path"].as_str().unwrap_or("")
                    );
                }
            }
        }
        PresetCommands::Remove {
            id,
            global,
            no_sync,
        } => {
            let scope = if global || workspace_root.is_none() {
                LedgerScope::Global
            } else {
                LedgerScope::Project
            };
            let (base_manifest, local_manifest) = match scope {
                LedgerScope::Global => (
                    paths.global_manifest_file(),
                    paths.global_local_manifest_file(),
                ),
                LedgerScope::Project => {
                    let ws = workspace_root.unwrap();
                    (ws.join("skm.toml"), ws.join("skm.local.toml"))
                }
            };
            let removed_base = remove_preset_from_manifest(&base_manifest, &id)?;
            let removed_local = remove_preset_from_manifest(&local_manifest, &id)?;
            if !removed_base && !removed_local {
                return Err(SkmError::InvalidArgument(format!(
                    "unknown preset '{id}' in {} or {}",
                    base_manifest.display(),
                    local_manifest.display()
                )));
            }
            if removed_base {
                println!("Removed preset '{id}' from {}", base_manifest.display());
            }
            if removed_local {
                println!("Removed preset '{id}' from {}", local_manifest.display());
            }
            if !no_sync {
                let engine = Engine::open(paths.clone())?;
                let ws = if scope == LedgerScope::Project {
                    workspace_root
                } else {
                    None
                };
                let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                let mut sync_opts = SyncOptions::default();
                if !confirm_new_recipe_installs(
                    &engine,
                    scope,
                    ws,
                    &mut sync_opts,
                    interactive,
                    false,
                    false,
                    &[],
                )? {
                    println!("Cancelled.");
                    return Ok(0);
                }
                let report = run_sync_with_progress(&engine, scope, ws, &sync_opts, true)?;
                print_sync_human(&report);
                if report.skipped_conflicts > 0 {
                    return Ok(2);
                }
            }
        }
    }
    Ok(0)
}

fn run_new_command(
    paths: &AppPaths,
    workspace_root: Option<&Path>,
    name: &str,
    global: bool,
    no_sync: bool,
) -> Result<i32> {
    let skill_id = name.trim();
    skm_core::store::validate_skill_id(skill_id)?;
    let scope = if global || workspace_root.is_none() {
        LedgerScope::Global
    } else {
        LedgerScope::Project
    };
    let base_dir = match scope {
        LedgerScope::Global => paths.config_dir.clone(),
        LedgerScope::Project => workspace_root.unwrap().to_path_buf(),
    };
    let parent = base_dir.join(if scope == LedgerScope::Project {
        "skills"
    } else {
        "local-skills"
    });
    let dest = parent.join(skill_id);
    if dest.exists() {
        return Err(SkmError::InvalidArgument(format!(
            "skill directory already exists: {}",
            dest.display()
        )));
    }
    let manifest_path = match scope {
        LedgerScope::Global => paths.global_manifest_file(),
        LedgerScope::Project => base_dir.join("skm.toml"),
    };
    let local_manifest_path = match scope {
        LedgerScope::Global => paths.global_local_manifest_file(),
        LedgerScope::Project => base_dir.join("skm.local.toml"),
    };
    for path in [&manifest_path, &local_manifest_path] {
        if !path.is_file() {
            continue;
        }
        let manifest = Manifest::load(path)?;
        if manifest.skills.contains_key(skill_id) {
            return Err(SkmError::InvalidArgument(format!(
                "skill '{skill_id}' already exists in {}; use `skm fork {skill_id}` to customize an existing skill or choose another name",
                path.display()
            )));
        }
    }
    // Best-effort check for skills coming from cached presets; uncached presets are
    // caught by the manifest/local checks above or during sync.
    match Engine::open(paths.clone()) {
        Ok(engine) => match engine.resolved_manifest_cached(scope, workspace_root) {
            Ok(resolved) if resolved.skills.contains_key(skill_id) => {
                return Err(SkmError::InvalidArgument(format!(
                    "skill '{skill_id}' is already provided by a preset or existing manifest entry; choose another name"
                )));
            }
            Ok(_) => {}
            Err(err) => {
                eprintln!(
                    "Warning: could not check preset-provided skill IDs for '{skill_id}': {err}"
                );
            }
        },
        Err(err) => {
            eprintln!("Warning: could not check preset-provided skill IDs for '{skill_id}': {err}");
        }
    }
    std::fs::create_dir_all(&dest)?;
    let content = format!(
        "---\nname: {skill_id}\ndescription: Describe what this skill does and when to use it\n---\n\n# {skill_id}\n\nTODO: Add instructions for the agent.\n"
    );
    let skill_md = dest.join("SKILL.md");
    std::fs::write(&skill_md, content)?;
    let rel_path = if scope == LedgerScope::Project {
        format!("./skills/{skill_id}")
    } else {
        format!("./local-skills/{skill_id}")
    };
    if let Err(err) = upsert_skill_in_manifest(
        &manifest_path,
        skill_id,
        &SkillSpec {
            path: Some(rel_path),
            link_mode: Some(LocalLinkMode::Direct),
            ..Default::default()
        },
    ) {
        let _ = std::fs::remove_dir_all(&dest);
        return Err(err);
    }
    println!(
        "Created local skill '{skill_id}' at {}.\nEdit it with `skm edit {skill_id}` (or set $EDITOR and edit the file directly).",
        skill_md.display()
    );
    if !no_sync {
        let engine = Engine::open(paths.clone())?;
        let ws = if scope == LedgerScope::Project {
            workspace_root
        } else {
            None
        };
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        let mut sync_opts = SyncOptions::default();
        if !confirm_new_recipe_installs(
            &engine,
            scope,
            ws,
            &mut sync_opts,
            interactive,
            false,
            false,
            &[],
        )? {
            println!("Cancelled.");
            return Ok(0);
        }
        let report = run_sync_with_progress(&engine, scope, ws, &sync_opts, true)?;
        print_sync_human(&report);
        if report.skipped_conflicts > 0 {
            return Ok(2);
        }
    }
    Ok(0)
}

fn run_set_skill_pinned(
    paths: &AppPaths,
    workspace_root: Option<&Path>,
    id: &str,
    global: bool,
    pinned: bool,
) -> Result<i32> {
    let scope = if global || workspace_root.is_none() {
        LedgerScope::Global
    } else {
        LedgerScope::Project
    };
    let manifest_path = match scope {
        LedgerScope::Global => paths.global_manifest_file(),
        LedgerScope::Project => workspace_root.unwrap().join("skm.toml"),
    };
    let manifest = Manifest::load(&manifest_path)?;
    if !manifest.skills.contains_key(id) {
        return Err(SkmError::UnknownSkill(id.to_string()));
    }
    set_skill_pinned_in_manifest(&manifest_path, id, pinned)?;
    println!(
        "{} skill '{id}' in {}",
        if pinned { "Pinned" } else { "Unpinned" },
        manifest_path.display()
    );
    Ok(0)
}

fn entry_config_format(
    entry: &skm_core::ledger::LedgerEntry,
    agents: &[ResolvedAgent],
) -> ConfigFormat {
    for id in &entry.agent_ids {
        if let Some(agent) = agents.iter().find(|a| a.id() == id)
            && let Some(fmt) = match entry.artifact_kind {
                ArtifactKind::Mcp => agent.mcp_format_for_scope(entry.scope),
                _ => None,
            }
        {
            return fmt;
        }
    }
    match entry.target_path.extension().and_then(|e| e.to_str()) {
        Some("toml") => ConfigFormat::Toml,
        Some("jsonc") => ConfigFormat::Jsonc,
        _ => {
            if entry
                .agent_ids
                .iter()
                .any(|id| matches!(id.as_str(), "opencode" | "windsurf" | "zed"))
            {
                ConfigFormat::Jsonc
            } else {
                ConfigFormat::Json
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UninstallDirKind {
    Config,
    Data,
    Cache,
}

impl UninstallDirKind {
    fn all() -> [Self; 3] {
        [Self::Config, Self::Data, Self::Cache]
    }

    fn label(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Data => "data",
            Self::Cache => "cache",
        }
    }

    fn env_var(self) -> &'static str {
        match self {
            Self::Config => "SKM_CONFIG_DIR",
            Self::Data => "SKM_DATA_DIR",
            Self::Cache => "SKM_CACHE_DIR",
        }
    }

    fn path(self, paths: &AppPaths) -> &Path {
        match self {
            Self::Config => &paths.config_dir,
            Self::Data => &paths.data_dir,
            Self::Cache => &paths.cache_dir,
        }
    }

    fn known_files(self) -> &'static [&'static str] {
        match self {
            // Avoid generic names like config.toml so an unrelated directory (e.g. ~/.cargo)
            // cannot masquerade as an skm directory.
            Self::Config => &["skm.toml", "skm.local.toml", "skm.lock", "skm.local.lock"],
            Self::Data => &["state.json", "state.json.bak"],
            Self::Cache => &[],
        }
    }

    fn known_dirs(self) -> &'static [&'static str] {
        match self {
            Self::Config => &[],
            Self::Data => &[],
            Self::Cache => &["git", "registries", "subagent-renders"],
        }
    }
}

fn dir_matches_env_override(var: &str, dir: &Path) -> bool {
    std::env::var(var)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .is_some_and(|value| PathBuf::from(value) == dir)
}

/// Returns true when an env-overridden directory carries a marker, recognizable skm-owned
/// files, or is empty (nothing to lose). Default skm directories are not required to carry
/// these; they are already trusted by their OS-standard location.
fn uninstall_dir_looks_skm_owned(kind: UninstallDirKind, dir: &Path) -> bool {
    if std::fs::symlink_metadata(dir.join(".skm-owned"))
        .is_ok_and(|meta| meta.file_type().is_file())
    {
        return true;
    }
    if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none()) {
        return true;
    }
    if kind
        .known_files()
        .iter()
        .any(|name| dir.join(name).is_file())
    {
        return true;
    }
    kind.known_dirs().iter().any(|name| dir.join(name).is_dir())
}

fn validate_uninstall_dirs(paths: &AppPaths) -> Result<()> {
    let overridden: Vec<UninstallDirKind> = UninstallDirKind::all()
        .into_iter()
        .filter(|kind| dir_matches_env_override(kind.env_var(), kind.path(paths)))
        .collect();
    validate_uninstall_dirs_impl(paths, &overridden)
}

fn validate_uninstall_dirs_impl(paths: &AppPaths, overridden: &[UninstallDirKind]) -> Result<()> {
    let dirs: Vec<(UninstallDirKind, PathBuf)> = UninstallDirKind::all()
        .into_iter()
        .filter(|kind| kind.path(paths).exists())
        .map(|kind| {
            let dir = kind.path(paths);
            (
                kind,
                std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()),
            )
        })
        .collect();
    let home =
        skm_core::config::home_dir().map(|home| std::fs::canonicalize(&home).unwrap_or(home));
    for (kind, dir) in &dirs {
        let label = kind.label();
        if dir.parent().is_none() {
            return Err(SkmError::InvalidArgument(format!(
                "refusing to remove skm {label} directory {}: it is a filesystem root",
                dir.display()
            )));
        }
        if let Some(home) = &home {
            if dir == home {
                return Err(SkmError::InvalidArgument(format!(
                    "refusing to remove skm {label} directory {}: it is your home directory",
                    dir.display()
                )));
            }
            if home.starts_with(dir) {
                return Err(SkmError::InvalidArgument(format!(
                    "refusing to remove skm {label} directory {}: it contains your home directory {}",
                    dir.display(),
                    home.display()
                )));
            }
        }
        for (other_kind, other) in &dirs {
            if other != dir && other.starts_with(dir) {
                return Err(SkmError::InvalidArgument(format!(
                    "refusing to remove skm {label} directory {}: it contains skm {} directory {}",
                    dir.display(),
                    other_kind.label(),
                    other.display()
                )));
            }
        }
        if overridden.contains(kind) && !uninstall_dir_looks_skm_owned(*kind, dir) {
            let var = kind.env_var();
            return Err(SkmError::InvalidArgument(format!(
                "refusing to remove overridden skm {label} directory {} ({var} is set): it does not look skm-owned (no .skm-owned marker or known skm files). Unset {var} or remove the directory manually if intended",
                dir.display()
            )));
        }
    }
    Ok(())
}

fn run_uninstall_command(
    paths: &AppPaths,
    workspace_root: Option<&Path>,
    keep_files: bool,
    force: bool,
    yes: bool,
    dry_run: bool,
) -> Result<i32> {
    let ledger_path = paths.ledger_file();
    let ledger = OwnershipLedger::load(&ledger_path)?;
    let engine = Engine::open(paths.clone())?;
    let agents = probe_agents(paths, &engine.config, workspace_root)?;
    if !keep_files {
        validate_uninstall_dirs(paths)?;
    }
    let recipe_count = ledger
        .entries
        .iter()
        .filter(|entry| entry.strategy == DeployedStrategy::Recipe)
        .count();
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if !dry_run && !yes {
        if interactive {
            let dirs: Vec<String> = [
                ("config", &paths.config_dir),
                ("data", &paths.data_dir),
                ("cache", &paths.cache_dir),
            ]
            .into_iter()
            .filter(|(_, dir)| dir.exists())
            .map(|(label, dir)| format!("{label} {}", dir.display()))
            .collect();
            let recipes = if recipe_count > 0 {
                format!(" and run {recipe_count} recipe uninstall command(s)")
            } else {
                String::new()
            };
            let detail = if keep_files || dirs.is_empty() {
                format!("Unlink all skm-managed deployments{recipes}? [y/N]: ")
            } else {
                format!(
                    "Unlink all skm-managed deployments{recipes} and remove skm directories ({})? [y/N]: ",
                    dirs.join(", ")
                )
            };
            eprint!("{detail}");
            std::io::stderr().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                println!("Cancelled.");
                return Ok(0);
            }
        } else {
            return Err(SkmError::InvalidArgument(
                "pass --yes to confirm uninstall in non-interactive mode".into(),
            ));
        }
    }

    let ansi = Ansi::stdout();
    let mut removed_targets = 0usize;
    let mut removed_configs = 0usize;
    let mut failed = 0usize;
    let mut skipped_modified = 0usize;
    let mut kept_entries: Vec<skm_core::ledger::LedgerEntry> = Vec::new();
    for entry in &ledger.entries {
        match entry.strategy {
            DeployedStrategy::ConfigPatch => {
                let Some(mkey) = entry.managed_key.as_deref() else {
                    failed += 1;
                    eprintln!(
                        "Warning: skipping config entry '{}' in {} because it has no managed key",
                        entry.artifact_id,
                        entry.target_path.display()
                    );
                    continue;
                };
                let format = entry_config_format(entry, &agents);
                let ops = entry
                    .managed_value_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                    .and_then(|v| {
                        let key = v.get("array_key")?.as_str()?.to_string();
                        let match_json = v.get("item_json")?.as_str()?.to_string();
                        Some(vec![PatchOp::RemoveArrayItem { key, match_json }])
                    })
                    .unwrap_or_else(|| {
                        vec![PatchOp::RemoveKey {
                            key: mkey.to_string(),
                        }]
                    });
                if dry_run {
                    println!(
                        "  {} config entry {} in {}",
                        ansi.cyan("would remove"),
                        entry.artifact_id,
                        entry.target_path.display()
                    );
                } else if entry.target_path.exists() {
                    let result = (|| -> Result<()> {
                        let patcher = patcher_for_format(format);
                        let diff = patcher.plan_patch(&entry.target_path, &ops)?;
                        if diff.is_changed() {
                            patcher.apply_patch(&entry.target_path, &diff)?;
                        }
                        Ok(())
                    })();
                    match result {
                        Ok(()) => {
                            removed_configs += 1;
                            println!(
                                "  {} config entry {} in {}",
                                ansi.green("Removed"),
                                entry.artifact_id,
                                entry.target_path.display()
                            );
                        }
                        Err(err) => {
                            failed += 1;
                            kept_entries.push(entry.clone());
                            eprintln!(
                                "Warning: could not remove config entry {} from {}: {err}; leaving its ledger entry for a retry",
                                entry.artifact_id,
                                entry.target_path.display()
                            );
                        }
                    }
                }
            }
            DeployedStrategy::Recipe => {
                let meta = entry
                    .managed_value_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
                let cmd: Vec<String> = meta
                    .as_ref()
                    .and_then(|v| v.get("uninstall_cmd"))
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let working_dir = meta
                    .as_ref()
                    .and_then(|v| v.get("working_dir"))
                    .and_then(|v| v.as_str())
                    .map(PathBuf::from);
                if !cmd.is_empty() {
                    if dry_run {
                        println!(
                            "  {} recipe {}: {}",
                            ansi.cyan("would run"),
                            entry.artifact_id,
                            cmd.join(" ")
                        );
                    } else {
                        let mut c = std::process::Command::new(&cmd[0]);
                        c.args(&cmd[1..]);
                        if let Some(dir) = working_dir {
                            c.current_dir(dir);
                        }
                        match c.status() {
                            Ok(status) if status.success() => {
                                removed_targets += 1;
                                println!(
                                    "  {} recipe {} ({})",
                                    ansi.green("Uninstalled"),
                                    entry.artifact_id,
                                    cmd.join(" ")
                                );
                            }
                            _ => {
                                failed += 1;
                                kept_entries.push(entry.clone());
                                eprintln!(
                                    "Warning: recipe uninstall for {} failed; leaving its ledger entry for a retry",
                                    entry.artifact_id
                                );
                            }
                        }
                    }
                }
            }
            _ => {
                let has_local_edits = if entry.artifact_kind == ArtifactKind::Subagent {
                    skm_core::adapters::subagents::subagent_target_edit_state(
                        &entry.target_path,
                        entry.strategy,
                        &entry.content_hash,
                    ) != skm_core::adapters::subagents::SubagentTargetEditState::Clean
                } else {
                    entry.strategy == DeployedStrategy::Copy
                        && entry.target_path.exists()
                        && skm_core::store::hash_directory(&entry.target_path)
                            .map(|actual| actual != entry.content_hash)
                            .unwrap_or(true)
                };
                if !force && has_local_edits {
                    skipped_modified += 1;
                    if dry_run {
                        println!(
                            "  {} deployment {} (local modifications or unreadable; pass --force to remove)",
                            ansi.yellow("would skip"),
                            entry.target_path.display()
                        );
                    } else {
                        kept_entries.push(entry.clone());
                        eprintln!(
                            "Warning: managed copy at {} has local modifications or could not be read; skipping (pass --force to remove it)",
                            entry.target_path.display()
                        );
                    }
                    continue;
                }
                if dry_run {
                    println!(
                        "  {} deployment {}",
                        ansi.cyan("would remove"),
                        entry.target_path.display()
                    );
                    continue;
                }
                match skm_core::engine::deployer::remove_managed_target(
                    &entry.target_path,
                    entry.strategy,
                ) {
                    Ok(()) => {
                        removed_targets += 1;
                        println!(
                            "  {} deployment {}",
                            ansi.green("Removed"),
                            entry.target_path.display()
                        );
                    }
                    Err(err) => {
                        failed += 1;
                        kept_entries.push(entry.clone());
                        eprintln!(
                            "Warning: could not remove deployment {}: {err}; leaving its ledger entry for a retry",
                            entry.target_path.display()
                        );
                    }
                }
            }
        }
    }
    if dry_run {
        if !keep_files {
            for (label, dir) in [
                ("config", &paths.config_dir),
                ("data", &paths.data_dir),
                ("cache", &paths.cache_dir),
            ] {
                if dir.exists() {
                    let manifest_note = if label == "config" {
                        " (includes global skm.toml)"
                    } else {
                        ""
                    };
                    println!(
                        "  {} skm {label} directory {}{manifest_note}",
                        ansi.cyan("would remove"),
                        dir.display()
                    );
                }
            }
        }
        if skipped_modified > 0 {
            println!(
                "Dry run: {skipped_modified} modified copy(ies) would be skipped; a real run would keep skm config/data/cache files and exit 1."
            );
        } else {
            println!("Dry run: no files were removed.");
        }
        return Ok(0);
    }
    if keep_files || !kept_entries.is_empty() {
        let mut ledger = ledger;
        let kept_count = kept_entries.len();
        ledger.entries = kept_entries;
        ledger.save_atomic(&ledger_path)?;
        if kept_count > 0 {
            println!(
                "Kept {kept_count} ownership entr{} and skm config/data/cache files for retry.",
                if kept_count == 1 { "y" } else { "ies" }
            );
        } else {
            println!("Kept skm config/data/cache files (cleared ownership ledger).");
        }
    } else {
        for (label, dir) in [
            ("config", &paths.config_dir),
            ("data", &paths.data_dir),
            ("cache", &paths.cache_dir),
        ] {
            if dir.exists() {
                std::fs::remove_dir_all(dir)?;
                println!("Removed skm {label} directory {}", dir.display());
            }
        }
    }
    println!(
        "Uninstall complete: removed {removed_targets} deployment(s) and {removed_configs} config entr{}; {failed} failure(s), {skipped_modified} modified copy(ies) skipped. Remove the skm binary manually if desired.",
        if removed_configs == 1 { "y" } else { "ies" }
    );
    Ok(if failed > 0 || skipped_modified > 0 {
        1
    } else {
        0
    })
}

fn open_path_in_os(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("open")
            .arg(path)
            .status()
            .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to launch file manager: {e}")))?;
        if !status.success() {
            return Err(SkmError::Other(anyhow::anyhow!(
                "file manager exited with {status}"
            )));
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        // `explorer.exe` launches without shell metacharacter interpretation, and commonly exits
        // with status 1 even when the window opened successfully, so only report spawn failures.
        std::process::Command::new("explorer")
            .arg(path)
            .status()
            .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to launch explorer: {e}")))?;
        Ok(())
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let status = std::process::Command::new("xdg-open")
            .arg(path)
            .status()
            .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to launch file manager: {e}")))?;
        if !status.success() {
            return Err(SkmError::Other(anyhow::anyhow!(
                "file manager exited with {status}"
            )));
        }
        Ok(())
    }
}

fn open_file_in_editor(path: &Path) -> Result<()> {
    let editor_raw = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .ok_or_else(|| {
            SkmError::InvalidArgument(
                "no editor configured: set $VISUAL or $EDITOR (e.g. `EDITOR=nano skm edit ...`)"
                    .into(),
            )
        })?;
    let parts = split_editor_command(&editor_raw)?;
    let Some((prog, args)) = parts.split_first() else {
        return Err(SkmError::InvalidArgument("empty $EDITOR value".into()));
    };
    // Resolve via `which` so Windows `.cmd`/`.bat` shims (e.g. `code.cmd`) are found without
    // routing arguments through `cmd /C` (which breaks on quoted paths and shell metacharacters).
    let resolved_prog = which::which(prog).unwrap_or_else(|_| std::path::PathBuf::from(prog));
    let status = std::process::Command::new(&resolved_prog)
        .args(args)
        .arg(path)
        .status()
        .map_err(|e| SkmError::Other(anyhow::anyhow!("failed to launch editor '{prog}': {e}")))?;
    if !status.success() {
        return Err(SkmError::Other(anyhow::anyhow!(
            "editor '{prog}' exited with {status}"
        )));
    }
    Ok(())
}

/// Splits an `$EDITOR` string like `code --wait` or `"/path/with spaces/ed" -w` into tokens.
fn split_editor_command(raw: &str) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if let Some(q) = quote {
        return Err(SkmError::InvalidArgument(format!(
            "unclosed quote ({q}) in $VISUAL/$EDITOR command"
        )));
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    Ok(tokens)
}

fn dedup_validated_agents(
    engine: &Engine,
    workspace_root: Option<&Path>,
    raw_agents: &[String],
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for raw in raw_agents {
        let trimmed = raw.trim();
        validate_known_agent(&engine.paths, &engine.config, workspace_root, trimmed)?;
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

fn format_agent_selection(selection: &AgentSelection) -> String {
    match selection {
        AgentSelection::All => "all agents".to_string(),
        AgentSelection::Only(list) if list.is_empty() => "none".to_string(),
        AgentSelection::Only(list) => list.join(", "),
        AgentSelection::Exclude(list) if list.is_empty() => "all agents".to_string(),
        AgentSelection::Exclude(list) => format!("all except {}", list.join(", ")),
    }
}

fn warn_if_inactive_agents(engine: &Engine, workspace_root: Option<&Path>, requested: &[String]) {
    if requested.is_empty() {
        return;
    }
    if let Ok(probed) = probe_agents(&engine.paths, &engine.config, workspace_root) {
        let inactive: Vec<&str> = requested
            .iter()
            .filter(|id| {
                !probed
                    .iter()
                    .any(|a| a.descriptor.id == **id && a.state.included_in_sync())
            })
            .map(String::as_str)
            .collect();
        if !inactive.is_empty() {
            eprintln!(
                "Note: agent(s) not currently active (ignored or not detected): {} — run `skm agents` to inspect or pin them.",
                inactive.join(", ")
            );
        }
    }
}

fn print_add_subagent_target_agents(engine: &Engine, workspace_root: Option<&Path>) {
    let active: Vec<String> = probe_agents(&engine.paths, &engine.config, workspace_root)
        .map(|agents| {
            agents
                .into_iter()
                .filter(|a| a.state.included_in_sync() && a.descriptor.subagents.is_some())
                .map(|a| a.descriptor.id)
                .collect()
        })
        .unwrap_or_default();
    if active.is_empty() {
        println!("Target agents: none support subagents");
    } else {
        println!("Target agents: all detected ({})", active.join(", "));
    }
}

fn print_add_target_agents(
    engine: &Engine,
    workspace_root: Option<&Path>,
    selection: Option<&AgentSelection>,
) {
    match selection {
        Some(sel) => {
            println!("Target agents: {}", format_agent_selection(sel));
            warn_if_inactive_agents(engine, workspace_root, sel.referenced_agents());
        }
        None => {
            let active: Vec<String> = probe_agents(&engine.paths, &engine.config, workspace_root)
                .map(|agents| {
                    agents
                        .into_iter()
                        .filter(|a| a.state.included_in_sync())
                        .map(|a| a.descriptor.id)
                        .collect()
                })
                .unwrap_or_default();
            if active.is_empty() {
                println!("Target agents: all detected agents");
            } else {
                println!("Target agents: all detected ({})", active.join(", "));
            }
        }
    }
}

fn enrich_global_scope_miss(
    engine: &Engine,
    err: SkmError,
    kind: ArtifactKind,
    id: &str,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    cmd: &str,
) -> SkmError {
    if scope != LedgerScope::Global || workspace_root.is_none() {
        return err;
    }
    let is_matching_unknown = matches!(
        (&err, kind),
        (SkmError::UnknownSkill(_), ArtifactKind::Skill)
            | (SkmError::UnknownSubagent(_), ArtifactKind::Subagent)
            | (SkmError::UnknownMcp(_), ArtifactKind::Mcp)
            | (SkmError::UnknownHook(_), ArtifactKind::Hook)
            | (SkmError::UnknownRecipe(_), ArtifactKind::Recipe)
    );
    if !is_matching_unknown {
        return err;
    }
    // Only a genuine Global-scope miss gets the hint: if the ID is declared in Global, the
    // error came from something else (e.g. an upstream skill that disappeared) and must surface as-is.
    if engine
        .scope_manifest_location(kind, id, LedgerScope::Global, None)
        .is_some()
    {
        return err;
    }
    let Some(hint) = engine.cross_scope_command(kind, id, scope, workspace_root, cmd) else {
        return err;
    };
    let detail = format!("'{id}' (not in Global scope, but found in this project — run: {hint})");
    match kind {
        ArtifactKind::Skill => SkmError::UnknownSkill(detail),
        ArtifactKind::Subagent => SkmError::UnknownSubagent(detail),
        ArtifactKind::Mcp => SkmError::UnknownMcp(detail),
        ArtifactKind::Hook => SkmError::UnknownHook(detail),
        ArtifactKind::Recipe => SkmError::UnknownRecipe(detail),
    }
}

fn print_other_scope_shadow_note(
    engine: &Engine,
    kind: ArtifactKind,
    id: &str,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    cmd: &str,
) {
    let Some(hint) = engine.cross_scope_command(kind, id, scope, workspace_root, cmd) else {
        return;
    };
    let ansi = Ansi::stdout();
    let msg = match scope {
        LedgerScope::Project => format!(
            "Note: '{id}' also exists in Global scope (unchanged; run `{hint}` to remove it there too)."
        ),
        LedgerScope::Global => format!(
            "Note: '{id}' also exists in this project (unchanged; run `{hint}` to remove it there too)."
        ),
    };
    println!("{}", ansi.dim(&msg));
}

fn resolve_requested_init_skills(
    preview: &InitProjectPreview,
    requested: &[String],
) -> Result<Vec<String>> {
    let missing: Vec<&str> = requested
        .iter()
        .map(String::as_str)
        .filter(|id| {
            !preview.discovered_skills.iter().any(|s| s.skill_id == *id)
                && !preview.declared_skill_ids.iter().any(|d| d == *id)
        })
        .collect();
    if !missing.is_empty() {
        let found: Vec<&str> = preview
            .discovered_skills
            .iter()
            .map(|s| s.skill_id.as_str())
            .collect();
        return Err(SkmError::InvalidArgument(format!(
            "unknown skill(s) to adopt: {} (discovered: {})",
            missing.join(", "),
            if found.is_empty() {
                "none".to_string()
            } else {
                found.join(", ")
            }
        )));
    }
    let mut deduped = Vec::new();
    for id in requested {
        // Already-declared skills are already present in skm.toml, so requesting them is a no-op.
        if preview.discovered_skills.iter().any(|s| &s.skill_id == id) && !deduped.contains(id) {
            deduped.push(id.clone());
        }
    }
    Ok(deduped)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InitAdoption {
    AdoptAll,
    Adopt(Vec<String>),
    Empty,
    Cancel,
}

fn format_init_preview(preview: &InitProjectPreview, ansi: &Ansi) -> String {
    use skm_core::registry::sanitize_remote_text;
    use std::fmt::Write;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        ansi.bold("Project init preview:"),
        sanitize_remote_text(&preview.workspace_root.display().to_string())
    );
    let manifest_state = if preview.manifest_exists {
        "skm.toml exists; adopted skills will be added to it"
    } else {
        "skm.toml will be created"
    };
    let _ = writeln!(out, "  Manifest: {manifest_state}");
    if preview.discovered_skills.is_empty() {
        let _ = writeln!(out, "  No existing project skills found.");
        return out;
    }
    let _ = writeln!(
        out,
        "  Found {} existing project skill(s):",
        preview.discovered_skills.len()
    );
    for (idx, skill) in preview.discovered_skills.iter().enumerate() {
        let found = if skill.found_in_agents.is_empty() {
            "unknown".to_string()
        } else {
            skill.found_in_agents.join(", ")
        };
        let targets = if skill.target_agents.is_empty() {
            "no active agents".to_string()
        } else {
            skill.target_agents.join(", ")
        };
        let _ = writeln!(
            out,
            "    {:>2}. {}  (source: {}; found in: {}; syncs to: {})",
            idx + 1,
            sanitize_remote_text(&skill.skill_id),
            sanitize_remote_text(&skill.rel_path),
            sanitize_remote_text(&found),
            sanitize_remote_text(&targets),
        );
    }

    let _ = writeln!(out, "  Planned sync operations:");
    if preview.planned_ops.is_empty() {
        let _ = writeln!(
            out,
            "    (each skill is already in its own agent folder or no active agents target it)"
        );
    } else {
        for op in &preview.planned_ops {
            let _ = writeln!(
                out,
                "    + install {} [{}] -> {}",
                sanitize_remote_text(&op.skill_id),
                sanitize_remote_text(&op.agent_ids.join(", ")),
                sanitize_remote_text(&op.target_path),
            );
        }
    }
    if !preview.invalid_skill_ids.is_empty() {
        let _ = writeln!(
            out,
            "  Skipped invalid skill folder(s): {}",
            sanitize_remote_text(&preview.invalid_skill_ids.join(", "))
        );
    }
    out
}

fn parse_init_adoption(
    line: &str,
    skills: &[DiscoveredInitSkill],
) -> std::result::Result<InitAdoption, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(InitAdoption::Cancel);
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "y" | "yes" | "all") {
        return Ok(InitAdoption::AdoptAll);
    }
    if matches!(lower.as_str(), "n" | "no" | "q" | "quit" | "cancel") {
        return Ok(InitAdoption::Cancel);
    }
    if matches!(lower.as_str(), "e" | "empty" | "none" | "skip") {
        return Ok(InitAdoption::Empty);
    }
    let mut selected: Vec<String> = Vec::new();
    for token in trimmed.split(|c: char| c == ',' || c.is_whitespace()) {
        if token.is_empty() {
            continue;
        }
        let found = if let Some(exact) = skills.iter().find(|s| s.skill_id == token) {
            Some(exact.skill_id.clone())
        } else if let Ok(idx) = token.parse::<usize>() {
            if idx == 0 || idx > skills.len() {
                return Err(format!(
                    "selection {idx} is out of range (choose 1..={})",
                    skills.len()
                ));
            }
            Some(skills[idx - 1].skill_id.clone())
        } else {
            let case_matches: Vec<&DiscoveredInitSkill> = skills
                .iter()
                .filter(|s| s.skill_id.eq_ignore_ascii_case(token))
                .collect();
            match case_matches.as_slice() {
                [one] => Some(one.skill_id.clone()),
                [] => None,
                _ => {
                    let names: Vec<&str> =
                        case_matches.iter().map(|s| s.skill_id.as_str()).collect();
                    return Err(format!(
                        "ambiguous skill '{token}' matches {} (use the exact name or number)",
                        names.join(", ")
                    ));
                }
            }
        };
        match found {
            Some(id) => {
                if !selected.contains(&id) {
                    selected.push(id);
                }
            }
            None => {
                return Err(format!(
                    "unknown skill '{token}' (use numbers 1..={} or displayed skill IDs)",
                    skills.len()
                ));
            }
        }
    }
    if selected.is_empty() {
        return Err("no skills selected".to_string());
    }
    Ok(InitAdoption::Adopt(selected))
}

fn prompt_init_adoption(preview: &InitProjectPreview, sync_after: bool) -> Result<InitAdoption> {
    let mut err = std::io::stderr();
    let prompt = if sync_after {
        "Adopt and sync these skills? [y] adopt all, [e] initialize empty, [n] cancel, or numbers/names to select: "
    } else {
        "Adopt these skills? [y] adopt all, [e] initialize empty, [n] cancel, or numbers/names to select: "
    };
    loop {
        write!(err, "{prompt}")?;
        err.flush()?;
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            return Ok(InitAdoption::Cancel);
        }
        match parse_init_adoption(&line, &preview.discovered_skills) {
            Ok(choice) => return Ok(choice),
            Err(msg) => writeln!(err, "{msg}")?,
        }
    }
}

fn format_import_preview(preview: &ImportPreview, ansi: &Ansi) -> String {
    use skm_core::registry::sanitize_remote_text;
    use std::fmt::Write;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{}",
        ansi.bold(&format!(
            "Import preview ({})",
            scope_desc(preview.scope, preview.workspace_root.as_deref())
        ))
    );
    let local_only_count = preview.mcp.iter().filter(|m| m.local_only).count()
        + preview.hooks.iter().filter(|h| h.local_only).count();
    if local_only_count > 0 {
        let _ = writeln!(
            out,
            "  {} {}",
            ansi.yellow("Warning:"),
            ansi.yellow(&format!(
                "{local_only_count} item(s) came from Claude local-only project config (~/.claude.json projects or .claude/settings.local.json). Importing will write them to the shared skm.toml and deploy them to shared agent config files (.mcp.json / .claude/settings.json)."
            ))
        );
    }
    let _ = writeln!(out, "  Scanned existing agent sources:");
    if preview.scanned.is_empty() {
        let _ = writeln!(out, "    (none found)");
    } else {
        for source in &preview.scanned {
            let _ = writeln!(
                out,
                "    - {} {}: {}",
                sanitize_remote_text(&source.agent_id),
                source.kind.as_str(),
                sanitize_remote_text(&source.path.to_string_lossy())
            );
        }
    }
    let _ = writeln!(out, "  Skills to import ({}):", preview.skills.len());
    for skill in &preview.skills {
        let _ = writeln!(
            out,
            "    - {}  (source: {}; agents: {})",
            sanitize_remote_text(&skill.id),
            sanitize_remote_text(&skill.display_path),
            sanitize_remote_text(&skill.agents.join(", "))
        );
    }
    let _ = writeln!(out, "  MCP servers to import ({}):", preview.mcp.len());
    for server in &preview.mcp {
        let transport = server.spec.transport.unwrap_or(McpTransport::Stdio);
        let target = match transport {
            McpTransport::Stdio => {
                let cmd = redact_mcp_command_line(
                    server.spec.command.as_deref(),
                    server.spec.args.as_deref(),
                );
                format!("stdio: {}", sanitize_remote_text(&cmd))
            }
            McpTransport::Http | McpTransport::Sse => format!(
                "{}: {}",
                transport.as_str(),
                sanitize_remote_text(&redact_mcp_url(server.spec.url.as_deref().unwrap_or("")))
            ),
        };
        let local_flag = if server.local_only {
            "; LOCAL-ONLY SOURCE — will be shared"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "    - {}  ({target}; agents: {}; from: {}{local_flag})",
            sanitize_remote_text(&server.id),
            sanitize_remote_text(&server.agents.join(", ")),
            sanitize_remote_text(&server.sources.join(", "))
        );
    }
    let _ = writeln!(out, "  Hooks to import ({}):", preview.hooks.len());
    for hook in &preview.hooks {
        let event = hook.spec.event.map(|e| e.as_str()).unwrap_or("unknown");
        let matcher = hook
            .spec
            .matcher
            .as_deref()
            .map(|m| format!(" matcher={m}"))
            .unwrap_or_default();
        let local_flag = if hook.local_only {
            "; LOCAL-ONLY SOURCE — will be shared"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "    - {}  ({event}{matcher}: {}; agents: {}; from: {}{local_flag})",
            sanitize_remote_text(&hook.id),
            sanitize_remote_text(hook.spec.command.as_deref().unwrap_or_default()),
            sanitize_remote_text(&hook.agents.join(", ")),
            sanitize_remote_text(&hook.sources.join(", "))
        );
    }
    let _ = writeln!(out, "  Skipped ({}):", preview.skipped.len());
    for skip in &preview.skipped {
        let id = skip.id.as_deref().unwrap_or("?");
        let _ = writeln!(
            out,
            "    - [{}] {} ({}): {}",
            skip.kind.as_str(),
            sanitize_remote_text(id),
            sanitize_remote_text(&skip.source),
            sanitize_remote_text(&skip.reason)
        );
    }
    out
}

fn print_add_onboarding(
    engine: &Engine,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    skill_ids: &[String],
    selection: Option<&AgentSelection>,
    deployed: bool,
) {
    use skm_core::registry::sanitize_remote_text;
    use std::fmt::Write;

    let selection = selection.cloned().unwrap_or(AgentSelection::All);
    let agents = probe_agents(&engine.paths, &engine.config, workspace_root).unwrap_or_default();
    let affected: Vec<_> = agents
        .into_iter()
        .filter(|a| a.state.included_in_sync() && selection.matches(a.id()))
        .collect();
    if affected.is_empty() {
        return;
    }
    let link_mode = match scope {
        LedgerScope::Project => {
            let base_mode = workspace_root
                .and_then(|ws| Manifest::load(&ws.join("skm.toml")).ok())
                .and_then(|m| m.project.link_mode);
            let local_mode = workspace_root
                .and_then(|ws| {
                    let p = ws.join("skm.local.toml");
                    p.is_file().then(|| Manifest::load(&p).ok()).flatten()
                })
                .and_then(|m| m.project.link_mode);
            local_mode
                .or(base_mode)
                .unwrap_or(engine.config.deploy.link_mode)
        }
        LedgerScope::Global => engine.config.deploy.link_mode,
    };
    let mut out = String::new();
    let _ = writeln!(out);
    let _ = writeln!(out, "Next steps (filesystem deployment only):");
    if !deployed {
        let _ = writeln!(
            out,
            "  Deployment is not complete yet; resolve any sync conflicts shown above, then run `skm sync` before checking inside your agent."
        );
    }
    let example_id = skill_ids
        .first()
        .map(|s| sanitize_remote_text(s))
        .unwrap_or_else(|| "<skill-id>".to_string());
    for agent in affected {
        let target = agent
            .target_skills_dir(scope, workspace_root, link_mode)
            .map(|root| {
                let display_dir = |dir: &Path| {
                    workspace_root
                        .and_then(|ws| dir.strip_prefix(ws).ok())
                        .map(|rel| format!("./{}", rel.to_string_lossy().replace('\\', "/")))
                        .unwrap_or_else(|| dir.to_string_lossy().replace('\\', "/"))
                };
                if skill_ids.len() <= 3 {
                    skill_ids
                        .iter()
                        .map(|id| {
                            sanitize_remote_text(&display_dir(&root.join(id).join("SKILL.md")))
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                } else {
                    format!(
                        "{} ({} skill(s))",
                        sanitize_remote_text(&display_dir(&root)),
                        skill_ids.len()
                    )
                }
            })
            .unwrap_or_else(|| "configured agent skills folder".to_string());
        let label = if deployed { "deployed at" } else { "target" };
        let _ = writeln!(
            out,
            "  • {} ({}): {label} {}",
            sanitize_remote_text(&agent.descriptor.name),
            sanitize_remote_text(agent.id()),
            target
        );
        let _ = writeln!(
            out,
            "      {} Start a new session if it was already running, then ask it to use the skill by name (e.g. \"Use the {example_id} skill to ...\").",
            agent_onboarding_hint(agent.id(), &agent.descriptor.name)
        );
    }
    let _ = writeln!(
        out,
        "  Note: skm cannot verify the running agent loaded it; if a skill does not appear, run `skm show {example_id}` or `skm doctor`."
    );
    let direct_local = skill_ids.iter().any(|sid| {
        let mut manifests = Vec::new();
        if let Some(ws) = workspace_root {
            manifests.push(ws.join("skm.toml"));
            manifests.push(ws.join("skm.local.toml"));
        }
        manifests.push(engine.paths.global_manifest_file());
        manifests.push(engine.paths.global_local_manifest_file());
        manifests.into_iter().any(|path| {
            Manifest::load(&path)
                .ok()
                .and_then(|m| m.skills.get(sid).cloned())
                .is_some_and(|spec| {
                    spec.path.is_some() && spec.link_mode == Some(LocalLinkMode::Direct)
                })
        })
    });
    if direct_local {
        let _ = writeln!(
            out,
            "  Note: direct local skills are symlinked to your source folder — editing the skill through an agent folder edits your source files for every project."
        );
    }
    let ansi = Ansi::stdout();
    print!("{}", ansi.dim(out.trim_end()));
    println!();
}

fn agent_onboarding_hint(agent_id: &str, agent_name: &str) -> String {
    match agent_id {
        "claude" => "In Claude Code,".to_string(),
        "claude-desktop" => "In Claude Desktop,".to_string(),
        "codex" => "In Codex,".to_string(),
        "cursor" => "In Cursor (legacy),".to_string(),
        "grok" => "In Grok Build,".to_string(),
        "gemini" => "In Gemini CLI,".to_string(),
        "windsurf" => "In Windsurf,".to_string(),
        "copilot" => "In VS Code / Copilot,".to_string(),
        "cline" => "In Cline,".to_string(),
        "roo" => "In Roo Code,".to_string(),
        "zed" => "In Zed,".to_string(),
        "opencode" => "In OpenCode,".to_string(),
        "agy" => "In Antigravity,".to_string(),
        "pi" => "In Pi,".to_string(),
        _ => format!("In {agent_name},"),
    }
}

fn disabled_mcp_hint(
    engine: &Engine,
    scopes: &[LedgerScope],
    workspace_root: Option<&Path>,
    wanted: &str,
) -> String {
    let mut files = Vec::new();
    for sc in scopes {
        match sc {
            LedgerScope::Global => {
                files.push(engine.paths.global_manifest_file());
                let local = engine.paths.global_local_manifest_file();
                if local.is_file() {
                    files.push(local);
                }
            }
            LedgerScope::Project => {
                if let Some(ws) = workspace_root {
                    files.push(ws.join("skm.toml"));
                    let local = ws.join("skm.local.toml");
                    if local.is_file() {
                        files.push(local);
                    }
                }
            }
        }
    }
    for path in files {
        if let Ok(m) = Manifest::load(&path)
            && m.mcp
                .get(wanted)
                .is_some_and(|spec| spec.enabled == Some(false))
        {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("manifest");
            return format!(" (disabled in {name})");
        }
    }
    String::new()
}

fn resolve_mcp_command(cmd: &str, env: &BTreeMap<String, String>, base: &Path) -> Result<PathBuf> {
    let path_env = env
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok());
    let lookup = if (cmd.contains('/') || cmd.contains('\\')) && Path::new(cmd).is_relative() {
        base.join(cmd)
    } else {
        PathBuf::from(cmd)
    };
    which::which_in(&lookup, path_env.as_deref(), base).map_err(|_| {
        SkmError::InvalidArgument(format!(
            "MCP server command '{cmd}' was not found on PATH or under {}",
            base.display()
        ))
    })
}

fn run_mcp_exec(
    engine: &Engine,
    id: &str,
    global: bool,
    workspace_root: Option<&Path>,
) -> Result<i32> {
    let (scope, ws) = if global || workspace_root.is_none() {
        (LedgerScope::Global, None)
    } else {
        (LedgerScope::Project, workspace_root)
    };
    let specs = engine.resolved_mcp_specs(scope, ws)?;
    let spec = specs.get(id).ok_or_else(|| {
        SkmError::InvalidArgument(format!(
            "unknown MCP server '{id}' in {} scope",
            match scope {
                LedgerScope::Global => "global",
                LedgerScope::Project => "project",
            }
        ))
    })?;
    if !skm_core::mcp_env::mcp_is_stdio(spec) {
        return Err(SkmError::InvalidArgument(format!(
            "skm mcp exec only supports stdio MCP servers ('{id}' is not stdio)"
        )));
    }
    let env_file_path = match spec.env_file.as_deref() {
        Some(raw) => Some(skm_core::mcp_env::resolve_env_file_path(
            scope,
            ws,
            &engine.paths.config_dir,
            raw,
        )?),
        None => None,
    };
    let env = skm_core::mcp_env::build_mcp_stdio_environment(spec, env_file_path.as_deref())?;
    let base = match scope {
        LedgerScope::Project => ws.unwrap_or_else(|| Path::new(".")),
        LedgerScope::Global => &engine.paths.config_dir,
    };
    let raw_cmd = spec.command.as_deref().unwrap_or_default().trim();
    let cmd = skm_core::mcp_env::expand_env_refs_with_lookup(raw_cmd, &env)?;
    let resolved = resolve_mcp_command(&cmd, &env, base)?;
    let mut command = std::process::Command::new(&resolved);
    if let Some(args) = &spec.args {
        for arg in args {
            command.arg(skm_core::mcp_env::expand_env_refs_with_lookup(arg, &env)?);
        }
    }
    for (key, value) in &env {
        command.env(key, value);
    }
    let launch_error = |err: &std::io::Error| {
        SkmError::Other(anyhow::anyhow!(
            "failed to launch MCP server '{id}' command '{}': {err}",
            sanitize_terminal_multiline(raw_cmd)
        ))
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = command.exec();
        Err(launch_error(&err))
    }
    #[cfg(not(unix))]
    {
        let status = command.status().map_err(|err| launch_error(&err))?;
        Ok(status.code().unwrap_or(1))
    }
}

fn format_mcp_add_preview(
    engine: &Engine,
    scope: LedgerScope,
    workspace_root: Option<&Path>,
    id: &str,
    spec: &McpServerSpec,
    selection: &AgentSelection,
    allow_missing_binary: bool,
) -> String {
    use skm_core::registry::sanitize_remote_text;
    use std::fmt::Write;

    let transport = spec.transport.unwrap_or(McpTransport::Stdio);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "MCP server '{}' ({}) will be written to {}:",
        sanitize_remote_text(id),
        transport.as_str(),
        scope_desc(scope, workspace_root)
    );
    match transport {
        McpTransport::Stdio => {
            let cmd = spec.command.as_deref().unwrap_or_default().trim();
            let command_line = redact_mcp_command_line(Some(cmd), spec.args.as_deref());
            let _ = writeln!(
                out,
                "  Agents will execute this command: {}",
                sanitize_remote_text(&command_line)
            );
            if mcp_command_on_path_in(spec, workspace_root) == Some(false) && allow_missing_binary {
                let _ = writeln!(
                    out,
                    "  Warning: command '{}' was not found on PATH (allowed by --allow-missing-binary).",
                    sanitize_remote_text(cmd)
                );
            }
        }
        McpTransport::Http | McpTransport::Sse => {
            let _ = writeln!(
                out,
                "  Agents will connect to this endpoint: {}",
                sanitize_remote_text(&redact_mcp_url(spec.url.as_deref().unwrap_or("")))
            );
        }
    }
    let affected: Vec<String> = probe_agents(&engine.paths, &engine.config, workspace_root)
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.state.included_in_sync() && selection.matches(&a.descriptor.id))
        .map(|a| format!("{} ({})", a.descriptor.name, a.descriptor.id))
        .collect();
    if affected.is_empty() {
        let _ = writeln!(
            out,
            "  Affected agents: none detected for this selection (config will still be saved in the manifest)."
        );
    } else {
        let _ = writeln!(out, "  Affected agents: {}", affected.join(", "));
    }
    if let Some(env_file) = spec.env_file.as_deref() {
        let _ = writeln!(
            out,
            "  Env file: {} (loaded only for the server process by `skm mcp exec`)",
            sanitize_remote_text(env_file)
        );
    }
    let env_refs = collect_mcp_env_refs(spec);
    if !env_refs.is_empty() {
        let listed: Vec<String> = env_refs
            .iter()
            .map(|name| {
                let state = if std::env::var(name).is_ok() {
                    "set"
                } else {
                    "unset"
                };
                format!("{name} ({state})")
            })
            .collect();
        let _ = writeln!(out, "  Environment references: {}", listed.join(", "));
    }
    let _ = writeln!(
        out,
        "  Note: this only writes configuration; server startup/connectivity is not verified. Run `skm mcp test {id}` after adding.",
        id = sanitize_remote_text(id)
    );
    out
}

fn confirm_mcp_add(preview: &str, interactive: bool, yes: bool) -> Result<bool> {
    let mut input = std::io::stdin().lock();
    let mut err = std::io::stderr().lock();
    confirm_mcp_add_io(preview, interactive, yes, &mut input, &mut err)
}

fn confirm_mcp_add_io<R: std::io::BufRead, W: Write>(
    preview: &str,
    interactive: bool,
    yes: bool,
    input: &mut R,
    err: &mut W,
) -> Result<bool> {
    write!(err, "{preview}")?;
    if !interactive || yes {
        return Ok(true);
    }
    write!(err, "Write this MCP config to agent files? [y/N]: ")?;
    err.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

/// Resolves the write scope and prevents silent Global-scope writes when the current folder
/// looks like an uninitialized project (inside Git or containing common project markers).
fn resolve_write_scope_guarded(
    engine: &Engine,
    global: bool,
    workspace_root: Option<&Path>,
    cwd: &Path,
    interactive: bool,
    offer_init: bool,
    yes: bool,
) -> Result<Option<(LedgerScope, Option<std::path::PathBuf>)>> {
    let mut input = std::io::stdin().lock();
    let mut err = std::io::stderr().lock();
    resolve_write_scope_guarded_io(
        engine,
        global,
        workspace_root,
        cwd,
        interactive,
        offer_init,
        yes,
        &mut input,
        &mut err,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_write_scope_guarded_io<R: std::io::BufRead, W: Write>(
    engine: &Engine,
    global: bool,
    workspace_root: Option<&Path>,
    cwd: &Path,
    interactive: bool,
    offer_init: bool,
    yes: bool,
    input: &mut R,
    err: &mut W,
) -> Result<Option<(LedgerScope, Option<std::path::PathBuf>)>> {
    if global {
        return Ok(Some((LedgerScope::Global, None)));
    }
    if let Some(ws) = workspace_root {
        return Ok(Some((LedgerScope::Project, Some(ws.to_path_buf()))));
    }
    let Some(project_root) = detect_uninitialized_project_dir(cwd, workspace_root) else {
        return Ok(Some((LedgerScope::Global, None)));
    };
    if interactive && offer_init && !yes {
        writeln!(
            err,
            "No skm.toml found, but {} looks like a project.",
            project_root.display()
        )?;
        write!(
            err,
            "Initialize a project skm.toml at {} and use Project scope? [y/N]: ",
            project_root.join("skm.toml").display()
        )?;
        err.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            engine.init_project(&project_root, GitMode::LocalExclude, None)?;
            writeln!(
                err,
                "Initialized {}",
                project_root.join("skm.toml").display()
            )?;
            return Ok(Some((LedgerScope::Project, Some(project_root))));
        }
        write!(err, "Continue with Global scope instead? [y/N]: ")?;
        err.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Ok(Some((LedgerScope::Global, None)));
        }
        return Ok(None);
    }
    writeln!(
        err,
        "Warning: no skm.toml found, but {} looks like a project; writing to Global scope instead. Run `skm init` to manage this project, or pass `--global` to acknowledge Global scope.",
        project_root.display()
    )?;
    Ok(Some((LedgerScope::Global, None)))
}

fn validate_known_agent(
    paths: &AppPaths,
    config: &GlobalConfig,
    workspace_root: Option<&Path>,
    agent_id: &str,
) -> Result<()> {
    let agents = probe_agents(paths, config, workspace_root)?;
    if agents.iter().any(|a| a.id() == agent_id) {
        Ok(())
    } else {
        let mut valid: Vec<&str> = agents.iter().map(|a| a.id()).collect();
        valid.sort_unstable();
        valid.dedup();
        let hint = skm_core::config::suggest_closest(agent_id, &valid)
            .map(|s| format!(" (did you mean '{s}'?)"))
            .unwrap_or_default();
        Err(SkmError::UnknownAgent(format!(
            "'{agent_id}'; valid agents: {}{hint}",
            valid.join(", ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skm_core::engine::recipe_install_is_recorded;

    fn engine_with_skill_in_scopes(
        in_global: bool,
    ) -> (tempfile::TempDir, Engine, std::path::PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(paths.config_file(), "schema_version = 1\n").unwrap();
        let manifest = "schema_version = 1\n[skills.foo]\npath = \"./foo\"\n";
        if in_global {
            std::fs::write(paths.global_manifest_file(), manifest).unwrap();
        }
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("skm.toml"), manifest).unwrap();
        (tmp, Engine::open(paths).unwrap(), ws)
    }

    #[test]
    fn enrich_global_scope_miss_hints_only_when_id_is_missing_from_global() {
        let (_tmp, engine, ws) = engine_with_skill_in_scopes(false);
        let err = enrich_global_scope_miss(
            &engine,
            SkmError::UnknownSkill("foo".into()),
            ArtifactKind::Skill,
            "foo",
            LedgerScope::Global,
            Some(&ws),
            "skm update",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("found in this project — run: skm update foo"),
            "{msg}"
        );

        // Declared in both scopes: a Global failure (e.g. upstream skill vanished) must surface as-is.
        let (_tmp, engine, ws) = engine_with_skill_in_scopes(true);
        let err = enrich_global_scope_miss(
            &engine,
            SkmError::UnknownSkill("foo".into()),
            ArtifactKind::Skill,
            "foo",
            LedgerScope::Global,
            Some(&ws),
            "skm update",
        );
        let msg = err.to_string();
        assert!(!msg.contains("found in this project"), "{msg}");
    }

    #[test]
    fn shorten_source_strips_scheme_and_dot_git() {
        assert_eq!(
            shorten_source("https://github.com/obra/superpowers.git"),
            "github.com/obra/superpowers"
        );
        assert_eq!(
            shorten_source("http://gitlab.com/org/repo.git"),
            "gitlab.com/org/repo"
        );
        assert_eq!(
            shorten_source("git@github.com:obra/superpowers.git"),
            "git@github.com:obra/superpowers"
        );
        assert_eq!(
            shorten_source("https://alice:ghp_secret123@github.com/obra/superpowers.git"),
            "github.com/obra/superpowers"
        );
        assert_eq!(
            shorten_source("ssh://token@gitlab.com/org/private.git"),
            "gitlab.com/org/private"
        );
        assert_eq!(
            shorten_source("https://bot:ab/cd@git.example.com/org/repo.git"),
            "git.example.com/org/repo"
        );
        assert_eq!(
            shorten_source("https://bot:ab?cd#ef@git.example.com/org/repo.git"),
            "git.example.com/org/repo"
        );
        assert_eq!(
            shorten_source("https://github.com/org/repo@main"),
            "github.com/org/repo@main"
        );
    }

    #[test]
    fn format_sync_progress_renders_clear_messages() {
        assert_eq!(
            format_sync_progress(&SyncProgress::FetchingRepo {
                source: "https://github.com/obra/superpowers.git".into(),
            }),
            "Fetching github.com/obra/superpowers..."
        );
        assert_eq!(
            format_sync_progress(&SyncProgress::PrefetchingBlobs {
                source: "https://github.com/nextlevelbuilder/ui-ux-pro-max-skill.git".into(),
                count: 200,
            }),
            "Downloading 200 file(s) from github.com/nextlevelbuilder/ui-ux-pro-max-skill..."
        );
        assert_eq!(
            format_sync_progress(&SyncProgress::MaterializingSkill {
                index: 3,
                total: 22,
                skill_id: "brand".into(),
            }),
            "Materializing skills (3/22): brand..."
        );
        assert_eq!(
            format_sync_progress(&SyncProgress::ApplyingOps { total: 12 }),
            "Applying 12 change(s)..."
        );
    }

    #[test]
    fn format_search_table_aligns_and_truncates_long_columns() {
        use skm_core::registry::{RegistryEntry, RegistrySearchHit};

        let hits = vec![
            RegistrySearchHit {
                provider_id: "community".into(),
                entry: RegistryEntry {
                    kind: Default::default(),
                    id: "anthropics/skills/pdf".into(),
                    name: "pdf".into(),
                    author: Some("anthropics".into()),
                    description: Some("Read, merge, and extract PDF files cleanly.".into()),
                    installs: Some(254_393),
                    tags: vec![],
                    source: "github:anthropics/skills".into(),
                    subpath: None,
                    default_ref: None,
                    verified: None,
                    official: None,
                },
            },
            RegistrySearchHit {
                provider_id: "community".into(),
                entry: RegistryEntry {
                    kind: Default::default(),
                    id: "very-long-org-name/very-long-repository-name-here/extremely-long-skill-name".into(),
                    name: "extremely-long-skill-name".into(),
                    author: None,
                    description: Some("A really long description that must truncate nicely on narrow terminals.".into()),
                    installs: None,
                    tags: vec![],
                    source: "github:very-long-org-name/very-long-repository-name-here".into(),
                    subpath: None,
                    default_ref: None,
                    verified: None,
                    official: None,
                },
            },
        ];

        let table = format_search_table(&hits, Some(120));
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3, "{table}");
        // Header and both rows share the exact same display column start for DESCRIPTION.
        let desc_col = display_width(lines[0].split("DESCRIPTION").next().unwrap());
        assert_eq!(
            display_width(lines[1].split("Read,").next().unwrap()),
            desc_col,
            "{table}"
        );
        assert_eq!(
            display_width(lines[2].split("A really").next().unwrap()),
            desc_col,
            "{table}"
        );
        assert!(lines[1].contains("anthropics"), "{table}");
        assert!(lines[1].contains("254.4k"), "{table}");

        // On piped output (`None`), neither the long ID nor description is truncated.
        let piped = format_search_table(&hits, None);
        assert!(
            piped.contains(
                "very-long-org-name/very-long-repository-name-here/extremely-long-skill-name"
            ),
            "{piped}"
        );
        assert!(
            piped.contains(
                "A really long description that must truncate nicely on narrow terminals."
            ),
            "{piped}"
        );
        assert!(!piped.contains('…'), "{piped}");

        // Narrow terminal with 3 IDs sharing a prefix hides AUTHOR and keeps IDs distinct.
        let shared = ["pdf", "docx", "canvas-design"]
            .into_iter()
            .map(|leaf| RegistrySearchHit {
                provider_id: "community".into(),
                entry: RegistryEntry {
                    kind: Default::default(),
                    id: format!("anthropics/skills/{leaf}"),
                    name: leaf.into(),
                    author: Some("anthropics".into()),
                    description: Some("中文说明用于测试宽度截断效果".into()),
                    installs: Some(1000),
                    tags: vec![],
                    source: "github:anthropics/skills".into(),
                    subpath: None,
                    default_ref: None,
                    verified: None,
                    official: None,
                },
            })
            .collect::<Vec<_>>();
        let narrow = format_search_table(&shared, Some(60));
        assert!(narrow.contains("anthropics/skills/pdf"), "{narrow}");
        assert!(narrow.contains("anthropics/skills/docx"), "{narrow}");
        assert!(
            narrow.contains("anthropics/skills/canvas-design"),
            "{narrow}"
        );
        for line in narrow.lines() {
            assert!(
                display_width(line) <= 60,
                "line too wide ({}): {line}",
                display_width(line)
            );
        }

        // Very narrow terminal middle-truncates IDs so distinguishing leaves remain visible.
        let very_narrow = format_search_table(&shared, Some(48));
        assert!(very_narrow.contains("pdf"), "{very_narrow}");
        assert!(very_narrow.contains("docx"), "{very_narrow}");
        assert!(very_narrow.contains("canvas-design"), "{very_narrow}");
        assert!(very_narrow.contains('…'), "{very_narrow}");
    }

    #[test]
    fn truncate_progress_clips_long_lines() {
        let short = "Fetching github.com/obra/superpowers...";
        assert_eq!(truncate_progress(short, 78), short);
        let long = "Downloading 200 file(s) from github.com/some-very-long-organization-name/some-very-long-repo-name...";
        let clipped = truncate_progress(long, 50);
        assert_eq!(clipped.chars().count(), 50);
        assert!(clipped.ends_with("..."));
    }

    #[test]
    fn hooks_enable_help_shows_enable_usage_and_keeps_add_recipe_alias() {
        let mut cmd = Cli::command();
        let hooks = cmd.find_subcommand_mut("hooks").expect("hooks subcommand");
        let enable = hooks
            .find_subcommand_mut("enable")
            .expect("hooks enable subcommand");
        let help = enable.render_help().to_string();
        assert!(
            help.contains("Usage: enable [OPTIONS] <RECIPE>")
                || help.contains("Usage: skm hooks enable [OPTIONS] <RECIPE>"),
            "unexpected help output:\n{help}"
        );
        assert!(
            !help.contains("add-recipe"),
            "hooks enable help should not display add-recipe:\n{help}"
        );

        let parsed = Cli::try_parse_from(["skm", "hooks", "add-recipe", "rtk", "-g"])
            .expect("legacy add-recipe alias should remain accepted");
        assert!(matches!(
            parsed.command,
            Some(Commands::Hooks {
                action: HookCommands::Enable {
                    ref recipe,
                    global: true,
                    ..
                }
            }) if recipe == "rtk"
        ));
    }

    #[test]
    fn all_cli_arguments_and_flags_have_help_descriptions() {
        fn check_command(cmd: &clap::Command, path: &str) {
            for arg in cmd.get_arguments() {
                let id = arg.get_id().as_str();
                if id == "help" || id == "version" {
                    continue;
                }
                assert!(
                    arg.get_help().is_some(),
                    "missing help description for argument '{id}' on command '{path}'"
                );
            }
            for sub in cmd.get_subcommands() {
                if sub.get_name() == "help" {
                    continue;
                }
                check_command(sub, &format!("{path} {}", sub.get_name()));
            }
        }
        let cmd = Cli::command();
        check_command(&cmd, "skm");
    }

    #[test]
    fn run_future_stays_small_for_windows_stack() {
        let cli = Cli {
            scope: None,
            verbose: false,
            command: None,
        };
        let fut = run(cli);
        let size = std::mem::size_of_val(&fut);
        // Windows default main-thread stack is 1 MiB; keep the top-level Future tiny.
        assert!(size <= 16 * 1024, "run() future is too large: {size} bytes");
    }

    #[test]
    fn evaluate_install_consent_covers_tty_non_tty_yes_public_and_risk_cases() {
        use skm_core::security::{RiskCategory, RiskFinding, RiskSeverity, SkillInstallPreview};

        let make_preview = |public: bool, risks: Vec<RiskFinding>| SkillInstallPreview {
            skill_id: "demo".into(),
            name: Some("demo".into()),
            description: None,
            source: "github:acme/demo".into(),
            author: Some("acme".into()),
            registry: public.then(|| "community".into()),
            is_public_registry: public,
            ref_name: None,
            subpath: None,
            resolved_commit: None,
            installs: None,
            verified: None,
            official: None,
            skill_md_preview: Some("# Demo".into()),
            skill_md_truncated: false,
            supporting_files: Vec::new(),
            files_truncated: 0,
            files_truncated_lower_bound: false,
            risks,
            risks_truncated: 0,
        };

        let clean = vec![make_preview(false, vec![])];
        // Clean non-TTY: silent proceed.
        assert_eq!(
            evaluate_install_consent(&clean, false, false, false, false),
            InstallConsentDecision::Proceed {
                show_preview: false
            }
        );
        // Clean TTY: interactive prompt.
        assert_eq!(
            evaluate_install_consent(&clean, true, false, false, false),
            InstallConsentDecision::PromptInteractive {
                has_blocking_risks: false
            }
        );
        // Clean TTY with --yes: proceed.
        assert_eq!(
            evaluate_install_consent(&clean, true, true, false, false),
            InstallConsentDecision::Proceed {
                show_preview: false
            }
        );

        // Explicit public registry non-TTY: proceeds but shows preview!
        let explicit_public = vec![make_preview(true, vec![])];
        assert_eq!(
            evaluate_install_consent(&explicit_public, false, false, false, false),
            InstallConsentDecision::Proceed { show_preview: true }
        );
        // Bare public registry non-TTY: requires --yes.
        assert!(matches!(
            evaluate_install_consent(&explicit_public, false, false, true, false),
            InstallConsentDecision::RequireYes(msg) if msg.contains("bare skill ID")
        ));

        // Info-only script finding does NOT block non-TTY.
        let info_only = vec![make_preview(
            false,
            vec![RiskFinding {
                category: RiskCategory::ExecutableScript,
                severity: RiskSeverity::Info,
                file: "scripts/run.sh".into(),
                line: None,
                summary: "script".into(),
                snippet: None,
            }],
        )];
        assert_eq!(
            evaluate_install_consent(&info_only, false, false, false, false),
            InstallConsentDecision::Proceed {
                show_preview: false
            }
        );

        // High/Medium risk requires --yes non-TTY and prompts with warning on TTY.
        let risky = vec![make_preview(
            false,
            vec![RiskFinding {
                category: RiskCategory::RemoteCodeExecution,
                severity: RiskSeverity::High,
                file: "SKILL.md".into(),
                line: Some(4),
                summary: "rce".into(),
                snippet: None,
            }],
        )];
        assert!(matches!(
            evaluate_install_consent(&risky, false, false, false, false),
            InstallConsentDecision::RequireYes(msg) if msg.contains("security warning")
        ));
        assert_eq!(
            evaluate_install_consent(&risky, true, false, false, false),
            InstallConsentDecision::PromptInteractive {
                has_blocking_risks: true
            }
        );
        assert_eq!(
            evaluate_install_consent(&risky, false, true, false, false),
            InstallConsentDecision::Proceed { show_preview: true }
        );

        // Bulk --all non-TTY requires --yes.
        assert!(matches!(
            evaluate_install_consent(&clean, false, false, false, true),
            InstallConsentDecision::RequireYes(msg) if msg.contains("bulk `--all`")
        ));
    }

    #[test]
    fn evaluate_update_consent_and_recipe_preview_formatting() {
        use skm_core::engine::{RecipeActionPreview, RecipeStepPreview, SkillUpdateDiff};
        use skm_core::git::{FileChange, FileChangeKind};
        use skm_core::security::{RiskCategory, RiskFinding, RiskSeverity};

        let make_diff = |risks: Vec<RiskFinding>| SkillUpdateDiff {
            skill_id: "pdf".into(),
            source: "github:acme/skills".into(),
            subpath: None,
            current_commit: Some("1111111111111111".into()),
            latest_commit: "2222222222222222".into(),
            affected_agents: vec!["claude".into()],
            compare_url: Some("https://github.com/acme/skills/compare/1111..2222".into()),
            skill_md_diff: Some("@@ -1 +1 @@\n-old\n+new".into()),
            skill_md_diff_truncated: false,
            local_diff_error: None,
            file_changes: vec![FileChange {
                path: "scripts/new.sh".into(),
                kind: FileChangeKind::Added,
            }],
            file_changes_truncated: 0,
            risks,
            risks_truncated: 0,
            is_preset: false,
            preset_skills: Vec::new(),
            preset_hooks: Vec::new(),
            preset_mcp: Vec::new(),
            recovery_note: "Recovery: pin ref in skm.toml.".into(),
        };

        let benign = vec![make_diff(vec![])];
        assert_eq!(
            evaluate_update_consent(&benign, false, false),
            UpdateConsentDecision::Proceed
        );
        assert_eq!(
            evaluate_update_consent(&benign, true, false),
            UpdateConsentDecision::PromptInteractive {
                has_blocking_risks: false
            }
        );
        assert_eq!(
            evaluate_update_consent(&benign, true, true),
            UpdateConsentDecision::Proceed
        );

        let risky = vec![make_diff(vec![RiskFinding {
            category: RiskCategory::RemoteCodeExecution,
            severity: RiskSeverity::High,
            file: "SKILL.md".into(),
            line: Some(3),
            summary: "rce".into(),
            snippet: None,
        }])];
        assert!(matches!(
            evaluate_update_consent(&risky, false, false),
            UpdateConsentDecision::RequireYes(msg) if msg.contains("--yes")
        ));
        assert_eq!(
            evaluate_update_consent(&risky, false, true),
            UpdateConsentDecision::Proceed
        );

        let rendered_diff = format_update_diffs(&benign, &Ansi(false));
        assert!(rendered_diff.contains("claude"), "{rendered_diff}");
        assert!(
            rendered_diff.contains("compare/1111..2222"),
            "{rendered_diff}"
        );
        assert!(rendered_diff.contains("scripts/new.sh"), "{rendered_diff}");
        assert!(rendered_diff.contains("+new"), "{rendered_diff}");
        assert!(rendered_diff.contains("Recovery:"), "{rendered_diff}");

        let recipe_prev = RecipeActionPreview {
            recipe_id: "rtk".into(),
            display_name: "RTK".into(),
            binary: "rtk".into(),
            action: RecipeAction::Install,
            scope: LedgerScope::Global,
            steps: vec![RecipeStepPreview {
                agent_ids: vec!["claude".into()],
                command: vec!["rtk".into(), "init".into(), "--global".into()],
                touches: vec!["~/.claude/CLAUDE.md".into()],
            }],
            touches: vec!["~/.claude/CLAUDE.md".into()],
            category: None,
            provides: Vec::new(),
            dry_run_output: None,
            undo_note: "Runs uninstall on undo.".into(),
        };
        let rendered_recipe = format_recipe_action_preview(&recipe_prev, &Ansi(false));
        assert!(
            rendered_recipe.contains("Program: rtk"),
            "{rendered_recipe}"
        );
        assert!(
            rendered_recipe.contains("rtk init --global"),
            "{rendered_recipe}"
        );
        assert!(
            rendered_recipe.contains("~/.claude/CLAUDE.md"),
            "{rendered_recipe}"
        );
    }

    #[test]
    fn parse_init_adoption_accepts_all_empty_cancel_and_selection() {
        let skills = vec![
            DiscoveredInitSkill {
                skill_id: "alpha".into(),
                rel_path: "./.claude/skills/alpha".into(),
                found_in_agents: vec!["claude".into()],
                target_agents: vec!["claude".into()],
            },
            DiscoveredInitSkill {
                skill_id: "beta".into(),
                rel_path: "./.claude/skills/beta".into(),
                found_in_agents: vec!["claude".into()],
                target_agents: vec!["claude".into()],
            },
        ];
        assert_eq!(parse_init_adoption("", &skills), Ok(InitAdoption::Cancel));
        assert_eq!(
            parse_init_adoption("y", &skills),
            Ok(InitAdoption::AdoptAll)
        );
        assert_eq!(
            parse_init_adoption("ALL", &skills),
            Ok(InitAdoption::AdoptAll)
        );
        assert_eq!(parse_init_adoption("n", &skills), Ok(InitAdoption::Cancel));
        assert_eq!(
            parse_init_adoption("empty", &skills),
            Ok(InitAdoption::Empty)
        );
        assert_eq!(
            parse_init_adoption("2, beta", &skills),
            Ok(InitAdoption::Adopt(vec!["beta".into()]))
        );
        assert_eq!(
            parse_init_adoption("1 beta", &skills),
            Ok(InitAdoption::Adopt(vec!["alpha".into(), "beta".into()]))
        );
        assert!(
            parse_init_adoption("3", &skills)
                .unwrap_err()
                .contains("out of range")
        );
        assert!(
            parse_init_adoption("nope", &skills)
                .unwrap_err()
                .contains("unknown skill")
        );

        // Exact names win over numeric indices and case-insensitive matches.
        let tricky = vec![
            DiscoveredInitSkill {
                skill_id: "2".into(),
                rel_path: "./2".into(),
                found_in_agents: vec!["claude".into()],
                target_agents: vec!["claude".into()],
            },
            DiscoveredInitSkill {
                skill_id: "Foo".into(),
                rel_path: "./Foo".into(),
                found_in_agents: vec!["claude".into()],
                target_agents: vec!["claude".into()],
            },
            DiscoveredInitSkill {
                skill_id: "foo".into(),
                rel_path: "./foo".into(),
                found_in_agents: vec!["claude".into()],
                target_agents: vec!["claude".into()],
            },
        ];
        assert_eq!(
            parse_init_adoption("2", &tricky),
            Ok(InitAdoption::Adopt(vec!["2".into()]))
        );
        assert_eq!(
            parse_init_adoption("Foo", &tricky),
            Ok(InitAdoption::Adopt(vec!["Foo".into()]))
        );
        assert_eq!(
            parse_init_adoption("foo", &tricky),
            Ok(InitAdoption::Adopt(vec!["foo".into()]))
        );
        // Ambiguous case-insensitive names need exact spelling.
        assert!(
            parse_init_adoption("FOO", &tricky)
                .unwrap_err()
                .contains("ambiguous")
        );
        let two_same_case = vec![
            DiscoveredInitSkill {
                skill_id: "Foo".into(),
                rel_path: "./Foo".into(),
                found_in_agents: vec![],
                target_agents: vec![],
            },
            DiscoveredInitSkill {
                skill_id: "FOO".into(),
                rel_path: "./FOO".into(),
                found_in_agents: vec![],
                target_agents: vec![],
            },
        ];
        assert!(
            parse_init_adoption("foo", &two_same_case)
                .unwrap_err()
                .contains("ambiguous")
        );
        assert_eq!(
            parse_init_adoption("Foo", &two_same_case),
            Ok(InitAdoption::Adopt(vec!["Foo".into()]))
        );
    }

    #[test]
    fn resolve_write_scope_guarded_io_prompts_init_global_cancel_and_eof() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(paths.config_file(), "schema_version = 1\n").unwrap();
        let engine = Engine::open(paths).unwrap();

        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();

        // Answer y -> create skm.toml and return Project scope.
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut err = Vec::new();
        let out = resolve_write_scope_guarded_io(
            &engine, false, None, &proj, true, true, false, &mut input, &mut err,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.0, LedgerScope::Project);
        assert!(proj.join("skm.toml").is_file());
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("Initialize a project skm.toml"), "{err}");
        assert!(err.contains("Initialized"), "{err}");

        // Answer n then y -> stay Global without creating skm.toml.
        let proj_global = tmp.path().join("proj-global");
        std::fs::create_dir_all(&proj_global).unwrap();
        std::fs::write(proj_global.join("Cargo.toml"), "x").unwrap();
        let mut input = std::io::Cursor::new(b"n\ny\n".to_vec());
        let mut err = Vec::new();
        let out = resolve_write_scope_guarded_io(
            &engine,
            false,
            None,
            &proj_global,
            true,
            true,
            false,
            &mut input,
            &mut err,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.0, LedgerScope::Global);
        assert!(!proj_global.join("skm.toml").exists());
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("Continue with Global scope instead?"), "{err}");

        // Answer n then n -> cancelled.
        let mut input = std::io::Cursor::new(b"n\nn\n".to_vec());
        let mut err = Vec::new();
        let out = resolve_write_scope_guarded_io(
            &engine,
            false,
            None,
            &proj_global,
            true,
            true,
            false,
            &mut input,
            &mut err,
        )
        .unwrap();
        assert!(out.is_none());

        // EOF cancels cleanly.
        let mut input = std::io::Cursor::new(Vec::new());
        let mut err = Vec::new();
        let out = resolve_write_scope_guarded_io(
            &engine,
            false,
            None,
            &proj_global,
            true,
            true,
            false,
            &mut input,
            &mut err,
        )
        .unwrap();
        assert!(out.is_none());

        // Commands that cannot initialize a project (offer_init=false) only warn.
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut err = Vec::new();
        let out = resolve_write_scope_guarded_io(
            &engine,
            false,
            None,
            &proj_global,
            true,
            false,
            false,
            &mut input,
            &mut err,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.0, LedgerScope::Global);
        assert!(!proj_global.join("skm.toml").exists());
        let err = String::from_utf8(err).unwrap();
        assert!(!err.contains("Initialize a project skm.toml"), "{err}");
        assert!(err.contains("writing to Global scope"), "{err}");

        // --yes skips the scope prompt and proceeds with Global.
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut err = Vec::new();
        let out = resolve_write_scope_guarded_io(
            &engine,
            false,
            None,
            &proj_global,
            true,
            true,
            true,
            &mut input,
            &mut err,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out.0, LedgerScope::Global);
        assert!(!proj_global.join("skm.toml").exists());
        let err = String::from_utf8(err).unwrap();
        assert!(!err.contains("Initialize a project skm.toml"), "{err}");
    }
    #[test]
    fn confirm_mcp_add_io_prompts_unless_yes_or_noninteractive() {
        let mut out = Vec::new();
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        assert!(!confirm_mcp_add_io("Preview\n", true, false, &mut input, &mut out).unwrap());
        let rendered = String::from_utf8(out).unwrap();
        assert!(
            rendered.contains("Write this MCP config to agent files? [y/N]:"),
            "{rendered}"
        );

        let mut out = Vec::new();
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        assert!(confirm_mcp_add_io("Preview\n", true, false, &mut input, &mut out).unwrap());

        let mut out = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new()); // EOF -> decline
        assert!(!confirm_mcp_add_io("Preview\n", true, false, &mut input, &mut out).unwrap());

        let mut out = Vec::new();
        let mut input = std::io::Cursor::new(Vec::new());
        assert!(confirm_mcp_add_io("Preview\n", false, false, &mut input, &mut out).unwrap());
        assert!(String::from_utf8(out).unwrap().contains("Preview"));

        let mut out = Vec::new();
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        assert!(confirm_mcp_add_io("Preview\n", true, true, &mut input, &mut out).unwrap());
    }

    #[test]
    fn evaluate_preset_consent_handles_empty_safe_bulk_and_risky_presets() {
        use skm_core::engine::{PresetAddPreview, PresetHookPreview};
        use skm_core::manifest::{AgentSelection, HookEvent, HookKind};
        use skm_core::security::{RiskCategory, RiskFinding, RiskSeverity, SkillInstallPreview};

        let base =
            |skills: Vec<SkillInstallPreview>, hooks: Vec<PresetHookPreview>| PresetAddPreview {
                preset_id: "upstream".into(),
                name: None,
                source: "github:org/repo".into(),
                ref_name: Some("main".into()),
                path: "preset.toml".into(),
                resolved_commit: "abc".into(),
                content_hash: "blake3:00".into(),
                skills,
                subagents: Vec::new(),
                hooks,
                mcp: Vec::new(),
            };
        let safe_skill = |id: &str| SkillInstallPreview {
            skill_id: id.into(),
            name: None,
            description: None,
            source: "github:org/repo".into(),
            author: None,
            registry: None,
            is_public_registry: false,
            ref_name: None,
            subpath: None,
            resolved_commit: None,
            installs: None,
            verified: None,
            official: None,
            skill_md_preview: None,
            skill_md_truncated: false,
            supporting_files: Vec::new(),
            files_truncated: 0,
            files_truncated_lower_bound: false,
            risks: Vec::new(),
            risks_truncated: 0,
        };

        let empty = base(vec![], vec![]);
        assert_eq!(
            evaluate_preset_consent(&empty, false, false),
            InstallConsentDecision::Proceed {
                show_preview: false
            }
        );
        assert_eq!(
            evaluate_preset_consent(&empty, true, false),
            InstallConsentDecision::PromptInteractive {
                has_blocking_risks: false
            }
        );
        assert_eq!(
            evaluate_preset_consent(&empty, true, true),
            InstallConsentDecision::Proceed {
                show_preview: false
            }
        );

        let single = base(vec![safe_skill("alpha")], vec![]);
        assert_eq!(
            evaluate_preset_consent(&single, false, false),
            InstallConsentDecision::Proceed {
                show_preview: false
            }
        );
        assert_eq!(
            evaluate_preset_consent(&single, true, false),
            InstallConsentDecision::PromptInteractive {
                has_blocking_risks: false
            }
        );

        let bulk = base(vec![safe_skill("alpha"), safe_skill("beta")], vec![]);
        assert!(matches!(
            evaluate_preset_consent(&bulk, false, false),
            InstallConsentDecision::RequireYes(msg)
                if msg.contains("confirmation required before installing")
                    && msg.contains("without `--preset`")
        ));

        let risky_hook = PresetHookPreview {
            hook_id: "guard".into(),
            kind: Some(HookKind::Command),
            recipe_id: None,
            binary: None,
            install_cmd: Vec::new(),
            status_cmd: Vec::new(),
            event: Some(HookEvent::PreToolUse),
            matcher: None,
            command: Some("echo hi".into()),
            agents: AgentSelection::All,
            risks: vec![RiskFinding {
                category: RiskCategory::ShellExecution,
                severity: RiskSeverity::High,
                file: "hooks.guard".into(),
                line: None,
                summary: "shell".into(),
                snippet: None,
            }],
        };
        let risky = base(vec![], vec![risky_hook]);
        assert!(matches!(
            evaluate_preset_consent(&risky, false, false),
            InstallConsentDecision::RequireYes(msg) if msg.contains("security warning")
        ));
        assert_eq!(
            evaluate_preset_consent(&risky, false, true),
            InstallConsentDecision::Proceed { show_preview: true }
        );
    }

    #[test]
    fn recipe_install_is_recorded_checks_legacy_and_per_agent_hashes() {
        let entry = |managed_key: Option<&str>, agents: &[&str], hash: &str| {
            let value = serde_json::json!({
                "scope": "project",
                "artifact_kind": "hook",
                "artifact_id": "mytool",
                "agent_ids": agents,
                "target_path": ".skm-recipe/mytool",
                "managed_key": managed_key,
                "strategy": "recipe",
                "content_hash": hash,
                "updated_at": "2026-01-01T00:00:00Z",
            });
            let entry: skm_core::ledger::LedgerEntry = serde_json::from_value(value).unwrap();
            entry
        };
        let agents = vec!["claude".to_string()];

        let per_agent_same = entry(Some("recipe:mytool:claude"), &["claude"], "per-agent");
        assert!(recipe_install_is_recorded(
            &[&per_agent_same],
            "mytool",
            Some("recipe:mytool:claude"),
            &agents,
            "per-agent",
            "legacy"
        ));
        assert!(!recipe_install_is_recorded(
            &[&per_agent_same],
            "mytool",
            Some("recipe:mytool:claude"),
            &agents,
            "per-agent-v2",
            "legacy"
        ));

        let legacy_same = entry(Some("recipe:mytool"), &["claude"], "legacy");
        assert!(recipe_install_is_recorded(
            &[&legacy_same],
            "mytool",
            Some("recipe:mytool:claude"),
            &agents,
            "per-agent",
            "legacy"
        ));
        assert!(
            !recipe_install_is_recorded(
                &[&legacy_same],
                "mytool",
                Some("recipe:mytool:claude"),
                &agents,
                "per-agent",
                "legacy-changed"
            ),
            "changed legacy command must require re-confirmation"
        );
        assert!(
            !recipe_install_is_recorded(
                &[&legacy_same],
                "mytool",
                Some("recipe:mytool:claude"),
                &["other".to_string()],
                "per-agent",
                "legacy"
            ),
            "legacy entry not covering this agent must require confirmation"
        );

        let legacy_no_key = entry(None, &["claude"], "legacy");
        assert!(recipe_install_is_recorded(
            &[&legacy_no_key],
            "mytool",
            Some("recipe:mytool:claude"),
            &agents,
            "per-agent",
            "legacy"
        ));
    }

    #[test]
    fn uninstall_dir_guard_rejects_parent_directories_and_roots() {
        let tmp = tempfile::TempDir::new().unwrap();
        let parent = tmp.path().join("shared");
        let child = parent.join("skm-data");
        std::fs::create_dir_all(&child).unwrap();
        let paths = AppPaths {
            config_dir: parent.clone(),
            data_dir: child,
            cache_dir: tmp.path().join("cache"),
        };
        let err = validate_uninstall_dirs(&paths).unwrap_err().to_string();
        assert!(err.contains("contains skm data directory"), "{err}");

        let root_paths = AppPaths {
            config_dir: std::path::PathBuf::from("/"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        let err = validate_uninstall_dirs(&root_paths)
            .unwrap_err()
            .to_string();
        assert!(err.contains("filesystem root"), "{err}");
    }

    #[test]
    fn uninstall_dir_guard_requires_skm_ownership_for_overridden_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths {
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
            cache_dir: tmp.path().join("cache"),
        };
        for dir in [&paths.config_dir, &paths.data_dir, &paths.cache_dir] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("keep.txt"), "user data").unwrap();
        }
        let overridden = |kind: UninstallDirKind| [kind];
        assert!(validate_uninstall_dirs_impl(&paths, &[]).is_ok());

        // Generic config.toml alone is not enough to prove an override is skm-owned.
        std::fs::write(paths.config_dir.join("config.toml"), "schema_version = 1\n").unwrap();
        assert!(
            validate_uninstall_dirs_impl(&paths, &overridden(UninstallDirKind::Config)).is_err()
        );

        let err = validate_uninstall_dirs_impl(&paths, &overridden(UninstallDirKind::Data))
            .unwrap_err()
            .to_string();
        assert!(err.contains("SKM_DATA_DIR"), "{err}");
        assert!(err.contains("skm-owned"), "{err}");

        std::fs::write(paths.data_dir.join("state.json"), "{}").unwrap();
        assert!(validate_uninstall_dirs_impl(&paths, &overridden(UninstallDirKind::Data)).is_ok());

        std::fs::write(paths.data_dir.join(".skm-owned"), "").unwrap();
        assert!(validate_uninstall_dirs_impl(&paths, &overridden(UninstallDirKind::Data)).is_ok());

        std::fs::write(paths.config_dir.join("skm.toml"), "schema_version = 1\n").unwrap();
        assert!(
            validate_uninstall_dirs_impl(&paths, &overridden(UninstallDirKind::Config)).is_ok()
        );

        std::fs::create_dir_all(paths.cache_dir.join("git")).unwrap();
        assert!(validate_uninstall_dirs_impl(&paths, &overridden(UninstallDirKind::Cache)).is_ok());

        // An overridden cache dir holding only `subagent-renders/` is also recognized as skm-owned.
        let subagent_cache_paths = AppPaths {
            config_dir: tmp.path().join("config-sub"),
            data_dir: tmp.path().join("data-sub"),
            cache_dir: tmp.path().join("cache-sub"),
        };
        std::fs::create_dir_all(subagent_cache_paths.cache_dir.join("subagent-renders")).unwrap();
        assert!(
            validate_uninstall_dirs_impl(
                &subagent_cache_paths,
                &overridden(UninstallDirKind::Cache)
            )
            .is_ok(),
            "cache dir with only subagent-renders/ must be recognized as skm-owned"
        );

        // An empty overridden directory has nothing to lose and is safe to remove.
        let empty = tempfile::TempDir::new().unwrap();
        let empty_paths = AppPaths {
            config_dir: tmp.path().join("config2"),
            data_dir: tmp.path().join("data2"),
            cache_dir: empty.path().join("empty-cache"),
        };
        std::fs::create_dir_all(&empty_paths.cache_dir).unwrap();
        assert!(
            validate_uninstall_dirs_impl(&empty_paths, &overridden(UninstallDirKind::Cache))
                .is_ok()
        );
        let empty_kinds = [UninstallDirKind::Config, UninstallDirKind::Data];
        std::fs::create_dir_all(&empty_paths.config_dir).unwrap();
        std::fs::create_dir_all(&empty_paths.data_dir).unwrap();
        assert!(validate_uninstall_dirs_impl(&empty_paths, &empty_kinds).is_ok());
    }
    #[test]
    fn resolve_mcp_command_finds_tools_on_configured_path() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let tool = {
            let path = tmp.path().join("fake-mcp-tool.cmd");
            std::fs::write(&path, "@echo off\r\nexit /b 0\r\n").unwrap();
            path
        };
        #[cfg(unix)]
        let tool = {
            use std::os::unix::fs::PermissionsExt;
            let path = tmp.path().join("fake-mcp-tool");
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let path_env = std::env::join_paths([tmp.path()])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let env = BTreeMap::from([("PATH".to_string(), path_env)]);
        let resolved = resolve_mcp_command("fake-mcp-tool", &env, tmp.path()).unwrap();
        assert_eq!(resolved, tool);
        assert!(resolve_mcp_command("definitely-missing-tool-xyz", &env, tmp.path()).is_err());
    }
}
