# skm

`skm` is an agent-agnostic skills manager for AI coding agents. It keeps skills in one canonical, content-addressed store and projects them into each agent's skill directories using declarative manifests, a reproducible lockfile, and a staged **Plan → Preview → Apply** workflow.

Run `skm` in a terminal for the Ratatui **Skills × Agents** dashboard, or drive the same `skm-core` planner from scriptable CLI commands.

## Features

* **One library, many agents:** built-in descriptors for `agy`, `claude`, `codex`, `cursor`, `opencode`, and `pi`; add custom agents with TOML — no Rust code required.
* **Declarative & reproducible:** committed `skm.toml` + `skm.lock`; machine-local overrides in `skm.local.toml`; lossless `toml_edit` manifest edits that preserve comments and formatting across `[skills]`, `[mcp]`, and `[hooks]`.
* **Unified MCP management:** declare `[mcp.<id>]` once with `${ENV_VAR}` secret indirection (validated against raw secret literals) and losslessly patch JSON, JSONC, and TOML agent configs while preserving user comments and manual entries.
* **Two-tier Hooks:** orchestrate external tool recipes (e.g., built-in `rtk` + custom `<config>/recipes/*.toml`) and declarative native command hooks across compatible drivers (`claude`, `codex`, `cursor`, `agy`), with explicit `unsupported_driver` notices for plugin-only runtimes (`opencode`, `pi`).
* **Cross-platform deployment:** symlinks on POSIX, directory junctions on Windows, and managed-copy fallback (`vendored` mode); worktree- and submodule-safe `git rev-parse --git-path info/exclude`.
* **Safe reconciliation:** content-addressed `blake3` store, ownership ledger (`state.json`) with file locking, unmanaged-path/key and drift conflict guards, per-conflict `Adopt` / `Replace` / `Skip` resolution.
* **Flexible sources:** Git URLs and shorthands, local paths, team presets, and registry references (`registry:<provider>/<skill-id>` or bare `<skill-id>`).
* **Registries:** private/static `catalog.json` or `catalog.toml` catalogs from local files, Git repos, or HTTPS URLs, plus a TTL-cached public community index gated by `enable_public`.
* **TUI dashboard:** Library & Matrix view, staged SyncPlan Diff/Apply modal, `SKILL.md` preview drawer, Discover, Agents, Doctor, MCP, and Hooks tabs, with non-blocking async I/O.
* **CLI parity:** every operation is scriptable with `--json` output and stable exit codes.

## Installation

### Linux & macOS

```bash
curl -fsSL https://raw.githubusercontent.com/higamigu/skm/main/install.sh | bash
```

Installs the latest GitHub Release binary to `~/.local/bin`. Configure with environment variables such as `SKM_INSTALL_DIR=/usr/local/bin`, `SKM_VERSION=0.2.1`, or `SKM_REPO=owner/repo`. The script verifies `SHA256SUMS` when available and prints a `PATH` hint if needed.

### Windows

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://raw.githubusercontent.com/higamigu/skm/main/install.ps1 | iex"
```

Installs `skm.exe` to `%LOCALAPPDATA%\Programs\skm\bin`. Override with `$env:SKM_INSTALL_DIR`, `$env:SKM_VERSION`, or `$env:SKM_REPO`.

### From source

Requires a recent stable Rust toolchain (edition 2024) and the system `git` binary on `PATH`.

```bash
cargo build --release --locked --bin skm
./target/release/skm --help
```

Releases are automated by [`.github/workflows/release.yml`](.github/workflows/release.yml): pushing a `v*` tag matching `[workspace.package].version` (for example `v0.2.1`) builds Linux `x86_64` / `aarch64` and Windows `x86_64` archives, publishes them immediately with checksums and automatically generated release notes, then builds both macOS `aarch64` / `x86_64` archives sequentially in one `macos-latest` job and uploads them in a second wave with a complete `SHA256SUMS`. While the latest release lacks a compatible archive or checksum entry, `install.sh` falls back to the newest published release that has one. Release note categories are configured in [`.github/release.yml`](.github/release.yml); note that GitHub's auto-generated notes list merged pull requests, so changes pushed directly to `main` appear via the full changelog link.

To prepare a release locally, run `scripts/release.sh <version>` from a clean working tree. It bumps the workspace version in `Cargo.toml`, updates `Cargo.lock` and the version references in this README, commits `chore: release v<version>`, and creates the annotated tag `v<version>`; add `--push` to push the current branch and tag to `origin`.

### Shell completions

```bash
# bash
skm completions bash > ~/.local/share/bash-completion/completions/skm
# zsh
skm completions zsh > ~/.zfunc/_skm
# fish
skm completions fish > ~/.config/fish/completions/skm.fish
```

PowerShell and Elvish are supported by `skm completions <shell>` as well.

## Quick start

```bash
# 1. Scaffold a project-local skm.toml (run `git init` first if needed)
skm init

# 2. Add a skill from Git, a local path, or a registry
skm add github:org/agent-skills --skill spec-driven-development --ref main
skm add ./local-skills/my-skill
skm add registry:company/internal-deploy

# 3. Inspect desired vs. actual state and preview the plan
skm status
skm sync --dry-run

# 4. Apply the SyncPlan
skm sync

# 5. Check for drift, broken links, frontmatter issues, stale workspaces, etc.
skm doctor
```

Run `skm` with no subcommand inside an interactive terminal to open the TUI. Outside a TTY it falls back to `skm status`.

## TUI dashboard

Top tabs: `1: Matrix`, `2: Discover`, `3: Agents`, `4: Doctor`, `5: MCP`, `6: Hooks`.

Matrix tabs and panes show the filterable skill list, the interactive **Skills × Agents** grid, and the `SKILL.md` preview drawer.

Cell glyphs:

| Glyph | Meaning |
|---|---|
| `●` | linked (symlink/junction) |
| `◐` | managed copy |
| `⫘` | inherited via shared `.agents/skills` |
| `◇` | staged add/update |
| `×` | staged removal |
| `⚠` | conflict / drift |
| `○` | off |

Common keys:

| Key | Action |
|---|---|
| `j/k` or `↓/↑` | Move between skills |
| `h/l` or `←/→` | Move between agent columns |
| `Space` | Toggle focused agent for focused skill (applies immediately if `tui.instant_apply = true`) |
| `a` | Toggle all active agents for focused skill (Agents tab: show/hide undetected agents) |
| `d` | Stage removal of focused skill |
| `Enter` | Open/inspect focused skill in preview drawer |
| `p` | Toggle preview drawer (Matrix tab; pin/unpin agent in Agents tab) |
| `/` / `Esc` | Fuzzy filter skill list / clear filter or close modal |
| `s` | Open Diff & Apply modal |
| `u` / `U` | Undo last staged edit / check upstream updates |
| `g` | Toggle Global vs. Project scope |
| `r` | Refresh filesystem scan and SyncPlan |
| `Tab` / `1`–`6` | Switch tabs |
| `?` / `q` | Help overlay / quit (prompts if staged changes are unapplied) |

Inside the **Diff & Apply** modal: `j/k` moves, `a` stamps Adopt, `r` stamps Replace, `s` stamps Skip, `Enter` applies, `Esc` cancels.

Other tab keys:

* **Discover:** type a query for live registry search; `↑/↓` select a result; `Enter` searches/adds; `Ctrl+u` focuses the direct source input (Git URL, local path, or `preset:<git-url>` for a team preset bundle).
* **Agents:** `p` pin/unpin, `i` ignore/unignore, `o` open the user TOML override, `a` toggle undetected agents.
* **Doctor:** `f` repair safe diagnostics (broken targets, copy drift, stale workspaces), `r` re-run.
* **MCP (`5`):** `h/j/k/l` navigate MCP × Agents matrix, `Space` toggle agent, `a` toggle all MCP-capable agents, `d` stage removal, `p` toggle details drawer (shows `${ENV_VAR}` set/unset status without printing secrets).
* **Hooks (`6`):** `Space` enable an available recipe (such as `rtk`) or toggle a native command hook per agent, `a` toggle all compatible agents, `d` stage removal/uninstall.

## Manifest & lockfile

`skm.toml` (project-local or global in `<config>/skm.toml`):

```toml
schema_version = 1

[project]
git_mode = "local_exclude"   # local_exclude | gitignore | vendored
link_mode = "isolated"       # isolated | shared_root

[presets.team-core]
source = "github:org/agent-kit"
ref = "v1.4.0"
path = "preset.toml"

[skills.spec-driven-development]
source = "github:addyosmani/agent-skills"
subpath = "skills/spec-driven-development"
ref = "main"
agents = "all"               # "all" | ["claude", "agy"] | { exclude = ["pi"] }

[skills.repo-conventions]
path = "./skills/repo-conventions"  # local skill
link_mode = "direct"                # direct | snapshot
agents = "all"

[mcp.postgres]
transport = "stdio"          # stdio | http | sse
command = "npx"
args = ["-y", "@modelcontextprotocol/server-postgres"]
env = { DATABASE_URL = "${TEAM_DB_URL}" }
agents = ["claude", "cursor", "agy"]

[hooks.rtk]
kind = "recipe"
recipe = "rtk"

[hooks.lint-guard]
kind = "command"
event = "pre_tool_use"       # pre_tool_use | post_tool_use | user_prompt_submit | stop | session_start
matcher = "Bash"
command = "./scripts/lint-guard.sh"
agents = "all"
```

* **`skm.local.toml`** is a gitignored personal override file merged on top of `skm.toml`; it can override skills, MCP servers, hooks, and local presets.
* **`skm.lock`** pins preset commits and skill Git commits plus `blake3` content hashes. Sync verifies pinned content before deploying.
* **Preset precedence:** presets expand in lexical preset-ID order; collisions between presets require an explicit `[skills.<id>]` override; manifest and local overrides win over preset fields; `enabled = false` filters an entry out.
* **Secret hygiene:** `[mcp.*]` rejects raw secret/token literals in `env`, `headers`, and `url` userinfo, forwarding `${ENV_VAR}` syntax per agent convention (`${VAR}` for Claude Code and Antigravity, `${env:VAR}` for Cursor, `{env:VAR}` for OpenCode). Codex does not interpolate values, so `env = { NAME = "${NAME}" }` becomes `env_vars = ["NAME"]`, a whole `"${VAR}"` header becomes `env_http_headers`, and `Authorization = "Bearer ${VAR}"` becomes `bearer_token_env_var`; anything else (such as forwarding a variable under a different name) is reported as a per-server conflict for Codex. An invalid server is skipped on its own and never blocks the rest of the sync.
* **Recipe trust:** inline recipe commands (`binary`, `install_cmd`, `uninstall_cmd`, `status_cmd`) are run only from manifests you wrote. In a team preset they are always refused (presets may only reference built-in or user recipes by ID). In a committed project `skm.toml` they require `skm sync --trust-recipes`. `skm.local.toml` and the global manifest are always trusted.

## Registries

Configure registry sources in `<config>/config.toml`:

```toml
schema_version = 1

[registries]
enable_public = true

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
```

`static` / `static_git` sources load a `catalog.json` or `catalog.toml` from a local path, remote catalog URL, or Git repo. Remote snapshots and community search responses are cached under `<cache>/registries/<provider-id>.json`.

Static catalog example:

```json
{
  "schema_version": 1,
  "name": "Engineering Skills Catalog",
  "skills": [
    {
      "id": "internal-deploy",
      "name": "Internal Deploy",
      "description": "Deployment runbook for internal services",
      "tags": ["infra", "ci-cd"],
      "source": "git@git.company.com:infra/deploy-skill.git",
      "subpath": "skills/internal-deploy",
      "default_ref": "v2.1.0"
    }
  ]
}
```

Search and add:

```bash
skm search deploy --json
skm add registry:company/internal-deploy
skm add internal-deploy
```

Bare `<skill-id>` references resolve against enabled registry sources in configured priority order. `--ref` can override a catalog entry's `default_ref` during `skm add`.

## Presets

```bash
# Add a preset from a Git repo (preset.toml defaults to <repo>/preset.toml)
skm add github:org/agent-kit --preset --ref v1.4.0
# Personal/local preset stored in skm.local.toml
skm add github:org/agent-kit --preset --local
```

In the TUI Discover tab, enter `preset:<git-url>` in the direct source input to add and sync a preset bundle.

Preset commits and `preset.toml` content hashes are locked in `skm.lock`; `skm update --check` reports upstream preset updates as `preset:<preset-id>`, and `skm update` re-locks and applies them.

## Agents & paths

Built-in agent descriptors live in [`agents/`](agents/) and are embedded into the binary. Override a built-in or define a custom agent by dropping `<config>/agents/<id>.toml` (see [`docs/DESIGN-rev1.md`](docs/DESIGN-rev1.md) for the descriptor schema).

Detection is zero-subprocess by default: `PATH` binary probes, OS app paths, config dirs, and project directories. States: `Active`, `Pinned`, `ConfigOnly`, `ProjectVisible`, `NotFound`, `Ignored`.

Deployment fallback when `deploy.default_strategy = "auto"`:

1. symlink
2. Windows directory junction
3. managed copy (hashed with `blake3`; forced for `vendored` projects or agents without symlink support)

### Configuration & storage paths

Override OS defaults with environment variables:

| Variable | Purpose |
|---|---|
| `SKM_CONFIG_DIR` | Global config, manifests, lockfiles, custom agent descriptors |
| `SKM_DATA_DIR` | Content-addressed store blobs, ownership ledger (`state.json`), `state.lock` |
| `SKM_CACHE_DIR` | Shared Git cache and registry catalog/search caches |
| `XDG_CONFIG_HOME` | Respected for config discovery on macOS when `SKM_CONFIG_DIR` is unset |

Layout summary:

* `<config>/config.toml`, `skm.toml`, `skm.local.toml`, `skm.lock`, `agents/*.toml`
* `<data>/store/blobs/<blake3-16>/`, `state.json`, `state.lock`
* `<cache>/git/<url-blake3-16>/`, `registries/<provider-id>.json`

## CLI reference

| Command | Description |
|---|---|
| `skm` | Launch TUI (falls back to `status` when not a TTY) |
| `skm init` | Scaffold project `skm.toml`; `--from-existing [adopt\|import]`, `--git-mode` |
| `skm add <source>` | Add skill(s) or preset from Git, local path, or registry; flags include `--skill`, `--all`, `--ref`, `--preset`, `--preset-path`, `--global`, `--local`, `--no-sync` |
| `skm remove <id>` | Unlink managed targets and remove from manifest; `--global`, `--local`, `--purge-store` |
| `skm sync` | Reconcile disk against manifest + lockfile; `--scope`, `--dry-run`, `--agent`, `--all`, `--adopt`, `--force`, `--trust-recipes`, `--json` |
| `skm update [id]` | Fetch upstream changes, update lockfile, re-sync; `--check`, `--dry-run`, `--scope`, `--json` |
| `skm status` | Show desired vs. actual matrix and pending/conflict counts; `--scope`, `--json` |
| `skm search <query>` | Search enabled registries; `--limit`, `--json` |
| `skm agents` | List agents/detection/probes/paths and manage overrides; `--all`, `--pin`, `--ignore`, `--reset`, `--json` |
| `skm doctor` | Audit links, copy drift, frontmatter, shadowing, stale workspaces, lock gaps; `--fix`, `--json` |
| `skm gc` | Prune dead workspaces from `state.json` and unreferenced store blobs; `--dry-run`, `--json` |
| `skm mcp <list\|add\|remove>` | Manage unified MCP servers with `${ENV_VAR}` secret hygiene and lossless config patching |
| `skm hooks <list\|recipes\|add-recipe\|add\|remove>` | Manage external hook recipes (e.g. `rtk`) and declarative native command hooks |
| `skm completions <shell>` | Generate shell completions (`bash`, `zsh`, `fish`, `powershell`, `elvish`) |

Exit codes:

* `0` — success / in sync
* `1` — runtime, I/O, Git, registry, or integrity error
* `2` — sync completed with unresolved conflicts, or `doctor` / `update --check` found issues
* `3` — invalid CLI arguments or unknown agent/skill/provider ID

## Development

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --locked --bin skm
```

Workspace layout:

```text
crates/
├── skm-core/   # config, manifests, store, Git transport, deployer, ledger, registry, planner
├── skm-tui/    # Ratatui dashboard, state machine, async worker
└── skm-cli/    # Clap CLI binary + hermetic integration tests
agents/         # embedded built-in agent descriptors
recipes/        # embedded built-in external hook recipes (e.g. rtk.toml)
docs/           # DESIGN.md and DESIGN-rev1.md architecture specifications
```

CI runs the workspace test suite on Ubuntu, macOS, and Windows plus clippy with warnings denied ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)).

Architecture details are documented in [`docs/DESIGN-rev1.md`](docs/DESIGN-rev1.md).

## License

MIT — see [LICENSE](LICENSE).
