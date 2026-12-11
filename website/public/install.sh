#!/usr/bin/env sh
set -eu

# SlimEmu installer (https://slimemu.dev/install.sh)
# Installs `slim-emu` and `slim-emud` (plus signed `slim-emu-vz` on macOS Apple Silicon) into ~/.local/bin.

REPO="${SLIM_EMU_REPO:-mrmike/slimemu}"
INSTALL_DIR="${SLIM_EMU_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${SLIM_EMU_VERSION:-latest}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Darwin)
    case "$ARCH" in
      arm64) TARGET="aarch64-apple-darwin" ;;
      *)
        echo "Error: macOS requires Apple Silicon (arm64); detected $ARCH" >&2
        exit 1
        ;;
    esac
    ;;
  Linux)
    case "$ARCH" in
      x86_64) TARGET="x86_64-unknown-linux-gnu" ;;
      aarch64|arm64) TARGET="aarch64-unknown-linux-gnu" ;;
      *)
        echo "Error: unsupported Linux architecture: $ARCH" >&2
        exit 1
        ;;
    esac
    ;;
  *)
    echo "Error: unsupported OS: $OS (SlimEmu supports macOS 14+ Apple Silicon and Linux KVM)" >&2
    exit 1
    ;;
esac

if [ "$VERSION" = "latest" ]; then
  BASE_URL="https://github.com/$REPO/releases/latest/download"
else
  BASE_URL="https://github.com/$REPO/releases/download/$VERSION"
fi

ARCHIVE="slim-emu-${TARGET}.tar.gz"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading $ARCHIVE from $BASE_URL..."
curl -fsSL "$BASE_URL/$ARCHIVE" -o "$TMP_DIR/$ARCHIVE"

if curl -fsSL "$BASE_URL/SHA256SUMS" -o "$TMP_DIR/SHA256SUMS" 2>/dev/null; then
  EXPECTED="$(awk -v file="$ARCHIVE" '$2 == file || $2 == "*" file { print $1; exit }' "$TMP_DIR/SHA256SUMS")"
  if [ -n "$EXPECTED" ]; then
    if command -v sha256sum >/dev/null 2>&1; then
      ACTUAL="$(sha256sum "$TMP_DIR/$ARCHIVE" | awk '{print $1}')"
    else
      ACTUAL="$(shasum -a 256 "$TMP_DIR/$ARCHIVE" | awk '{print $1}')"
    fi
    if [ "$EXPECTED" != "$ACTUAL" ]; then
      echo "Error: SHA-256 mismatch for $ARCHIVE (expected $EXPECTED, got $ACTUAL)" >&2
      exit 1
    fi
    echo "Verified SHA-256 checksum."
  fi
fi

mkdir -p "$INSTALL_DIR"
tar -xzf "$TMP_DIR/$ARCHIVE" -C "$TMP_DIR"

install -m 0755 "$TMP_DIR/slim-emu" "$INSTALL_DIR/slim-emu"
if [ -f "$TMP_DIR/slim-emud" ]; then
  install -m 0755 "$TMP_DIR/slim-emud" "$INSTALL_DIR/slim-emud"
fi
if [ -f "$TMP_DIR/crosvm" ]; then
  install -m 0755 "$TMP_DIR/crosvm" "$INSTALL_DIR/crosvm"
fi
if [ -f "$TMP_DIR/slim-emu-vz" ]; then
  install -m 0755 "$TMP_DIR/slim-emu-vz" "$INSTALL_DIR/slim-emu-vz"
  if [ "$OS" = "Darwin" ] && [ -f "$TMP_DIR/slim-emu-vz.entitlements" ] && command -v codesign >/dev/null 2>&1; then
    codesign --entitlements "$TMP_DIR/slim-emu-vz.entitlements" --force -s - "$INSTALL_DIR/slim-emu-vz" >/dev/null 2>&1 || true
  fi
fi

echo ""
echo "Installed slim-emu to $INSTALL_DIR/slim-emu"
case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    echo "Add it to your PATH:"
    echo "  export PATH=\"$INSTALL_DIR:\$PATH\""
    ;;
esac
echo ""
echo "Next steps:"
echo "  slim-emu doctor"
echo "  slim-emu image pull android-36 --prewarm"
