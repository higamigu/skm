---
name: delivering-milestone-prs
description: Use when starting, continuing, or finishing a GitHub milestone in this repository — including pulling up milestone issues, moving to the next batch after a PR merges, cutting a version release, or closing out a milestone.
---

# Delivering Milestone PRs

## Overview

Deliver a `higamigu/skm` GitHub milestone as reviewed batches of PRs on a release branch, then merge to `main` and cut the release only after explicit user approval. Choose implementation details in-thread; ask the user only for milestone reviewer selection, decisions with genuine product trade-offs, and final approval to merge/release to `main`.

**REQUIRED SUB-SKILLS:** `test-driven-development` and `verification-before-completion`.

## Non-negotiables

- **Release base branch:** Create `release/vX.Y.Z` from updated `main`. All batch PRs target `release/vX.Y.Z`; only the final release PR targets `main`. *(Target `main` directly only if the user explicitly asks; in direct-to-`main` mode, do not self-merge PRs unless explicitly authorized.)*
- **Batching & commits:** Group 2–6 related milestone issues touching overlapping crates or surfaces into one PR (use a single-issue PR only for a standalone, large change). Never mix milestones. Use conventional commits broken down logically: one commit per issue (or per phase for a large issue), plus separate commit(s) for review fixes.
- **PR titles & issue linking:** Use concise, changelog-friendly conventional PR titles (`feat(scope): ...`, `fix(scope): ...`). Open every PR with T3 `pull_request_create` (never `gh pr create`), call `link_issue` for every issue taken on or filed, and include `Closes #N` in PR bodies. Because GitHub does not auto-close issues merged into a non-default branch, the final release PR to `main` must list `Closes #N` for every open milestone issue.
- **Dynamic reviewer selection (T3 `orchestrator_capabilities`):** At milestone kickoff, call `orchestrator_capabilities` once, filter to enabled providers (`canRunChildTask: true`), and propose **3 distinct candidate reviewer models** (provider, model ID, effort/reasoning option — avoid duplicating the same model at different effort levels when 3+ enabled models exist) with **1 recommended pick based on the milestone type** — plus an explicit **manual pick** option (any other available provider/model/option, or user-driven review without a delegate). Wait for the user's pick before starting reviews. If a requested provider or model is unavailable in `orchestrator_capabilities`, report it and stop — never silently substitute another model.
  - **Patch / polish (`vX.Y.Z`, `Z > 0` — fixes, UX polish, docs):** Recommend a fast, high-signal model at `medium`–`high` effort, alongside a cross-provider reviewer and a maximum-depth option.
  - **Minor / feature (`vX.Y.0` — new capabilities/subsystems):** Recommend a strong reasoning model at `high` effort (preferring a different provider/family than `inheritedModel`), alongside a fast/balanced option and a maximum-depth option.
  - **Major / breaking / security-sensitive (`vX.0.0` — architecture, migrations, security):** Recommend the highest-capability model at `high`/`xhigh` effort, alongside an independent cross-provider high-effort model and a balanced option.
- **Review loop & follow-up issues:** Every PR review and re-check is a **new**, read-only `delegate_task` on the user-selected reviewer target (never reuse or poll an old delegate). Fix all `Blocking` findings and feasible `Non-blocking` findings on the same PR, push, and launch a new `delegate_task` re-check until `APPROVE`. For `Out-of-scope` gaps, file labeled GitHub issues on the appropriate future milestone (current milestone only if release-blocking) and call `link_issue` — never silently drop them.
- **Merge method & CI gates:** Merge via rebase-and-merge only (`pull_request_merge` with `method: "rebase"` and `expectedHeadSha`, or `gh pr merge --rebase`). Never squash or create merge commits. Never merge on failing or pending checks. Required CI is Ubuntu + Windows, plus macOS (`ci:macos` label) on the final release PR and on any PR touching macOS paths, symlinks, or install scripts.
- **Final merge approval & handback:** Merging `release/vX.Y.Z` to `main` and running the release script require explicit user approval after the release PR is green. Call `unwatch_pull_request` on any watched PR before handing back to the user.
- **Release & cleanup:** Never bump versions on the release branch. Run `bash scripts/release.sh X.Y.Z --push` only from clean, synced `main`, wait for the full 2-wave release workflow to finish (`gh run watch --exit-status`), verify all 5 platform archives + `SHA256SUMS`, clean merged local/remote branches, and close the milestone.

## Workflow

1. **Kick off milestone & pick reviewer.**
   - Inspect open issues, labels, and dependencies in the target milestone (`gh issue list --milestone ...`).
   - Classify the milestone type (patch/polish, minor/feature, or major/breaking).
   - Call `orchestrator_capabilities` once. Select 3 concrete candidate reviewer targets from enabled providers (`canRunChildTask: true`), mark 1 as `(Recommended)` with a 1-line rationale tied to the milestone type, and ask the user to choose — explicitly allowing a manual pick (custom provider/model/option, or manual user review).
   - Create `release/vX.Y.Z` from updated `main` and group the open issues into ordered batches.
2. **Implement each batch test-first.**
   - Branch off updated `release/vX.Y.Z` (use `gh issue develop <issue> --base release/vX.Y.Z` when tracking a single primary issue in GitHub's sidebar).
   - Call `link_issue` for each issue in the batch.
   - Follow `test-driven-development`, split commits logically, and run local gates before every push:
     ```bash
     cargo fmt --all -- --check
     cargo clippy --workspace --all-targets -- -D warnings
     cargo test --workspace
     ```
   - Whenever a batch touches `install.sh`, `scripts/release.sh`, or `README.md`, also run:
     ```bash
     python3 tests/install_fallback_test.py
     python3 tests/release_script_test.py
     ```
     *(Keep the current workspace version string in `README.md` so `scripts/release.sh` passes.)*
3. **Open & watch the batch PR.**
   - Open the PR via `pull_request_create` targeting `release/vX.Y.Z` with a concise conventional title, relevant labels (include `ci:macos` if touching macOS paths, symlinks, or install scripts), change summary, verification output, and `Closes #N`.
   - Call `watch_pull_request` on the PR (never poll with `sleep` or `gh --watch`).
4. **Run the review loop.**
   - Launch a fresh read-only `delegate_task` on the user-selected reviewer target containing:
     - **Context:** PR URL, `<head> -> <base>`, exact head SHA, linked issue numbers/URLs, and batch scope.
     - **Constraint:** Read-only review — do not edit files, commit, push, or merge.
     - **Required output format:**
       1. `Verdict:` `APPROVE` or `REQUEST_CHANGES`
       2. `Blocking:` `[file:line]` + impact + concrete fix (or `None`)
       3. `Non-blocking:` feasible improvements for this PR (or `None`)
       4. `Out-of-scope:` follow-up issue title, rationale, suggested labels and future milestone (or `None`)
   - Fix all `Blocking` and feasible `Non-blocking` items in commits on the same PR; file and `link_issue` all `Out-of-scope` items.
   - Push fixes and launch a **new** `delegate_task` re-check until `APPROVE`.
5. **Merge batch & re-check milestone.**
   - Once review is `APPROVE` and all required CI checks are green on the exact head SHA, rebase-merge via `pull_request_merge` (`method: "rebase"`, `expectedHeadSha`).
   - Sync local `release/vX.Y.Z` and delete the merged batch branch locally and remotely.
   - **Re-query open issues in the milestone** before starting the next batch so any review-filed blockers or newly added milestone issues are folded into the remaining batches.
6. **Prepare the final release PR.**
   - After all milestone issues are merged to `release/vX.Y.Z`, push/sync `release/vX.Y.Z` and open `release/vX.Y.Z -> main` (`release: vX.Y.Z`) via `pull_request_create` with label `ci:macos`, milestone highlights, and `Closes #N` for every open milestone issue.
   - Call `link_issue` for any unlinked milestone issues.
   - Watch via `watch_pull_request` until Ubuntu, Windows, and macOS checks are green on the head SHA.
   - Call `unwatch_pull_request`, present the green PR and closing issue list, and ask the user for explicit approval to merge to `main` and cut the release.
7. **Merge to `main` & cut the release.**
   - Only after explicit user approval: rebase-merge the release PR (`pull_request_merge` `method: "rebase"`), switch to clean synced `main`, and run:
     ```bash
     bash scripts/release.sh X.Y.Z --push
     ```
   - Monitor the full 2-wave GitHub Actions release run until completion:
     ```bash
     gh run watch --exit-status
     ```
   - Run `gh release view vX.Y.Z` and confirm **all 5 platform archives** (Linux `x86_64`, Linux `aarch64`, Windows `x86_64`, macOS `aarch64`, macOS `x86_64`) **plus `SHA256SUMS`** are attached (Wave 1 publishes Linux + Windows; Wave 2 publishes both macOS archives and the complete `SHA256SUMS`).
8. **Clean up & close milestone.**
   - Confirm all milestone issues are closed; close the milestone if still open:
     ```bash
     gh api -X PATCH repos/higamigu/skm/milestones/<number> -f state=closed
     ```
   - Delete merged local and remote branches (batch branches and `release/vX.Y.Z`) and prune (`git fetch --prune`); keep `main` and any unrelated unmerged branches. Sync `main`.
   - Report completion only after the milestone is closed and all 5 release archives + `SHA256SUMS` are verified.

## Quick Reference

| Gate / step | Exact requirement |
|---|---|
| Base branch | `release/vX.Y.Z` from `main` (unless user asks for direct-to-`main`) |
| Reviewer selection | Call `orchestrator_capabilities` → offer 3 models (1 recommended for milestone type) + manual pick |
| Local Rust checks | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` |
| Local script/README checks | `python3 tests/install_fallback_test.py`, `python3 tests/release_script_test.py` |
| macOS CI label | Add `ci:macos` on final release PR and any PR touching macOS paths, symlinks, or install scripts |
| PR & issue tools | `pull_request_create`, `link_issue`, `watch_pull_request`, `unwatch_pull_request` (before handback), `pull_request_merge` (`"rebase"`) |
| Release command | `bash scripts/release.sh X.Y.Z --push` on clean synced `main` (after user approval) |
| Release assets | Linux `x86_64` + `aarch64`, Windows `x86_64`, macOS `aarch64` + `x86_64`, `SHA256SUMS` |

## Common Mistakes / Red Flags

| Thought / shortcut | Correct behavior |
|---|---|
| "Hardcode one reviewer model or pick silently" | Call `orchestrator_capabilities`, propose 3 milestone-tailored models (1 recommended) + manual pick, and wait for user choice |
| "Requested model isn't in capabilities; I'll pick a close one" | Report unavailability to the user and wait — never substitute models unasked |
| "One PR per issue for 12 issues" | Batch 2–6 related issues; break down with logical conventional commits |
| "Batch 1 merged, straight to my original Batch 2 plan" | Re-query open milestone issues first so review-added issues are included |
| "Squash-merge is fine" | Rebase-and-merge only (`method: "rebase"`) |
| "CI is still running; merge now" | Wait for green required CI (including `ci:macos` when applicable) on the exact head SHA |
| "Release PR is green, I'll merge to `main` and tag now" | Call `unwatch_pull_request` and wait for explicit user approval first |
| "Wave 1 Linux + Windows tarballs are up, close milestone" | Wait for `gh run watch --exit-status` and verify all 5 archives (including both macOS) + `SHA256SUMS` |
| "Edited README/install.sh, cargo test passed so push" | Also run `python3 tests/install_fallback_test.py` and `python3 tests/release_script_test.py` |
| "Review nit is out of scope, skip it" | File a labeled issue on the appropriate future milestone and call `link_issue` |
| "Put the version bump commit on `release/vX.Y.Z`" | Merge to `main` first, then run `bash scripts/release.sh X.Y.Z --push` on clean `main` |
