#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CONFIG="${1:-release}"

cd "$SCRIPT_DIR"
swift build -c "$CONFIG"

BIN_PATH="$SCRIPT_DIR/.build/$CONFIG/slim-emu-vz"
if [[ ! -f "$BIN_PATH" ]]; then
    # SwiftPM may place binaries in an architecture-qualified subdirectory.
    BIN_PATH="$(swift build -c "$CONFIG" --show-bin-path)/slim-emu-vz"
fi

codesign --entitlements "$SCRIPT_DIR/slim-emu-vz.entitlements" --force -s - "$BIN_PATH"
echo "Built and signed: $BIN_PATH"
