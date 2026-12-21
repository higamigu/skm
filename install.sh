#!/usr/bin/env bash
set -euo pipefail

REPO="${SKM_REPO:-higamigu/skm}"
INSTALL_DIR="${SKM_INSTALL_DIR:-${XDG_BIN_HOME:-$HOME/.local/bin}}"
GITHUB="${SKM_GITHUB_URL:-https://github.com}"
API="${SKM_API_URL:-https://api.github.com}"

fail() {
  echo "skm installer: $*" >&2
  exit 1
}

command -v curl >/dev/null 2>&1 || fail "curl is required"
command -v tar >/dev/null 2>&1 || fail "tar is required"

case "$(uname -s)" in
  Linux) os_part="unknown-linux-gnu" ;;
  Darwin) os_part="apple-darwin" ;;
  *) fail "unsupported OS '$(uname -s)'; on Windows use install.ps1" ;;
esac

case "$(uname -m)" in
  x86_64 | amd64) arch_part="x86_64" ;;
  arm64 | aarch64) arch_part="aarch64" ;;
  *) fail "unsupported architecture '$(uname -m)'" ;;
esac

target="${arch_part}-${os_part}"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/skm-install.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

latest_tag() {
  local latest_url effective resolved
  latest_url="${GITHUB}/${REPO}/releases/latest"
  effective="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$latest_url" 2>/dev/null || true)"
  resolved="${effective##*/}"
  if ! printf '%s' "$resolved" | grep -q '^v'; then
    resolved="$(curl -fsSL "${API}/repos/${REPO}/releases/latest" 2>/dev/null \
      | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
      | head -n 1 || true)"
  fi
  printf '%s' "$resolved"
}

release_supports_target() {
  local tag="$1"
  local version="${tag#v}"
  local asset="skm-${version}-${target}.tar.gz"
  local sums="${tmp}/SHA256SUMS.${tag}"

  curl -fsSLI -o /dev/null "${GITHUB}/${REPO}/releases/download/${tag}/${asset}" 2>/dev/null || return 1

  if curl -fsSL "${GITHUB}/${REPO}/releases/download/${tag}/SHA256SUMS" -o "$sums" 2>/dev/null; then
    awk -v f="$asset" '$2 == f || $2 == ("*" f) { found=1 } END { exit !found }' "$sums" || return 1
  fi
  return 0
}

if [ -n "${SKM_VERSION:-}" ]; then
  version="${SKM_VERSION#v}"
  tag="v${version}"
else
  tag="$(latest_tag)"
  case "$tag" in
    v*) ;;
    *) fail "could not determine latest release tag for ${REPO}" ;;
  esac
  if ! release_supports_target "$tag"; then
    compatible=""
    while IFS= read -r candidate; do
      case "$candidate" in
        v*) ;;
        *) continue ;;
      esac
      if [ "$candidate" = "$tag" ]; then
        continue
      fi
      if release_supports_target "$candidate"; then
        compatible="$candidate"
        break
      fi
    done <<EOF
$(curl -fsSL "${API}/repos/${REPO}/releases?per_page=20" 2>/dev/null \
  | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' || true)
EOF
    if [ -z "$compatible" ]; then
      fail "no published release contains an artifact for ${target}"
    fi
    tag="$compatible"
  fi
  version="${tag#v}"
fi

asset="skm-${version}-${target}.tar.gz"
base_url="${GITHUB}/${REPO}/releases/download/${tag}"

echo "Downloading ${asset} (${tag})..."
curl -fsSL "${base_url}/${asset}" -o "${tmp}/${asset}" \
  || fail "failed to download ${base_url}/${asset}"

if curl -fsSL "${base_url}/SHA256SUMS" -o "${tmp}/SHA256SUMS" 2>/dev/null; then
  expected="$(awk -v f="$asset" '$2 == f || $2 == ("*" f) { print $1; exit }' "${tmp}/SHA256SUMS")"
  if [ -z "$expected" ]; then
    fail "checksum entry for ${asset} not found in SHA256SUMS"
  fi
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "${tmp}/${asset}" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "${tmp}/${asset}" | awk '{print $1}')"
  else
    actual=""
    echo "skm installer: warning: neither sha256sum nor shasum found; skipping checksum verification" >&2
  fi
  if [ -n "$actual" ] && [ "$actual" != "$expected" ]; then
    fail "checksum verification failed for ${asset}"
  fi
else
  echo "skm installer: warning: SHA256SUMS not available; skipping checksum verification" >&2
fi

tar -xzf "${tmp}/${asset}" -C "$tmp"
[ -f "${tmp}/skm" ] || fail "archive did not contain skm binary"

mkdir -p "$INSTALL_DIR"
if command -v install >/dev/null 2>&1; then
  install -m 0755 "${tmp}/skm" "${INSTALL_DIR}/skm"
else
  cp "${tmp}/skm" "${INSTALL_DIR}/skm"
  chmod 0755 "${INSTALL_DIR}/skm"
fi

echo "Installed skm ${tag} to ${INSTALL_DIR}/skm"
if ! command -v git >/dev/null 2>&1; then
  if [ "$(uname -s)" = "Darwin" ]; then
    git_hint="xcode-select --install (or 'brew install git')"
  else
    git_hint="your package manager (e.g. 'sudo apt install git' or 'sudo dnf install git')"
  fi
  echo "skm installer: warning: 'git' was not found on PATH. skm needs Git to install skills from GitHub/GitLab — install it via ${git_hint}." >&2
fi
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    PATH_LINE="export PATH=\"${INSTALL_DIR}:\$PATH\""
    case "$(basename "${SHELL:-sh}")" in
      zsh) PATH_PROFILE="${ZDOTDIR:-$HOME}/.zshrc" ;;
      fish)
        PATH_PROFILE="${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"
        PATH_LINE="fish_add_path \"${INSTALL_DIR}\""
        ;;
      bash)
        if [ "$(uname -s)" = "Darwin" ] && [ -f "$HOME/.bash_profile" ]; then
          PATH_PROFILE="$HOME/.bash_profile"
        else
          PATH_PROFILE="$HOME/.bashrc"
        fi
        ;;
      *) PATH_PROFILE="$HOME/.profile" ;;
    esac
    if [ "${SKM_MODIFY_PATH:-}" = "1" ]; then
      mkdir -p "$(dirname "$PATH_PROFILE")"
      if ! grep -Fqsx -- "${PATH_LINE}" "$PATH_PROFILE" 2>/dev/null; then
        printf '\n# Added by skm installer\n%s\n' "${PATH_LINE}" >> "${PATH_PROFILE}"
      fi
      echo "Added ${INSTALL_DIR} to PATH in ${PATH_PROFILE}. Restart your shell or run: source \"${PATH_PROFILE}\""
    else
      echo "Add ${INSTALL_DIR} to your PATH by appending this line to ${PATH_PROFILE}:"
      echo "  ${PATH_LINE}"
      echo "Or re-run the installer with SKM_MODIFY_PATH=1 to append it automatically."
    fi
    ;;
esac
"${INSTALL_DIR}/skm" --version || true
