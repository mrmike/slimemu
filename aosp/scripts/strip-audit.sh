#!/usr/bin/env bash
# Slim Android Emulator — AOSP Strip Audit Gate (Section 3.2 & Phase 2 Exit Criteria)
#
# Verifies that:
# 1. Required compatibility packages are present (SystemUI, PermissionController, WebView, SlimLauncher).
# 2. Stripped bloat packages/subsystems are absent (Dialer, Contacts, Bluetooth, NFC, bootanimation, etc.).
# 3. Optional compressed bundle archive stays within the 400 MiB size budget.
#
# Usage:
#   ./aosp/scripts/strip-audit.sh --installed-files /path/to/installed-files.txt [--bundle-archive /path/to/bundle.tar.zst]
set -euo pipefail

INSTALLED_FILES=""
BUNDLE_ARCHIVE=""
MAX_BUNDLE_BYTES="${MAX_BUNDLE_BYTES:-419430400}" # 400 MiB

while [[ $# -gt 0 ]]; do
    case "$1" in
        --installed-files) INSTALLED_FILES="$2"; shift 2 ;;
        --bundle-archive) BUNDLE_ARCHIVE="$2"; shift 2 ;;
        --max-bytes) MAX_BUNDLE_BYTES="$2"; shift 2 ;;
        *) echo "Unknown flag: $1" >&2; exit 2 ;;
    esac
done

if [[ -z "$INSTALLED_FILES" || ! -f "$INSTALLED_FILES" ]]; then
    echo "ERROR: --installed-files <path> is required and must exist" >&2
    exit 2
fi

REQUIRED_MODULES=(
    "SystemUI"
    "PermissionController"
    "webview"
    "SlimLauncher"
    "SettingsProvider"
)

FORBIDDEN_MODULES=(
    "bootanimation"
    "Dialer"
    "Contacts"
    "Messaging"
    "Calendar"
    "DeskClock"
    "Calculator"
    "Gallery2"
    "Music"
    "QuickSearchBox"
    "Browser2"
    "Bluetooth"
    "NfcNci"
    "PrintSpooler"
    "SetupWizard"
    "EmergencyInfo"
    "LiveWallpapersPicker"
    "ManagedProvisioning"
)

FAILURES=0

echo "Auditing installed modules in: $INSTALLED_FILES"
for mod in "${REQUIRED_MODULES[@]}"; do
    if ! grep -qiE "(^|/)${mod}(\.apk|/|$)" "$INSTALLED_FILES"; then
        echo "  [FAIL] Missing required compatibility module: $mod" >&2
        FAILURES=$((FAILURES + 1))
    else
        echo "  [OK]   Keep present: $mod"
    fi
done

for mod in "${FORBIDDEN_MODULES[@]}"; do
    if grep -qiE "(^|/)${mod}(\.apk|/|$)" "$INSTALLED_FILES"; then
        echo "  [FAIL] Forbidden stripped module still installed: $mod" >&2
        FAILURES=$((FAILURES + 1))
    fi
done

if [[ -n "$BUNDLE_ARCHIVE" ]]; then
    if [[ ! -f "$BUNDLE_ARCHIVE" ]]; then
        echo "  [FAIL] Bundle archive not found: $BUNDLE_ARCHIVE" >&2
        FAILURES=$((FAILURES + 1))
    else
        size_bytes="$(wc -c < "$BUNDLE_ARCHIVE" | tr -d ' ')"
        if [[ "$size_bytes" -gt "$MAX_BUNDLE_BYTES" ]]; then
            echo "  [FAIL] Bundle archive size ${size_bytes}B exceeds budget ${MAX_BUNDLE_BYTES}B" >&2
            FAILURES=$((FAILURES + 1))
        else
            echo "  [OK]   Bundle size ${size_bytes}B <= ${MAX_BUNDLE_BYTES}B"
        fi
    fi
fi

if [[ "$FAILURES" -gt 0 ]]; then
    echo "Strip audit FAILED with $FAILURES violation(s)." >&2
    exit 1
fi

echo "Strip audit PASSED."
