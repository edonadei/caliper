#!/bin/sh
# Standalone installer for Caliper (https://github.com/edonadei/caliper).
# Usage:
#   curl -fsSL https://github.com/edonadei/caliper/releases/latest/download/install.sh | sh
# Environment overrides:
#   CALIPER_VERSION=v0.27.2   Pin a specific release tag (default: latest)
#   CALIPER_INSTALL_DIR=...   Destination directory (default: $HOME/.local/bin)
#   CALIPER_REPO=...          GitHub repo slug (default: edonadei/caliper)

set -eu

REPO="${CALIPER_REPO:-edonadei/caliper}"
INSTALL_DIR="${CALIPER_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${CALIPER_VERSION:-latest}"

fail() {
  printf 'caliper installer: %s\n' "$1" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || fail "missing required command: $1"
}

detect_target() {
  os=$(uname -s)
  arch=$(uname -m)

  case "$os" in
    Darwin) os_part="apple-darwin" ;;
    Linux)
      if command -v ldd >/dev/null 2>&1 && ldd --version 2>&1 | grep -qi musl; then
        fail "Linux musl/Alpine is not yet supported by prebuilt tarballs. Install via \`uv tool install caliper-eval\` or build from source."
      fi
      os_part="unknown-linux-gnu"
      ;;
    *) fail "unsupported OS: $os (Windows users: use install.ps1)" ;;
  esac

  case "$arch" in
    arm64|aarch64) arch_part="aarch64" ;;
    x86_64|amd64) arch_part="x86_64" ;;
    *) fail "unsupported CPU architecture: $arch" ;;
  esac

  printf '%s-%s' "$arch_part" "$os_part"
}

verify_sha256() {
  file="$1"
  expected="$2"
  if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$file" | awk '{print $1}')
  elif command -v shasum >/dev/null 2>&1; then
    actual=$(shasum -a 256 "$file" | awk '{print $1}')
  else
    fail "missing sha256sum or shasum for checksum verification"
  fi
  [ "$actual" = "$expected" ] || fail "checksum mismatch for $(basename "$file"): expected $expected, got $actual"
}

main() {
  need_cmd curl
  need_cmd tar
  need_cmd awk
  need_cmd mktemp

  target=$(detect_target)
  archive="caliper-${target}.tar.gz"

  if [ "$VERSION" = "latest" ]; then
    base_url="https://github.com/${REPO}/releases/latest/download"
  else
    case "$VERSION" in
      v*) tag="$VERSION" ;;
      *) tag="v$VERSION" ;;
    esac
    base_url="https://github.com/${REPO}/releases/download/${tag}"
  fi

  tmpdir=$(mktemp -d)
  trap 'rm -rf "$tmpdir"' EXIT INT TERM

  printf 'Downloading %s...\n' "$archive"
  curl -fsSL "${base_url}/${archive}" -o "${tmpdir}/${archive}" || fail "failed to download ${base_url}/${archive}"
  curl -fsSL "${base_url}/SHA256SUMS.txt" -o "${tmpdir}/SHA256SUMS.txt" || fail "failed to download ${base_url}/SHA256SUMS.txt"

  expected=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1; exit }' "${tmpdir}/SHA256SUMS.txt")
  [ -n "$expected" ] || fail "no checksum entry for ${archive} in SHA256SUMS.txt"
  verify_sha256 "${tmpdir}/${archive}" "$expected"

  tar -xzf "${tmpdir}/${archive}" -C "$tmpdir"
  [ -f "${tmpdir}/caliper" ] || fail "archive did not contain caliper binary"

  mkdir -p "$INSTALL_DIR"
  tmp_dest="${INSTALL_DIR}/.caliper.tmp.$$"
  cp "${tmpdir}/caliper" "$tmp_dest"
  chmod 755 "$tmp_dest"
  mv -f "$tmp_dest" "${INSTALL_DIR}/caliper"

  installed_ver=$("${INSTALL_DIR}/caliper" --version 2>/dev/null || printf 'caliper')
  printf 'Installed %s to %s/caliper\n' "$installed_ver" "$INSTALL_DIR"

  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      printf '\nAdd %s to your PATH to run `caliper` directly:\n' "$INSTALL_DIR"
      printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
      ;;
  esac
}

main "$@"
