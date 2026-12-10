use std::fs;
use std::path::PathBuf;
use std::process::Command;

use slim_storage::ImageBundle;
use tempfile::tempdir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn aosp_device_tree_contains_required_phase2_artifacts() {
    let root = repo_root();
    let required = [
        "aosp/manifest/local_manifest.xml",
        "aosp/device/slim/virtio/AndroidProducts.mk",
        "aosp/device/slim/virtio/slim_virtio_arm64.mk",
        "aosp/device/slim/virtio/slim_virtio_x86_64.mk",
        "aosp/device/slim/virtio/slim_virtio_base.mk",
        "aosp/device/slim/virtio/BoardConfig.mk",
        "aosp/device/slim/virtio/product.prop",
        "aosp/device/slim/virtio/vendor.prop",
        "aosp/device/slim/virtio/init.slim.rc",
        "aosp/device/slim/virtio/fstab.slim_virtio",
        "aosp/device/slim/virtio/vintf/manifest.xml",
        "aosp/device/slim/virtio/hal_stubs/Android.bp",
        "aosp/device/slim/virtio/packages/SlimLauncher/Android.bp",
        "aosp/scripts/build.sh",
        "aosp/scripts/strip-audit.sh",
        "aosp/scripts/package-bundle.sh",
        "aosp/scripts/smoke-test.sh",
    ];

    for rel in required {
        assert!(
            root.join(rel).is_file(),
            "missing required Phase 2 AOSP file: {rel}"
        );
    }

    let product_prop =
        fs::read_to_string(root.join("aosp/device/slim/virtio/product.prop")).unwrap();
    assert!(product_prop.contains("ro.boot.nobootanim=1"));
    assert!(product_prop.contains("dalvik.vm.heapsize=256m"));
    assert!(product_prop.contains("pm.dexopt.bg-dexopt=skip"));
    assert!(
        !product_prop
            .lines()
            .any(|l| l.trim_start().starts_with("ro.dalvik.vm.enable_uffd_gc=")),
        "product.prop must not duplicate AOSP 16's built-in ro.dalvik.vm.enable_uffd_gc"
    );
    assert!(
        !product_prop
            .lines()
            .any(|l| l.trim_start().starts_with("ro.sf.lcd_density=")),
        "product.prop must not lock ro.sf.lcd_density so bootconfig --display DPI applies"
    );

    let vendor_prop = fs::read_to_string(root.join("aosp/device/slim/virtio/vendor.prop")).unwrap();
    assert!(vendor_prop.contains("ro.adb.secure=0"));
    assert!(vendor_prop.contains("persist.adb.vsock_port=5555"));
    for blocked in [
        "ro.hardware.egl=",
        "ro.hardware.vulkan=",
        "ro.hardware.gralloc=",
        "ro.hardware.hwcomposer=",
    ] {
        assert!(
            !vendor_prop
                .lines()
                .any(|l| l.trim_start().starts_with(blocked)),
            "vendor.prop must not hardcode {blocked} (blocks init_graphics.vendor.rc bootconfig)"
        );
    }
}

#[test]
fn strip_audit_passes_clean_manifest_and_rejects_bloat() {
    let root = repo_root();
    let script = root.join("aosp/scripts/strip-audit.sh");
    let tmp = tempdir().unwrap();

    let clean_installed = tmp.path().join("installed-clean.txt");
    fs::write(
        &clean_installed,
        "\
12345 /system_ext/priv-app/SystemUI/SystemUI.apk
23456 /system/priv-app/PermissionController/PermissionController.apk
34567 /product/app/webview/webview.apk
45678 /system_ext/priv-app/SlimLauncher/SlimLauncher.apk
56789 /system/priv-app/SettingsProvider/SettingsProvider.apk
",
    )
    .unwrap();

    let ok = Command::new("bash")
        .arg(&script)
        .args(["--installed-files", clean_installed.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "strip-audit failed on clean list: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    let clean_apex_installed = tmp.path().join("installed-clean-apex.txt");
    fs::write(
        &clean_apex_installed,
        "\
12345 /system_ext/priv-app/SystemUI/SystemUI.apk
23456 /system/apex/com.android.permission.capex
34567 /product/app/webview/webview.apk
45678 /system_ext/priv-app/SlimLauncher/SlimLauncher.apk
56789 /system/priv-app/SettingsProvider/SettingsProvider.apk
",
    )
    .unwrap();

    let ok_apex = Command::new("bash")
        .arg(&script)
        .args(["--installed-files", clean_apex_installed.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        ok_apex.status.success(),
        "strip-audit failed on AOSP 16 APEX list: {}",
        String::from_utf8_lossy(&ok_apex.stderr)
    );

    let bloated_installed = tmp.path().join("installed-bloated.txt");
    fs::write(
        &bloated_installed,
        "\
12345 /system_ext/priv-app/SystemUI/SystemUI.apk
23456 /system/priv-app/PermissionController/PermissionController.apk
34567 /product/app/webview/webview.apk
45678 /system_ext/priv-app/SlimLauncher/SlimLauncher.apk
56789 /system/priv-app/SettingsProvider/SettingsProvider.apk
99999 /system/app/Dialer/Dialer.apk
",
    )
    .unwrap();

    let fail = Command::new("bash")
        .arg(&script)
        .args(["--installed-files", bloated_installed.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !fail.status.success(),
        "strip-audit should reject forbidden Dialer module"
    );
}

#[test]
fn package_bundle_produces_manifest_verified_by_slim_storage() {
    let root = repo_root();
    let script = root.join("aosp/scripts/package-bundle.sh");
    let tmp = tempdir().unwrap();

    let product_out = tmp.path().join("product_out");
    let out_dir = tmp.path().join("dist");
    fs::create_dir_all(&product_out).unwrap();
    fs::create_dir_all(&out_dir).unwrap();

    fs::write(product_out.join("Image"), b"mock-arm64-gki-kernel").unwrap();
    fs::write(product_out.join("initramfs.img"), b"mock-initramfs").unwrap();
    fs::write(product_out.join("super.img"), b"mock-erofs-super").unwrap();
    fs::write(product_out.join("userdata.img"), b"mock-sparse-userdata").unwrap();
    fs::write(product_out.join("metadata.img"), b"mock-metadata").unwrap();

    let res = Command::new("bash")
        .arg(&script)
        .args([
            "--product-out",
            product_out.to_str().unwrap(),
            "--arch",
            "arm64",
            "--version",
            "0.1.0",
            "--out-dir",
            out_dir.to_str().unwrap(),
            "--no-archive",
        ])
        .output()
        .unwrap();

    assert!(
        res.status.success(),
        "package-bundle.sh failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );

    let staged = out_dir.join("slim-android-36-arm64-v0.1.0");
    let bundle = ImageBundle::open(&staged).unwrap();
    assert!(bundle.manifest.is_some());
    let verified = bundle.verify_checksums().unwrap();
    assert_eq!(verified.len(), 5);
    assert!(verified.iter().all(|r| r.verified));
}
