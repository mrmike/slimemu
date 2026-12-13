# SlimEmu

Lightweight, headless Android emulator with ~2–3s snapshot boot, parallel leases, and a native 19-tool MCP server for AI agents and CI.

- **Website & Docs**: [slimemu.dev](https://slimemu.dev)
- **Architecture Blueprint**: [docs/architecture.md](docs/architecture.md)
- **License**: [Apache-2.0](LICENSE) (see [NOTICE](NOTICE) for AOSP and Linux kernel notices)

## Monorepo Layout (Phases 1–5)

```text
├── Cargo.toml                        # Rust workspace
├── crates/
│   ├── slim-proto/                   # Shared vsock RPC, daemon IPC, stream (:7001), and VZ protocols
│   ├── slim-storage/                 # APFS clonefile, Linux FICLONE/qcow2, golden snapshots, registry pull
│   ├── slim-vmm/                     # VmmBackend trait, Linux crosvm driver, macOS VZ IPC, ADB/vsock bridges
│   ├── slim-agentd/                  # In-guest Rust daemon (vsock :7000 RPC + on-demand :7001 streamer)
│   ├── slim-daemon/                  # `slim-emud` lease manager, capacity governor, checkpoints, PID/TTL reaper
│   ├── slim-mcp/                     # 19-tool MCP stdio server for concurrent AI agent sessions
│   └── slim-cli/                     # `slim-emu` CLI (run, acquire, view, mcp, checkpoint, network, image, daemon)
├── macos/
│   └── slim-emu-vz/                  # Signed Swift helper for Apple Virtualization.framework (macOS 14+)
├── aosp/
│   ├── manifest/                     # Local AOSP 16 manifest stripping bloat projects
│   ├── device/slim/virtio/           # Custom AOSP 16 VirtIO device tree, no-op AIDL HAL stubs, SlimLauncher
│   ├── packages/SlimUiBridge/        # Platform-signed UiAutomation + SurfaceControl + InputManager daemon
│   └── scripts/                      # Build, strip-audit, deterministic packager, and KVM smoke test
├── ci/templates/                     # Ready-to-use GitHub Actions & GitLab CI templates
├── scripts/
│   └── verify-parallel-vms.sh        # Phase 1 parallel VM verification script
└── docs/
    └── architecture.md
```

## Build & Test

### Rust Workspace (Linux & macOS)

```bash
cargo test --workspace
cargo build --release --bins
```

### macOS `slim-emu-vz` Helper (Apple Silicon, macOS 14+)

```bash
./macos/slim-emu-vz/build.sh
```

Builds and signs `slim-emu-vz` with the `com.apple.security.virtualization` entitlement.

## Quick Start

### 1. Check host readiness

```bash
slim-emu doctor
```

On **Linux**, `slim-emu` (`crosvm`) requires read/write access to both `/dev/kvm` and `/dev/vhost-vsock` (no root or `CAP_NET_ADMIN` required in `--offline` mode):

```bash
sudo modprobe vhost_vsock
sudo chmod 0666 /dev/kvm /dev/vhost-vsock   # or configure udev rules for the kvm group
```

### 2. Pull or inspect an image bundle

```bash
slim-emu image pull android-36 --prewarm
slim-emu image ls
```

### 3. Ephemeral hermetic CI mode

```bash
slim-emu run --ephemeral --offline --image android-36 \
  --exec "./gradlew connectedDebugAndroidTest"
```

### 4. Multi-session AI Agent & MCP mode (`slim-emud`)

```bash
# Auto-starts slim-emud, acquires a PID-bound lease, exposes 19 MCP tools over stdio
slim-emu mcp --image android-36

# Or manage leases, checkpoints, networking, and the on-demand live viewer directly:
slim-emu acquire --image android-36
slim-emu network off              # drop eth0 + ConnectivityManager mid-session
slim-emu network on               # restore eth0 + DHCP connectivity
slim-emu checkpoint save <lease-id> after-login
slim-emu checkpoint rollback <lease-id> after-login
slim-emu view <lease-id>
slim-emu release <lease-id>
```

### 5. Build custom minimal AOSP 16 images (Self-hosted Linux build server)

```bash
AOSP_ROOT=/srv/aosp ./aosp/scripts/build.sh --arch all --version 0.1.0 --smoke-test
```

## Contributing & Security

- See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup and verification checks.
- See [SECURITY.md](SECURITY.md) for private vulnerability reporting.
- Licensed under the [Apache License, Version 2.0](LICENSE).
