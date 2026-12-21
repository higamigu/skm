<!--
Thanks for contributing! Please read CONTRIBUTING.md first.
Use a Conventional Commits title, e.g. `feat(core): ...`, `fix(tui): ...`, `docs: ...`.
-->

## Summary

<!-- What does this change, and why? -->

Closes #

## Verification

<!-- How did you test this? Paste relevant command output, or describe the manual TUI/CLI steps. -->

## Checklist

- [ ] `cargo fmt --all -- --check` passes
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings` passes
- [ ] `cargo test --workspace --locked` passes
- [ ] Added or updated tests (bug fixes include a regression test)
- [ ] Updated `README.md` for user-visible changes (commands, flags, manifest keys, TUI keys, agent paths)
- [ ] Ran the Python tests in `tests/` if this touches `install.sh`, `scripts/`, or `README.md`
- [ ] Commits follow [Conventional Commits](https://www.conventionalcommits.org/) and each one builds on its own
- [ ] Requested the `ci:macos` label if this touches macOS-specific paths, symlinks, or install scripts
