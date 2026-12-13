use std::fs;
use std::process::Command;

use tempfile::tempdir;

fn slim_emu_bin() -> &'static str {
    env!("CARGO_BIN_EXE_slim-emu")
}

#[test]
fn cli_doctor_json_succeeds() {
    let dir = tempdir().unwrap();
    let output = Command::new(slim_emu_bin())
        .args(["doctor", "--json"])
        .env("SLIM_EMU_CACHE_DIR", dir.path().join("cache"))
        .env("SLIM_EMU_RUNTIME_DIR", dir.path().join("run"))
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(parsed.get("os").is_some());
    assert!(parsed.get("kvm_available").is_some());
    assert!(parsed.get("vhost_vsock_available").is_some());
    assert!(parsed.get("cow").is_some());
}

#[test]
fn cli_image_manifest_verify_and_clone_disk() {
    let dir = tempdir().unwrap();
    let img_dir = dir.path().join("cuttlefish-virtio");
    fs::create_dir_all(&img_dir).unwrap();

    fs::write(img_dir.join("bzImage"), b"fake-gki-kernel").unwrap();
    fs::write(img_dir.join("initramfs.img"), b"fake-initramfs").unwrap();
    fs::write(img_dir.join("super.img"), b"fake-erofs-super").unwrap();
    fs::write(img_dir.join("userdata-blank.img"), vec![0xABu8; 8192]).unwrap();
    fs::write(img_dir.join("metadata-blank.img"), vec![0xCDu8; 4096]).unwrap();

    // 1. Inspect auto-detected Cuttlefish/VirtIO layout.
    let inspect_auto = Command::new(slim_emu_bin())
        .args(["image", "inspect", img_dir.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(inspect_auto.status.success());
    let auto_json: serde_json::Value = serde_json::from_slice(&inspect_auto.stdout).unwrap();
    assert_eq!(auto_json["bundle"]["arch"], "x86_64");

    // 2. Generate manifest.json with SHA-256 digests.
    let init_out = Command::new(slim_emu_bin())
        .args([
            "image",
            "init-manifest",
            img_dir.to_str().unwrap(),
            "--version",
            "0.1.0-test",
            "--api-level",
            "36",
            "--arch",
            "x86_64",
        ])
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "init-manifest failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert!(img_dir.join("manifest.json").is_file());

    // 3. Re-inspect with --verify to validate every SHA-256 digest.
    let verify_out = Command::new(slim_emu_bin())
        .args([
            "image",
            "inspect",
            img_dir.to_str().unwrap(),
            "--verify",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(verify_out.status.success());
    let verify_json: serde_json::Value = serde_json::from_slice(&verify_out.stdout).unwrap();
    assert_eq!(verify_json["checksums"].as_array().unwrap().len(), 5);

    // 4. Test `slim-emu clone-disk`.
    let cloned_dst = dir.path().join("cloned-userdata.img");
    let clone_out = Command::new(slim_emu_bin())
        .args([
            "clone-disk",
            img_dir.join("userdata-blank.img").to_str().unwrap(),
            cloned_dst.to_str().unwrap(),
            "--cow",
            "auto",
        ])
        .output()
        .unwrap();
    assert!(
        clone_out.status.success(),
        "clone-disk failed: {}",
        String::from_utf8_lossy(&clone_out.stderr)
    );
    assert!(cloned_dst.is_file());
}
