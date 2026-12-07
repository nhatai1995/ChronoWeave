#!/bin/sh
# ChronoWeave installer for Linux & macOS (SHA256-verified, POSIX sh).
set -eu

TMP_DIR=""

cleanup() {
  if [ -n "${TMP_DIR:-}" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}

usage() {
  cat <<EOF
ChronoWeave installer (Linux / macOS)

Usage:
  install.sh [OPTIONS]

Options:
  --version <vX.Y.Z|latest>  Release tag to install (default: latest)
  --install-dir <DIR>        Target binary directory (default: \$HOME/.local/bin)
  --repo <OWNER/REPO>        GitHub repository (default: nhatai1995/ChronoWeave)
  --from-dir <DIR>           Install from a local directory containing archive + SHA256SUMS.txt
  --dry-run                  Print resolved plan without downloading or writing files
  -h, --help                 Show this help message
EOF
}

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Linux)
      case "$arch" in
        x86_64|amd64) echo "x86_64-unknown-linux-gnu" ;;
        *)
          echo "error: unsupported Linux architecture: $arch (prebuilt: x86_64; use cargo install)" >&2
          exit 1
          ;;
      esac
      ;;
    Darwin)
      case "$arch" in
        arm64|aarch64) echo "aarch64-apple-darwin" ;;
        x86_64) echo "x86_64-apple-darwin" ;;
        *)
          echo "error: unsupported macOS architecture: $arch" >&2
          exit 1
          ;;
      esac
      ;;
    *)
      echo "error: unsupported OS: $os (on Windows use scripts/install.ps1)" >&2
      exit 1
      ;;
  esac
}

download_file() {
  url="$1"
  dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --proto '=https' --tlsv1.2 "$url" -o "$dest"
  elif command -v wget >/dev/null 2>&1; then
    wget -q --https-only --secure-protocol=TLSv1_2 "$url" -O "$dest"
  else
    echo "error: curl or wget is required to download ChronoWeave" >&2
    exit 1
  fi
}

resolve_latest_version() {
  repo="$1"
  tmp_json="$2"
  api_url="https://api.github.com/repos/${repo}/releases/latest"
  download_file "$api_url" "$tmp_json"
  tag="$(awk -F'"' '/"tag_name"[[:space:]]*:/ { print $4; exit }' "$tmp_json")"
  if [ -z "$tag" ]; then
    echo "error: could not resolve latest release tag from $api_url" >&2
    exit 1
  fi
  printf '%s' "$tag"
}

compute_sha256() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print tolower($1)}'
  else
    echo "error: sha256sum or shasum is required to verify release integrity" >&2
    exit 1
  fi
}

main() {
  repo="${CW_REPO:-nhatai1995/ChronoWeave}"
  version="${CW_VERSION:-latest}"
  install_dir="${CW_INSTALL_DIR:-$HOME/.local/bin}"
  from_dir=""
  dry_run=0

  while [ "$#" -gt 0 ]; do
    case "$1" in
      --version)
        version="${2:-}"
        shift 2
        ;;
      --install-dir)
        install_dir="${2:-}"
        shift 2
        ;;
      --repo)
        repo="${2:-}"
        shift 2
        ;;
      --from-dir)
        from_dir="${2:-}"
        shift 2
        ;;
      --dry-run)
        dry_run=1
        shift
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        echo "error: unknown option: $1" >&2
        usage >&2
        exit 1
        ;;
    esac
  done

  target="$(detect_target)"
  TMP_DIR="$(mktemp -d)"
  trap cleanup EXIT HUP INT TERM

  if [ "$version" = "latest" ]; then
    if [ -n "$from_dir" ]; then
      echo "error: --version <vX.Y.Z> is required when using --from-dir" >&2
      exit 1
    fi
    if [ "$dry_run" -eq 1 ]; then
      echo "[dry-run] repo=$repo target=$target version=latest install_dir=$install_dir"
      exit 0
    fi
    version="$(resolve_latest_version "$repo" "$TMP_DIR/latest.json")"
  fi

  archive="chronoweave-${version}-${target}.tar.gz"
  base_url="https://github.com/${repo}/releases/download/${version}"

  if [ "$dry_run" -eq 1 ]; then
    echo "[dry-run] version=$version target=$target archive=$archive install_dir=$install_dir"
    if [ -n "$from_dir" ]; then
      echo "[dry-run] source=$from_dir/$archive"
    else
      echo "[dry-run] url=$base_url/$archive"
    fi
    exit 0
  fi

  archive_path="$TMP_DIR/$archive"
  sums_path="$TMP_DIR/SHA256SUMS.txt"

  if [ -n "$from_dir" ]; then
    cp "$from_dir/$archive" "$archive_path"
    cp "$from_dir/SHA256SUMS.txt" "$sums_path"
  else
    echo "Downloading ${archive}..."
    download_file "${base_url}/${archive}" "$archive_path"
    download_file "${base_url}/SHA256SUMS.txt" "$sums_path"
  fi

  expected_sha="$(awk -v f="$archive" '
    {
      name = $2
      sub(/^\*/, "", name)
      if (name == f) { print tolower($1); exit }
    }
  ' "$sums_path")"

  if [ -z "$expected_sha" ]; then
    echo "error: checksum entry for $archive not found in SHA256SUMS.txt" >&2
    exit 1
  fi

  actual_sha="$(compute_sha256 "$archive_path")"
  if [ "$expected_sha" != "$actual_sha" ]; then
    echo "error: SHA256 mismatch for $archive!" >&2
    echo "  expected: $expected_sha" >&2
    echo "  actual:   $actual_sha" >&2
    exit 1
  fi
  echo "Verified SHA256: $actual_sha"

  extract_dir="$TMP_DIR/extract"
  mkdir -p "$extract_dir"
  tar -xzf "$archive_path" -C "$extract_dir"

  for bin in cw chronoweave-daemon chronoweave-mcp; do
    if [ ! -f "$extract_dir/$bin" ]; then
      echo "error: expected binary '$bin' missing from archive $archive" >&2
      exit 1
    fi
  done

  mkdir -p "$install_dir"
  was_daemon_running=0
  if [ -x "$install_dir/cw" ]; then
    status_out="$("$install_dir/cw" daemon status 2>/dev/null || true)"
    if printf '%s\n' "$status_out" | grep -q '^status=running'; then
      was_daemon_running=1
      "$install_dir/cw" daemon stop >/dev/null 2>&1 || true
    fi
  fi

  for bin in cw chronoweave-daemon chronoweave-mcp; do
    tmp_dest="$install_dir/.${bin}.tmp.$$"
    cp "$extract_dir/$bin" "$tmp_dest"
    chmod 0755 "$tmp_dest"
    mv -f "$tmp_dest" "$install_dir/$bin"
  done

  if [ "$was_daemon_running" -eq 1 ]; then
    if "$install_dir/cw" daemon start >/dev/null 2>&1; then
      echo "Restarted ChronoWeave background daemon."
    else
      echo "warning: daemon was stopped for upgrade; run 'cw daemon start' to restart it." >&2
    fi
  fi

  echo "Installed ChronoWeave (${version}) into $install_dir"
  case ":${PATH:-}:" in
    *":$install_dir:"*) ;;
    *)
      echo ""
      echo "Add to your PATH if not already present:"
      echo "  export PATH=\"$install_dir:\$PATH\""
      ;;
  esac
  echo ""
  echo "Next steps:"
  echo "  cw version"
  echo "  cw init && cw setup"
}

main "$@"
