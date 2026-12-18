#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/release.sh <version> [--push]

Prepare a release commit and annotated tag.

  <version>   New semantic version without the leading "v" (for example 0.3.0)
  --push      Push the current branch and the new tag to origin after committing

The script requires a clean working tree. It updates [workspace.package].version in
Cargo.toml, replaces the previous version in README.md, refreshes Cargo.lock with
`cargo check --workspace`, then commits `chore: release v<version>` and creates
an annotated tag `v<version>`.
EOF
}

die() {
  echo "error: $*" >&2
  exit 1
}

version=""
push=false

for arg in "$@"; do
  case "$arg" in
    --push)
      push=true
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "error: unknown option: $arg" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [[ -n "$version" ]]; then
        die "unexpected argument: $arg"
      fi
      version="$arg"
      ;;
  esac
done

if [[ -z "$version" ]]; then
  echo "error: version is required" >&2
  usage >&2
  exit 2
fi

if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  die "invalid version: $version (expected semver like 0.3.0)"
fi

repo_root="$(git rev-parse --show-toplevel 2>/dev/null)" || die "not inside a git repository"
cd "$repo_root"

for file in Cargo.toml Cargo.lock README.md; do
  [[ -f "$file" ]] || die "missing required file: $file"
done

branch="$(git branch --show-current)"
if [[ -z "$branch" ]]; then
  die "detached HEAD; check out a branch first"
fi

if [[ -n "$(git status --porcelain)" ]]; then
  die "working tree is not clean; commit or stash changes first"
fi

if [[ "$push" == true ]]; then
  git remote get-url origin >/dev/null 2>&1 || die "remote 'origin' is not configured"
fi

old_version="$(awk -F'"' '/^\[workspace\.package\]/{in_pkg=1; next} /^\[/{in_pkg=0} in_pkg && /^version *=/{print $2; exit}' Cargo.toml)"
[[ -n "$old_version" ]] || die "failed to read [workspace.package].version from Cargo.toml"

if [[ "$version" == "$old_version" ]]; then
  die "workspace version is already $version"
fi

tag="v$version"
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  die "tag $tag already exists"
fi

if ! grep -Fq -- "$old_version" README.md; then
  die "README.md does not contain workspace version $old_version"
fi

tmp_file="$(mktemp)"
cleanup() {
  rm -f "$tmp_file"
}
trap cleanup EXIT

awk -v new_version="$version" '
  /^\[workspace\.package\]/ { in_pkg = 1; print; next }
  /^\[/ { in_pkg = 0 }
  in_pkg && /^version[[:space:]]*=/ && !updated {
    sub(/"[^"]*"/, "\"" new_version "\"")
    updated = 1
  }
  { print }
  END { if (!updated) exit 1 }
' Cargo.toml > "$tmp_file"
mv "$tmp_file" Cargo.toml

awk -v old="$old_version" -v new="$version" '
  {
    line = $0
    out = ""
    while ((idx = index(line, old)) > 0) {
      out = out substr(line, 1, idx - 1) new
      line = substr(line, idx + length(old))
    }
    print out line
  }
' README.md > "$tmp_file"
mv "$tmp_file" README.md

trap - EXIT
rm -f "$tmp_file"

echo "Updating Cargo.lock..."
cargo check --workspace --quiet

if ! grep -Fq "version = \"$version\"" Cargo.lock; then
  die "Cargo.lock was not updated to $version"
fi

git add -- Cargo.toml Cargo.lock README.md
if git diff --cached --quiet; then
  die "nothing to commit"
fi
git commit -m "chore: release $tag"
git tag -a "$tag" -m "skm $tag"

if [[ "$push" == true ]]; then
  git push origin "$branch" "$tag"
  echo "Released $tag and pushed $branch and $tag to origin."
else
  echo "Released $tag locally."
  echo "Push with: git push origin $branch $tag"
fi
