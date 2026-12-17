# Staggered Release Design

Date: 2026-12-17

## Intent

GitHub-hosted macOS runner queues can delay a release for a long time. Linux and
Windows artifacts should become available as soon as their builds finish, while
macOS builds run as a later wave without breaking installs or version checks.

## Goals

- Keep the tag-vs-workspace-version preflight check.
- Build and publish Linux (`x86_64`, `aarch64`) and Windows (`x86_64`) artifacts
  immediately on a `v*` tag push.
- Build both macOS targets sequentially in one `macos-latest` job so only one
  scarce macOS runner is requested.
- When the macOS job finishes, upload the macOS archives and replace
  `SHA256SUMS` with checksums covering all five archives.
- Make `install.sh` fall back to the newest published release that has an
  artifact and valid checksum entry for the requested platform when
  `SKM_VERSION` is not pinned.
- Keep explicit `SKM_VERSION` installs exact: they fail rather than falling back.

## Non-Goals

- Changing macOS runner labels or cross-compiling macOS binaries from Linux.
- Publishing releases as drafts or prereleases.
- Adding fallback to `install.ps1`; Windows is always part of the fast publish
  wave, so its assets never lag behind the release.

## Workflow Design

`.github/workflows/release.yml` keeps the `preflight` job and splits the rest:

1. `build-fast` matrix: Linux x86_64, Linux aarch64, Windows x86_64.
2. `publish-fast` (needs `preflight`, `build-fast`): downloads only the fast
   artifacts, generates partial `SHA256SUMS`, creates/updates the GitHub Release
   with generated notes, and uploads the fast artifacts plus checksums.
3. `build-macos` (needs `preflight`): one `macos-latest` job installs both
   darwin Rust targets, builds them sequentially, packages both archives, and
   uploads them as one `skm-macos` artifact.
4. `publish-macos` (needs `publish-fast`, `build-macos`): downloads all run
   artifacts, generates complete `SHA256SUMS`, and uploads only the two macOS
   archives plus the complete checksum file with `--clobber`.

If the macOS job is queued or fails, the release is already usable on fast
platforms. Re-running failed jobs rebuilds only the macOS job and backfills the
assets. During the gap, `install.sh` falls back on macOS instead of failing on
the missing or checksum-mismatched asset.

## Installer Fallback Design

When `SKM_VERSION` is unset, `install.sh`:

1. Resolves the latest release tag as before.
2. Checks that the release has the target archive (HTTP HEAD) and, when
   `SHA256SUMS` exists, an entry for that archive.
3. If the latest release is not usable, queries
   `releases?per_page=20` and selects the first release, newest first, that
   passes the same check.
4. Fails if no compatible release is found.

If a release has no `SHA256SUMS`, asset existence alone makes it a candidate,
preserving the installer's existing checksum-unavailable warning behavior.
The presence check catches a release whose macOS asset is still absent; the
checksum-entry check catches a stale asset left in a re-published release whose
new partial checksum file does not cover it.

## Testing

- A Python stdlib HTTP fixture server runs `bash install.sh` against fake
  releases and verifies:
  - latest release missing the platform asset falls back;
  - latest release present but missing the checksum entry falls back;
  - latest release with valid asset and checksum installs latest directly;
  - latest release with an archive and no `SHA256SUMS` still installs with warning;
  - explicit `SKM_VERSION` with a bad release fails without falling back.
- Workflow YAML is parsed and asserted to contain the five expected jobs and
  their `needs` relationships.
- Existing `cargo test --workspace --locked` keeps passing.
