# Changelog

All notable changes to SlimEmu are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0/).

## [Unreleased]

### Added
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
