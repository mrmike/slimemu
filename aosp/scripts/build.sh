#!/usr/bin/env bash
# Slim Android Emulator — Self-Hosted Linux AOSP 16 Build Pipeline (Section 8.1)
#
# Builds `slim_virtio_arm64-trunk_staging-userdebug` and/or `slim_virtio_x86_64-trunk_staging-userdebug`,
# packages deterministic GPT VirtIO `.tar.zst` bundles + `manifest.json`, and optionally executes
# the KVM crosvm smoke test.
#
# Usage:
#   AOSP_ROOT=/srv/aosp ./aosp/scripts/build.sh --arch arm64 --version 0.1.0-aosp16-r4
#   AOSP_ROOT=/srv/aosp ./aosp/scripts/build.sh --arch all --version 0.1.0-aosp16-r4 --out ./dist --smoke-test
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

AOSP_ROOT="${AOSP_ROOT:-}"
ARCH_TARGET="all"
VERSION="0.1.0-aosp16-r4"
OUT_DIR="$REPO_ROOT/dist"
RUN_SMOKE_TEST=0
SYNC_REPO=0
JOBS="${JOBS:-$(nproc 2>/dev/null || echo 16)}"

while [ $# -gt 0 ]; do
    case "$1" in
        --aosp-root) AOSP_ROOT="$2"; shift 2 ;;
        --arch) ARCH_TARGET="$2"; shift 2 ;;
        --version) VERSION="$2"; shift 2 ;;
        --out) OUT_DIR="$2"; shift 2 ;;
        --smoke-test) RUN_SMOKE_TEST=1; shift ;;
        --sync) SYNC_REPO=1; shift ;;
        --jobs|-j) JOBS="$2"; shift 2 ;;
        *) echo "Unknown flag: $1" >&2; exit 2 ;;
    esac
done

if [ -z "$AOSP_ROOT" ] || [ ! -d "$AOSP_ROOT" ]; then
    echo "ERROR: Set AOSP_ROOT or pass --aosp-root pointing to an initialized AOSP 16 checkout." >&2
    exit 1
fi

mkdir -p "$OUT_DIR"

if [ "$SYNC_REPO" -eq 1 ]; then
    echo "=== Syncing AOSP 16 repo ==="
    (cd "$AOSP_ROOT" && repo sync -c --no-tags --no-clone-bundle -j"$JOBS")
fi

# 1. Stage SlimEmu device config, SlimLauncher, and SlimUiBridge as REAL directories inside
#    AOSP_ROOT (never symlinks pointing outside AOSP_ROOT, which Soong's glob walker skips).
STAGE_DEVICE="$AOSP_ROOT/device/slim/virtio"
rm -rf "$STAGE_DEVICE"
mkdir -p "$AOSP_ROOT/device/slim"
cp -a "$REPO_ROOT/aosp/device/slim/virtio" "$STAGE_DEVICE"
chmod 0755 "$STAGE_DEVICE/slim-boot-setup.sh"

if [ -d "$REPO_ROOT/aosp/packages/SlimUiBridge" ]; then
    mkdir -p "$STAGE_DEVICE/packages"
    rm -rf "$STAGE_DEVICE/packages/SlimUiBridge"
    cp -a "$REPO_ROOT/aosp/packages/SlimUiBridge" "$STAGE_DEVICE/packages/SlimUiBridge"
fi

# Ensure Ubuntu 24.04 AppArmor allows nested nsjail inside AOSP 16 build actions.
if [ -f /proc/sys/kernel/apparmor_restrict_unprivileged_userns ]; then
    if [ "$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null || echo 0)" = "1" ]; then
        if [ "$(id -u)" -eq 0 ]; then
            sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 >/dev/null 2>&1 || true
        elif command -v sudo >/dev/null 2>&1; then
            sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 >/dev/null 2>&1 || true
        fi
    fi
fi

stage_agentd_bp() {
    local arch="$1"
    local bin_rel="${arch}/slim-agentd"
    local bp_path="$STAGE_DEVICE/prebuilt/Android.bp"
    rm -f "$bp_path"
    if [ -f "$STAGE_DEVICE/prebuilt/${bin_rel}" ]; then
        cat > "$bp_path" <<EOF
cc_prebuilt_binary {
    name: "slim-agentd",
    vendor: true,
    srcs: ["${bin_rel}"],
    check_elf_files: false,
    strip: {
        none: true,
    },
}
EOF
        echo "  Enabled prebuilt slim-agentd (${bin_rel}) via prebuilt/Android.bp"
    else
        echo "  NOTE: No prebuilt slim-agentd found at prebuilt/${bin_rel}; building without slim-agentd"
    fi
}

build_arch() {
    local arch="$1"
    local lunch_target="slim_virtio_${arch}-trunk_staging-userdebug"
    echo "=== Building ${lunch_target} (jobs=${JOBS}) ==="

    stage_agentd_bp "$arch"

    local extra_targets=""
    if [ -f "$STAGE_DEVICE/prebuilt/Android.bp" ]; then
        extra_targets="slim-agentd"
    fi

    (
        cd "$AOSP_ROOT"
        # Ensure OUT_DIR stays relative inside AOSP_ROOT (Soong rejects external absolute OUT_DIR).
        unset USE_CCACHE CCACHE_EXEC
        # AOSP's build/envsetup.sh, lunch, and m reference optional unset variables (e.g. $TOP).
        set +u
        # shellcheck disable=SC1091
        source build/envsetup.sh
        lunch "$lunch_target"
        # shellcheck disable=SC2086
        m -j"$JOBS" \
            out/target/product/virtio/super.img \
            out/target/product/virtio/boot.img \
            out/target/product/virtio/init_boot.img \
            out/target/product/virtio/vendor_boot.img \
            out/target/product/virtio/userdata.img \
            out/target/product/virtio/vbmeta.img \
            out/target/product/virtio/vbmeta_system.img \
            out/target/product/virtio/vbmeta_system_dlkm.img \
            out/target/product/virtio/vbmeta_vendor_dlkm.img \
            SlimUiBridge slim-ui-bridge SlimLauncher $extra_targets
    )

    local product_out="$AOSP_ROOT/out/target/product/virtio"
    local installed_files="$product_out/installed-files-all.txt"
    cat "$product_out"/installed-files*.txt > "$installed_files" 2>/dev/null || true
    if [ -s "$installed_files" ]; then
        echo "=== Running Strip Audit (${arch}) ==="
        "$SCRIPT_DIR/strip-audit.sh" --installed-files "$installed_files"
    fi

    echo "=== Packaging Bundle (${arch}) ==="
    "$SCRIPT_DIR/package-bundle.sh" \
        --aosp-root "$AOSP_ROOT" \
        --product-out "$product_out" \
        --arch "$arch" \
        --version "$VERSION" \
        --bundle-name "android-36-${arch}" \
        --out-dir "$OUT_DIR"

    if [ "$RUN_SMOKE_TEST" -eq 1 ]; then
        echo "=== Running KVM Smoke Test (${arch}) ==="
        "$SCRIPT_DIR/smoke-test.sh" --bundle-dir "$OUT_DIR/android-36-${arch}"
    fi
}

case "$ARCH_TARGET" in
    arm64) build_arch arm64 ;;
    x86_64) build_arch x86_64 ;;
    all)
        build_arch arm64
        build_arch x86_64
        ;;
    *)
        echo "ERROR: unsupported --arch '$ARCH_TARGET' (expected arm64, x86_64, or all)" >&2
        exit 2
        ;;
esac

echo "=== Build pipeline complete. Artifacts in $OUT_DIR ==="
