# Staggered Release Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Publish Linux/Windows release assets immediately while macOS builds in one later-wave job, with installer fallback during the gap.

**Architecture:** Split `release.yml` into `build-fast`/`publish-fast` and `build-macos`/`publish-macos`. `install.sh` probes release compatibility and falls back to an older published release when the latest lacks a usable artifact/checksum entry. `install.ps1` is unchanged.

**Tech Stack:** GitHub Actions, Bash, Python 3 stdlib test harness, Rust workspace.

**Spec:** `docs/superpowers/specs/2026-12-17-staggered-release-design.md`

## Global Constraints

- Tag must equal `[workspace.package].version` with a leading `v`, or the release fails in `preflight`.
- Fast wave targets: `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`.
- macOS targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`, both in one `macos-latest` job.
- Archive names remain `skm-<version>-<target>.tar.gz` and `skm-<version>-<target>.zip`.
- `SHA256SUMS` is always in `sha256sum` format, with paths relative to `dist/`.
- Explicit `SKM_VERSION` never falls back.

## Review Focus

- Latest release has a stale platform archive left from a previous publish, but its new `SHA256SUMS` lacks that archive's entry: installer must skip it.
- Latest release's archive request returns 404: installer must skip it without treating that as fatal.
- Release has no `SHA256SUMS` at all: installer must still accept the platform archive and keep warning/skipping checksum verification.
- macOS job finishes after the fast release is already public: `publish-macos` must upload only macOS archives and complete `SHA256SUMS`, without clobbering fast assets with partial checksums.
- An explicit `SKM_VERSION` points at a release with a missing or checksum-mismatched asset: install must fail, not silently pick an older release.

---

### Task 1: Installer fallback

**Files:**
- Create: `tests/install_fallback_test.py`
- Modify: `install.sh`
- Modify: `.github/workflows/ci.yml`

**Interfaces:**
- Produces in `install.sh`: shell functions `latest_tag()` (prints latest tag or empty), `release_supports_target(tag)` (returns 0 iff the release has the platform archive and, if `SHA256SUMS` exists, an entry for it), and existing `fail(message)` behavior.
- Environment overrides already supported by `install.sh`: `SKM_GITHUB_URL`, `SKM_API_URL`, `SKM_INSTALL_DIR`, `SKM_VERSION`, `SKM_REPO`.

- [ ] **Step 1: Write the failing installer test harness**

Create `tests/install_fallback_test.py` using only Python stdlib. It must start an HTTP server on `127.0.0.1:0`, create fixture archives with an executable `skm` script that prints `skm <version>`, compute their SHA-256 sums, and serve:

- `/higamigu/skm/releases/latest` -> 302 to `/higamigu/skm/releases/tag/<latest>`;
- `/higamigu/skm/releases/tag/<tag>` -> 200 for HEAD;
- `/api/repos/higamigu/skm/releases` -> pretty JSON array with `"tag_name": "<tag>"` entries newest first;
- `/higamigu/skm/releases/download/<tag>/<asset>` -> archive bytes or 404;
- `/higamigu/skm/releases/download/<tag>/SHA256SUMS` -> checksum text or 404.

Implement the five assertions from the spec as separate functions:
`test_falls_back_when_latest_asset_missing`, `test_falls_back_when_latest_checksum_entry_missing`, `test_uses_latest_when_asset_and_checksum_valid`, `test_accepts_release_without_checksum_file`, `test_explicit_version_does_not_fall_back`.

Run `python3 tests/install_fallback_test.py`.
Expected: fallback cases fail because current `install.sh` tries the latest archive/checksum and errors.

- [ ] **Step 2: Implement release selection in `install.sh`**

Create the temp directory before release selection so probes can cache checksum files. Keep `tag="v${version}"` for explicit `SKM_VERSION`.

For unset `SKM_VERSION`, use `latest_tag()` as today. If `release_supports_target "$tag"` is false, fetch `${API}/repos/${REPO}/releases?per_page=20`, extract `"tag_name"` values in order with `sed`, and pick the first `v*` tag passing `release_supports_target`. Fail with a clear message if none pass.

`release_supports_target` checks the archive with `curl -fsSLI -o /dev/null`, then downloads `SHA256SUMS` into the temp dir; if that succeeds, require an `awk` match for the archive name, and if `SHA256SUMS` is unavailable (404/network failure), accept the release so existing checksum-skipping behavior is preserved.

- [ ] **Step 3: Run installer tests until green**

Run `python3 tests/install_fallback_test.py`.
Expected: all five tests pass.

- [ ] **Step 4: Wire installer tests into CI**

Add a Linux-only step after `cargo test` in `.github/workflows/ci.yml`:
`run: python3 tests/install_fallback_test.py`.

- [ ] **Step 5: Commit**

```bash
git add install.sh tests/install_fallback_test.py .github/workflows/ci.yml
git commit -m "fix(install): fall back to newest compatible release"
```

### Task 2: Staggered release workflow and docs

**Files:**
- Modify: `.github/workflows/release.yml`
- Modify: `README.md`

**Interfaces:**
- GitHub Actions jobs: `preflight`, `build-fast` (matrix of the three fast targets), `publish-fast`, `build-macos`, `publish-macos`.
- Artifact names: fast artifacts `skm-${{ matrix.target }}`, macOS artifact `skm-macos` containing both `skm-<version>-<darwin-target>.tar.gz` files.

- [ ] **Step 1: Restructure release jobs**

Update `.github/workflows/release.yml`:

- `build-fast` keeps the existing build/package/upload steps for the three fast targets and `needs: preflight`.
- `publish-fast` has `needs: [preflight, build-fast]`, downloads artifacts with `pattern: skm-*-*` and `merge-multiple: true`, generates partial `SHA256SUMS`, and reuses the existing release-note/create-or-edit/upload logic.
- `build-macos` has `needs: preflight`, runs on `macos-latest`, installs both darwin Rust targets, builds both sequentially, packages both archives, and uploads artifact `skm-macos`.
- `publish-macos` has `needs: [publish-fast, build-macos]`, downloads all run artifacts with `pattern: skm-*` and `merge-multiple: true`, generates complete `SHA256SUMS`, and uploads only `dist/skm-*-apple-darwin.tar.gz` plus `dist/SHA256SUMS` with `--clobber`.

Ensure `publish-macos` does not recreate or edit release notes and does not upload fast archives.

- [ ] **Step 2: Validate workflow structure**

Parse `.github/workflows/release.yml` with a YAML parser (install PyYAML to a temp target if needed) and assert exactly these jobs and needs:
`preflight` none; `build-fast` `{preflight}`; `publish-fast` `{preflight, build-fast}`; `build-macos` `{preflight}`; `publish-macos` `{publish-fast, build-macos}`. Assert `build-macos` has a single matrix-free `macos-latest` job and uploads `skm-macos`. Assert `publish-macos` uploads only `dist/skm-*-apple-darwin.tar.gz` and `dist/SHA256SUMS` and does not reference `dist/*`.

Run `git diff --check`.
Expected: parse succeeds, assertions pass, no whitespace errors.

- [ ] **Step 3: Update README release paragraph**

Document that the tag push publishes Linux/Windows immediately, macOS assets are backfilled from a single macOS job, and `install.sh` falls back to the newest release with a compatible artifact when the latest lacks one.

- [ ] **Step 4: Run full local verification**

Run:
`python3 tests/install_fallback_test.py && cargo test --workspace --locked`
Expected: all installer tests and workspace tests pass.

- [ ] **Step 5: Commit**

```bash
git add .github/workflows/release.yml README.md
git commit -m "ci(release): stagger fast and macOS release waves"
```
