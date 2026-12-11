# Changelog

All notable changes to SlimEmu are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0/).

## [Unreleased]

## [0.1.2] - 2026-12-11

### Added
- **Homebrew tap & formula automation**: added `scripts/generate-homebrew-formula.sh` and an automated `update-homebrew` release job for `mrmike/homebrew-tap` (`brew install mrmike/tap/slim-emu`).

### Fixed
- **Linux `crosvm` launch (`--serial`)**: removed unsupported `earlycon=true` from `hardware=virtio-console` in `CrosvmBackend::build_run_args` (which caused `crosvm` to exit with `invalid value virtio-console: earlycon not supported for hardware`).
- **Linux `crosvm` PCI boot devices**: included `pci0000:00` (Linux x86_64) and `10000.pci` (Linux ARM64) alongside `40000000.pci` in default `androidboot.boot_devices` and arch-specific `package-bundle.sh` bootconfig.

## [0.1.1] - 2026-12-11

### Added
- **Bundled Linux `crosvm` hypervisor**: Linux `x86_64` and `aarch64` release tarballs now bundle a prebuilt `crosvm` binary (with `balloon`, `gpu`, `qcow`, `net`, and snapshot support), automatically resolved next to `slim-emu` / `slim-emud` and installed by `install.sh`.
- **`--no-wait-boot` flag on `slim-emu run`**: opt out of waiting for `sys.boot_completed=1` when only waiting for guest ADB vsock `:5555`.
- **Android 16 `x86_64` image documentation**: marked `android-36` (`x86_64`, `0.1.0-aosp16-r4`, `~912 MB`) as available in docs.

### Fixed
- **`slim-emu run --exec` boot readiness**: wait for `sys.boot_completed=1` (via `slim-agentd` ping with `adb` fallback) within `--boot-timeout` before reporting ready or executing `--exec`.
- **Linux `ext4` / `qcow2` golden snapshots & checkpoints**: materialize standalone raw disks when committing golden snapshots and mid-session checkpoints so snapshots never depend on deleted/mutated `work_dir` backing files, and auto-detect `qcow2` backing format in `create_qcow2_overlay`.
- **`crosvm` snapshot disk-vs-memory consistency**: suspend `crosvm` before `snapshot take` + disk copy in `prewarm_golden` and `checkpoint_save` (and always resume live leases after `checkpoint_save`).
- **Linux CPU model snapshot keying**: include a `/proc/cpuinfo` CPU fingerprint in `host_os_version()` on Linux so KVM snapshots invalidate cleanly across heterogeneous x86_64/ARM64 CI runners.

### Previous Unreleased Highlights (included in 0.1.1)
- **Mid-session network toggle**: `slim-emu network on|off|status` CLI commands, daemon RPCs, and MCP `set_network` tool to disconnect/reconnect guest Ethernet (`eth0`) and Android `ConnectivityManager` mid-session without restarting the VM.
- **Screenshot/input coordinate alignment**: MCP `screenshot` now reports native `display_width`, `display_height`, `scale_x`, and `scale_y`; MCP `tap` and `swipe` accept `coordinate_space: "screenshot"` or explicit `image_width`/`image_height` for automatic scaling.
- **Live viewer keyboard & clipboard paste**: interactive keyboard typing, special keys, and paste support in `slim-emu view`.
- **Chunked large-APK streaming**: streams APKs above 16 MiB in 4 MiB chunks directly into guest `pm install-write` over vsock (with backwards-compatible fallback for older guest images).
- **Official website & documentation**: Astro + Starlight site for `slimemu.dev` under `website/`.
- **Open-source release hygiene**: rebranded to **SlimEmu** (`mrmike/slimemu`) with Apache-2.0 `LICENSE`, `NOTICE`, `SECURITY.md`, `CONTRIBUTING.md`, and `CHANGELOG.md`.

### Fixed
- **`wait_for_element` reliability**: enabled multi-window accessibility inspection (`FLAG_RETRIEVE_INTERACTIVE_WINDOWS`) in `SlimUiBridge`, normalized Unicode whitespace/NBSP, added `content_desc` fallback, and added Jetpack Compose merged clickable-button label matching.
- **`ui_tree` token efficiency**: removed duplicate `json` payload field and enforced interactive-only pruning with hoisted clickable button labels.
- **`launch_app` reliability & unlocked leases**: ensured restored leases always start awake/unlocked and launch apps via `cmd package resolve-activity` + `am start -W` instead of falling back blindly to `monkey`.

## [0.1.0] - 2026-04-01

### Added
- Initial SlimEmu workspace (`slim-proto`, `slim-storage`, `slim-vmm`, `slim-agentd`, `slim-daemon`, `slim-mcp`, `slim-cli`) with Apple Silicon `Virtualization.framework` helper (`slim-emu-vz`), Linux `crosvm` KVM backend, pure-Rust per-VM `UserNetGateway`, Copy-on-Write golden snapshots, mid-session checkpoints, on-demand live browser viewer, and minimal AOSP 16 VirtIO image build pipeline.
