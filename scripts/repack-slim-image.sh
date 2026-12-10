#!/usr/bin/env bash
# Slim Android Emulator — Local OrbStack / Docker Image Repacker
#
# Slims a prebuilt Cuttlefish ARM64 bundle locally on macOS (via OrbStack/Docker) or Linux
# without needing a full AOSP Linux build server:
#   - Strips consumer bloat APKs from product & system_ext
#   - Disables Cuttlefish host-coupled HAL loops & eth0 renaming (enables VZNAT DHCP automatically)
#   - Injects `slim-agentd` (vsock :7000 / :7001) + compiled `SlimUiBridge.jar` (@slim_ui_bridge)
#   - Patches initramfs fstab to mount repacked EROFS partitions cleanly
#
# Usage:
#   ./scripts/repack-slim-image.sh \
#     --in  ~/Library/Caches/slim-emu/test-images/cf-arm64-bundle \
#     --out ~/Library/Caches/slim-emu/images/android-37-slim-arm64
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

CACHE_BASE="${HOME}/Library/Caches/slim-emu"
if [ "$(uname -s)" != "Darwin" ]; then
    CACHE_BASE="${XDG_CACHE_HOME:-$HOME/.cache}/slim-emu"
fi

IN_DIR="${CACHE_BASE}/test-images/cf-arm64-bundle"
OUT_DIR="${CACHE_BASE}/images/android-37-slim-arm64"
AGENTD_BIN="${REPO_ROOT}/target/aarch64-linux-android/release/slim-agentd"
UIBRIDGE_JAR=""
DEFAULT_RAM_MB=1536
DOCKER_IMAGE="slimemu-repack-tools:ubuntu24"

while [ $# -gt 0 ]; do
    case "$1" in
        --in) IN_DIR="$2"; shift 2 ;;
        --out) OUT_DIR="$2"; shift 2 ;;
        --agentd) AGENTD_BIN="$2"; shift 2 ;;
        --uibridge-jar) UIBRIDGE_JAR="$2"; shift 2 ;;
        --ram) DEFAULT_RAM_MB="$2"; shift 2 ;;
        -h|--help)
            sed -n '2,18p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

if [ ! -f "$IN_DIR/super.img" ] || [ ! -f "$IN_DIR/initramfs.img" ] || [ ! -f "$IN_DIR/Image" ]; then
    echo "ERROR: Input bundle '$IN_DIR' must contain super.img, initramfs.img, and Image." >&2
    exit 1
fi

if [ ! -f "$AGENTD_BIN" ]; then
    echo "ERROR: Guest slim-agentd binary not found at '$AGENTD_BIN'." >&2
    echo "Build it with: cargo build --release --target aarch64-linux-android -p slim-agentd" >&2
    exit 1
fi

if ! command -v docker >/dev/null 2>&1; then
    echo "ERROR: docker CLI not found. Install/start OrbStack or Docker first." >&2
    exit 1
fi

# ---------------------------------------------------------------------------
# 1. Compile SlimUiBridge.jar locally if not explicitly provided
# ---------------------------------------------------------------------------
TMP_WORK="$(mktemp -d "${TMPDIR:-/tmp}/slim-repack.XXXXXX")"
cleanup() {
    rm -rf "$TMP_WORK"
}
trap cleanup EXIT

if [ -z "$UIBRIDGE_JAR" ]; then
    ANDROID_SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}"
    JAVA_BIN_DIR=""
    if [ -n "${JAVA_HOME:-}" ] && [ -x "${JAVA_HOME}/bin/javac" ]; then
        JAVA_BIN_DIR="${JAVA_HOME}/bin"
    elif [ -x "/opt/homebrew/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home/bin/javac" ]; then
        JAVA_HOME="/opt/homebrew/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home"
        JAVA_BIN_DIR="${JAVA_HOME}/bin"
    elif [ -x "/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home/bin/javac" ]; then
        JAVA_HOME="/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home"
        JAVA_BIN_DIR="${JAVA_HOME}/bin"
    elif command -v javac >/dev/null 2>&1; then
        JAVA_BIN_DIR="$(dirname "$(command -v javac)")"
    fi

    ANDROID_JAR=""
    for api in android-36 android-37.0 android-35 android-34; do
        if [ -f "$ANDROID_SDK/platforms/$api/android.jar" ]; then
            ANDROID_JAR="$ANDROID_SDK/platforms/$api/android.jar"
            break
        fi
    done

    D8_BIN=""
    for bt in 36.0.0 37.0.0 35.0.0 34.0.0; do
        if [ -x "$ANDROID_SDK/build-tools/$bt/d8" ]; then
            D8_BIN="$ANDROID_SDK/build-tools/$bt/d8"
            break
        fi
    done

    if [ -n "$JAVA_BIN_DIR" ] && [ -n "$ANDROID_JAR" ] && [ -n "$D8_BIN" ]; then
        echo "=== Compiling SlimUiBridge.jar (javac + d8) ==="
        mkdir -p "$TMP_WORK/uibridge/stubs/android/app" "$TMP_WORK/uibridge/stubs-cls" "$TMP_WORK/uibridge/cls"
        cat > "$TMP_WORK/uibridge/stubs/android/app/IUiAutomationConnection.java" <<'EOF'
package android.app;
public interface IUiAutomationConnection {}
EOF
        cat > "$TMP_WORK/uibridge/stubs/android/app/UiAutomationConnection.java" <<'EOF'
package android.app;
public class UiAutomationConnection implements IUiAutomationConnection {
    public UiAutomationConnection() {}
}
EOF
        cat > "$TMP_WORK/uibridge/stubs/android/app/UiAutomation.java" <<'EOF'
package android.app;
import android.graphics.Bitmap;
import android.os.Looper;
import android.view.InputEvent;
import android.view.accessibility.AccessibilityNodeInfo;
public final class UiAutomation {
    public static final int FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES = 0x00000001;
    public UiAutomation(Looper looper, IUiAutomationConnection connection) {}
    public void connect(int flags) {}
    public AccessibilityNodeInfo getRootInActiveWindow() { return null; }
    public Bitmap takeScreenshot() { return null; }
    public boolean injectInputEvent(InputEvent event, boolean sync) { return false; }
}
EOF
        "$JAVA_BIN_DIR/javac" --release 17 -cp "$ANDROID_JAR" \
            -d "$TMP_WORK/uibridge/stubs-cls" \
            "$TMP_WORK/uibridge/stubs/android/app/"*.java
        "$JAVA_BIN_DIR/javac" --release 17 -cp "$TMP_WORK/uibridge/stubs-cls:$ANDROID_JAR" \
            -d "$TMP_WORK/uibridge/cls" \
            "$REPO_ROOT/aosp/packages/SlimUiBridge/src/dev/slimemu/uibridge/SlimUiBridgeMain.java"
        JAVA_HOME="${JAVA_HOME:-}" "$D8_BIN" --min-api 34 --lib "$ANDROID_JAR" \
            --output "$TMP_WORK/SlimUiBridge.jar" \
            "$TMP_WORK/uibridge/cls/dev/slimemu/uibridge/"*.class
        UIBRIDGE_JAR="$TMP_WORK/SlimUiBridge.jar"
        echo "Built SlimUiBridge.jar ($(wc -c < "$UIBRIDGE_JAR" | tr -d ' ') bytes)"
    else
        echo "WARN: Android SDK d8 or javac not found; continuing without SlimUiBridge.jar." >&2
    fi
fi

# ---------------------------------------------------------------------------
# 2. Build/reuse cached OrbStack Docker image with erofs-utils + lz4 + cpio
# ---------------------------------------------------------------------------
if ! docker image inspect "$DOCKER_IMAGE" >/dev/null 2>&1; then
    echo "=== Building cached Docker tool image ($DOCKER_IMAGE) ==="
    cat > "$TMP_WORK/Dockerfile" <<'EOF'
FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update -qq && \
    apt-get install -y -qq --no-install-recommends \
      erofs-utils cpio lz4 gzip python3 attr coreutils && \
    rm -rf /var/lib/apt/lists/*
EOF
    docker build -q -t "$DOCKER_IMAGE" "$TMP_WORK" >/dev/null
fi

# ---------------------------------------------------------------------------
# 3. Stage payload files to inject into the guest image
# ---------------------------------------------------------------------------
mkdir -p "$TMP_WORK/payload" "$OUT_DIR"
cp "$AGENTD_BIN" "$TMP_WORK/payload/slim-agentd"
chmod 0755 "$TMP_WORK/payload/slim-agentd"

if [ -n "$UIBRIDGE_JAR" ] && [ -f "$UIBRIDGE_JAR" ]; then
    cp "$UIBRIDGE_JAR" "$TMP_WORK/payload/SlimUiBridge.jar"
    chmod 0644 "$TMP_WORK/payload/SlimUiBridge.jar"
fi

cat > "$TMP_WORK/payload/slim-ui-bridge" <<'EOF'
#!/system/bin/sh
# Wait until Android WindowManager / Accessibility are registered before connecting UiAutomation.
i=0
while [ "$i" -lt 60 ]; do
    if [ "$(getprop sys.boot_completed)" = "1" ]; then
        break
    fi
    sleep 1
    i=$((i + 1))
done
export CLASSPATH=/system_ext/framework/SlimUiBridge.jar
exec /system/bin/app_process /system/bin dev.slimemu.uibridge.SlimUiBridgeMain "$@"
EOF
chmod 0755 "$TMP_WORK/payload/slim-ui-bridge"

cat > "$TMP_WORK/payload/slim-boot-setup.sh" <<'EOF'
#!/system/bin/sh
# SlimEmu Cuttlefish-repack boot helper:
# 1. Provide loopback /dev/block/by-name/frp so PersistentDataBlockService boots cleanly.
# 2. Launch Cuttlefish lights & oemlock HALs in root/ptmx mode so SystemServer never stalls.
# 3. Ensure eth0 is up for VZNAT / slirp networking.

if [ ! -e /dev/block/by-name/frp ]; then
    mkdir -p /data/local/tmp
    if [ ! -f /data/local/tmp/frp.img ]; then
        dd if=/dev/zero of=/data/local/tmp/frp.img bs=1024 count=512 2>/dev/null || true
    fi
    chmod 666 /data/local/tmp/frp.img 2>/dev/null || true
    LOOP_DEV="$(losetup -f -s /data/local/tmp/frp.img 2>/dev/null || true)"
    if [ -n "$LOOP_DEV" ]; then
        chmod 666 "$LOOP_DEV" 2>/dev/null || true
        ln -sf "$LOOP_DEV" /dev/block/by-name/frp 2>/dev/null || true
    fi
fi

if [ -x /apex/com.google.cf.light/bin/hw/android.hardware.light-service.cuttlefish ]; then
    /apex/com.google.cf.light/bin/hw/android.hardware.light-service.cuttlefish </dev/null >/dev/null 2>&1 &
fi

if [ -x /apex/com.google.cf.oemlock/bin/hw/android.hardware.oemlock-service.remote ]; then
    /apex/com.google.cf.oemlock/bin/hw/android.hardware.oemlock-service.remote /dev/ptmx </dev/null >/dev/null 2>&1 &
fi

if ip link show buried_eth0 >/dev/null 2>&1; then
    ip link set buried_eth0 name eth0 2>/dev/null || true
fi
ip link set eth0 up 2>/dev/null || true

# Wait for boot_completed and apply headless/fast-test UI defaults.
i=0
while [ "$i" -lt 90 ]; do
    if [ "$(getprop sys.boot_completed)" = "1" ]; then
        locksettings set-disabled true 2>/dev/null || true
        wm dismiss-keyguard 2>/dev/null || true
        settings put global window_animation_scale 0 2>/dev/null || true
        settings put global transition_animation_scale 0 2>/dev/null || true
        settings put global animator_duration_scale 0 2>/dev/null || true
        settings put system screen_off_timeout 1800000 2>/dev/null || true
        svc power stayon true 2>/dev/null || true
        break
    fi
    sleep 1
    i=$((i + 1))
done
EOF
chmod 0755 "$TMP_WORK/payload/slim-boot-setup.sh"

cat > "$TMP_WORK/payload/init.slim.rc" <<'EOF'
# SlimEmu Repacked Image Services (auto-started on boot)

on post-fs-data
    start slim_boot_setup
    start slim_agentd

on property:sys.boot_completed=1
    start slim_ui_bridge

service slim_boot_setup /vendor/bin/slim-boot-setup.sh
    class main
    user root
    group root
    seclabel u:r:su:s0
    oneshot

service slim_agentd /vendor/bin/slim-agentd
    class main
    user root
    group root inet system
    seclabel u:r:su:s0

service slim_ui_bridge /system_ext/bin/slim-ui-bridge
    class late_start
    user root
    group root system graphics input
    seclabel u:r:su:s0
    disabled
EOF
chmod 0644 "$TMP_WORK/payload/init.slim.rc"

# Copy static untouched bundle files (APFS clonefile on macOS for speed)
echo "=== Preparing output bundle directory: $OUT_DIR ==="
if [ "$(uname -s)" = "Darwin" ]; then
    cp -c "$IN_DIR/Image" "$OUT_DIR/Image"
    cp -c "$IN_DIR/userdata.img" "$OUT_DIR/userdata.img"
    cp -c "$IN_DIR/metadata.img" "$OUT_DIR/metadata.img"
    cp -c "$IN_DIR/super.img" "$OUT_DIR/super.img"
else
    cp --reflink=auto "$IN_DIR/Image" "$OUT_DIR/Image"
    cp --reflink=auto "$IN_DIR/userdata.img" "$OUT_DIR/userdata.img"
    cp --reflink=auto "$IN_DIR/metadata.img" "$OUT_DIR/metadata.img"
    cp --reflink=auto "$IN_DIR/super.img" "$OUT_DIR/super.img"
fi

# ---------------------------------------------------------------------------
# 4. Run Linux EROFS + initramfs repacker inside OrbStack / Docker
# ---------------------------------------------------------------------------
cat > "$TMP_WORK/repack_inside_linux.py" <<'PYEOF'
#!/usr/bin/env python3
import os
import re
import shutil
import struct
import subprocess
import sys
from pathlib import Path

IN_DIR = Path("/in")
OUT_DIR = Path("/out")
PAYLOAD = Path("/payload")
WORK = Path("/tmp/repack_work")
WORK.mkdir(parents=True, exist_ok=True)

STRIP_PRODUCT_APPS = [
    "app/Browser2",
    "app/Calendar",
    "app/Camera2",
    "app/DeskClock",
    "app/Gallery2",
    "app/Music",
    "app/PhotoTable",
    "app/QuickSearchBox",
    "app/messaging",
    "priv-app/Contacts",
    "priv-app/Dialer",
    "priv-app/ImsServiceEntitlement",
    "priv-app/SettingsIntelligence",
]

STRIP_SYSTEM_EXT_APPS = [
    "priv-app/AvatarPicker",
    "priv-app/CFSatelliteService",
    "priv-app/CarrierConfig",
    "priv-app/EmergencyInfo",
    "priv-app/GbaService",
    "priv-app/SelfieSegService",
    "priv-app/ThemePicker",
    "priv-app/ThreadNetworkDemoApp",
    "priv-app/WallpaperCropper",
]

STRIP_VENDOR_APEXES = [
    "apex/com.android.hardware.nfc.apex",
    "apex/com.android.hardware.threadnetwork.apex",
    "apex/com.android.hardware.uwb.apex",
    "apex/com.google.cf.bt.apex",
    "apex/com.google.cf.ir.apex",
    "apex/com.google.cf.rild.apex",
    "apex/com.google.cf.wifi.apex",
    "apex/com.google.cf.wpa_supplicant.apex",
]

def run(cmd, check=True, **kwargs):
    r = subprocess.run(cmd, check=check, **kwargs)
    return r

def copy_selinux_xattr(src_ref: Path, dst: Path):
    r = subprocess.run(
        ["getfattr", "--only-values", "-n", "security.selinux", str(src_ref)],
        capture_output=True,
    )
    if r.returncode == 0 and r.stdout:
        label = r.stdout.rstrip(b"\x00\n").decode("utf-8", errors="ignore")
        if label:
            subprocess.run(["setfattr", "-n", "security.selinux", "-v", label, str(dst)], check=False)

def read_lp_partitions(super_path: Path):
    super_off = 2048 * 512
    parts = {}
    with open(super_path, "rb") as f:
        f.seek(super_off + 12288)
        hdr = f.read(256)
        descs = [struct.unpack("<III", hdr[80 + i * 12 : 80 + (i + 1) * 12]) for i in range(4)]
        tables_off = super_off + 12288 + 256
        f.seek(tables_off + descs[1][0])
        exts = [struct.unpack("<QIQI", f.read(descs[1][2])[:24]) for _ in range(descs[1][1])]
        for i in range(descs[0][1]):
            f.seek(tables_off + descs[0][0] + i * descs[0][2])
            p = f.read(descs[0][2])
            name = p[:36].split(b"\x00", 1)[0].decode()
            _, first_ext, num_ext, _ = struct.unpack("<IIII", p[36:52])
            if num_ext > 0:
                secs, _, start_sec, _ = exts[first_ext]
                parts[name] = (super_off + start_sec * 512, secs * 512)
    return parts

def extract_raw(super_path: Path, offset: int, size: int, dst: Path):
    with open(super_path, "rb") as src, open(dst, "wb") as out:
        src.seek(offset)
        rem = size
        while rem > 0:
            chunk = src.read(min(rem, 4 * 1024 * 1024))
            if not chunk:
                break
            out.write(chunk)
            rem -= len(chunk)

def write_into_extent(super_path: Path, offset: int, max_size: int, img_path: Path):
    new_size = img_path.stat().st_size
    if new_size > max_size:
        raise RuntimeError(f"{img_path.name} ({new_size} bytes) exceeds extent ({max_size} bytes)")
    with open(super_path, "r+b") as dst, open(img_path, "rb") as src:
        dst.seek(offset)
        rem = new_size
        while rem > 0:
            chunk = src.read(min(rem, 4 * 1024 * 1024))
            dst.write(chunk)
            rem -= len(chunk)
        # Zero tail bytes so stale EROFS blocks are cleared
        tail = max_size - new_size
        if tail > 0:
            zero_buf = b"\x00" * (4 * 1024 * 1024)
            while tail > 0:
                n = min(tail, len(zero_buf))
                dst.write(zero_buf[:n])
                tail -= n

def repack_partition(name: str, offset: int, size: int, mutator):
    raw_img = WORK / f"{name}.orig.img"
    mnt_dir = WORK / f"mnt_{name}"
    tree_dir = WORK / f"tree_{name}"
    new_img = WORK / f"{name}.new.img"
    mnt_dir.mkdir(exist_ok=True)
    if tree_dir.exists():
        shutil.rmtree(tree_dir)

    extract_raw(IN_DIR / "super.img", offset, size, raw_img)
    run(["mount", "-t", "erofs", "-o", "ro,loop", str(raw_img), str(mnt_dir)])
    try:
        run(["cp", "-a", "--preserve=all", str(mnt_dir), str(tree_dir)])
    finally:
        run(["umount", str(mnt_dir)])

    mutator(tree_dir)

    run(["mkfs.erofs", "-zlz4hc", "-T0", str(new_img), str(tree_dir)], stdout=subprocess.DEVNULL)
    old_mb = size / (1024 * 1024)
    new_mb = new_img.stat().st_size / (1024 * 1024)
    print(f"  Repacked {name:14s}: {old_mb:6.1f} MiB -> {new_mb:6.1f} MiB (saved {old_mb - new_mb:5.1f} MiB)")
    write_into_extent(OUT_DIR / "super.img", offset, size, new_img)
    raw_img.unlink(missing_ok=True)
    new_img.unlink(missing_ok=True)
    shutil.rmtree(tree_dir, ignore_errors=True)

def strip_paths(root: Path, rel_paths):
    removed = 0
    for rel in rel_paths:
        p = root / rel
        if p.is_dir():
            shutil.rmtree(p)
            removed += 1
        elif p.exists():
            p.unlink()
            removed += 1
    return removed

def mutate_product(root: Path):
    n = strip_paths(root, STRIP_PRODUCT_APPS)
    # Remove ringtone / alarm / notification audio bloat
    for sub in ("media/audio/ringtones", "media/audio/alarms", "media/audio/notifications"):
        d = root / sub
        if d.is_dir():
            shutil.rmtree(d)
    print(f"    product_a: stripped {n} bloat app directories + audio bloat")

def mutate_system_ext(root: Path):
    n = strip_paths(root, STRIP_SYSTEM_EXT_APPS)
    # Install SlimUiBridge.jar + slim-ui-bridge launcher
    jar_src = PAYLOAD / "SlimUiBridge.jar"
    if jar_src.exists():
        fw_dir = root / "framework"
        fw_dir.mkdir(exist_ok=True)
        dst_jar = fw_dir / "SlimUiBridge.jar"
        shutil.copy2(jar_src, dst_jar)
        os.chmod(dst_jar, 0o644)
        ref_jars = [p for p in fw_dir.glob("*.jar") if p != dst_jar]
        if ref_jars:
            copy_selinux_xattr(ref_jars[0], dst_jar)

        bin_dir = root / "bin"
        bin_dir.mkdir(exist_ok=True)
        dst_bin = bin_dir / "slim-ui-bridge"
        shutil.copy2(PAYLOAD / "slim-ui-bridge", dst_bin)
        os.chmod(dst_bin, 0o755)
        ref_bins = [p for p in bin_dir.iterdir() if p.is_file() and p != dst_bin]
        if ref_bins:
            copy_selinux_xattr(ref_bins[0], dst_bin)
        print(f"    system_ext_a: stripped {n} bloat apps + installed SlimUiBridge.jar & slim-ui-bridge")
    else:
        print(f"    system_ext_a: stripped {n} bloat apps (SlimUiBridge.jar skipped)")

def mutate_vendor(root: Path):
    # 1. Strip unused radio/modem Cuttlefish APEXes that crash-loop without Cuttlefish host daemons
    n_apex = strip_paths(root, STRIP_VENDOR_APEXES)

    # 2. Empty sensors hals.conf so android.hardware.sensors-service.multihal registers cleanly
    hals_conf = root / "etc/sensors/hals.conf"
    if hals_conf.exists():
        hals_conf.write_text("")

    # 3. Disable seriallogging.rc
    ser_rc = root / "etc/init/seriallogging.rc"
    if ser_rc.exists():
        ser_rc.write_text("# disabled by SlimEmu repack\n")

    # 4. Append slim properties (preserve eth0, disable bootanimation)
    bprop = root / "build.prop"
    if bprop.exists():
        extra = (
            "\n# SlimEmu repacked properties\n"
            "ro.vendor.disable_rename_eth0=1\n"
            "ro.boot.nobootanim=1\n"
            "debug.sf.nobootanimation=1\n"
        )
        with open(bprop, "a") as f:
            f.write(extra)

    # 5. Install slim-agentd, slim-boot-setup.sh, and init.slim.rc
    bin_dir = root / "bin"
    init_dir = root / "etc/init"
    ref_bin = next((p for p in bin_dir.iterdir() if p.is_file()), None)
    ref_rc = next((p for p in init_dir.glob("*.rc")), None)

    for fname in ("slim-agentd", "slim-boot-setup.sh"):
        dst = bin_dir / fname
        shutil.copy2(PAYLOAD / fname, dst)
        os.chmod(dst, 0o755)
        if ref_bin:
            copy_selinux_xattr(ref_bin, dst)

    dst_rc = init_dir / "init.slim.rc"
    shutil.copy2(PAYLOAD / "init.slim.rc", dst_rc)
    os.chmod(dst_rc, 0o644)
    if ref_rc:
        copy_selinux_xattr(ref_rc, dst_rc)

    print(f"    vendor_a: stripped {n_apex} unused radio APEXes + injected slim-agentd, init.slim.rc, eth0 & HAL fixes")

def repack_initramfs():
    raw_data = (IN_DIR / "initramfs.img").read_bytes()
    lz4_legacy = b"\x02\x21\x4c\x18"
    bc_magic = b"#BOOTCONFIG\n"

    # Extract optional trailing Linux bootconfig block
    bc_text = None
    ramdisks_data = raw_data
    if raw_data.endswith(bc_magic):
        bc_size, _bc_csum = struct.unpack("<II", raw_data[-20:-12])
        bc_start = len(raw_data) - 20 - bc_size
        bc_text = raw_data[bc_start:-20].rstrip(b"\x00").decode("utf-8")
        ramdisks_data = raw_data[:bc_start]

    # Split concatenated LZ4 legacy ramdisks: part1 (vendor_boot with fstab) + rest (init_boot)
    second_idx = ramdisks_data.find(lz4_legacy, 4)
    if second_idx != -1:
        part1_lz4 = ramdisks_data[:second_idx]
        part2_rest = ramdisks_data[second_idx:]
    else:
        part1_lz4 = ramdisks_data
        part2_rest = b""

    part1_in = WORK / "part1.lz4"
    part1_in.write_bytes(part1_lz4)

    ram_dir = WORK / "initramfs_tree"
    if ram_dir.exists():
        shutil.rmtree(ram_dir)
    ram_dir.mkdir()
    raw_cpio = WORK / "initramfs.cpio"
    with open(raw_cpio, "wb") as out_f:
        run(["lz4", "-dc", str(part1_in)], stdout=out_f)
    with open(raw_cpio, "rb") as in_f:
        run(["cpio", "-idmu", "--quiet"], cwd=ram_dir, stdin=in_f)

    patched = 0
    for fstab in ram_dir.rglob("fstab*"):
        if not fstab.is_file():
            continue
        text = fstab.read_text()
        # Strip ,avb_keys=... and ,avb... options cleanly without corrupting adjacent flags
        new_text = re.sub(r",avb_keys=[^,\s]+", "", text)
        new_text = re.sub(r",avb(?:=[^,\s]+)?(?=[,\s]|$)", "", new_text)
        if new_text != text:
            fstab.write_text(new_text)
            patched += 1

    out_cpio = WORK / "initramfs.new.cpio"
    with open(out_cpio, "wb") as cpio_out:
        find_proc = subprocess.Popen(["find", "."], cwd=ram_dir, stdout=subprocess.PIPE)
        cpio_proc = subprocess.Popen(
            ["cpio", "-o", "-H", "newc", "--quiet"],
            cwd=ram_dir,
            stdin=find_proc.stdout,
            stdout=cpio_out,
        )
        find_proc.stdout.close()
        cpio_proc.wait()
        find_proc.wait()
        if cpio_proc.returncode != 0:
            raise RuntimeError("cpio repack failed")

    part1_out = WORK / "part1.new.lz4"
    run(["lz4", "-l", "-9", "-f", str(out_cpio), str(part1_out)], stderr=subprocess.DEVNULL)
    new_part1 = part1_out.read_bytes()
    # Pad concatenated initramfs archive to 4-byte alignment
    if len(new_part1) % 4 != 0:
        new_part1 += b"\x00" * (4 - (len(new_part1) % 4))

    assembled = new_part1 + part2_rest
    if bc_text is not None:
        if len(assembled) % 4 != 0:
            assembled += b"\x00" * (4 - (len(assembled) % 4))
        extra_lines = []
        if "androidboot.selinux" not in bc_text:
            extra_lines.append("androidboot.selinux = permissive")
        if "androidboot.veritymode" not in bc_text:
            extra_lines.append("androidboot.veritymode = disabled")
        if extra_lines:
            bc_text = bc_text.rstrip("\n") + "\n" + "\n".join(extra_lines) + "\n"
        bc_bytes = bc_text.encode("utf-8")
        if len(bc_bytes) % 4 != 0:
            bc_bytes += b"\x00" * (4 - (len(bc_bytes) % 4))
        bc_csum = sum(bc_bytes) & 0xFFFFFFFF
        assembled += bc_bytes + struct.pack("<II", len(bc_bytes), bc_csum) + bc_magic

    (OUT_DIR / "initramfs.img").write_bytes(assembled)
    print(f"  Repacked initramfs.img ({len(raw_data)} -> {len(assembled)} bytes, patched {patched} fstabs + bootconfig)")

def main():
    print("=== Inspecting super.img LP partitions ===")
    parts = read_lp_partitions(IN_DIR / "super.img")
    for name, mutator in (
        ("product_a", mutate_product),
        ("system_ext_a", mutate_system_ext),
        ("vendor_a", mutate_vendor),
    ):
        if name not in parts:
            raise RuntimeError(f"Partition {name} not found in super.img")
        off, sz = parts[name]
        repack_partition(name, off, sz, mutator)

    repack_initramfs()
    print("=== Linux repack step finished ===")

if __name__ == "__main__":
    main()
PYEOF
chmod 0755 "$TMP_WORK/repack_inside_linux.py"

echo "=== Running EROFS & initramfs repack inside OrbStack Docker ==="
docker run --rm --privileged \
    -v "$IN_DIR:/in:ro" \
    -v "$OUT_DIR:/out" \
    -v "$TMP_WORK/payload:/payload:ro" \
    -v "$TMP_WORK/repack_inside_linux.py:/repack.py:ro" \
    "$DOCKER_IMAGE" \
    python3 /repack.py

# ---------------------------------------------------------------------------
# 5. Write updated manifest.json (with selinux=permissive & tuned default RAM)
# ---------------------------------------------------------------------------
python3 - "$IN_DIR/manifest.json" "$OUT_DIR/manifest.json" "$DEFAULT_RAM_MB" <<'PYEOF'
import json, sys
src, dst, ram_mb = sys.argv[1], sys.argv[2], int(sys.argv[3])
m = json.load(open(src))
m["version"] = m.get("version", "cf") + "-slim"
m["default_ram_mb"] = ram_mb
cmdline = list(m.get("kernel_cmdline", []))
for flag in ("androidboot.selinux=permissive", "androidboot.veritymode=disabled"):
    if flag not in cmdline:
        cmdline.append(flag)
m["kernel_cmdline"] = cmdline
m["sha256"] = {}
with open(dst, "w") as f:
    json.dump(m, f, indent=2)
    f.write("\n")
PYEOF

echo "=== Repacked SlimEmu bundle ready ==="
du -sh "$IN_DIR" "$OUT_DIR"
ls -lh "$OUT_DIR"
