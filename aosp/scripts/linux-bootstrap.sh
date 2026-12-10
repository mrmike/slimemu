#!/usr/bin/env bash
# Slim Android Emulator — One-Shot Linux (Ubuntu 24.04 x86_64) AOSP Build Bootstrap
#
# Designed for a fresh Ubuntu 24.04 x86_64 machine or cloud VM (e.g. Hetzner / GCP / AWS / bare-metal
# with 16-32 dedicated vCPUs, 64-128 GB RAM, 500+ GB NVMe).
#
# What this script does end-to-end:
#   1. Verifies host architecture (Linux x86_64), RAM, and disk space.
#   2. Installs Ubuntu 24.04 AOSP 16 build dependencies, `repo`, and `ccache` (50 GiB).
#   3. Installs Rust + Android NDK and cross-compiles `slim-agentd` for arm64 / x86_64,
#      staging the binaries into `aosp/device/slim/virtio/prebuilt/<arch>/slim-agentd`.
#   4. Initializes & shallow-syncs AOSP 16 (`repo init --depth=1 --partial-clone`) with
#      `aosp/manifest/local_manifest.xml` applied before sync to skip bloat repos.
#   5. Runs `aosp/scripts/build.sh` (compile, strip-audit, deterministic `.tar.zst` bundle,
#      and optional KVM crosvm smoke test).
#   6. Optionally uploads the finished bundles + `manifest.json` to a GitHub Release.
#
# Quick Start on a fresh Ubuntu 24.04 x86_64 server:
#   git clone https://github.com/mrmike/slimemu.git
#   cd slimemu
#   ./aosp/scripts/linux-bootstrap.sh --arch arm64 --version 0.1.0
#   # Or build both arm64 + x86_64 and upload to GitHub Releases:
#   ./aosp/scripts/linux-bootstrap.sh --arch all --version 0.1.0 --upload-release v0.1.0
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

AOSP_ROOT="/srv/aosp"
AOSP_MANIFEST_URL="https://android.googlesource.com/platform/manifest"
AOSP_BRANCH="android-16.0.0_r4"
ARCH_TARGET="arm64"
VERSION="0.1.0-aosp16-r4"
OUT_DIR="${REPO_ROOT}/dist"
NDK_VERSION="r27c"
ANDROID_API_LEVEL="35"
CCACHE_SIZE="50G"
JOBS="$(nproc 2>/dev/null || echo 16)"
SKIP_APT=0
SKIP_SYNC=0
SKIP_AGENTD=0
RUN_SMOKE_TEST=0
UPLOAD_RELEASE=""
FORCE=0

usage() {
    cat <<EOF
Usage: $0 [options]

Options:
  --aosp-root <dir>        Directory for AOSP checkout (default: ${AOSP_ROOT})
  --aosp-branch <branch>   AOSP manifest branch/tag (default: ${AOSP_BRANCH})
  --arch <arm64|x86_64|all> Target guest architecture (default: ${ARCH_TARGET})
  --version <ver>          Bundle version string (default: ${VERSION})
  --out <dir>              Output directory for .tar.zst bundles (default: ${OUT_DIR})
  --jobs, -j <n>           Parallel build jobs (default: ${JOBS})
  --ccache-size <size>     ccache max size (default: ${CCACHE_SIZE})
  --skip-apt               Skip apt package installation
  --skip-sync              Skip repo init & sync (reuse existing AOSP_ROOT)
  --skip-agentd            Skip Rust cross-compilation of slim-agentd
  --smoke-test             Run KVM crosvm smoke test after packaging
  --upload-release <tag>   Upload dist artifacts to GitHub Release <tag> via \`gh\`
  --force                  Continue even if RAM/disk preflight warnings trigger
  -h, --help               Show this help
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --aosp-root) AOSP_ROOT="$2"; shift 2 ;;
        --aosp-branch) AOSP_BRANCH="$2"; shift 2 ;;
        --arch) ARCH_TARGET="$2"; shift 2 ;;
        --version) VERSION="$2"; shift 2 ;;
        --out) OUT_DIR="$2"; shift 2 ;;
        --jobs|-j) JOBS="$2"; shift 2 ;;
        --ccache-size) CCACHE_SIZE="$2"; shift 2 ;;
        --skip-apt) SKIP_APT=1; shift ;;
        --skip-sync) SKIP_SYNC=1; shift ;;
        --skip-agentd) SKIP_AGENTD=1; shift ;;
        --smoke-test) RUN_SMOKE_TEST=1; shift ;;
        --upload-release) UPLOAD_RELEASE="$2"; shift 2 ;;
        --force) FORCE=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "ERROR: Unknown option '$1'" >&2; usage >&2; exit 2 ;;
    esac
done

case "$ARCH_TARGET" in
    arm64|x86_64|all) ;;
    *) echo "ERROR: --arch must be arm64, x86_64, or all (got '$ARCH_TARGET')" >&2; exit 2 ;;
esac

SUDO=""
if [ "$(id -u)" -ne 0 ]; then
    if command -v sudo >/dev/null 2>&1; then
        SUDO="sudo"
    else
        echo "ERROR: Run as root or install sudo to provision Ubuntu packages." >&2
        exit 1
    fi
fi

# ---------------------------------------------------------------------------
# 1. Host Preflight Checks
# ---------------------------------------------------------------------------
echo "=== [1/6] Host Preflight Checks ==="
OS_NAME="$(uname -s)"
HOST_ARCH="$(uname -m)"
if [ "$OS_NAME" != "Linux" ] || [ "$HOST_ARCH" != "x86_64" ]; then
    echo "ERROR: AOSP 16 must be built on Linux x86_64 (detected ${OS_NAME}/${HOST_ARCH})." >&2
    echo "Run on an Ubuntu 24.04 x86_64 Linux host/VM or use scripts/repack-slim-image.sh on macOS." >&2
    exit 1
fi

RAM_GB="$(awk '/MemTotal/ { printf "%d", $2 / 1024 / 1024 }' /proc/meminfo)"
CHECK_PARENT="$(dirname "$AOSP_ROOT")"
[ -d "$AOSP_ROOT" ] && CHECK_PARENT="$AOSP_ROOT"
mkdir -p "$CHECK_PARENT" 2>/dev/null || $SUDO mkdir -p "$CHECK_PARENT"
FREE_GB="$(df -BG "$CHECK_PARENT" | awk 'NR==2 { gsub(/G/,"",$4); print $4 }')"

echo "  Host:      ${OS_NAME}/${HOST_ARCH}, ${JOBS} CPUs, ${RAM_GB} GiB RAM, ${FREE_GB} GiB free at ${CHECK_PARENT}"
echo "  Target:    arch=${ARCH_TARGET}, branch=${AOSP_BRANCH}, version=${VERSION}"
echo "  AOSP Root: ${AOSP_ROOT}"

if [ "$RAM_GB" -lt 48 ] || [ "$FREE_GB" -lt 350 ]; then
    echo "WARN: Recommended minimum for AOSP 16 is >= 64 GiB RAM and >= 450 GiB free NVMe." >&2
    if [ "$FORCE" -ne 1 ]; then
        echo "Re-run with --force to proceed anyway." >&2
        exit 1
    fi
fi

ulimit -n 65536 2>/dev/null || true

# Ubuntu 24.04 restricts unprivileged user namespaces via AppArmor by default,
# which blocks nested `nsjail` invocations inside AOSP 16 (e.g. trusty_security_vm).
if [ -f /proc/sys/kernel/apparmor_restrict_unprivileged_userns ]; then
    $SUDO sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 >/dev/null 2>&1 || true
fi

# ---------------------------------------------------------------------------
# 2. Install Ubuntu 24.04 AOSP Build Dependencies + repo + ccache
# ---------------------------------------------------------------------------
if [ "$SKIP_APT" -eq 0 ]; then
    echo "=== [2/6] Installing Ubuntu 24.04 AOSP build dependencies ==="
    $SUDO env DEBIAN_FRONTEND=noninteractive apt-get update -qq
    $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
        bc bison build-essential ca-certificates cpio curl e2fsprogs flex fontconfig \
        g++-multilib gcc-multilib gdisk git git-lfs gnupg jq lib32ncurses-dev lib32z1-dev \
        libgl1-mesa-dev libncurses-dev libssl-dev libxml2-utils lz4 python3 \
        python-is-python3 rsync unzip xsltproc zip zlib1g-dev zstd
else
    echo "=== [2/6] Skipping apt install (--skip-apt) ==="
fi

if ! command -v repo >/dev/null 2>&1; then
    echo "Installing Google 'repo' launcher -> /usr/local/bin/repo"
    $SUDO curl -fsSL https://storage.googleapis.com/git-repo-downloads/repo -o /usr/local/bin/repo
    $SUDO chmod 0755 /usr/local/bin/repo
fi

# Ensure git has an identity configured so `repo init` does not prompt interactively
if [ -z "$(git config --global user.name || true)" ]; then
    git config --global user.name "SlimEmu Builder"
fi
if [ -z "$(git config --global user.email || true)" ]; then
    git config --global user.email "builder@example.com"
fi
git config --global color.ui false

# Do not force USE_CCACHE=1 by default: AOSP 16's nsjail mounts `/` read-only and
# Ninja's `out/` directory already caches incremental rebuilds without nsjail conflicts.

# ---------------------------------------------------------------------------
# 3. Cross-Compile Rust `slim-agentd` for Guest Android Target(s)
# ---------------------------------------------------------------------------
if [ "$SKIP_AGENTD" -eq 0 ]; then
    echo "=== [3/6] Cross-compiling Rust slim-agentd ==="
    if ! command -v cargo >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    fi
    # shellcheck disable=SC1091
    [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"

    NDK_BASE="${HOME}/.local/share/android-ndk"
    NDK_DIR="${NDK_BASE}/android-ndk-${NDK_VERSION}"
    if [ ! -d "$NDK_DIR" ]; then
        echo "Downloading Android NDK ${NDK_VERSION} (Linux x86_64)..."
        mkdir -p "$NDK_BASE"
        NDK_ZIP="${NDK_BASE}/android-ndk-${NDK_VERSION}-linux.zip"
        curl -fL "https://dl.google.com/android/repository/android-ndk-${NDK_VERSION}-linux.zip" -o "$NDK_ZIP"
        unzip -q "$NDK_ZIP" -d "$NDK_BASE"
        rm -f "$NDK_ZIP"
    fi
    TOOLCHAIN_BIN="${NDK_DIR}/toolchains/llvm/prebuilt/linux-x86_64/bin"

    build_agentd_arch() {
        local arch="$1"
        local rust_target=""
        local linker=""
        local env_key=""
        case "$arch" in
            arm64)
                rust_target="aarch64-linux-android"
                linker="${TOOLCHAIN_BIN}/aarch64-linux-android${ANDROID_API_LEVEL}-clang"
                env_key="CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER"
                ;;
            x86_64)
                rust_target="x86_64-linux-android"
                linker="${TOOLCHAIN_BIN}/x86_64-linux-android${ANDROID_API_LEVEL}-clang"
                env_key="CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER"
                ;;
        esac
        rustup target add "$rust_target"
        (
            cd "$REPO_ROOT"
            env "${env_key}=${linker}" cargo build --release --target "$rust_target" -p slim-agentd
        )
        local dst_dir="${REPO_ROOT}/aosp/device/slim/virtio/prebuilt/${arch}"
        mkdir -p "$dst_dir"
        cp "${REPO_ROOT}/target/${rust_target}/release/slim-agentd" "${dst_dir}/slim-agentd"
        chmod 0755 "${dst_dir}/slim-agentd"
        echo "  Staged slim-agentd (${arch}) -> ${dst_dir}/slim-agentd"
    }

    if [ "$ARCH_TARGET" = "all" ]; then
        build_agentd_arch arm64
        build_agentd_arch x86_64
    else
        build_agentd_arch "$ARCH_TARGET"
    fi
else
    echo "=== [3/6] Skipping slim-agentd cross-compile (--skip-agentd) ==="
fi

# ---------------------------------------------------------------------------
# 4. Initialize & Shallow-Sync AOSP 16 Source Tree
# ---------------------------------------------------------------------------
$SUDO mkdir -p "$AOSP_ROOT"
$SUDO chown -R "$(id -u):$(id -g)" "$AOSP_ROOT"

if [ "$SKIP_SYNC" -eq 0 ]; then
    echo "=== [4/6] Initializing & syncing AOSP (${AOSP_BRANCH}) into ${AOSP_ROOT} ==="
    (
        cd "$AOSP_ROOT"
        repo init \
            -u "$AOSP_MANIFEST_URL" \
            -b "$AOSP_BRANCH" \
            --depth=1 \
            --partial-clone \
            --clone-filter=blob:limit=10M

        # Limit sync concurrency to avoid Googlesource 429 rate-limiting on partial clones
        SYNC_JOBS="$JOBS"
        if [ "$SYNC_JOBS" -gt 12 ]; then
            SYNC_JOBS=12
        fi
        repo sync -c --no-tags --no-clone-bundle --optimized-fetch --prune -j"$SYNC_JOBS"
    )
else
    echo "=== [4/6] Skipping repo sync (--skip-sync) ==="
fi

# ---------------------------------------------------------------------------
# 5. Run SlimEmu AOSP Build Pipeline (Compile + Strip Audit + Package)
# ---------------------------------------------------------------------------
echo "=== [5/6] Running aosp/scripts/build.sh ==="
BUILD_ARGS=(
    --aosp-root "$AOSP_ROOT"
    --arch "$ARCH_TARGET"
    --version "$VERSION"
    --out "$OUT_DIR"
    --jobs "$JOBS"
)
if [ "$RUN_SMOKE_TEST" -eq 1 ]; then
    BUILD_ARGS+=(--smoke-test)
fi

"${SCRIPT_DIR}/build.sh" "${BUILD_ARGS[@]}"

# ---------------------------------------------------------------------------
# 6. Optional GitHub Release Upload & Teardown Reminder
# ---------------------------------------------------------------------------
echo "=== [6/6] Build Artifacts Ready ==="
ls -lh "$OUT_DIR"

if [ -n "$UPLOAD_RELEASE" ]; then
    if ! command -v gh >/dev/null 2>&1; then
        echo "ERROR: --upload-release requested but GitHub CLI 'gh' is not installed." >&2
        exit 1
    fi
    echo "Uploading artifacts in ${OUT_DIR} to GitHub Release ${UPLOAD_RELEASE}..."
    gh release view "$UPLOAD_RELEASE" >/dev/null 2>&1 || \
        gh release create "$UPLOAD_RELEASE" --title "SlimEmu Android 16 ${UPLOAD_RELEASE}" --notes "Automated AOSP 16 SlimEmu VirtIO bundles."
    gh release upload "$UPLOAD_RELEASE" "${OUT_DIR}"/*.tar.zst "${OUT_DIR}"/*.json --clobber
    echo "Uploaded release ${UPLOAD_RELEASE}!"
fi

cat <<EOF

===========================================================================
SlimEmu AOSP 16 build complete!
Artifacts: ${OUT_DIR}

Download to your local machine with:
  scp root@<build-host-ip>:${OUT_DIR}/*.tar.zst .

REMINDER: If using an hourly cloud VM, delete it once your artifacts are downloaded
          or uploaded to GitHub Releases so billing stops!
===========================================================================
EOF
