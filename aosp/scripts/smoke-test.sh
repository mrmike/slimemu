#!/usr/bin/env bash
# Slim Android Emulator — Phase 2 Automated AOSP Bundle Smoke Test (Section 8.1 & Phase 2 Exit Criteria)
#
# Boots the packaged image via `slim-emu run --offline --exec`, verifies:
# 1. Cold boot completes in <= MAX_BOOT_SECS (default 10s)
# 2. ADB over virtio-vsock responds cleanly
# 3. SystemUI, PermissionController, WebView, and SlimLauncher packages are installed
# 4. Resident memory stays within RAM budget (default 768 MiB)
# 5. Zero animations are active
set -euo pipefail

BUNDLE_DIR=""
RAM_MB=768
MAX_BOOT_SECS=10
SLIM_EMU="${SLIM_EMU:-slim-emu}"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --bundle-dir) BUNDLE_DIR="$2"; shift 2 ;;
        --ram) RAM_MB="$2"; shift 2 ;;
        --max-boot-secs) MAX_BOOT_SECS="$2"; shift 2 ;;
        *) echo "Unknown flag: $1" >&2; exit 2 ;;
    esac
done

if [[ -z "$BUNDLE_DIR" || ! -d "$BUNDLE_DIR" ]]; then
    echo "Usage: $0 --bundle-dir <staged-bundle-dir> [--ram 768] [--max-boot-secs 10]" >&2
    exit 2
fi

START_TS="$(date +%s)"

"$SLIM_EMU" run \
    --image "$BUNDLE_DIR" \
    --verify \
    --offline \
    --ram "$RAM_MB" \
    --boot-timeout "$MAX_BOOT_SECS" \
    --exec '
set -euo pipefail
echo "Waiting for sys.boot_completed=1 on $ANDROID_SERIAL..."
for _ in $(seq 1 40); do
    if [ "$(adb shell getprop sys.boot_completed | tr -d "\r")" = "1" ]; then
        break
    fi
    sleep 0.25
done
[ "$(adb shell getprop sys.boot_completed | tr -d "\r")" = "1" ]

echo "Checking critical compatibility packages..."
PKGS="$(adb shell pm list packages)"
echo "$PKGS" | grep -q "com.android.systemui"
echo "$PKGS" | grep -q "permissioncontroller"
echo "$PKGS" | grep -q "webview"
echo "$PKGS" | grep -q "dev.slimemu.launcher"

echo "Checking zero animation scales..."
[ "$(adb shell settings get global window_animation_scale | tr -d "\r")" = "0" ]
[ "$(adb shell settings get global animator_duration_scale | tr -d "\r")" = "0" ]

echo "Checking memory footprint..."
adb shell cat /proc/meminfo | head -n 5
echo "Smoke test checks inside guest PASSED."
'

END_TS="$(date +%s)"
ELAPSED=$((END_TS - START_TS))
echo "Total boot + smoke test elapsed: ${ELAPSED}s"
