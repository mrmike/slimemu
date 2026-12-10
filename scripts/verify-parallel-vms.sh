#!/usr/bin/env bash
# Phase 1 exit-criterion validation script:
# Launches two parallel Android VirtIO VMs on macOS Apple Silicon (slim-emu-vz)
# or Linux KVM (crosvm), verifies isolated 127.0.0.1:<port> ADB serials and
# independent ADB command execution, then cleanly tears down both VMs.
#
# Usage:
#   ./scripts/verify-parallel-vms.sh /path/to/virtio-android-image-dir [--offline]
set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "Usage: $0 <image-bundle-dir> [extra slim-emu run flags...]" >&2
    exit 2
fi

IMAGE_DIR="$1"
shift
EXTRA_FLAGS=("$@")

SLIM_EMU="${SLIM_EMU:-cargo run --quiet --bin slim-emu --}"
TMP_DIR="$(mktemp -d)"
PID1=""
PID2=""

cleanup() {
    set +e
    [[ -n "$PID1" ]] && kill -TERM "$PID1" 2>/dev/null
    [[ -n "$PID2" ]] && kill -TERM "$PID2" 2>/dev/null
    wait "$PID1" 2>/dev/null
    wait "$PID2" 2>/dev/null
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

echo "=== Host Diagnostics ==="
$SLIM_EMU doctor

echo "=== Starting VM 1 and VM 2 in parallel ==="
$SLIM_EMU run --image "$IMAGE_DIR" --name parallel-vm-1 --json ${EXTRA_FLAGS[@]+"${EXTRA_FLAGS[@]}"} >"$TMP_DIR/vm1.json" &
PID1=$!

$SLIM_EMU run --image "$IMAGE_DIR" --name parallel-vm-2 --json ${EXTRA_FLAGS[@]+"${EXTRA_FLAGS[@]}"} >"$TMP_DIR/vm2.json" &
PID2=$!

wait_for_json() {
    local file="$1"
    local pid="$2"
    for _ in $(seq 1 120); do
        if [[ -s "$file" ]]; then
            return 0
        fi
        if ! kill -0 "$pid" 2>/dev/null; then
            echo "VM process $pid exited prematurely" >&2
            return 1
        fi
        sleep 0.5
    done
    echo "Timed out waiting for VM readiness JSON in $file" >&2
    return 1
}

wait_for_json "$TMP_DIR/vm1.json" "$PID1"
wait_for_json "$TMP_DIR/vm2.json" "$PID2"

SERIAL1="$(jq -r '.adb_serial' "$TMP_DIR/vm1.json")"
SERIAL2="$(jq -r '.adb_serial' "$TMP_DIR/vm2.json")"

echo "VM 1 ready: $SERIAL1"
echo "VM 2 ready: $SERIAL2"

if [[ -z "$SERIAL1" || -z "$SERIAL2" || "$SERIAL1" == "$SERIAL2" ]]; then
    echo "ERROR: expected two distinct non-empty ADB serials (got '$SERIAL1' and '$SERIAL2')" >&2
    exit 1
fi

echo "=== Verifying isolated ADB sessions ==="
adb devices -l
adb -s "$SERIAL1" shell getprop ro.product.model
adb -s "$SERIAL2" shell getprop ro.product.model

echo "SUCCESS: Two parallel Android VMs booted with isolated ADB serials ($SERIAL1, $SERIAL2)."
