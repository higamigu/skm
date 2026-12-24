# Subagent Management Design

Date: 2026-12-19
Updated: 2026-12-21 (native Antigravity `agy_md` support)
Milestone: v0.7.0 — Subagent Management
Integration branch: `feat/subagents`

## Intent

Collections like [msitarzewski/agency-agents](https://github.com/msitarzewski/agency-agents)
ship hundreds of **subagents**: single Markdown files with YAML frontmatter whose
body is a system prompt. Each coding agent stores them in a different folder and,
for some, a different format. Today users copy them by hand or run per-repo shell
installers, and lose track of updates across tools and machines: the same problem
skm already solves for skills.

skm should manage subagents as a first-class artifact kind, next to skills, MCP
servers and hooks: one declared copy, deployed to every detected agent that
supports subagents, converted to each agent's format, tracked in the ledger and
updated with `skm update`.

## Goals

- Declare subagents in `skm.toml` (`[subagents.<id>]`), pinned in `skm.lock`,
  from the same sources as skills: Git (shorthand, URL, tree URL), local paths
  and (phase 3) registries and presets.
- Discover subagent files inside a repository, including large multi-folder
  collections, and let users pick a subset.
- Convert one source file into each agent's native format: Claude Code, Cursor,
  OpenCode, Codex CLI and Google Antigravity.
- Reuse the Plan → Preview → Apply pipeline, ownership ledger, conflict guards
  (Adopt / Replace / Skip), Doctor and `--json` output unchanged in spirit.
- Never silently widen what a subagent is allowed to do when a target agent
  cannot express the source's tool restrictions.

## Non-Goals

- Running, orchestrating or routing between subagents. skm only installs files.
- Editing subagent content, or authoring tools for writing new subagents.
- Cursor rules (`.cursor/rules/*.mdc`), `AGENTS.md`, Aider `CONVENTIONS.md` or
  `.windsurfrules`. These are instruction files, not subagents; they may be a
  separate artifact kind later.
- A guaranteed lossless round trip. Conversion is one-way, source → target.
- Agents without native subagent files (Pi today), beyond reporting them as
  unsupported.

## Terminology

In skm, **agent** already means a coding tool (`skm agents`, the Agents tab,
`agents = [...]` selections, `agents/*.toml` descriptors). To avoid ambiguity
the new artifact is always called a **subagent**: `[subagents.<id>]`,
`skm subagents …`, `ArtifactKind::Subagent`, the "Subagents" TUI tab. User-facing
text never calls them "agents".

## Decisions

These were the open questions from the evaluation; each is settled here with
the reason.

1. **Name: "subagents".** It is the term Claude Code, Cursor and Codex use, and
   it cannot be confused with skm's agents.
2. **Antigravity gets native Markdown (`agy_md`); Pi is unsupported.**
   Antigravity natively discovers custom subagents from
   `~/.gemini/config/agents/<id>.md` and `.agents/agents/<id>.md` (as well as
   `<id>/agent.md`), matching the single-file Markdown model of Claude Code,
   Cursor and OpenCode—with `supports_symlinks = false` (managed copy) because
   Antigravity's boundary rules deny symlinks escaping its config roots. Pi has
   no native subagents (only third-party extensions), so its descriptor has no
   `[subagents]` section and skm reports `unsupported_agent` the same way hooks
   report `unsupported_driver`.
3. **Restrictions that cannot be expressed: warn, never widen silently.** When
   the source restricts tools and the target can express tool grants
   (`claude_md`, `opencode_md`, `agy_md`) or "read-only" (`cursor_md`,
   `codex_toml`), skm emits them. When the target cannot express the
   restriction at all, skm still installs but emits a `restriction_dropped`
   notice in the plan and a Doctor warning, so the user decides. A strict mode
   that refuses instead is left for later if users ask for it.

## Source Format

A subagent source is one `.md` file:

```markdown
---
name: Growth Hacker
description: Expert growth strategist for rapid, data-driven user acquisition.
tools: WebFetch, WebSearch, Read, Write, Edit
color: green
model: sonnet            # optional
---

# Growth Hacker
…system prompt…
```

- Required: `name`, `description`, and a non-empty body.
- Recognized: `tools` (comma-separated string or YAML list, Claude Code tool
  vocabulary), `model`, `color` (name or `#RRGGBB`).
- All other keys (`emoji`, `vibe`, `services`, …) are kept in the stored source
  but not emitted to targets.

### Discovery rules

Inside a source tree, a file is a subagent candidate when all of these hold:

- extension `.md`;
- not named `README.md`, `CONTRIBUTING*.md`, `CHANGELOG.md`, `LICENSE.md`,
  `SECURITY.md`, `AGENTS.md`, `CLAUDE.md` or `SKILL.md` (case-insensitive);
- not under a skipped directory (`.git`, `node_modules`, `target`, `.hg`,
  `.svn`, `.github`);
- not inside a skill folder (any ancestor up to the source root contains
  `SKILL.md`), so a skill's reference files are never picked up;
- frontmatter parses and has `name` and `description`, and the body is not
  empty.

Files that fail the last rule are skipped silently during discovery (they are
usually docs), but `skm subagents add --verbose` lists them with the reason.

### IDs

- The ID is the slugified file stem (`marketing/marketing-growth-hacker.md` →
  `marketing-growth-hacker`), validated with `validate_skill_id`.
- Two candidates with the same ID in one source is an error that lists both
  paths and suggests `--subdir`. `--as <id>` renames a single selected
  subagent.
- The frontmatter `name` is kept as the display name (in the lockfile and the
  UI). It is not used as an identifier because collections use free text
  (`Growth Hacker`).

## Configuration

### Agent descriptors

Descriptors gain an optional `[subagents]` section. No section means the agent
does not support subagents.

```toml
# agents/claude.toml
[subagents]
global_dir = "~/.claude/agents"
project_dir = ".claude/agents"
format = "claude_md"
supports_symlinks = true
```

| Agent | `global_dir` | `project_dir` | `format` |
|---|---|---|---|
| `claude` | `~/.claude/agents` (`CLAUDE_CONFIG_DIR` → `$CLAUDE_CONFIG_DIR/agents`) | `.claude/agents` | `claude_md` |
| `cursor` | `~/.cursor/agents` | `.cursor/agents` | `cursor_md` |
| `opencode` | `~/.config/opencode/agents` | `.opencode/agents` | `opencode_md` |
| `codex` | `~/.codex/agents` | `.codex/agents` | `codex_toml` |
| `agy` | `~/.gemini/config/agents` | `.agents/agents` | `agy_md` |
| `pi` | no section | | |

- Paths resolve exactly like `[skills]` dirs, including `env_home`
  (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `AGY_HOME`, each resolving to
  `<env_home>/agents`) and the user override files in
  `<config>/agents/*.toml`, so custom agents can add subagent support with TOML
  only.
- All formats require `global_dir` and `project_dir`. `agy` sets
  `supports_symlinks = false` (managed copy), matching its `[skills]` section
  because Antigravity's read boundary denies symlink targets escaping
  `~/.gemini/config/` or `.agents/`.
- Unknown `format` values are a descriptor validation error naming the valid
  ones.
- Cursor's CLI and Cloud Agents do not read `~/.cursor/agents`; the Agents tab
  and `skm agents` detail text say so for global scope. Workspace
  `.agents/agents/` custom agents in the Antigravity App require workspace
  trust (unlike skills/rules).

### Manifest

```toml
[subagents.marketing-growth-hacker]
source = "msitarzewski/agency-agents"
subpath = "marketing/marketing-growth-hacker.md"   # the file, not a folder
ref = "main"                                       # optional
agents = ["claude", "codex"]                       # optional, same AgentSelection as skills
enabled = true                                     # optional

[subagents.my-reviewer]
path = "./subagents/my-reviewer.md"                # local file
link_mode = "direct"                               # direct (default) | snapshot
```

`SubagentSpec` mirrors `SkillSpec` (`source`, `subpath`, `ref`, `path`,
`link_mode`, `agents`, `enabled`, `registry`), but `subpath`/`path` point at a
file. It is merged across global, project and `skm.local.toml` layers exactly
like skills, and edited losslessly with `toml_edit`.

### Lockfile

A new array, parallel to `[[skills]]`:

```toml
[[subagents]]
id = "marketing-growth-hacker"
source_kind = "git"
source = "https://github.com/msitarzewski/agency-agents"
subpath = "marketing/marketing-growth-hacker.md"
ref = "main"
resolved_commit = "…"
content_hash = "…"          # hash of the source file bytes
display_name = "Growth Hacker"
```

## Architecture

```
source file ──ingest──▶ store blob (source.md)
                           │
                           ├─render(claude_md)───▶ rendered blob ──link/copy──▶ ~/.claude/agents/<id>.md
                           ├─render(codex_toml)──▶ rendered blob ──link/copy──▶ ~/.codex/agents/<id>.toml
                           └─render(agy_md)──────▶ rendered blob ──copy───────▶ ~/.gemini/config/agents/<id>.md
```

### Store

- Ingest: the source file is stored as a one-file blob directory
  (`<blob>/source.md`), so `ContentStore`, `hash_directory`, verification and GC
  work unchanged.
- Render: per `(source hash, format, renderer version)` the renderer writes a
  rendered blob, content-addressed by the rendered bytes, holding one file
  (`<id>.md` / `<id>.toml`).
- `RENDERER_VERSION` is a constant bumped whenever any renderer's output
  changes, so upgrades re-render and re-deploy without a source change.
- Ledger `store_path` points at the rendered blob, so existing GC
  (`referenced_store_paths`) keeps it alive. GC also keeps source blobs
  referenced by `[[subagents]]` entries in global and live project lockfiles
  (`skm.lock` / `skm.local.lock`) alive so offline re-sync and doctor continue
  to work.
- Local `link_mode = "direct"` skips the store for the source but still renders
  into the store; every sync re-reads the live file.

### Renderers

All renderers are pure functions `(ParsedSubagent, id) -> RenderedSubagent
{ files, notices }`, unit-tested with golden files.

Tool restriction analysis, shared by all renderers:

- No `tools` key → unrestricted; nothing to translate.
- `tools` present → restricted. It is **read-only** only when every listed tool
  is in the known read-only Claude allowlist (`Read`, `Glob`, `Grep`, `LS`,
  `WebFetch`, `WebSearch`, `NotebookRead`, `TodoRead`, `TodoWrite`); unknown,
  custom, MCP (`mcp__*`), and delegating (`Task`/`Agent`/`Skill`) tools are
  treated conservatively as potentially writable.

Per format:

- **`claude_md`**: frontmatter `name: <id>`, `description`, then `tools`,
  `model`, `color` when present; body unchanged. Lossless apart from dropping
  unknown keys and normalizing `name` to the ID (Claude Code uses `name` as the
  identifier).
- **`cursor_md`**: `name: <id>`, `description`, `model` only when it is a value
  Cursor accepts (otherwise dropped with a notice), `readonly: true` when
  read-only. A restricted but writable tool list cannot be expressed →
  `restriction_dropped` notice. Body unchanged; an empty body is impossible
  because discovery rejects it (Cursor drops agents with an empty body).
- **`opencode_md`**: no `name` (OpenCode derives the ID from the filename),
  `description`, `mode: subagent`, `color` as `#RRGGBB` (named colors mapped
  through a fixed table, unknown names dropped with a notice), and tool
  restrictions mapped to OpenCode's permission settings (exact keys verified
  against current OpenCode docs during implementation; v2 deprecates some v1
  frontmatter fields). Files are always written flat, because nested paths
  change the OpenCode ID.
- **`codex_toml`**: built with `toml_edit` so escaping is correct:
  `name = "<id>"`, `description`, `developer_instructions` as a multi-line
  string holding the body, `sandbox_mode = "read-only"` when read-only. A
  restricted but writable tool list → `restriction_dropped`. Read-only sources
  also emit `restriction_dropped` because the current Codex docs (checked
  2026-12-21 at
  <https://learn.chatgpt.com/docs/agent-configuration/subagents>) state that
  custom agent files cannot override the parent session's `sandbox_mode` /
  approval policy and do not create a separate read-only sandbox; skm still
  writes `sandbox_mode` per this spec, for forward compatibility, but warns that
  Codex does not enforce it today. `model` is dropped with a notice, because
  Claude model aliases are not Codex models.
- **`agy_md`**: frontmatter `name: <id>`, `description`, `subagent: true`,
  `mainAgent: false`; body unchanged. Tool restrictions are mapped from Claude
  Code tool names to Antigravity's native tools (`Read`/`Glob`/`Grep` →
  `read_file`; `Edit`/`MultiEdit` → `edit_file`; `Write` → `write_file`;
  `Bash` → `run_command`, `manage_task`; `WebSearch`/`WebFetch` →
  `search_web`), deduplicated in deterministic order. Unmapped source tool
  names are never emitted verbatim (Antigravity has a known issue where unknown
  tool names in `tools` can hang subagent execution): if some tools map and
  others do not, emit only the mapped tools with a notice naming the dropped
  tools; if no tools map, omit `tools` and emit a `restriction_dropped` notice.
  `model` is dropped with a notice (Claude aliases are not Antigravity tiers
  `inherit`/`flash`/`pro`), and `color` is dropped without notice. If `<id>`
  matches a reserved Antigravity built-in name (`default`, `self`, `research`,
  `browser`, `image-generator`), emit a warning notice. Frontmatter keys and
  tool names were checked on 2026-12-21 against
  <https://antigravity.google/docs/subagents.md> and
  <https://antigravity.google/docs/migration/claude-code>, including the
  Claude→Antigravity tool mapping (`read_file`, `edit_file`, `write_file`,
  `run_command`, `manage_task`, `search_web`) and the documented
  `subagent`/`mainAgent`/`model`/`tools` fields.

### Planning: `SubagentAdapter`

A new `ArtifactAdapter` with `kind() = ArtifactKind::Subagent`, structured like
`SkillAdapter`:

- For each enabled subagent × agent in sync (Active/Pinned) whose selection
  matches: no `[subagents]` → `Notice { code: "unsupported_agent" }`; otherwise
  target = `<dir>/<id>.<ext>`.
- Install / Update / Remove / Adopt / SkipConflict follow the skill rules: a
  ledger-less existing target is `UnmanagedExisting`, drifted managed copies are
  protected, `--adopt`/`--force` and per-target resolutions apply.
- Renderer notices become `SyncOp::Notice` with
  `artifact_kind: Subagent`.
- Project scope adds subagent targets to the Git exclude block, like skills.
  `git_mode = vendored` forces copies, like skills.

`MaterializedSkill`'s role is played by a new `MaterializedSubagent { id,
display_name, source_file, store_blob_path, content_hash, is_local_direct }`
held in `PlanContext.materialized_subagents`.

### Deploying single files

- New `deploy_file_target(source_file, target_path, preferred,
  supports_symlinks, force_copy)`: atomic temp-symlink-then-rename on POSIX,
  `symlink_file` on Windows when allowed (developer mode), else managed copy
  written atomically. Junctions never apply to files.
- `remove_managed_target` already handles files for every strategy.
- Ledger entries use `artifact_kind = "subagent"`, `target_path` = the file,
  `strategy` = `symlink` or `copy`, and `content_hash` = hash of the rendered
  output, used for copy-drift detection.

### Status and Doctor

- `StatusReport` gains `subagents: Vec<SubagentStatusRow>` with per-agent cells
  (`linked`, `copied`, `pending`, `conflict`, `unsupported`, `off`).
- Doctor checks: broken link, symlink/target mismatch (`subagent_link_mismatch`
  when a managed symlink was replaced by a regular file or retargeted — fixable
  — or when any managed target, symlink or copy, was replaced by a directory —
  never auto-fixed), copy drift (fixable by redeploy),
  stale render (`RENDERER_VERSION` changed; fixable by sync), `restriction_dropped`
  and other lossy-render notices (warning), invalid source frontmatter (error),
  orphan ledger entries, and unmanaged files in subagent dirs that shadow a
  managed ID (info).

## CLI

A command group, matching `skm mcp` and `skm hooks`:

```
skm subagents list [--global|--project] [--json]
skm subagents add <source> [--subagent <id>]... [--subdir <dir>]... [--all]
                           [--as <id>] [--ref <ref>] [-g|--global] [-l|--local]
                           [--no-sync] [--replace] [--json]
skm subagents remove <id> [-g|--global] [-l|--local] [--force]
```

- `add` with a multi-subagent source and no selection opens the existing
  interactive picker on a TTY (with the folder shown), and errors with the
  candidate list off a TTY, exactly like `skm add` for skills. `--subdir
  marketing` limits discovery to a folder (agency-agents' "divisions").
- `skm sync`, `skm update`, `skm status` and `skm doctor` include subagents
  with no new flags. `skm status` prints a separate Subagents × Agents matrix.
  `skm update <id>` accepts subagent IDs; an ID defined as both a skill and a
  subagent is an error asking for `--kind`.
- `skm agents` shows a SUBAGENTS column (format or `—`).
- Exit codes and `--json` follow existing conventions.

## TUI

- New tab `7: Subagents` (the existing Recipes tab moved to `8`) with the same
  Items × Agents grid, glyphs, filter, `Space`/`a`/`d`, Instant/Staged modes
  and undo as the MCP and Hooks tabs. Unsupported agents show `—`.
- The preview drawer shows the source body and, per focused agent, the
  rendered output and its notices.
- Discover: pasting a source that contains subagents and no skills offers the
  subagent picker. A source with both asks which kind to add.

## Registries and Presets (phase 3)

- Catalog entries gain `kind = "skill" | "subagent"` (default `skill`, so
  existing catalogs keep working). `subpath` points at the file for subagents.
  `skm search` shows the kind.
- `skm subagents add registry:<provider>/<id>` and bare IDs resolve through
  enabled catalogs, and a subagent entry is rejected by `skm add` (and vice
  versa). A bare ID matching entries of both kinds asks which one to use.
- The public community index response parser accepts an optional `kind`
  field, but the current skills.sh API does not advertise one: community-index
  entries default to skills, so subagent entries are private/static-catalog
  only unless the index supplies `kind`.
- `preset.toml` may contain `[subagents]`, merged like preset skills, with
  `from_preset` recorded in the lockfile.

## Compatibility

- Additive manifest and lockfile changes. skm versions before v0.7.0 ignore
  `[subagents]`, but **an older skm that rewrites `skm.lock` drops the
  `[[subagents]]` entries.** The release notes must say so; projects mixing
  versions should upgrade together. The lock `schema_version` stays `1` because
  old versions do not check it, so bumping it would not protect anything.
- Descriptor `schema_version` stays `1`; `[subagents]` is optional.
- Existing ledgers load unchanged; `ArtifactKind::Subagent` is a new variant.

## Rollout

Work merges into `feat/subagents` through per-issue PRs, and `feat/subagents`
merges to `main` once phase 1 is complete and documented.

1. **Phase 1, native Markdown:** data model, discovery and sources, store and
   rendering for `claude_md`, `cursor_md`, `opencode_md`, adapter and single-file
   deploy, CLI, Doctor, docs.
2. **Phase 2, conversion:** `codex_toml`, `agy_md` (native Antigravity Markdown
   with tool mapping and managed-copy deploy), restriction notices end-to-end.
3. **Phase 3, ecosystem:** TUI tab, registry `kind`, preset `[subagents]`.

## Testing

- Unit: frontmatter parsing (string vs list `tools`, CRLF, BOM, empty body),
  discovery rules (README skipped, skill reference files skipped, `--subdir`,
  duplicate IDs), ID slugging, restriction analysis.
- Golden files per renderer for a fixture set: unrestricted, read-only,
  restricted-writable, named and hex colors, `model` present, body with TOML
  special characters (`'''`, `"""`, backslashes) for `codex_toml`, and unmapped
  tools / reserved built-in IDs for `agy_md`.
- Engine: install / update / remove / adopt / conflict for each format in
  global and project scope; renderer version bump triggers re-render;
  `agy` copy-mode deploy in global (`AGY_HOME`) and project (`.agents/agents`)
  scope; `unsupported_agent` notice for Pi; vendored mode forces copies; GC
  keeps rendered blobs referenced by the ledger.
- Deployer: file symlink and copy, atomic replace of an existing link, Windows
  copy fallback (CI).
- CLI integration: `skm subagents add` against a local fixture shaped like
  agency-agents (division folders, `integrations/` READMEs, a `strategy/`
  file without frontmatter), `--json` output shape, status matrix.
