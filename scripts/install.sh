#!/bin/sh
# ChronoWeave installer for Linux & macOS (SHA256-verified, POSIX sh).
set -eu

REPO="${CW_REPO:-nhatai1995/ChronoWeave}"
VERSION="${CW_VERSION:-latest}"
INSTALL_DIR="${CW_INSTALL_DIR:-$HOME/.local/bin}"
FROM_DIR=""
DRY_RUN=0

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

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      VERSION="${2:-}"
      shift 2
      ;;
    --install-dir)
      INSTALL_DIR="${2:-}"
      shift 2
      ;;
    --repo)
      REPO="${2:-}"
      shift 2
      ;;
    --from-dir)
      FROM_DIR="${2:-}"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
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
  api_url="https://api.github.com/repos/${REPO}/releases/latest"
  tmp_json="$1"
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

TARGET="$(detect_target)"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT HUP INT TERM

if [ "$VERSION" = "latest" ]; then
  if [ -n "$FROM_DIR" ]; then
    echo "error: --version <vX.Y.Z> is required when using --from-dir" >&2
    exit 1
  fi
  if [ "$DRY_RUN" -eq 1 ]; then
    echo "[dry-run] repo=$REPO target=$TARGET version=latest install_dir=$INSTALL_DIR"
    exit 0
  fi
  VERSION="$(resolve_latest_version "$TMP_DIR/latest.json")"
fi

ARCHIVE="chronoweave-${VERSION}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"

if [ "$DRY_RUN" -eq 1 ]; then
  echo "[dry-run] version=$VERSION target=$TARGET archive=$ARCHIVE install_dir=$INSTALL_DIR"
  if [ -n "$FROM_DIR" ]; then
    echo "[dry-run] source=$FROM_DIR/$ARCHIVE"
  else
    echo "[dry-run] url=$BASE_URL/$ARCHIVE"
  fi
  exit 0
fi

ARCHIVE_PATH="$TMP_DIR/$ARCHIVE"
SUMS_PATH="$TMP_DIR/SHA256SUMS.txt"

if [ -n "$FROM_DIR" ]; then
  cp "$FROM_DIR/$ARCHIVE" "$ARCHIVE_PATH"
  cp "$FROM_DIR/SHA256SUMS.txt" "$SUMS_PATH"
else
  echo "Downloading ${ARCHIVE}..."
  download_file "${BASE_URL}/${ARCHIVE}" "$ARCHIVE_PATH"
  download_file "${BASE_URL}/SHA256SUMS.txt" "$SUMS_PATH"
fi

EXPECTED_SHA="$(awk -v f="$ARCHIVE" '
  {
    name = $2
    sub(/^\*/, "", name)
    if (name == f) { print tolower($1); exit }
  }
' "$SUMS_PATH")"

if [ -z "$EXPECTED_SHA" ]; then
  echo "error: checksum entry for $ARCHIVE not found in SHA256SUMS.txt" >&2
  exit 1
fi

ACTUAL_SHA="$(compute_sha256 "$ARCHIVE_PATH")"
if [ "$EXPECTED_SHA" != "$ACTUAL_SHA" ]; then
  echo "error: SHA256 mismatch for $ARCHIVE!" >&2
  echo "  expected: $EXPECTED_SHA" >&2
  echo "  actual:   $ACTUAL_SHA" >&2
  exit 1
fi
echo "Verified SHA256: $ACTUAL_SHA"

EXTRACT_DIR="$TMP_DIR/extract"
mkdir -p "$EXTRACT_DIR"
tar -xzf "$ARCHIVE_PATH" -C "$EXTRACT_DIR"

mkdir -p "$INSTALL_DIR"
if [ -x "$INSTALL_DIR/cw" ]; then
  "$INSTALL_DIR/cw" daemon stop >/dev/null 2>&1 || true
fi

for bin in cw chronoweave-daemon chronoweave-mcp; do
  if [ ! -f "$EXTRACT_DIR/$bin" ]; then
    echo "error: expected binary '$bin' missing from archive $ARCHIVE" >&2
    exit 1
  fi
  tmp_dest="$INSTALL_DIR/.${bin}.tmp.$$"
  cp "$EXTRACT_DIR/$bin" "$tmp_dest"
  chmod 0755 "$tmp_dest"
  mv -f "$tmp_dest" "$INSTALL_DIR/$bin"
done

echo "Installed ChronoWeave (${VERSION}) into $INSTALL_DIR"
case ":${PATH:-}:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    echo ""
    echo "Add to your PATH if not already present:"
    echo "  export PATH=\"$INSTALL_DIR:\$PATH\""
    ;;
esac
echo ""
echo "Next steps:"
echo "  cw version"
echo "  cw init && cw setup"
