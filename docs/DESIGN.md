# `skm` — Agent-Agnostic Skills Manager Design Specification (`DESIGN.md`)

> **Working Name:** `skm` (placeholder; easily renamed across crate/binary/config paths)  
> **Target Stack:** Rust (single static binary), Ratatui (TUI), Clap (CLI), Tokio (async I/O)  
> **Target Platforms:** Linux, macOS, Windows (native)  
> **Status:** Locked Architecture Frame — Ready for Implementation

---

## Overview

`skm` is an open-source, TUI-first, single-binary manager for AI coding agent skills. It provides a central canonical library and a visual Skills × Agents matrix without a desktop runtime, while backing workflows with declarative manifests and lockfiles for reproducible team setups.

### Scope Boundaries

| Phase | Deliverables |
|---|---|
| **v1 (Skills Core)** | Canonical skill store, Git/Registry/Local/Preset sources, auto-detection of installed agents, config-driven agent descriptors (6 built-in agents), cross-OS deployment (symlink / Windows junction / managed copy), ownership ledger, staged TUI dashboard, scriptable CLI parity. |
| **Phase 1.5 (MCP Configs)** | Unified MCP server registry in manifests, `${ENV_VAR}` secret indirection, lossless format-preserving patching of agent JSON/JSONC/TOML configs. |
| **Phase 2 (Hooks)** | Two-tier hook management: external tool recipe orchestration (e.g., `rtk`) plus declarative native command hooks for agents with compatible hook schemas. |
| **Phase 3 (Subagent Management, v0.7.0)** | First-class `[subagents.<id>]` artifacts from Git, local paths, registries (`kind = "subagent"`), and presets; per-agent rendering to `claude_md`, `cursor_md`, `opencode_md`, `codex_toml`, and `agy_md`; single-file deploy, ledger status, Doctor checks, CLI/TUI workflows. |

### Non-Goals (v1)
* Acting as a runtime proxy or wrapper around coding agents.
* Hosting a proprietary cloud backend or requiring user accounts.
* Mutating user-managed files outside recorded ownership without explicit confirmation.
* Reimplementing third-party hook tool internals (such as `rtk` command rewriters).

---

## 1. System Architecture & Workspace Layout

Both the TUI and CLI are thin frontends over a single deterministic engine (`skm-core`). Every state mutation flows through a three-stage pipeline:

1. **Plan:** Load manifests, resolve sources/lockfile, probe installed agents, inspect the filesystem and ownership ledger, and compute a pure `SyncPlan` containing typed operations and detected conflicts.
2. **Preview:** Render the `SyncPlan` in the TUI Diff/Apply modal or CLI `--dry-run` / `--json` output. Zero filesystem writes occur before this stage completes.
3. **Apply:** Execute approved operations transactionally where possible, update the ownership ledger (`state.json`), and refresh project Git exclude blocks.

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
    │       ├── config.rs       # Global config & OS path resolution
    │       ├── manifest.rs     # skm.toml, skm.lock, preset.toml schemas
    │       ├── store.rs        # Canonical store, hashing, garbage collection
    │       ├── ledger.rs       # state.json ownership tracking
    │       ├── git.rs          # System git runner + exclude block manager
    │       ├── registry/       # RegistryProvider trait + Static & Community impls
    │       ├── discovery.rs    # SKILL.md parser & leaf directory projection
    │       ├── agents/         # AgentDescriptor loader & OS probing engine
    │       ├── subagents/      # Subagent frontmatter parsing helpers/renderers + notices
    │       ├── engine/         # Planner, SyncPlan IR, Deployer, Conflict resolver
    │       └── adapters/       # ArtifactAdapter trait (skill, MCP, hooks, subagent adapters)
    ├── skm-tui/                # Ratatui application, state machine, async worker
    └── skm-cli/                # Clap binary entrypoint dispatching to TUI or subcommands
```

### Core Dependency Selections
* **TUI & CLI:** `ratatui`, `crossterm`, `clap` (with derive + shell completions)
* **Async & HTTP:** `tokio`, `reqwest` (rustls-tls to avoid OpenSSL packaging issues)
* **Serialization & Patching:** `serde`, `toml`, `toml_edit`, `serde_json`, `serde_yaml` (for `SKILL.md` frontmatter)
* **OS & Filesystem:** `directories`, `junction` (native Windows directory junctions), `which`, `walkdir`, `blake3` (fast content hashing for managed copies)

---

## 2. Filesystem Layout & Data Schemas

### OS Storage Paths

| Purpose | Linux | macOS | Windows |
|---|---|---|---|
| **Global Config & Manifest** | `~/.config/skm/` | `~/Library/Application Support/skm/` | `%APPDATA%\skm\` |
| **User Agent Descriptors** | `~/.config/skm/agents/*.toml` | `~/Library/Application Support/skm/agents/*.toml` | `%APPDATA%\skm\agents\*.toml` |
| **Canonical Store & Ledger** | `~/.local/share/skm/` | `~/Library/Application Support/skm/` | `%LOCALAPPDATA%\skm\` |
| **Registry / Git Cache** | `~/.cache/skm/` | `~/Library/Caches/skm/` | `%LOCALAPPDATA%\skm\cache\` |

Inside the canonical data directory:
* `store/blobs/<blake3-16>/` — Immutable content-addressed blobs. Skills store an extracted leaf directory (`SKILL.md` plus companion files such as `scripts/`, `references/`, `assets/`); subagents store a one-file source blob (`source.md`) and rendered output blobs (`<id>.md` or `<id>.toml`). Ledger `store_path` values point at rendered blobs for subagents so garbage collection keeps them alive while referenced.
* `state.json` — Local ownership ledger (machine-local, never committed to Git), including `artifact_kind = "subagent"` entries whose `target_path` is the single deployed file and whose `content_hash` is the hash of the rendered output.

Inside the cache directory (`SKM_CACHE_DIR`):
* `subagent-renders/<cache-key>.json` — Render metadata per `(source hash, subagent ID, format, RENDERER_VERSION)` so unchanged renders reuse store blobs without re-rendering.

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
url = "[https://skills.sh](https://skills.sh)"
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

### Declarative Manifest (`skm.toml`)

Used identically for **global** (`~/.config/skm/skm.toml`) and **project-local** (`./skm.toml`) scopes.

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

[skills.spec-driven-dev]
source = "github:addyosmani/agent-skills"
subpath = "skills/spec-driven-development"
ref = "main"
agents = "all"                  # "all" (detected) | ["claude", "agy"] | { exclude = ["pi"] }

[skills.internal-deploy]
source = "git@git.company.com:infra/deploy-skill.git"
ref = "v2.1.0"
agents = ["claude", "opencode", "agy"]

[skills.local-scratch]
path = "../my-local-skills/scratch"
agents = ["claude"]

[subagents.marketing-growth-hacker]
source = "msitarzewski/agency-agents"
subpath = "marketing/marketing-growth-hacker.md"   # the file, not a folder
ref = "main"
agents = ["claude", "codex"]                        # same AgentSelection as skills
enabled = true

[subagents.my-reviewer]
path = "../my-subagents/reviewer.md"                # local file
link_mode = "direct"                                # direct | snapshot

# --- Reserved sections parsed & preserved by v1, executed in Phase 1.5 / 2 ---
[mcp]
[hooks]
```

`SubagentSpec` mirrors `SkillSpec` (`source`, `subpath`, `ref`, `path`, `link_mode`, `agents`, `enabled`, `registry`) with `subpath`/`path` pointing at a file. It merges across global, project, and `skm.local.toml` layers and preset `[subagents.<id>]` entries exactly like skills; preset collisions require an explicit override.

---

### Lockfile (`skm.lock`)

Committed alongside project `skm.toml` (and maintained globally for reproducible rollbacks). Guarantees every teammate receives bit-identical skill versions.

```toml
schema_version = 1
generated_by = "skm 0.1.0"

[[skills]]
id = "spec-driven-dev"
source = "[https://github.com/addyosmani/agent-skills.git](https://github.com/addyosmani/agent-skills.git)"
subpath = "skills/spec-driven-development"
resolved_commit = "9f82c1e4a0b7d31e5f9c2a1b4d8e7f6a5c4b3a21"
content_hash = "blake3:4a91f0c8e2d7..."
skill_name = "spec-driven-development"

[[subagents]]
id = "marketing-growth-hacker"
source_kind = "git"                  # git | local_snapshot
source = "https://github.com/msitarzewski/agency-agents.git"
subpath = "marketing/marketing-growth-hacker.md"
ref = "main"
resolved_commit = "a1b2c3d4e5f6..."
content_hash = "blake3:9c8d7e6f5a4b..."  # store hash of the one-file source blob (source.md)
display_name = "Growth Hacker"
# from_preset = "team-core"          # Present when expanded from a preset
```

> **Compatibility / upgrade note:** the lockfile `schema_version` stays `1` because older skm versions do not check it. Older versions ignore `[subagents]`, but an older skm that rewrites `skm.lock` drops the `[[subagents]]` entries. Mixed-version teams should upgrade together.

---

### Ownership Ledger (`state.json`)

Tracks every path materialized by `skm` on the current machine so `skm` never silently overwrites or deletes unmanaged user files.

```json
{
  "schema_version": 1,
  "entries": [
    {
      "scope": "project",
      "workspace_root": "/home/user/work/project-repo",
      "artifact_kind": "skill",
      "artifact_id": "internal-deploy",
      "agent_id": "claude",
      "target_path": "/home/user/work/project-repo/.claude/skills/internal-deploy",
      "store_path": "/home/user/.local/share/skm/store/internal-deploy/9f82c1e",
      "strategy": "symlink",
      "content_hash": "blake3:4a91f0c8e2d7...",
      "updated_at": "2026-12-17T08:50:00Z"
    }
  ]
}
```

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
    },
    {
      "id": "growth-hacker",
      "name": "Growth Hacker",
      "kind": "subagent",
      "source": "git@git.company.com:marketing/agency-agents.git",
      "subpath": "marketing/marketing-growth-hacker.md",
      "default_ref": "main"
    }
  ]
}
```

For subagents, `subpath` names the Markdown file (validated against traversal); `kind` defaults to `"skill"` so existing catalogs keep working. The public community index does not currently advertise a subagent kind, so subagents are private/static-catalog only for now.

---

## 3. Agent Descriptor Specification & Auto-Detection

Adding a new agent requires **no Rust code** for standard skill directories: drop a TOML file into `~/.config/skm/agents/<id>.toml`. User files with the same `id` as a built-in override the built-in definition cleanly.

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
layout = "flat"                 # Leaf dir containing SKILL.md directly under target dir
shared_root = true              # Project path uses the cross-agent .agents/skills standard
supports_symlinks = true

[subagents]
global_dir = "~/.gemini/config/agents"
project_dir = ".agents/agents"
format = "agy_md"               # claude_md | cursor_md | opencode_md | codex_toml | agy_md
supports_symlinks = false       # Antigravity boundary rules deny symlink targets escaping config roots

# Reserved boundaries for Phase 1.5 and Phase 2
[mcp]
global_file = "~/.gemini/config/mcp_config.json"
project_file = ".agents/mcp.json"
format = "json"
root_key = "mcpServers"
adapter = "standard_mcp"

[hooks]
driver = "plugin_dir"
global_dir = "~/.gemini/config/plugins"
project_dir = ".agents/plugins"
```

> **Schema extensions:** `[detect]` also accepts `config_dirs_{macos,windows,linux}` and `env_home_subdir`; `[mcp]` accepts `global_file_{macos,windows,linux}`, `project_format`, `project_root_key`, and `project_adapter` so agents with OS-specific config paths or different global/project schemas (e.g. Copilot CLI `mcpServers` vs VS Code `servers`, Zed `context_servers`) are described declaratively. Built-in adapters: `standard_mcp`, `cursor_mcp`, `opencode_mcp`, `codex_toml_mcp`, `grok_toml_mcp`, `zed_mcp`, `windsurf_mcp`, `copilot_mcp`, and `vscode_mcp` (with `${env:VAR}` interpolation for Cursor, Windsurf, and VS Code). Claude Desktop shares Claude Code's skill folders but uses its own platform-specific `claude_desktop_config.json` for MCP.
>
> `[subagents]` is optional and requires `global_dir`, `project_dir`, and `format`; `supports_symlinks` defaults to `true` (`false` forces managed copies). An unknown `format` is a descriptor validation error, and omitting the section marks the agent unsupported for subagents (`unsupported_agent` notice / `—` in the TUI grid). Paths expand like `[skills]` directories, including `env_home` overrides (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `AGY_HOME`, resolving to `<env_home>/agents`) and user descriptor overrides; custom agents can add subagent support with TOML only. Built-in formats: `claude` → `claude_md`, `cursor` → `cursor_md`, `opencode` → `opencode_md`, `codex` → `codex_toml`, `agy` → `agy_md` (managed copy because `supports_symlinks = false`); other built-ins omit `[subagents]`.

### Built-In v1 Agent Matrix

| ID | Agent | Detect Probes (Summary) | Global Skills Dir | Project Skills Dir | Shared Root |
|---|---|---|---|---|---|
| `agy` | Google Antigravity | `agy` bin, `$AGY_HOME` / `~/.gemini/config`, OS app | `~/.gemini/config/skills` | `.agents/skills` | Project only |
| `claude` | Claude Code | `claude` bin, `$CLAUDE_CONFIG_DIR` / `~/.claude` | `~/.claude/skills` | `.claude/skills` | No |
| `claude-desktop` | Claude Desktop | OS app/config dirs (`~/Library/Application Support/Claude`, `%APPDATA%\Claude`, `~/.config/Claude`) | `~/.claude/skills` | `.claude/skills` | No (MCP: OS-specific `claude_desktop_config.json`) |
| `cline` | Cline | `cline` bin, `$CLINE_DIR` / `~/.cline` | `~/.cline/skills` | `.cline/skills` | Optional (`.agents/skills`) |
| `codex` | Codex CLI | `codex` bin, `$CODEX_HOME` / `~/.codex` | `~/.codex/skills` | `.codex/skills` | Optional (`.agents/skills`) |
| `copilot` | VS Code / Copilot | `copilot` bin, `$COPILOT_HOME` / `~/.copilot`, VS Code app | `~/.copilot/skills` | `.github/skills` | Optional (`.agents/skills`) |
| `cursor` | Cursor (legacy) | `cursor` bin, `~/.cursor`, OS app | `~/.cursor/skills` | `.cursor/skills` | No |
| `gemini` | Gemini CLI | `gemini` bin, `$GEMINI_CLI_HOME/.gemini` / `~/.gemini` | `~/.gemini/skills` | `.gemini/skills` | Optional (`.agents/skills`) |
| `grok` | Grok Build | `grok` bin, `$GROK_HOME` / `~/.grok` | `~/.grok/skills` | `.grok/skills` | Optional (`.agents/skills`) |
| `opencode` | OpenCode | `opencode` bin, `~/.config/opencode` | `~/.config/opencode/skills` | `.opencode/skills` | Optional (`.agents/skills`) |
| `pi` | Pi | `pi` bin, `~/.pi/agent` | `~/.pi/agent/skills` | `.pi/skills` | Optional (`.agents/skills`) |
| `roo` | Roo Code | `~/.roo`, VS Code global MCP storage | `~/.roo/skills` | `.roo/skills` | Optional (`.agents/skills`) |
| `windsurf` | Windsurf | `windsurf` bin, `~/.codeium/windsurf`, OS app | `~/.codeium/windsurf/skills` | `.windsurf/skills` | No |
| `zed` | Zed | `zed`/`zeditor` bin, `~/.config/zed` / `%APPDATA%\Zed`, OS app | `~/.agents/skills` | `.agents/skills` | Shared only (`.agents/skills`) |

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
3. **Local Paths:** `./relative/path` or `/abs/path` (linked directly or snapshotted into store when developing local skills).
4. **Team Presets:** Git or HTTPS URL pointing to a `preset.toml` bundle that expands into skill entries.

### System `git` Transport
* Invokes the user's system `git` binary with `GIT_TERMINAL_PROMPT=0` so authentication failures return structured errors instead of hanging the TUI.
* Automatically inherits `~/.ssh/config`, `ssh-agent` (Linux/macOS/Windows OpenSSH), internal TLS CA bundles, and Git credential helpers.
* **Monorepo optimization:** Uses `git clone --filter=blob:none --no-checkout --depth 1` plus `git sparse-checkout set <subpath>` when extracting a single skill from a multi-skill repository, then copies the resolved tree into the immutable store directory and records the commit SHA in `skm.lock`.

### `SKILL.md` Discovery & Leaf Projection
* Scanning a repo walks directories (respecting `.gitignore` and skipping `.git/`, `node_modules/`) looking for `SKILL.md` files with valid YAML frontmatter (`name`, `description`).
* Single-skill repos install immediately; multi-skill repos present an interactive picker in the TUI (or `--skill <name>` / `--all` in CLI).
* **Flat leaf projection:** Every deployed target links or copies the **leaf directory directly containing `SKILL.md`** to `<agent_skills_dir>/<skill_id>`. This prevents nested-folder discovery failures in agents that only scan one directory level deep (such as `agy` global scope).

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

### Reconcile Pipeline & `SyncPlan` IR
The planner computes a deterministic list of `SyncOp` items:
* `Install { artifact_id, agent_id, target, strategy }`
* `Update { artifact_id, agent_id, target, old_rev, new_rev }`
* `Remove { artifact_id, agent_id, target }`
* `Adopt { artifact_id, agent_id, target }` (user-approved takeover of an unmanaged path)
* `SkipConflict { artifact_id, agent_id, target, reason }`
* `UpdateGitExclude { repo_root, added, removed }`

### Cross-OS Deployment Fallback Chain
When `deploy.default_strategy = "auto"`:

| Priority | Mechanism | Platform / Condition |
|---|---|---|
| 1 | **Symlink** (`std::os::unix::fs::symlink` / `symlink_dir`) | Linux & macOS default; Windows when Developer Mode or privilege allows |
| 2 | **Directory Junction** (`junction::create`) | Windows default fallback — requires no admin elevation for local NTFS directories |
| 3 | **Managed Copy** (recursive copy + `blake3` digest in `state.json`) | Forced when agent sets `supports_symlinks = false`, cross-device link fails, or `project.git_mode = "vendored"` |

### Conflict Safety & Ledger Verification
Before mutating any target path:
1. Check `state.json`. If the path exists on disk but is **not** in the ledger, emit `SkipConflict(UnmanagedExisting)`. Never overwrite silently.
2. If the path is a **Managed Copy**, recompute its `blake3` hash and compare against `state.json`. If the hashes differ, emit `SkipConflict(LocalEditsDetected)` so local modifications are never lost.
3. In the TUI Diff/Apply modal (or via `--force` / `--adopt` in CLI), users can resolve each conflict individually (`Adopt`, `Replace`, or `Skip`).

### Shared-Root vs. Isolated Linking
* **Isolated mode (default):** Each enabled agent gets its own link in its private directory (`.claude/skills/<id>`, `.opencode/skills/<id>`, `.codex/skills/<id>`). Guarantees per-agent granularity in the matrix.
* **Shared-root mode (`link_mode = "shared_root"`):** Agents declaring `shared_root = true` share a single link under `.agents/skills/<id>`, while non-shared agents link into their private paths.
* **Duplicate guard:** `skm doctor` detects when the same skill exists in both `.agents/skills/<id>` and an agent's private directory (e.g., `.codex/skills/<id>`) and flags duplicate-discovery warnings.

### Project Git Integration (`project.git_mode`)
* **`local_exclude` (default):** Maintains a fenced block (`# >>> skm managed >>>` ... `# <<< skm managed <<<`) inside `.git/info/exclude` listing only materialized managed paths. Keeps `git status` clean per developer without modifying tracked `.gitignore`.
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
  * `1: Matrix` | `2: Discover` | `3: Agents` | `4: Doctor` | `5: MCP` | `6: Hooks` | `7: Subagents` | `8: Recipes`
* **Tab 1 — Library & Matrix (Default):**
  * **Left Pane (35%):** Filterable skill list (`/` to search), showing skill ID, source badge (`git`, `reg`, `preset`, `local`), update indicator (`↑`), and lock revision.
  * **Center Pane (45%):** Interactive Skills × Agents grid. Columns show `Active`, `Pinned`, and `[repo]` Project-Visible agents. Cell glyphs indicate state: `●` linked, `◐` copied, `◇` staged add, `×` staged remove, `⚠` conflict, `○` off.
  * **Right/Bottom Drawer (20%, toggleable with `p`):** Rendered `SKILL.md` frontmatter + body preview, resolved store path, and lock commit.
* **Tab 2 — Discover & Add:**
  * Live search bar across enabled registries + direct Git URL / preset input (`Ctrl+u`).
  * Multi-skill repo selector modal allowing cherry-picking individual skills before staging.
* **Tab 3 — Agents:**
  * Full catalog of built-in + custom TOML agents showing detection state, matched probe (`binary: /usr/local/bin/claude`), resolved global/project paths, and one-key actions to **Pin**, **Ignore**, or **Open TOML**.
* **Tab 4 — Doctor:**
  * Actionable diagnostics for broken links, drifted managed copies, invalid `SKILL.md` frontmatter, duplicate shared-root collisions, and out-of-sync lockfiles, with one-key repair (`f`).
* **Diff & Apply Modal (`s`):**
  * Grouped list of every pending filesystem and Git-exclude operation, inline conflict resolution toggles (`[A]dopt / [R]eplace / [S]kip`), and confirm (`Enter`) / abort (`Esc`).

### Keybindings & Async Model

| Key | Action |
|---|---|
| `h/j/k/l` or Arrows | Navigate skills list and agent matrix cells |
| `Space` | Toggle skill for focused agent (stages change, or applies immediately if `tui.instant_apply = true`) |
| `a` | Toggle all agents for focused skill (or toggle undetected agents in Agents tab) |
| `Tab` / `1-4` | Switch top-level tabs |
| `g` | Toggle Global vs. Project scope (when inside a workspace); outside one, previews existing project skills before creating `skm.toml` |
| `s` | Open Diff & Apply modal for staged `SyncPlan` |
| `u` | Undo last staged toggle (`U` to check upstream updates) |
| `/` | Fuzzy filter active list |
| `?` / `q` | Help overlay / Quit (prompts if unstaged changes exist) |

**Non-blocking I/O:** Git fetches, registry HTTP searches, and background `--version` probes run on Tokio tasks communicating over bounded `mpsc` channels so the Ratatui event loop stays responsive at 60 FPS with inline spinners.

---

## 7. CLI Specification & Exit Codes

Every TUI capability has a scriptable CLI counterpart executing the exact same `skm-core` planner.

### Subcommands

| Command | Description | Key Flags |
|---|---|---|
| `skm` | Launch interactive TUI (falls back to `status` if stdout is not a TTY) | `--scope global\|project` |
| `skm sync` | Reconcile disk state against manifest + lockfile for detected agents | `--dry-run`, `--agent <id>`, `--all`, `--adopt`, `--json` |
| `skm add <source>` | Add a skill, multi-skill pack, or preset from Git/registry/local (prints agent-specific next steps after deployment) | `--skill <name>`, `--ref <ref>`, `--preset`, `--global`, `--no-sync` |
| `skm remove <id>` | Remove skill from manifest and unlink managed targets | `--global`, `--purge-store` |
| `skm update [id]` | Fetch upstream changes, update `skm.lock`, and re-sync | `--check`, `--dry-run`, `--json` |
| `skm status` | Show desired vs. actual matrix and drift/conflict summary | `--scope`, `--json` |
| `skm agents` | List agents, detection states, matched probes, and resolved paths | `--all`, `--pin <id>`, `--ignore <id>`, `--json` |
| `skm doctor` | Audit links, copy drift, frontmatter validity, and duplicate roots | `--fix`, `--json` |
| `skm init` | Scaffold a project-local `skm.toml` (previews and confirms adoption of existing skills) | `--from-existing`, `--dry-run`, `--yes`, `--skill <id>`, `--empty`, `--git-mode <mode>` |
| `skm import` | Preview and import existing unmanaged skills, MCP servers, and native command hooks (Project or `--global`) | `--dry-run`, `--yes`, `--skill <id>`, `--mcp <id>`, `--hook <id>`, `--no-sync`, `--json` |

### Exit Codes (CI & Automation Contract)
* `0` — Success / in sync.
* `1` — Runtime or I/O error (Git failure, invalid manifest, network timeout).
* `2` — Sync completed with unresolved conflicts or `doctor` / `update --check` detected drift.
* `3` — Invalid CLI arguments or unknown agent/skill ID.

---

## 8. Extension Boundaries: Phase 1.5 (MCP) & Phase 2 (Hooks)

To ensure MCP and Hooks snap into `skm-core` without refactoring the planner, ledger, or TUI Diff modal, v1 establishes three explicit trait seams.

### Core Trait Seams

```rust
pub trait ArtifactAdapter: Send + Sync {
    fn kind(&self) -> ArtifactKind; // Skill | Mcp | Hook
    fn plan(
        &self,
        desired: &Manifest,
        agent: &ResolvedAgent,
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
   * Recipe TOML defines `binary`, `min_version`, `install_cmd` (e.g., `rtk init --global`), `status_cmd` (`rtk init --show`), and `uninstall_cmd`, with optional `global_*` / `project_*` variants of each command (including `global_status_cmd` / `project_status_cmd`, so health checks look at the install for the scope being checked).
   * `binary` + `min_version` describe the prerequisite on `PATH`; for tools run through a runtime (`binary = "node"` for an `npx` package), the optional `tool_version_marker` / `tool_version_cmd` read the tool's own version for display, without affecting the `min_version` check.
   * `skm` detects binary presence, runs health checks in `skm doctor`, surfaces toggle state in the Recipes tab, and invokes install/uninstall through the `SyncPlan` modal without duplicating `rtk`'s per-agent JSON/TS plumbing. First-class recipes live under `[recipes.<id>]` and are tracked with ledger `artifact_kind = "recipe"`; legacy `[hooks.<id>] kind = "recipe"` entries remain supported with their original `hook` ledger kind.
2. **Declarative Native Command Hooks:**
   * For simple custom lifecycle hooks (e.g., `pre_tool_use` shell checks), translates a minimal portable spec into target JSON/TOML entries for agents whose `[hooks].driver` declares compatibility (`claude`, `codex`, `cursor` legacy, `grok`, `agy`), while emitting a clear `UnsupportedDriver` notice for plugin-only runtimes (`opencode`, `pi`) rather than failing silently.

### Phase 3: Subagent Management (v0.7.0)
Subagents are managed alongside skills through a dedicated `SubagentAdapter` and pure renderers:
* **Source and store:** each subagent is one Markdown file (`name`, `description`, non-empty body; optional `tools`, `model`, `color`). Discovery accepts `.md` candidates with valid frontmatter, skips README/skill-reference files, and slugifies the file stem as the ID. The source file is stored as `store/blobs/<hash>/source.md`; rendered output blobs hold one target file (`<id>.md` or `<id>.toml`) keyed by `(source hash, ID, format, RENDERER_VERSION)`.
* **Renderers:** `claude_md` (lossless frontmatter subset), `cursor_md` (model allowlist, `readonly: true`), `opencode_md` (`mode: subagent`, color mapping, permission settings), `codex_toml` (`toml_edit`, `developer_instructions`), and `agy_md` (Antigravity tool mapping and managed-copy deploy). Lossy conversions emit notices (`restriction_dropped`, `model_dropped`, `color_dropped`, `tool_unmapped`, `reserved_builtin_name`); restrictions are never silently widened.
* **Deployment and status:** single-file symlink/copy deployment (`deploy_file_target`), ledger entries with `artifact_kind = "subagent"`, `StatusReport.subagents` per-agent cells (`linked`, `copied`, `pending`, `conflict`, `unsupported`, `off`), and Doctor checks for broken links, copy drift, stale renders, lossy notices, invalid frontmatter, orphans, and shadowing.
* **CLI and TUI:** `skm subagents list/add/remove`, subagents in `sync`, `update`, `status`, `agents`, and `doctor`; a `7: Subagents` TUI tab with the shared grid/preview/Diff modal and Discover source-kind picker; registry catalog `kind = "subagent"` entries and preset `[subagents]` expansion with `from_preset` lock entries.

---

## 9. Implementation Roadmap & Testing Strategy

### Milestones
1. **M1 — Core Engine & CLI MVP:** Manifest/lockfile parsing, embedded agent descriptors, auto-detection probing, system `git` fetcher + `SKILL.md` scanner, symlink/junction/copy deployer, ownership ledger, and `skm init / add / sync / status / agents`.
2. **M2 — Ratatui Dashboard:** Library & Matrix view, staged `SyncPlan` Diff/Apply modal, `SKILL.md` preview drawer, Agents & Doctor tabs, and async worker loop.
3. **M3 — Registries, Presets & Polish:** `StaticCatalogProvider`, `CommunityIndexProvider`, team preset expansion, `.git/info/exclude` automation, shell completions, and cross-OS release binaries (Linux x86_64/arm64, macOS arm64/x86_64, Windows x86_64).
4. **M4 — Phase 1.5 (MCP) & Phase 2 (Hooks):** Activate `ConfigPatcher`, MCP tab/sync, and Recipe + Native Hook adapters.
5. **M5 — Phase 3 (Subagent Management, v0.7.0):** Subagent data model/discovery, renderers for Claude Code/Cursor/OpenCode/Codex CLI/Antigravity, single-file deploy and Doctor diagnostics, `skm subagents` CLI and TUI Subagents tab, registry `kind` and preset `[subagents]`, and docs. See `docs/DESIGN-subagent.md` for the detailed specification.

### Testing Strategy
* **Unit Tests:** Manifest/lockfile round-trips, `SKILL.md` frontmatter edge cases, `SyncPlan` conflict matrix (unmanaged path, drifted copy, shared-root collision), and fenced `.git/info/exclude` edits.
* **Hermetic Integration Tests:** Local bare Git repos in `tempfile::TempDir` exercising sparse checkout, lockfile pinning, offline cache reuse, and `skm sync --json` snapshots.
* **Cross-OS CI Matrix:** GitHub Actions running `cargo test` on `ubuntu-latest`, `macos-latest`, and `windows-latest` (specifically verifying unprivileged Windows directory junctions and managed-copy fallback).
