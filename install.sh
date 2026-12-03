#!/bin/sh
# OpenAgentHarness one-line installer (macOS / Linux).
#
#   curl -fsSL https://raw.githubusercontent.com/Sangeeth-Talluri/open-agent-harness/main/install.sh | sh
#
# Downloads the latest release binary for this machine from GitHub
# Releases, verifies its SHA256 when the release ships a SHA256SUMS
# file, and installs `oah` into ${OAH_INSTALL_DIR:-$HOME/.local/bin}.
# No sudo, no telemetry.
set -eu

REPO="Sangeeth-Talluri/open-agent-harness"

fail() {
    echo "install.sh: error: $*" >&2
    exit 1
}

command -v curl >/dev/null 2>&1 || fail "curl is required but not found"
command -v tar >/dev/null 2>&1 || fail "tar is required but not found"

# --- Detect platform -> Rust target triple -----------------------------------
OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
    Linux)
        case "$ARCH" in
            x86_64 | amd64) TARGET="x86_64-unknown-linux-gnu" ;;
            *) fail "unsupported Linux architecture '$ARCH' (only x86_64 builds are published)" ;;
        esac
        ;;
    Darwin)
        case "$ARCH" in
            arm64) TARGET="aarch64-apple-darwin" ;;
            x86_64) TARGET="x86_64-apple-darwin" ;;
            *) fail "unsupported macOS architecture '$ARCH'" ;;
        esac
        ;;
    MINGW* | MSYS* | CYGWIN* | Windows_NT)
        fail "this looks like Windows — use install.ps1 instead:
  powershell -ExecutionPolicy Bypass -c \"irm https://raw.githubusercontent.com/$REPO/main/install.ps1 | iex\""
        ;;
    *)
        fail "unsupported operating system '$OS'"
        ;;
esac

# --- Resolve the latest release tag (no jq; follow the /latest redirect) ----
LATEST_URL="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest")" \
    || fail "could not reach GitHub to resolve the latest release"
TAG="${LATEST_URL##*/tag/}"
case "$TAG" in
    v*) ;;
    *) fail "could not determine the latest release tag (got: $LATEST_URL)" ;;
esac
VERSION="${TAG#v}"
ASSET="oah-$VERSION-$TARGET.tar.gz"
BASE="https://github.com/$REPO/releases/download/$TAG"

echo "Latest release: $TAG"
echo "Platform:       $TARGET"
echo "Downloading:    $ASSET"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT INT TERM

curl -fsSL -o "$WORK/$ASSET" "$BASE/$ASSET" \
    || fail "download failed: $BASE/$ASSET"

# --- Verify SHA256 when the release provides SHA256SUMS ----------------------
if curl -fsSL -o "$WORK/SHA256SUMS" "$BASE/SHA256SUMS" 2>/dev/null; then
    EXPECTED="$(grep -F " $ASSET" "$WORK/SHA256SUMS" | awk '{print $1}' | head -n 1)"
    [ -n "$EXPECTED" ] || EXPECTED="$(grep -F "$ASSET" "$WORK/SHA256SUMS" | awk '{print $1}' | head -n 1)"
    if [ -n "$EXPECTED" ]; then
        if command -v sha256sum >/dev/null 2>&1; then
            ACTUAL="$(sha256sum "$WORK/$ASSET" | awk '{print $1}')"
        elif command -v shasum >/dev/null 2>&1; then
            ACTUAL="$(shasum -a 256 "$WORK/$ASSET" | awk '{print $1}')"
        else
            ACTUAL=""
            echo "note: no sha256sum/shasum available — skipping checksum verification"
        fi
        if [ -n "$ACTUAL" ]; then
            [ "$ACTUAL" = "$EXPECTED" ] || fail "SHA256 mismatch for $ASSET (expected $EXPECTED, got $ACTUAL)"
            echo "SHA256 verified."
        fi
    else
        echo "note: $ASSET not listed in SHA256SUMS — skipping checksum verification"
    fi
else
    echo "note: this release has no SHA256SUMS file — skipping checksum verification"
fi

# --- Extract and install ------------------------------------------------------
mkdir -p "$WORK/extract"
tar -xzf "$WORK/$ASSET" -C "$WORK/extract" || fail "failed to extract $ASSET"
BIN="$(find "$WORK/extract" -type f -name oah | head -n 1)"
[ -n "$BIN" ] || fail "the archive did not contain an 'oah' binary"

INSTALL_DIR="${OAH_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$INSTALL_DIR"
cp "$BIN" "$INSTALL_DIR/oah"
chmod +x "$INSTALL_DIR/oah"

echo "Installed: $INSTALL_DIR/oah"
case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *)
        echo ""
        echo "Note: $INSTALL_DIR is not on your PATH. Add it with:"
        echo "  export PATH=\"$INSTALL_DIR:\$PATH\""
        ;;
esac
echo "Run 'oah --help' to get started."
