# `skm` — Agent-Agnostic Skills Manager Design Specification (`DESIGN-rev1.md`)

> **Working Name:** `skm` (placeholder; easily renamed across crate/binary/config paths)  
> **Revision:** 1 (supersedes baseline [`DESIGN.md`](./DESIGN.md))  
> **Target Stack:** Rust (single static binary), Ratatui (TUI), Clap (CLI), Tokio (async I/O)  
> **Target Platforms:** Linux, macOS, Windows (native)  
> **Status:** Revised Architecture Spec — Ready for Implementation

---

## Revision 1 Changelog (vs. `DESIGN.md`)

* **Shared-Root & Multi-Agent Planning:** Updated `ArtifactAdapter::plan` to accept `&[ResolvedAgent]` and deduplicate/merge operations by resolved `target_path`, preventing contradictory `Install`/`Remove` ops on `.agents/skills`. Added explicit `shared_project_dir` / `shared_root_only` fields to agent descriptors and defined shared-root UI coupling in the TUI matrix.
* **Content-Addressed Canonical Store:** Changed store layout from `store/<skill-id>/<short-rev>/` to `store/blobs/<blake3-16>/` to eliminate cross-project ID collisions, deduplicate across workspaces, and simplify reference-counted garbage collection (`skm gc`).
* **Git Worktrees, SHA Pinning & Cross-OS Determinism:** Replaced hardcoded `.git/info/exclude` with `git rev-parse --git-path info/exclude`; added shared per-remote bare/treeless Git cache with SHA-pinning fallback; enforced `-c core.autocrlf=false`, canonical `/` path sorting, and OS junk filtering for cross-OS `blake3` parity.
* **Presets, Local Skills & Scope Semantics:** Added `[[presets]]` locking in `skm.lock`, explicit preset/override precedence rules, optional gitignored `skm.local.toml`, and explicit global vs. project sync scope rules.
* **Safety, Concurrency & Integrity:** Added lockfile hash verification on sync, path-traversal sanitization, atomic writes with file locking for `state.json` / `skm.lock`, Windows junction-safe removal invariants, and stale-workspace pruning.
* **Dependencies, Paths & Cleanup:** Replaced deprecated `serde_yaml` with `serde_yml`; mandated lossless `toml_edit` for `skm.toml` in v1; added `SKM_*` / `XDG_CONFIG_HOME` overrides; aligned `agents/agy.toml` MCP/hooks paths (`mcp_config.json`, `hooks.json`); fixed broken TOML example URLs and minor wording nits.

---

## Overview

`skm` is an open-source, TUI-first, single-binary manager for AI coding agent skills. It provides a central canonical library and a visual Skills × Agents matrix without a desktop runtime, while backing workflows with declarative manifests and lockfiles for reproducible team setups.

### Scope Boundaries

| Phase | Deliverables |
|---|---|
| **v1 (Skills Core)** | Content-addressed canonical skill store, Git/Registry/Local/Preset sources, auto-detection of installed agents, config-driven agent descriptors (6 built-in agents), cross-OS deployment (symlink / Windows junction / managed copy), ownership ledger, staged TUI dashboard, scriptable CLI parity. |
| **Phase 1.5 (MCP Configs)** | Unified MCP server registry in manifests, `${ENV_VAR}` secret indirection, lossless format-preserving patching of agent JSON/JSONC/TOML configs. |
| **Phase 2 (Hooks)** | Two-tier hook management: external tool recipe orchestration (e.g., `rtk`) plus declarative native command hooks for agents with compatible hook schemas. |

### Non-Goals (v1)
* Acting as a runtime proxy or wrapper around coding agents.
* Hosting a proprietary cloud backend or requiring user accounts.
* Mutating user-managed files outside recorded ownership without explicit confirmation.
* Reimplementing third-party hook tool internals (such as `rtk` command rewriters).

---

## 1. System Architecture & Workspace Layout

Both the TUI and CLI are thin frontends over a single deterministic engine (`skm-core`). Every state mutation flows through a three-stage pipeline:

1. **Plan:** Load manifests (`skm.toml`, optional `skm.local.toml`), resolve presets/sources/lockfile, probe installed agents, inspect the filesystem and ownership ledger, and compute a pure `SyncPlan` containing target-deduplicated typed operations and detected conflicts.
2. **Preview:** Render the `SyncPlan` in the TUI Diff/Apply modal or CLI `--dry-run` / `--json` output. Zero filesystem writes occur before this stage completes.
3. **Apply:** Acquire the local state lock, execute approved operations transactionally where possible, atomically update the ownership ledger (`state.json`) and lockfile (`skm.lock`), and refresh project Git exclude blocks.

* **Global config (`<config>/config.toml`):** `[tui]`, `[deploy]`, `[registries]`, `[agents.overrides]`, and `[updates.compare_urls]` (host map for enterprise GitHub/GitLab compare links, using `github`, `gitlab`, or a `{host}`/`{repo}`/`{old}`/`{new}` template).

### Scope Semantics (Global vs. Project)

* **Manifests are independent per scope.** Project `skm.toml` never inherits or copies entries from global `<config>/skm.toml`; `skm sync` in a project defaults to project scope and leaves global deployments untouched (`--scope all` manages both).
* **Agents merge at runtime.** Agents load their own global and project configs together, so global skills/MCP/hooks stay active inside a project even when project-scope `skm status` only lists project entries. Project entries shadow global entries on ID/name collisions where the agent supports that merge.
* **Default views and hints.** In a project, `skm status`, `skm mcp list`, and `skm hooks list` show project scope only and print a hint when global entries remain active; `--scope all` shows both scopes.

### Repository Layout

```text
skm/
├── Cargo.toml                  # Rust workspace root
├── agents/                     # Embedded built-in agent TOML descriptors
│   ├── agy.toml
│   ├── claude.toml
│   ├── claude-desktop.toml
│   ├── cline.toml
│   ├── codex.toml
│   ├── copilot.toml
│   ├── cursor.toml
│   ├── gemini.toml
│   ├── grok.toml
│   ├── opencode.toml
│   ├── pi.toml
│   ├── roo.toml
│   ├── windsurf.toml
│   └── zed.toml
└── crates/
    ├── skm-core/               # Pure domain logic, I/O traits, and engine
    │   └── src/
    │       ├── config.rs       # Global config, env overrides & OS path resolution
    │       ├── manifest.rs     # skm.toml (toml_edit lossless), skm.local.toml, skm.lock, preset.toml
    │       ├── store.rs        # Content-addressed store, deterministic blake3 hashing, GC
    │       ├── ledger.rs       # state.json ownership tracking, atomic writes & file locking
    │       ├── git.rs          # System git runner, shared repo cache & worktree-safe exclude manager
    │       ├── registry/       # RegistryProvider trait + Static & Community impls
    │       ├── discovery.rs    # SKILL.md frontmatter parser, sanitization & leaf projection
    │       ├── agents/         # AgentDescriptor loader & OS probing engine
    │       ├── engine/         # Planner, target-grouped SyncPlan IR, Deployer, Conflict resolver
    │       └── adapters/       # ArtifactAdapter trait (SkillAdapter; future MCP/Hooks)
    ├── skm-tui/                # Ratatui application, state machine, async worker
    └── skm-cli/                # Clap binary entrypoint dispatching to TUI or subcommands
```

### Core Dependency Selections
* **TUI & CLI:** `ratatui`, `crossterm`, `clap` (with derive + shell completions)
* **Async & HTTP:** `tokio`, `reqwest` (`rustls-tls` to avoid OpenSSL packaging issues)
* **Serialization & Patching:** `serde`, `toml`, `toml_edit` (used in **v1** for lossless `skm.toml` updates preserving comments and reserved sections), `serde_json`, `serde_yml` (maintained replacement for archived `serde_yaml`, used for `SKILL.md` frontmatter)
* **OS & Filesystem:** `directories`, `junction` (native Windows directory junctions), `which`, `walkdir`, `blake3` (content addressing & managed-copy integrity), standard/crate file locking (`std::fs::File::lock` on Rust >= 1.89 or `fs2`)

---

## 2. Filesystem Layout & Data Schemas

### OS Storage Paths & Overrides

| Purpose | Env Override | Linux | macOS | Windows |
|---|---|---|---|---|
| **Global Config & Manifest** | `SKM_CONFIG_DIR` | `~/.config/skm/` | `~/Library/Application Support/skm/` (or `$XDG_CONFIG_HOME/skm/` if set) | `%APPDATA%\skm\` |
| **User Agent Descriptors** | — (under Config) | `<config>/agents/*.toml` | `<config>/agents/*.toml` | `<config>\agents\*.toml` |
| **Canonical Store & Ledger** | `SKM_DATA_DIR` | `~/.local/share/skm/` | `~/Library/Application Support/skm/` | `%LOCALAPPDATA%\skm\` |
| **Registry / Git Cache** | `SKM_CACHE_DIR` | `~/.cache/skm/` | `~/Library/Caches/skm/` | `%LOCALAPPDATA%\skm\cache\` |

> **Path Override Note:** Honoring `SKM_CONFIG_DIR` / `SKM_DATA_DIR` / `SKM_CACHE_DIR` (and `XDG_CONFIG_HOME` on macOS when explicitly exported) supports dotfiles workflows and enables fully isolated hermetic integration tests.

Inside the canonical data directory (`SKM_DATA_DIR`):
* `store/blobs/<blake3-16>/` — Immutable, content-addressed blobs. Skills store an extracted leaf directory containing `SKILL.md` and companion files (`scripts/`, `references/`, `assets/`); subagents store a one-file source blob (`source.md`) and rendered output blobs (`<id>.md` or `<id>.toml`). Content-addressing eliminates cross-project `<skill-id>` collisions, deduplicates identical artifacts across repos, and enables reference-counted garbage collection against `state.json` (subagent ledger `store_path` points at the rendered blob).
* `state.json` — Local ownership ledger (machine-local, never committed to Git).
* `state.lock` — Advisory lockfile guarding concurrent `apply` / `gc` mutations.

Inside the cache directory (`SKM_CACHE_DIR`):
* `git/<url-blake3-16>/` — Shared bare/treeless Git object cache per normalized remote URL, avoiding repeated clones of multi-skill monorepos.
* `registries/<provider-id>.json` — TTL-cached registry responses and static catalog snapshots.
* `subagent-renders/<cache-key>.json` — Render metadata keyed by `(source hash, subagent ID, format, RENDERER_VERSION)`, so unchanged subagents reuse rendered blobs without re-rendering.

---

### Global Application Config (`config.toml`)

Controls local machine behavior, UI preferences, and agent overrides. Not shared in team repositories.

```toml
schema_version = 1

[tui]
instant_apply = false           # Default: stage changes until Apply modal
show_hidden_agents = false      # Default: show Active + Pinned only
preview_pane = true

[deploy]
default_strategy = "auto"       # auto | symlink | junction | copy
link_mode = "isolated"          # isolated | shared_root

[registries]
enable_public = true            # Set false in restricted corporate environments

[[registries.sources]]
id = "community"
provider = "skills_sh"
url = "https://skills.sh"
enabled = true

[[registries.sources]]
id = "company"
provider = "static_git"
url = "git@git.company.com:platform/agent-catalog.git"
ref = "main"
enabled = true

[agents.overrides]
pinned = ["codex"]              # Always active in matrix & sync
ignored = ["cursor"]            # Always excluded even if detected
```

---

### Declarative Manifest (`skm.toml` & Optional `skm.local.toml`)

Used identically for **global** (`<config>/skm.toml`) and **project-local** (`./skm.toml`) scopes. All programmatic edits (`skm add`, `skm remove`, TUI toggles) use `toml_edit` to preserve user comments, key ordering, and reserved sections losslessly.

```toml
schema_version = 1

[project]
# Only honored in project-local skm.toml
git_mode = "local_exclude"      # local_exclude | gitignore | vendored
link_mode = "isolated"          # isolated | shared_root

[presets.team-core]
source = "git@git.company.com:platform/agent-kit.git"
ref = "v1.4.0"
path = "preset.toml"

[skills.spec-driven-development]
source = "github:addyosmani/agent-skills"
subpath = "skills/spec-driven-development"
ref = "main"
agents = "all"                  # "all" (detected) | ["claude", "agy"] | { exclude = ["pi"] }

[skills.internal-deploy]
source = "git@git.company.com:infra/deploy-skill.git"
ref = "v2.1.0"
agents = ["claude", "opencode", "agy"]

[skills.repo-conventions]
path = "./skills/repo-conventions"  # In-repo local skill (portable across teammates)
link_mode = "direct"                # direct (symlink/junction to path) | snapshot (copy to store)
agents = "all"

[subagents.marketing-growth-hacker]
source = "msitarzewski/agency-agents"
subpath = "marketing/marketing-growth-hacker.md"  # the subagent file, not a folder
ref = "main"
agents = ["claude", "codex"]

[subagents.my-reviewer]
path = "../my-subagents/reviewer.md"                # local file
link_mode = "direct"                                # direct | snapshot
agents = "all"

# --- Reserved sections parsed & preserved by v1, executed in Phase 1.5 / 2 ---
[mcp]
[hooks]
```

Subagents follow the same merge precedence as skills (presets → `skm.toml` → `skm.local.toml`) and support `enabled = false`; a preset collision requires an explicit `[subagents.<id>]` override.

#### Local Dev Overrides (`skm.local.toml`)
For personal, machine-local skills (such as `path = "../my-local-skills/scratch"` or temporary agent overrides) that must not break teammates, projects may optionally contain an untracked `skm.local.toml` (auto-added to `.git/info/exclude` in `local_exclude` mode). `skm` merges `skm.local.toml` on top of `skm.toml` at plan time without writing personal paths into the committed manifest or lockfile.

#### Preset & Override Precedence Rules
1. **Preset Expansion:** Presets declared under `[presets.*]` are expanded in lexical order by preset ID.
2. **Cross-Preset Collisions:** If two presets define the same skill ID without an explicit override in `[skills.<id>]`, planning fails with a deterministic conflict error rather than silently picking one.
3. **Manifest Overrides:** An explicit `[skills.<id>]` entry in `skm.toml` (or `skm.local.toml`) overrides matching fields (`agents`, `ref`, `enabled = false`) from any preset-expanded skill of the same ID.
4. **TUI Edits on Preset Skills:** Toggling an agent cell in the TUI for a preset-sourced skill writes a minimal `[skills.<id>]` override block (only overriding `agents`) into `skm.toml` via `toml_edit`.

---

### Lockfile (`skm.lock`)

Committed alongside project `skm.toml` (and maintained globally for reproducible rollbacks). Locks both **presets** and **skills** so every teammate receives bit-identical versions.

```toml
schema_version = 1
generated_by = "skm 0.1.0"

[[presets]]
id = "team-core"
source = "git@git.company.com:platform/agent-kit.git"
path = "preset.toml"
resolved_commit = "3c11a8b2e9f04d7a6c5e1b2f8d9a0e4c7b6a5d32"
content_hash = "blake3:7c3d9a1b0f4e8a2c..."

[[skills]]
id = "spec-driven-development"
source_kind = "git"             # git | local_snapshot (local_direct omitted from team lockfile)
source = "https://github.com/addyosmani/agent-skills.git"
subpath = "skills/spec-driven-development"
resolved_commit = "9f82c1e4a0b7d31e5f9c2a1b4d8e7f6a5c4b3a21"
content_hash = "blake3:4a91f0c8e2d7b3a1..."
skill_name = "spec-driven-development"
# from_preset = "team-core"     # Present when expanded from a preset

[[subagents]]
id = "marketing-growth-hacker"
source_kind = "git"
source = "https://github.com/msitarzewski/agency-agents.git"
subpath = "marketing/marketing-growth-hacker.md"
ref = "main"
resolved_commit = "a1b2c3d4e5f6..."
content_hash = "blake3:9c8d7e6f5a4b..."  # store hash of the one-file source blob (source.md)
display_name = "Growth Hacker"
# from_preset = "team-core"
```

> **Upgrade note:** skm versions before v0.7.0 ignore `[subagents]` but drop `[[subagents]]` entries when they rewrite `skm.lock` (the schema version stays `1`); mixed-version teams should upgrade together.

---

### Ownership Ledger (`state.json`)

Tracks every path materialized by `skm` on the current machine so `skm` never silently overwrites or deletes unmanaged user files. Written atomically (write temp file in same directory + rename) under `state.lock`.

```json
{
  "schema_version": 1,
  "entries": [
    {
      "scope": "project",
      "workspace_root": "/home/user/work/project-repo",
      "artifact_kind": "skill",
      "artifact_id": "internal-deploy",
      "agent_ids": ["claude"],
      "target_path": "/home/user/work/project-repo/.claude/skills/internal-deploy",
      "store_path": "/home/user/.local/share/skm/store/blobs/4a91f0c8e2d7b3a1",
      "strategy": "symlink",
      "content_hash": "blake3:4a91f0c8e2d7b3a1...",
      "updated_at": "2026-12-17T08:50:00Z"
    }
  ]
}
```

> **Note on `agent_ids`:** Storing a list of owning `agent_ids` per `target_path` allows shared-root targets (such as `.agents/skills/internal-deploy`) to record all agents that depend on that single materialized link/copy cleanly.

---

### Static Catalog & Team Preset Schema (`catalog.json` / `preset.toml`)

Enables any team to host a private skill marketplace or onboarding bundle inside a standard Git repository with zero backend services.

```json
{
  "schema_version": 1,
  "name": "Engineering Skills Catalog",
  "skills": [
    {
      "id": "internal-deploy",
      "name": "Internal Deploy",
      "description": "Zero-downtime deployment runbook for internal staging and production",
      "tags": ["infra", "ci-cd"],
      "source": "git@git.company.com:infra/deploy-skill.git",
      "subpath": ".",
      "default_ref": "v2.1.0"
    }
  ]
}
```

---

## 3. Agent Descriptor Specification & Auto-Detection

Adding a new agent requires **no Rust code** for standard skill directories: drop a TOML file into `<config>/agents/<id>.toml`. User files with the same `id` as a built-in override the built-in definition cleanly.

### Agent Descriptor Schema (`agents/agy.toml`)

```toml
schema_version = 1
id = "agy"
name = "Google Antigravity"

[detect]
binaries = ["agy"]
config_dirs = ["~/.gemini/config"]
env_home = "AGY_HOME"

[detect.app_paths]
macos = ["/Applications/Antigravity.app"]
windows = ["%LOCALAPPDATA%\\Programs\\Antigravity\\Antigravity.exe"]
linux = ["/usr/bin/agy", "~/.local/share/applications/antigravity.desktop"]

[skills]
global_dir = "~/.gemini/config/skills"
project_dir = ".agents/skills"
shared_project_dir = ".agents/skills"  # Shared cross-agent root when supported
shared_root_only = true                # True when agent has no separate private project dir
layout = "flat"                        # Leaf dir containing SKILL.md directly under target dir
supports_symlinks = false              # Antigravity denies symlink targets escaping ~/.gemini/config/

[subagents]
global_dir = "~/.gemini/config/agents"
project_dir = ".agents/agents"
format = "agy_md"                      # claude_md | cursor_md | opencode_md | codex_toml | agy_md
supports_symlinks = false              # Antigravity boundary rules deny symlinks escaping config roots

# Reserved boundaries for Phase 1.5 and Phase 2
[mcp]
global_file = "~/.gemini/config/mcp_config.json"
project_file = ".agents/mcp_config.json"
format = "json"
root_key = "mcpServers"
adapter = "standard_mcp"

[hooks]
driver = "hooks_json"                  # Supports hooks.json + plugins/<name>/plugin.json
global_file = "~/.gemini/config/hooks.json"
project_file = ".agents/hooks.json"
global_plugins_dir = "~/.gemini/config/plugins"
project_plugins_dir = ".agents/plugins"
```

> **Schema extensions:** `[detect]` also accepts `config_dirs_{macos,windows,linux}` and `env_home_subdir`; `[mcp]` accepts `global_file_{macos,windows,linux}`, `project_format`, `project_root_key`, and `project_adapter` so agents with OS-specific config paths or different global/project schemas (e.g. Copilot CLI `mcpServers` vs VS Code `servers`, Zed `context_servers`) are described declaratively. Built-in adapters: `standard_mcp`, `cursor_mcp`, `opencode_mcp`, `codex_toml_mcp`, `grok_toml_mcp`, `zed_mcp`, `windsurf_mcp`, `copilot_mcp`, and `vscode_mcp` (with `${env:VAR}` interpolation for Cursor, Windsurf, and VS Code). Claude Desktop shares Claude Code's skill folders but uses its own platform-specific `claude_desktop_config.json` for MCP.
>
> `[subagents]` is optional: omit it and the agent reports `unsupported_agent` for subagent syncs (TUI `—`). It requires `global_dir`, `project_dir`, and `format` (`claude_md`, `cursor_md`, `opencode_md`, `codex_toml`, or `agy_md`); `supports_symlinks` defaults to `true` (`false` forces managed copies). Paths expand like `[skills]`, including `env_home` (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `AGY_HOME`, resolving to `<env_home>/agents`) and user descriptor overrides. Built-in subagent formats: `claude` (`claude_md`), `cursor` (`cursor_md`), `opencode` (`opencode_md`), `codex` (`codex_toml`), `agy` (`agy_md`); other built-ins omit the section. Full rendering, conversion notices, and deploy rules are in `docs/DESIGN-subagent.md`.

### Built-In v1 Agent Matrix

| ID | Agent | Detect Probes (Summary) | Global Skills Dir | Private Project Dir | Shared Project Dir |
|---|---|---|---|---|---|
| `agy` | Google Antigravity | `agy` bin, `$AGY_HOME` / `~/.gemini/config`, OS app | `~/.gemini/config/skills` | — (`shared_root_only = true`) | `.agents/skills` |
| `claude` | Claude Code | `claude` bin, `$CLAUDE_CONFIG_DIR` / `~/.claude` | `~/.claude/skills` | `.claude/skills` | — |
| `claude-desktop` | Claude Desktop | OS app/config dirs (`~/Library/Application Support/Claude`, `%APPDATA%\Claude`, `~/.config/Claude`) | `~/.claude/skills` | `.claude/skills` | — |
| `cline` | Cline | `cline` bin, `$CLINE_DIR` / `~/.cline` | `~/.cline/skills` | `.cline/skills` | `.agents/skills` (optional) |
| `codex` | Codex CLI | `codex` bin, `$CODEX_HOME` / `~/.codex` | `~/.codex/skills` | `.codex/skills` | `.agents/skills` (optional) |
| `copilot` | VS Code / Copilot | `copilot` bin, `$COPILOT_HOME` / `~/.copilot`, VS Code app | `~/.copilot/skills` | `.github/skills` | `.agents/skills` (optional) |
| `cursor` | Cursor (legacy) | `cursor` bin, `~/.cursor`, OS app | `~/.cursor/skills` | `.cursor/skills` | — |
| `gemini` | Gemini CLI | `gemini` bin, `$GEMINI_CLI_HOME/.gemini` / `~/.gemini` | `~/.gemini/skills` | `.gemini/skills` | `.agents/skills` (optional) |
| `grok` | Grok Build | `grok` bin, `$GROK_HOME` / `~/.grok` | `~/.grok/skills` | `.grok/skills` | `.agents/skills` (optional) |
| `opencode` | OpenCode | `opencode` bin, `~/.config/opencode` | `~/.config/opencode/skills` | `.opencode/skills` | `.agents/skills` (optional) |
| `pi` | Pi | `pi` bin, `~/.pi/agent` | `~/.pi/agent/skills` | `.pi/skills` | `.agents/skills` (optional) |
| `roo` | Roo Code | `~/.roo`, VS Code global MCP storage | `~/.roo/skills` | `.roo/skills` | `.agents/skills` (optional) |
| `windsurf` | Windsurf | `windsurf` bin, `~/.codeium/windsurf`, OS app | `~/.codeium/windsurf/skills` | `.windsurf/skills` | — |
| `zed` | Zed | `zed`/`zeditor` bin, `~/.config/zed` / `%APPDATA%\Zed`, OS app | `~/.agents/skills` | — (`shared_root_only = true`) | `.agents/skills` |

### Auto-Detection Engine & State Machine

* **Performance budget:** Startup probing performs only `PATH` lookups (`which`) and `stat()` checks in parallel across descriptors—**zero subprocess spawns**—keeping cold boot latency well under 50 ms. Optional version probes (`--version`) run asynchronously in the background or on demand via `skm doctor`.
* **Path expansion:** Expands `~`, `$ENV_VAR` (Unix), `%ENV_VAR%` (Windows), and agent-specific `env_home` overrides consistently across OSes (with optional `env_home_subdir` when the env var names a home containing a config subdirectory, e.g. `GEMINI_CLI_HOME` + `.gemini`). `skm agents` also reports plain-language checked locations for undetected or `PATH`-only agents.

| State | Detection Condition | Matrix Visibility | Included in `sync` |
|---|---|---|---|
| **Active** | Binary or OS app path found | Shown | Yes |
| **ConfigOnly** | Config dir exists, no binary/app found | Hidden (surfaced in status badge) | No (1-key adopt) |
| **ProjectVisible** | Project dir (e.g., `.cursor/skills`) exists in workspace, agent not locally installed | Shown dimmed with `[repo]` badge in Project scope | No (read-only) |
| **NotFound** | No probes matched | Hidden unless toggled (`a`) | No |
| **Pinned** | Listed in `config.toml` `agents.overrides.pinned` | Shown | Yes |
| **Ignored** | Listed in `config.toml` `agents.overrides.ignored` | Hidden | No |

---

## 4. Sources, Git Transport & Registry Providers

### Source Resolution
`skm` accepts four source schemes:
1. **Git URLs & Shorthands:** `github:owner/repo`, `https://...`, `ssh://...`, `git@host:org/repo.git` (supports GitHub, GitLab, self-hosted Gitea, custom SSH ports).
2. **Registry References:** `registry:<provider>/<skill-id>` or bare `<skill-id>` resolved against enabled registries in priority order.
3. **Local Paths:** `./relative/path` or `/abs/path` (linked directly via `link_mode = "direct"` or snapshotted into the content-addressed store via `link_mode = "snapshot"`). Out-of-repo relative paths trigger a warning if added to a tracked project `skm.toml` (suggesting `skm.local.toml` instead).
4. **Team Presets:** Git or HTTPS URL pointing to a `preset.toml` bundle that expands into skill entries.

### System `git` Transport & Shared Cache
* Invokes the user's system `git` binary with `GIT_TERMINAL_PROMPT=0` and `-c core.autocrlf=false` so authentication failures return structured errors (never hanging the TUI) and line endings remain byte-identical across OSes.
* Automatically inherits `~/.ssh/config`, `ssh-agent` (Linux/macOS/Windows OpenSSH), internal TLS CA bundles, and Git credential helpers.
* **Shared per-remote cache:** Maintains one bare/treeless Git cache directory per normalized remote URL under `<cache>/git/<url-blake3-16>/`. Extracting 10 skills from one monorepo performs a single fetch per sync/update.
* **Lockfile SHA pinning with fallback:**
  1. When `skm.lock` pins a `resolved_commit`, fetch it via `git fetch --depth 1 --filter=blob:none origin <resolved_commit>`.
  2. If the remote Git server rejects unadvertised SHA wants (older self-hosted servers without `uploadpack.allowReachableSHA1InWant`), fall back to fetching the manifest `ref` and resolving `<resolved_commit>` from history.
  3. Extract only the skill's `subpath` (using sparse checkout / `git archive`) into a temporary staging dir, compute the canonical `blake3` hash, verify it matches `skm.lock` when locked, and atomically move it into `store/blobs/<blake3-16>/`.

### Deterministic Cross-OS Content Hashing (`blake3`)
To guarantee identical `content_hash` digests in `skm.lock` across Linux, macOS, and Windows:
* Walk files recursively in lexicographical order using normalized `/` relative path separators.
* Hash each file's normalized relative path, byte length, and raw content (extracted with `-c core.autocrlf=false`).
* Exclude OS metadata junk (`.DS_Store`, `Thumbs.db`, `desktop.ini`) when hashing target directories during drift detection.

### `SKILL.md` Discovery, Naming & Security Sanitization
* Scanning a repo walks directories (respecting `.gitignore` and skipping `.git/`, `node_modules/`) looking for `SKILL.md` files with valid YAML frontmatter (`name`, `description`).
* Single-skill repos install immediately; multi-skill repos present an interactive picker in the TUI (or `--skill <name>` / `--all` in CLI).
* **Flat leaf projection & naming:** Every deployed target links or copies the **leaf directory directly containing `SKILL.md`** to `<agent_skills_dir>/<skill_id>`. By default, `skm add` sets `skill_id` to the `SKILL.md` frontmatter `name` (aligning with the Agent Skills specification). Users may alias `skill_id` manually, in which case `skm doctor` emits an informational warning if the deployed folder name differs from frontmatter `name`.
* **Path traversal & symlink escape guard:** Before materializing any skill into the store or target directory, `skm` validates that `skill_id` is a single safe path segment (rejecting `..`, path separators, leading dots, and Windows reserved names like `CON`/`NUL`), validates `subpath` stays inside the repo root, and rejects internal symlinks inside a skill directory that escape the leaf boundary.

### `RegistryProvider` Trait
```rust
#[async_trait]
pub trait RegistryProvider: Send + Sync {
    fn id(&self) -> &str;
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<RegistryEntry>>;
    async fn resolve(&self, skill_id: &str) -> Result<SkillSourceSpec>;
}
```
* **`StaticCatalogProvider` (v1):** Loads `catalog.json` / `catalog.toml` from a cached Git repo or HTTPS URL. Powers private team catalogs with zero infrastructure.
* **`CommunityIndexProvider` (v1):** Queries the public ecosystem index (e.g., `skills.sh`) with local TTL caching and instant disablement via `registries.enable_public = false`.

---

## 5. Sync Engine, Cross-OS Deployment & Safety Guarantees

### Scope Resolution Rules
* Running `skm sync` inside a directory tree containing `skm.toml` defaults to **Project** scope; running outside any `skm.toml` workspace defaults to **Global** scope.
* Users can explicitly target `--scope project`, `--scope global`, or `--scope all` (syncs global first, then project).
* `skm doctor` warns if the same skill ID is installed in both global and project scopes (shadowing risk).

### Target-Grouped Reconcile Pipeline & `SyncPlan` IR
Rather than emitting independent ops per agent (which would conflict on shared directories), the planner resolves desired `(artifact, agent)` pairs into canonical `target_path` buckets, merges owning `agent_ids`, and emits a deterministic list of `SyncOp` items:
* `Install { artifact_id, agent_ids, target, strategy }`
* `Update { artifact_id, agent_ids, target, old_hash, new_hash }`
* `Remove { artifact_id, agent_ids, target }`
* `Adopt { artifact_id, agent_ids, target }` (user-approved takeover of an unmanaged path)
* `SkipConflict { artifact_id, agent_ids, target, reason }`
* `UpdateGitExclude { exclude_file, workspace_key, added, removed }`

### Cross-OS Deployment Fallback Chain
When `deploy.default_strategy = "auto"`:

| Priority | Mechanism | Platform / Condition |
|---|---|---|
| 1 | **Symlink** (`std::os::unix::fs::symlink` / `symlink_dir`) | Linux & macOS default; Windows when Developer Mode or privilege allows |
| 2 | **Directory Junction** (`junction::create`) | Windows default fallback — requires no admin elevation for local NTFS directories |
| 3 | **Managed Copy** (recursive copy + `blake3` digest in `state.json`) | Forced when agent sets `supports_symlinks = false`, cross-device link fails, or `project.git_mode = "vendored"` |

### Filesystem Safety, Concurrency & Ledger Verification
1. **Unmanaged path guard:** Check `state.json`. If `target_path` exists on disk but is **not** in the ledger, emit `SkipConflict(UnmanagedExisting)`. Never overwrite silently.
2. **Managed-copy drift guard:** Recompute the target's `blake3` hash (excluding OS junk files) and compare against `state.json`. If hashes differ, emit `SkipConflict(LocalEditsDetected)` so local edits are never lost.
3. **Lockfile integrity verification:** Before deploying from cache/fetch, verify the extracted skill's `blake3` hash matches `skm.lock`; abort with exit code `1` on mismatch.
4. **Atomic link swaps & safe junction removal:**
   * On POSIX, `Update` on a symlink creates a temporary symlink in the parent directory and calls `rename()` atomically so running agents never observe a missing directory.
   * On Windows, removing a junction or directory symlink **must** use `junction::delete` / `std::fs::remove_dir` (never `std::fs::remove_dir_all`), guaranteeing removal never traverses into or deletes the canonical store.
5. **Ledger locking & stale workspace pruning:** `state.json` and `skm.lock` are written via temp-file + atomic rename while holding `state.lock`. `skm doctor` and `skm gc` detect deleted/moved `workspace_root` paths in `state.json`, prune dead ledger entries, and garbage-collect unreferenced `store/blobs/*` directories.
6. **Interactive conflict resolution:** In the TUI Diff/Apply modal (or via `--force` / `--adopt` in CLI), users can resolve each conflict individually (`Adopt`, `Replace`, or `Skip`).

### Shared-Root vs. Isolated Linking
* **Isolated mode (default):** Agents with a private `project_dir` link into their private directory (`.claude/skills/<id>`, `.opencode/skills/<id>`, `.codex/skills/<id>`). Agents with `shared_root_only = true` (e.g., `agy`) always link into their `shared_project_dir` (`.agents/skills/<id>`).
* **Shared-root mode (`link_mode = "shared_root"`):** All agents declaring a `shared_project_dir` share a single materialized target under `.agents/skills/<id>`, tracked with all active `agent_ids` in `state.json`. Non-shared agents (`claude`, `claude-desktop`, `cursor` legacy, `windsurf`) link into their private paths.
* **Shared-root visibility & duplicate guard:**
  * Because agents that scan `.agents/skills` (e.g., `codex`, `opencode`, `pi`) automatically discover skills placed there for `agy`, the TUI matrix renders an explicit shared-root indicator (`⫘` / dimmed inherited glyph) when a skill is materialized in `.agents/skills`, preventing misleading "off" states.
  * `skm doctor` detects when the same skill exists in both `.agents/skills/<id>` and an agent's private directory (e.g., `.codex/skills/<id>`) and flags duplicate-discovery warnings.

### Project Git Integration (`project.git_mode`)
* **`local_exclude` (default):** Resolves the exclude file via `git rev-parse --git-path info/exclude` (correctly supporting standard repos, **Git worktrees**, and **submodules** where `.git` is a file). Maintains a workspace-scoped fenced block (`# >>> skm managed (<workspace-id>) >>>` ... `# <<< skm managed (<workspace-id>) <<<`) listing materialized managed paths and `skm.local.toml`. Keeps `git status` clean without touching tracked `.gitignore` or clobbering sibling worktrees.
* **`gitignore`:** Writes the same fenced block to the repository's `.gitignore`.
* **`vendored`:** Forces Managed Copy deployment and writes no ignore entries, enabling offline/zero-tool team checkouts.

---

## 6. TUI Design (Ratatui)

Running `skm` with no subcommands on an interactive TTY opens the dashboard.

### Screen Architecture

* **Top Status Bar (1 line):**
  * Active scope pill (`[G] Global` / `[P] Project: <repo-name>`)
  * Detected agents summary (`4 active · 1 dormant`)
  * Staged changes badge (`+2 ~1 -1 staged` or `Synced`)
* **Navigation Tabs (1 line):**
  * `1: Matrix` | `2: Discover` | `3: Agents` | `4: Doctor` *(future: `5: MCP` | `6: Hooks`)*
* **Tab 1 — Library & Matrix (Default):**
  * **Left Pane (35%):** Filterable skill list (`/` to search), showing skill ID, source badge (`git`, `reg`, `preset`, `local`), update indicator (`↑`), and lock revision.
  * **Center Pane (45%):** Interactive Skills × Agents grid. Columns show `Active`, `Pinned`, and `[repo]` Project-Visible agents. Cell glyphs indicate state: `●` linked, `◐` copied, `⫘` inherited via shared `.agents/skills`, `◇` staged add, `×` staged remove, `⚠` conflict, `○` off.
  * **Right/Bottom Drawer (20%, toggleable with `p`):** Rendered `SKILL.md` frontmatter + body preview, resolved store path, lock commit, and conflict details when focused on a `⚠` cell.
* **Tab 2 — Discover & Add:**
  * Live search bar across enabled registries + direct Git URL / preset input (`Ctrl+u`).
  * Multi-skill repo selector modal allowing cherry-picking individual skills before staging.
* **Tab 3 — Agents:**
  * Full catalog of built-in + custom TOML agents showing detection state, matched probe (`binary: /usr/local/bin/claude`), resolved global/project/shared paths, and one-key actions to **Pin**, **Ignore**, or **Open TOML**.
* **Tab 4 — Doctor:**
  * Actionable diagnostics for broken links, drifted managed copies, invalid `SKILL.md` frontmatter, skill ID vs. frontmatter `name` mismatches, global/project shadowing, duplicate shared-root collisions, stale workspaces, and out-of-sync lockfiles, with one-key repair (`f`).
* **Diff & Apply Modal (`s`):**
  * Grouped list of every pending filesystem and Git-exclude operation, inline conflict resolution toggles (`[A]dopt / [R]eplace / [S]kip`), and confirm (`Enter`) / abort (`Esc`).

### Keybindings & Async Model

| Key | Action |
|---|---|
| `h/j/k/l` or Arrows | Navigate skills list and agent matrix cells |
| `Space` | Toggle skill for focused agent (stages change, or applies immediately if `tui.instant_apply = true`) |
| `Enter` | Inspect focused skill / view conflict details in preview drawer |
| `a` | Toggle all agents for focused skill (or toggle undetected agents in Agents tab) |
| `d` | Stage removal of focused skill from manifest |
| `r` | Re-scan filesystem & re-compute `SyncPlan` |
| `Tab` / `1-4` | Switch top-level tabs |
| `g` | Toggle Global vs. Project scope (when inside a workspace) |
| `s` | Open Diff & Apply modal for staged `SyncPlan` |
| `u` | Undo last staged toggle (`U` to check upstream updates) |
| `/` / `Esc` | Fuzzy filter active list / clear filter or close modal |
| `?` / `q` | Help overlay / Quit (prompts if unapplied staged changes exist) |

**Non-blocking I/O:** Git fetches, registry HTTP searches, and background `--version` probes run on Tokio tasks communicating over bounded `mpsc` channels so the Ratatui event loop stays responsive at 60 FPS with inline spinners.

---

## 7. CLI Specification & Exit Codes

Every TUI capability has a scriptable CLI counterpart executing the exact same `skm-core` planner.

### Subcommands

| Command | Description | Key Flags |
|---|---|---|
| `skm` | Launch interactive TUI (falls back to `status` if stdout is not a TTY) | `--scope global\|project` |
| `skm sync` | Reconcile disk state against manifest + lockfile for detected agents | `--scope global\|project\|all`, `--dry-run`, `--agent <id>`, `--all`, `--adopt`, `--force`, `--json` |
| `skm add <source>` | Add a skill, multi-skill pack, or preset from Git/registry/local | `--skill <name>`, `--ref <ref>`, `--preset`, `--global`, `--local` (writes `skm.local.toml`), `--no-sync` |
| `skm remove <id>` | Remove skill from manifest and unlink managed targets | `--global`, `--local`, `--purge-store` |
| `skm update [id]` | Fetch upstream changes, update `skm.lock`, and re-sync | `--scope`, `--check`, `--dry-run`, `--json` |
| `skm status` | Show desired vs. actual matrix and drift/conflict summary | `--scope global\|project\|all`, `--json` |
| `skm agents` | List agents, detection states, matched probes, and resolved paths | `--all`, `--pin <id>`, `--ignore <id>`, `--json` |
| `skm doctor` | Audit links, copy drift, frontmatter validity, shadowing, stale workspaces, and duplicate roots | `--fix`, `--json` |
| `skm gc` | Prune dead workspaces from `state.json` and remove unreferenced store blobs & expired caches | `--dry-run`, `--json` |
| `skm init` | Scaffold a project-local `skm.toml` (optionally importing/adopting existing agent skills) | `--from-existing [adopt\|import]`, `--git-mode <mode>` |

> **`skm init --from-existing` Modes:**
> * `adopt` (default): Leaves existing in-repo skill directories in place and registers them in `skm.toml` as `path = "./..."` local skills + records ownership in `state.json`.
> * `import`: Snapshots existing skills into the content-addressed store, registers them, and replaces targets with managed links/copies.

### Exit Codes (CI & Automation Contract)
* `0` — Success / in sync.
* `1` — Runtime, integrity, or I/O error (Git failure, lockfile hash mismatch, invalid manifest, preset collision, network timeout).
* `2` — Sync completed with unresolved conflicts or `doctor` / `update --check` detected drift.
* `3` — Invalid CLI arguments or unknown agent/skill ID.

---

## 8. Extension Boundaries: Phase 1.5 (MCP) & Phase 2 (Hooks)

To ensure MCP and Hooks snap into `skm-core` without refactoring the planner, ledger, or TUI Diff modal, v1 establishes three explicit trait seams.

### Core Trait Seams

```rust
pub trait ArtifactAdapter: Send + Sync {
    fn kind(&self) -> ArtifactKind; // Skill | Mcp | Hook

    /// Plans across all resolved agents for a scope simultaneously so adapters can
    /// deduplicate shared-root targets (e.g., .agents/skills) and coordinate
    /// workspace-wide tools (e.g., external hook recipes).
    fn plan(
        &self,
        desired: &ResolvedManifest,
        agents: &[ResolvedAgent],
        ledger: &OwnershipLedger,
    ) -> Result<Vec<SyncOp>>;
}

pub trait ConfigPatcher: Send + Sync {
    /// Losslessly inserts/updates/removes only managed keys while preserving
    /// user formatting, comments, and unmanaged sibling entries.
    fn plan_patch(&self, file: &Path, managed_ops: &[PatchOp]) -> Result<FileDiff>;
    fn apply_patch(&self, file: &Path, diff: &FileDiff) -> Result<()>;
}
```

### Phase 1.5: MCP Config Management
* **Unified Manifest Block:**
  ```toml
  [mcp.postgres]
  transport = "stdio"
  command = "npx"
  args = ["-y", "@modelcontextprotocol/server-postgres"]
  env = { DATABASE_URL = "${TEAM_DB_URL}" }
  agents = ["claude", "cursor", "agy"]
  ```
* **Secret Hygiene:** `skm` validates that manifests never contain raw token literals where env indirection is expected, interpolating or forwarding `${ENV_VAR}` syntax per agent convention (and refusing to write plaintext secrets into tracked project files).
* **Lossless Patching:** Uses `toml_edit` for TOML configs (e.g., Codex `config.toml`) and a comment/formatting-preserving JSONC patcher for JSON configs (`.mcp.json`, `mcp_config.json`, `opencode.json`). `state.json` records managed server keys (`mcpServers.postgres`) so removing an MCP entry removes *only* that key while leaving manual edits untouched.

### Phase 2: Two-Tier Hook Management
Because coding agents use incompatible hook runtimes (JSON stdio hooks, TypeScript plugins, Python plugins, prompt rule files), hooks split cleanly into two adapters:

1. **External Tool Recipes (e.g., `rtk`):**
   * Wraps tools that ship and maintain their own per-agent installers.
   * Recipe TOML defines `binary`, `min_version`, `install_cmd` (e.g., `rtk init --global`), `status_cmd` (`rtk init --show`), and `uninstall_cmd`.
   * `skm` detects binary presence, runs health checks in `skm doctor`, surfaces toggle state in the Hooks tab, and invokes install/uninstall through the `SyncPlan` modal without duplicating `rtk`'s per-agent JSON/TS plumbing.
2. **Declarative Native Command Hooks:**
   * For simple custom lifecycle hooks (e.g., `pre_tool_use` shell checks), translates a minimal portable spec into target JSON/TOML entries for agents whose `[hooks].driver` declares compatibility (`claude`, `codex`, `cursor` legacy, `grok`, `agy`), while emitting a clear `UnsupportedDriver` notice for plugin-only runtimes (`opencode`, `pi`) rather than failing silently.

---

## 9. Implementation Roadmap & Testing Strategy

### Milestones
1. **M1 — Core Engine & CLI MVP:** Lossless `toml_edit` manifest/lockfile parsing, embedded agent descriptors, auto-detection probing, shared-cache system `git` fetcher + `SKILL.md` scanner with path sanitization, content-addressed store + cross-OS `blake3` hashing, symlink/junction/copy deployer, locked atomic ownership ledger, and `skm init / add / sync / status / agents / gc`.
2. **M2 — Ratatui Dashboard:** Library & Matrix view (including shared-root coupling glyphs), staged `SyncPlan` Diff/Apply modal, `SKILL.md` preview drawer, Agents & Doctor tabs, and async worker loop.
3. **M3 — Registries, Presets & Polish:** `StaticCatalogProvider`, `CommunityIndexProvider`, locked team preset expansion & override merging, worktree-safe `git rev-parse --git-path info/exclude` automation, shell completions, and cross-OS release binaries (Linux x86_64/arm64, macOS arm64/x86_64, Windows x86_64).
4. **M4 — Phase 1.5 (MCP) & Phase 2 (Hooks):** Activate `ConfigPatcher`, MCP tab/sync, and Recipe + Native Hook adapters.

### Testing Strategy
* **Unit Tests:** Lossless `toml_edit` manifest/lockfile round-trips, preset collision & override precedence, `SKILL.md` frontmatter edge cases & path-traversal rejection, cross-OS `blake3` determinism, target-grouped `SyncPlan` conflict matrix (unmanaged path, drifted copy, shared-root deduplication), and fenced `info/exclude` edits.
* **Hermetic Integration Tests:** Isolated `SKM_*` temp dirs + local bare Git repos (and Git worktrees) in `tempfile::TempDir` exercising shared-cache sparse checkout, lockfile SHA pinning & hash-mismatch failure, offline cache reuse, `skm gc` stale-workspace pruning, and `skm sync --json` snapshots.
* **Cross-OS CI Matrix:** GitHub Actions running `cargo test` on `ubuntu-latest`, `macos-latest`, and `windows-latest` (specifically verifying unprivileged Windows directory junctions, safe junction deletion without traversing the store, CRLF-safe hashing, and managed-copy fallback). Ubuntu and Windows run on every pull request; macOS runs on pushes to `main`, manual dispatch, and pull requests labelled `ci:macos`, because hosted macOS runners queue for long periods.
