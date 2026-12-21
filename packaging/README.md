# Package-manager manifests for skm

These templates are ready for publication once release checksums are generated
(`SHA256SUMS` is attached to every GitHub release):

- `homebrew/skm.rb` — Homebrew formula template for macOS/Linux (x86_64 + arm64).
- `scoop/skm.json` — Scoop manifest template for Windows x86_64/arm64.
- `winget/Higamigu.Skm.yaml` — Winget manifest template for Windows x86_64/arm64.

Replace `{{VERSION}}` with the release version (without `v`) and each
`{{SHA256_*}}` placeholder with the matching `SHA256SUMS` value before
publishing to a Homebrew tap, Scoop bucket, or Winget repository. External
publication requires maintainer credentials for those registries; the release
workflow already publishes the binaries and `SHA256SUMS` consumed by them.
