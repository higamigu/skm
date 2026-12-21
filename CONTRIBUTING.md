# Contributing to skm

Thanks for your interest in improving `skm`! Bug reports, feature ideas, docs fixes, new agent descriptors, and code changes are all welcome.

By participating in this project you agree to abide by the [Code of Conduct](CODE_OF_CONDUCT.md).

## Ways to contribute

- **Report a bug.** [Open an issue](https://github.com/higamigu/skm/issues/new) with your OS, `skm --version`, the command you ran (or the TUI steps), what you expected, and what happened. Output from `skm doctor` and the relevant part of `skm.toml` help a lot. Remove tokens, secrets, and private paths first.
- **Suggest a feature.** Open an issue describing the problem you're trying to solve before writing a large change, so we can agree on the approach first.
- **Add or fix an agent descriptor.** Built-in agents are plain TOML files in [`agents/`](agents/). Many agent-support changes need no Rust code at all.
- **Improve the docs.** The [README](README.md) is the user guide; architecture specs live in [`docs/`](docs/).

### Security issues

Please **do not** report security vulnerabilities in public issues. Use GitHub's [private vulnerability reporting](https://github.com/higamigu/skm/security/advisories/new) instead, and include steps to reproduce and the affected version. This matters most for `skm`'s token handling, self-update verification, and filesystem ownership guards.

## Development setup

You need:

- A recent stable Rust toolchain (edition 2024), with `rustfmt` and `clippy`
- The system `git` binary on `PATH`
- Python 3, to run the installer and release-script tests

```bash
git clone https://github.com/higamigu/skm.git
cd skm
cargo build --bin skm
cargo run --bin skm -- --help
```

### Workspace layout

```text
crates/
├── skm-core/   # config, manifests, store, Git transport, deployer, ledger, registry, planner, subagents
├── skm-tui/    # Ratatui dashboard, state machine, async worker
└── skm-cli/    # Clap CLI binary + hermetic integration tests
agents/         # embedded built-in agent descriptors (TOML)
recipes/        # embedded built-in external hook recipes (e.g. rtk.toml)
packaging/      # Homebrew, Scoop, and Winget manifest templates
scripts/        # release tooling
tests/          # Python tests for install.sh and release scripts
docs/           # architecture and design specifications
```

The TUI and CLI share one **Plan → Preview → Apply** engine in `skm-core`. Behavior changes usually belong in the core so both front ends get them. See [`docs/DESIGN-rev1.md`](docs/DESIGN-rev1.md) for the architecture and [`docs/DESIGN-subagent.md`](docs/DESIGN-subagent.md) for subagent management.

## Making a change

1. Fork the repository and create a branch from `main`, e.g. `fix/doctor-broken-junction` or `feat/agent-foo`.
2. Write a failing test first where practical, then make it pass. Bug fixes should come with a regression test.
3. Keep changes focused. Unrelated refactors are easier to review in a separate PR.
4. Update the README when you change user-visible behavior, such as commands, flags, manifest keys, TUI keys, or agent paths.
5. Run the checks below before pushing.

### Local checks

CI runs these on Ubuntu, Windows, and macOS, and they must pass:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

If you touch `install.sh`, `scripts/`, or `README.md`, also run:

```bash
python3 tests/install_fallback_test.py
python3 tests/release_script_test.py
python3 tests/release_notes_test.py
```

> `scripts/release.sh` rewrites the current version string in `README.md`, so don't change version references there by hand.

### Testing guidelines

- Tests must be **hermetic**. Never read or write the real `~/.claude`, `~/.codex`, or other agent folders, and never depend on the network. Use temporary directories and the existing fixtures under `crates/skm-core/tests/fixtures`.
- Keep in mind that `skm` runs on Linux, macOS, and Windows. Watch for path separators, CRLF line endings in golden files, symlinks versus Windows junctions, and Windows-reserved filenames (`CON`, `NUL`, …).
- Never weaken a safety guard (unmanaged-path conflicts, drift detection, ownership ledger checks, secret-literal validation) just to make a test pass.

### Adding a built-in agent

1. Add `agents/<id>.toml`, modeled on an existing descriptor that has a similar layout.
2. Add tests covering detection and the global and project skill paths, plus MCP, hooks, or subagent support if the agent has any.
3. Update the agent lists and paths in the README ([Features](README.md#features) and [Agents & paths](README.md#agents--paths)).

## Commits and pull requests

- Use [Conventional Commits](https://www.conventionalcommits.org/) with a crate or area scope, e.g. `feat(core): ...`, `fix(tui): ...`, `fix(cli,core): ...`, `docs: ...`, `test(core): ...`, `chore: ...`. Release notes are generated from these titles, so make them readable on their own.
- Split work into logical commits. Commits are **rebase-merged**, never squashed, so each one should build and explain a single change.
- Give each PR a conventional, changelog-friendly title. In the description, say what changed and why, how you verified it, and add `Closes #N` for the issues it resolves.
- macOS CI only runs on PRs labeled `ci:macos`. Ask for the label if your change touches macOS-specific paths, symlinks, or the install scripts.
- A maintainer will review your PR. Please respond to feedback with follow-up commits on the same branch, not a force-push that rewrites history already under review.

Feature work is often batched on a `release/vX.Y.Z` branch for a milestone. If a maintainer asks you to target one, rebase onto it. Otherwise, target `main`.

## Releases

Releases are cut by maintainers with `scripts/release.sh` and the [release workflow](.github/workflows/release.yml). Contributors never need to bump versions. See [Releasing](README.md#releasing) for details.

## License

Unless you explicitly state otherwise, any contribution you submit for inclusion in `skm` is licensed under the project's [MIT License](LICENSE), with no additional terms or conditions.
