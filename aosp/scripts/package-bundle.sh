#!/usr/bin/env bash
# Slim Android Emulator — Deterministic VirtIO Bundle Packager (Section 8.1)
#
# Supports two modes automatically:
#   1. Full AOSP 16 build output (when `vendor_boot.img`, `init_boot.img`, `unpack_bootimg`,
#      and `simg2img` are present): unpacks ramdisks, strips AVB flags from first-stage fstab,
#      appends `#BOOTCONFIG`, unsparses and wraps `super.img` / `userdata.img` / `metadata.img`
#      into sparse GPT disks, copies uncompressed GKI 6.12 kernel, and writes SHA-256 manifest.
#   2. Pre-assembled / mock product output (e.g. unit tests or pre-packaged images): copies
#      kernel, initramfs, super.img, userdata, and metadata directly and writes SHA-256 manifest.
#
# Usage:
#   ./aosp/scripts/package-bundle.sh [--aosp-root <dir>] --product-out <dir> --arch <arm64|x86_64> \
#       --version <ver> --out-dir <dir> [--bundle-name <name>] [--no-archive]
set -euo pipefail

AOSP_ROOT=""
PRODUCT_OUT=""
ARCH=""
VERSION="0.1.0-aosp16-r4"
API_LEVEL=36
OUT_DIR=""
BUNDLE_NAME=""
CREATE_ARCHIVE=1

while [ $# -gt 0 ]; do
    case "$1" in
        --aosp-root) AOSP_ROOT="$2"; shift 2 ;;
        --product-out) PRODUCT_OUT="$2"; shift 2 ;;
        --arch) ARCH="$2"; shift 2 ;;
        --version) VERSION="$2"; shift 2 ;;
        --api-level) API_LEVEL="$2"; shift 2 ;;
        --out-dir) OUT_DIR="$2"; shift 2 ;;
        --bundle-name) BUNDLE_NAME="$2"; shift 2 ;;
        --no-archive) CREATE_ARCHIVE=0; shift ;;
        *) echo "Unknown flag: $1" >&2; exit 2 ;;
    esac
done

if [ -z "$PRODUCT_OUT" ] || [ -z "$ARCH" ] || [ -z "$OUT_DIR" ]; then
    echo "Usage: $0 [--aosp-root <dir>] --product-out <dir> --arch <arm64|x86_64> --version <ver> --out-dir <dir>" >&2
    exit 2
fi

if [ -z "$AOSP_ROOT" ] && [ -d "$PRODUCT_OUT/../../../.." ]; then
    AOSP_ROOT="$(cd "$PRODUCT_OUT/../../../.." && pwd)"
fi

case "$ARCH" in
    arm64) KERNEL_NAME="Image" ;;
    x86_64) KERNEL_NAME="bzImage" ;;
    *) echo "ERROR: unsupported arch '$ARCH'" >&2; exit 2 ;;
esac

if [ -z "$BUNDLE_NAME" ]; then
    BUNDLE_NAME="slim-android-${API_LEVEL}-${ARCH}-v${VERSION}"
fi

STAGE_DIR="${OUT_DIR}/${BUNDLE_NAME}"
WORK_DIR="${OUT_DIR}/.pkg_work_${BUNDLE_NAME}"

rm -rf "$STAGE_DIR" "$WORK_DIR"
mkdir -p "$STAGE_DIR" "$WORK_DIR"
trap 'rm -rf "$WORK_DIR"' EXIT

python3 - "$AOSP_ROOT" "$PRODUCT_OUT" "$STAGE_DIR" "$WORK_DIR" "$ARCH" "$KERNEL_NAME" "$VERSION" "$API_LEVEL" <<'PYEOF'
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
from pathlib import Path

aosp_root = Path(sys.argv[1]) if sys.argv[1] else Path("/")
prod = Path(sys.argv[2])
out_dir = Path(sys.argv[3])
work = Path(sys.argv[4])
arch = sys.argv[5]
kernel_name = sys.argv[6]
version = sys.argv[7]
api_level = int(sys.argv[8])

host_bin = aosp_root / "out/host/linux-x86/bin"
unpack_bootimg = host_bin / "unpack_bootimg"
simg2img = host_bin / "simg2img"
lz4_bin = str(host_bin / "lz4") if (host_bin / "lz4").exists() else shutil.which("lz4")

def run(cmd):
    print("+", " ".join(map(str, cmd)), flush=True)
    subprocess.run(cmd, check=True)

def pad4(b: bytes) -> bytes:
    rem = len(b) % 4
    return b if rem == 0 else b + b"\x00" * (4 - rem)

def sparse_copy_into(src_path: Path, dst_fd: int, dst_offset: int):
    chunk_sz = 1024 * 1024
    zeros = b"\x00" * chunk_sz
    off = 0
    with open(src_path, "rb") as sf:
        while True:
            buf = sf.read(chunk_sz)
            if not buf:
                break
            if len(buf) == chunk_sz and buf == zeros:
                off += len(buf)
                continue
            if any(buf):
                os.pwrite(dst_fd, buf, dst_offset + off)
            off += len(buf)

def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            chunk = f.read(4 * 1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()

full_aosp_mode = (
    (prod / "vendor_boot.img").is_file()
    and (prod / "init_boot.img").is_file()
    and unpack_bootimg.is_file()
    and simg2img.is_file()
)

# 1. Locate uncompressed kernel
kernel_candidates = [
    aosp_root / f"kernel/prebuilts/6.12/{arch}/kernel-6.12",
    aosp_root / f"kernel/prebuilts/6.6/{arch}/kernel-6.6",
    prod / "kernel" / kernel_name,
    prod / kernel_name,
    prod / "kernel",
]
kernel_src = next((p for p in kernel_candidates if p.is_file()), None)
if kernel_src is None:
    raise SystemExit(f"ERROR: kernel ({kernel_name}) not found in {prod}")
shutil.copy2(kernel_src, out_dir / kernel_name)

initramfs_name = None
metadata_name = None
userdata_name = "userdata.img"

if full_aosp_mode:
    # 2. Unpack vendor_boot + init_boot ramdisks, strip AVB from first-stage fstab, append #BOOTCONFIG
    vb_dir = work / "vb"
    ib_dir = work / "ib"
    run([unpack_bootimg, "--boot_img", prod / "vendor_boot.img", "--out", vb_dir])
    run([unpack_bootimg, "--boot_img", prod / "init_boot.img", "--out", ib_dir])

    vr_dir = work / "vr_extracted"
    vr_dir.mkdir(parents=True)
    run([lz4_bin, "-d", "-f", str(vb_dir / "vendor_ramdisk00"), str(work / "vr.cpio")])
    with open(work / "vr.cpio", "rb") as cpio_in:
        subprocess.run(["cpio", "-idmu", "--no-absolute-filenames"], stdin=cpio_in, cwd=vr_dir, check=True)

    for fstab in sorted(vr_dir.rglob("fstab*")):
        if not fstab.is_file():
            continue
        orig = fstab.read_text()
        # Order matters: strip avb_keys first, then avb=<val>, then bare avb.
        fixed = re.sub(r",avb_keys=[^,\s]+", "", orig)
        fixed = re.sub(r",avb=[^,\s]+", "", fixed)
        fixed = re.sub(r",avb(?=[,\s]|$)", "", fixed)
        if fixed != orig:
            fstab.write_text(fixed)

    find_proc = subprocess.run(["find", ".", "-mindepth", "1"], cwd=vr_dir, capture_output=True, check=True)
    cpio_proc = subprocess.run(["cpio", "-H", "newc", "-o", "--quiet"], cwd=vr_dir, input=find_proc.stdout, capture_output=True, check=True)
    (work / "vr_new.cpio").write_bytes(cpio_proc.stdout)
    run([lz4_bin, "-l", "-12", "-f", str(work / "vr_new.cpio"), str(work / "vr_new.lz4")])

    bootconfig_lines = [
        "androidboot.force_normal_boot = 1",
        "androidboot.hardware = cutf_cvm",
        "androidboot.fstab_suffix = cf.f2fs.cts",
        "androidboot.slot_suffix = _a",
        "androidboot.boot_devices = pci0000:00" if arch == "x86_64" else "androidboot.boot_devices = 40000000.pci,10000.pci",
        "androidboot.verifiedbootstate = orange",
        "androidboot.vbmeta.device_state = unlocked",
        "androidboot.serialno = SLIMEMU0001",
        "androidboot.lcd_density = 320",
        "androidboot.console = hvc0",
        "androidboot.vsock_adb_port = 5555",
        "androidboot.hypervisor.vm.supported = 0",
        "androidboot.hypervisor.protected_vm.supported = 0",
        "androidboot.vendor.apex.com.android.hardware.gatekeeper = com.android.hardware.gatekeeper.nonsecure.apex",
        "androidboot.vendor.apex.com.android.hardware.keymint = com.android.hardware.keymint.rust_nonsecure.apex",
        "androidboot.vendor.apex.com.android.hardware.graphics.composer = com.android.hardware.graphics.composer.drm_hwcomposer.apex",
        "androidboot.hardware.egl = angle",
        "androidboot.hardware.vulkan = pastel",
        "androidboot.hardware.hwcomposer = drm_minigbm",
        "androidboot.hardware.gralloc = minigbm",
        "kernel.vmw_vsock_virtio_transport_common.virtio_transport_max_vsock_pkt_buf_size = 16384",
        "androidboot.selinux = permissive",
    ]
    bc_padded = pad4(("\n".join(bootconfig_lines) + "\n\x00").encode("utf-8"))
    bc_csum = sum(bc_padded) & 0xFFFFFFFF

    vr_new = (work / "vr_new.lz4").read_bytes()
    ir_bytes = (ib_dir / "ramdisk").read_bytes()
    initramfs = pad4(vr_new) + pad4(ir_bytes) + bc_padded + struct.pack("<II", len(bc_padded), bc_csum) + b"#BOOTCONFIG\n"
    (out_dir / "initramfs.img").write_bytes(initramfs)
    initramfs_name = "initramfs.img"

    # 3. Unsparse super.img & userdata.img and wrap into sparse GPT disks
    super_raw = work / "super_raw.img"
    userdata_raw = work / "userdata_raw.img"
    run([simg2img, prod / "super.img", super_raw])
    run([simg2img, prod / "userdata.img", userdata_raw])

    super_mib = (super_raw.stat().st_size + 1048575) // 1048576
    super_parts = [
        ("super", super_raw, super_mib),
        ("boot_a", prod / "boot.img", 64),
        ("init_boot_a", prod / "init_boot.img", 8),
        ("vendor_boot_a", prod / "vendor_boot.img", 64),
        ("vbmeta_a", prod / "vbmeta.img", 1),
        ("vbmeta_system_a", prod / "vbmeta_system.img", 1),
        ("vbmeta_system_dlkm_a", prod / "vbmeta_system_dlkm.img", 1),
        ("vbmeta_vendor_dlkm_a", prod / "vbmeta_vendor_dlkm.img", 1),
    ]
    total_mib = 1 + sum(sz for _, _, sz in super_parts) + 1
    super_gpt = out_dir / "super.img"
    with open(super_gpt, "wb") as f:
        f.truncate(total_mib * 1024 * 1024)

    sgdisk_cmd = ["sgdisk", "-Z"]
    cur_mib = 1
    offsets = []
    for idx, (name, src, sz_mib) in enumerate(super_parts, start=1):
        start_lba = cur_mib * 2048
        end_lba = (cur_mib + sz_mib) * 2048 - 1
        sgdisk_cmd += ["-n", f"{idx}:{start_lba}:{end_lba}", "-c", f"{idx}:{name}"]
        offsets.append((src, start_lba * 512))
        cur_mib += sz_mib
    sgdisk_cmd.append(str(super_gpt))
    run(sgdisk_cmd)

    fd = os.open(super_gpt, os.O_RDWR)
    try:
        for src, off in offsets:
            sparse_copy_into(src, fd, off)
    finally:
        os.close(fd)

    ud_mib = (userdata_raw.stat().st_size + 1048575) // 1048576
    ud_gpt = out_dir / userdata_name
    with open(ud_gpt, "wb") as f:
        f.truncate((1 + ud_mib + 1) * 1024 * 1024)
    run(["sgdisk", "-Z", "-n", f"1:2048:{(1 + ud_mib)*2048 - 1}", "-c", "1:userdata", str(ud_gpt)])
    fd = os.open(ud_gpt, os.O_RDWR)
    try:
        sparse_copy_into(userdata_raw, fd, 2048 * 512)
    finally:
        os.close(fd)

    meta_part = work / "meta_ext4.img"
    with open(meta_part, "wb") as f:
        f.truncate(32 * 1024 * 1024)
    run(["mkfs.ext4", "-q", "-F", "-L", "metadata", str(meta_part)])
    metadata_name = "metadata.img"
    meta_gpt = out_dir / metadata_name
    with open(meta_gpt, "wb") as f:
        f.truncate((1 + 32 + 1 + 1) * 1024 * 1024)
    run([
        "sgdisk", "-Z",
        "-n", f"1:2048:{(1 + 32)*2048 - 1}", "-c", "1:metadata",
        "-n", f"2:{(1 + 32)*2048}:{(1 + 33)*2048 - 1}", "-c", "2:misc",
        str(meta_gpt),
    ])
    fd = os.open(meta_gpt, os.O_RDWR)
    try:
        sparse_copy_into(meta_part, fd, 2048 * 512)
    finally:
        os.close(fd)

    cmdline = [
        "printk.devkmsg=on",
        "binder.impl=rust",
        "firmware_class.path=/first_stage_ramdisk/system/etc/firmware/",
        "loop.max_part=7",
        "init=/init",
        "bootconfig",
        "androidboot.hardware=cutf_cvm",
        "androidboot.selinux=permissive",
    ]
else:
    # Pre-assembled / mock product output mode
    for cand in [prod / "initramfs.img", prod / "ramdisk.img"]:
        if cand.is_file():
            shutil.copy2(cand, out_dir / "initramfs.img")
            initramfs_name = "initramfs.img"
            break

    if not (prod / "super.img").is_file():
        raise SystemExit(f"ERROR: super.img not found in {prod}")
    shutil.copy2(prod / "super.img", out_dir / "super.img")

    ud_src = next((p for p in [prod / "userdata-blank.img", prod / "userdata.img"] if p.is_file()), None)
    if ud_src is None:
        raise SystemExit(f"ERROR: userdata.img not found in {prod}")
    userdata_name = "userdata-blank.img"
    shutil.copy2(ud_src, out_dir / userdata_name)

    meta_src = next((p for p in [prod / "metadata-blank.img", prod / "metadata.img"] if p.is_file()), None)
    if meta_src is not None:
        metadata_name = "metadata-blank.img"
        shutil.copy2(meta_src, out_dir / metadata_name)

    cmdline = ["androidboot.hardware=slim_virtio"]

# 4. Compute SHA-256 digests and write manifest.json
files_to_hash = [kernel_name, "super.img", userdata_name]
if initramfs_name:
    files_to_hash.append(initramfs_name)
if metadata_name:
    files_to_hash.append(metadata_name)
sha_map = {fname: sha256_file(out_dir / fname) for fname in sorted(files_to_hash)}

manifest = {
    "version": version,
    "api_level": api_level,
    "arch": arch,
    "kernel": kernel_name,
    "initramfs": initramfs_name,
    "super_img": "super.img",
    "userdata_blank": userdata_name,
    "metadata_blank": metadata_name,
    "default_ram_mb": 1024,
    "default_display": {
        "width": 720,
        "height": 1280,
        "dpi": 320,
    },
    "sha256": sha_map,
    "kernel_cmdline": cmdline,
}
(out_dir / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
PYEOF

echo "Staged bundle directory: $STAGE_DIR"

if [ "$CREATE_ARCHIVE" -eq 1 ]; then
    ARCHIVE_PATH="${OUT_DIR}/${BUNDLE_NAME}.tar.zst"
    if command -v zstd >/dev/null 2>&1; then
        TAR_FLAGS=""
        if tar --help 2>&1 | grep -q -- "--sparse"; then
            TAR_FLAGS="--sparse"
        fi
        # shellcheck disable=SC2086
        tar $TAR_FLAGS -C "$OUT_DIR" -cf - "$BUNDLE_NAME" | zstd -T0 -9 -f -o "$ARCHIVE_PATH"
        cp "$STAGE_DIR/manifest.json" "${OUT_DIR}/${BUNDLE_NAME}.manifest.json"
        echo "Created deterministic bundle archive: $ARCHIVE_PATH ($(wc -c < "$ARCHIVE_PATH" | tr -d ' ') bytes)"
    else
        echo "WARNING: zstd not found; skipping .tar.zst compression (staged dir ready at $STAGE_DIR)" >&2
    fi
fi
