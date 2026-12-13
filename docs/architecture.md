# Slim Android Emulator — Architecture & Engineering Specification

> [!NOTE]
> This specification captures all architectural decisions from the design interview and defines the end-to-end blueprint for building a lightweight, custom AOSP-based Android emulator tailored for CI workflows and concurrent AI agent sessions.

---

## 1. Agreed Requirements & Targets

| Dimension | Decision |
|---|---|
| **Host Platforms** | Local macOS (Apple Silicon) + Linux CI runners (KVM) |
| **Guest Architectures** | `arm64` (Apple Silicon + ARM64 Linux CI) and `x86_64` (standard x86_64 Linux CI) |
| **AOSP Base** | Android 16 (API 36), AIDL VirtIO HALs, GKI kernel |
| **AOSP Profile** | **Slim Production-Compatible Test OS** — strip bloat apps, telephony, BT, NFC, animations, extra locales/fonts, and replace camera/audio/sensors with no-op AIDL stubs; **keep** minimal SystemUI, PermissionController, and WebView |
| **VMM Layer** | Native Apple `Virtualization.framework` (macOS) + `crosvm` (Linux KVM) sharing a single VirtIO hardware contract |
| **Graphics & Display** | Headless guest-side software rendering (SwiftShader + 2D VirtIO-GPU), configurable display defaulting to `720×1280 @ 320dpi`, plus optional on-demand live viewer |
| **Resource Target** | `512 MB – 1 GB` RAM & `2 vCPUs` per VM; **4–8 concurrent instances** on a 16–32 GB MacBook or standard CI runner |
| **Lifecycle & State** | Local host-generated **golden VM snapshot** + zero-copy **CoW ephemeral disks** (`~1–2s` spawn, mid-session checkpoint/rollback), with fast cold-boot fallback |
| **Agent & CI Interfaces** | Standard **ADB** (dedicated `127.0.0.1:<port>` bridged over `virtio-vsock`) **+** built-in fast **guest agent daemon over vsock** (`<100ms` screenshots/UI tree/input) exposed via CLI & **MCP server** |
| **Multi-Session Control** | Local manager daemon (`slim-emud`) with exclusive leases, PID/TTL auto-reaping, and RAM/concurrency caps + standalone `--ephemeral` CI CLI mode |
| **Networking** | Rootless NAT with outbound internet + host-localhost access (`10.0.2.2` / port forwarding) by default, plus `--offline` mode for hermetic CI |
| **Implementation Stack** | **Rust** (CLI, daemon, MCP server, `crosvm` driver, shared protocol crate, guest vsock daemon) + thin **Swift** helper (`slim-emu-vz`) for macOS `Virtualization.framework` & viewer + platform-signed Android UI bridge in AOSP |
| **Build & Distribution** | Dedicated self-hosted Linux build server publishing versioned `arm64` / `x86_64` VM bundles to GitHub Releases / S3 / internal registry |

---

## 2. System Architecture Overview

```mermaid
flowchart TB
    subgraph Clients["Clients (Parallel Agent Sessions & CI)"]
        A1["AI Agent Session 1 (MCP / CLI)"]
        A2["AI Agent Session 2 (MCP / CLI)"]
        CI["CI Runner (Gradle / Espresso / --ephemeral)"]
    end

    subgraph Host["Host Control Plane (Rust)"]
        MCP["slim-emu mcp (per-session stdio)"]
        CLI["slim-emu CLI"]
        DAEMON["slim-emud (Lease Manager, Resource Cap, Auto-Reaper, Snapshot/CoW Store)"]
        VIEW["Optional Live Viewer (Web / Native Window)"]
    end

    subgraph VMM["Native VMM Drivers"]
        VZ["macOS: slim-emu-vz (Swift / Virtualization.framework)"]
        CROSVM["Linux: crosvm (KVM)"]
        NET["Rootless NAT (VZNAT / gvproxy-slirp) + 10.0.2.2 / --offline"]
    end

    subgraph Guest["Custom Minimal AOSP 16 Guest (VirtIO)"]
        KERN["GKI Linux Kernel (virtio-blk, virtio-vsock, virtio-gpu 2D, virtio-net, virtio-input)"]
        ADBD["adbd (vsock :5555)"]
        AGENTD["slim-agentd (Rust, vsock :7000 / :7001)"]
        UIBRIDGE["SlimUiBridge (Platform-signed UiAutomation + SurfaceControl + InputManager)"]
        FW["Slim Android Framework (SurfaceFlinger + SwiftShader + SystemUI + PermissionController + WebView)"]
        STORAGE["RO super.img (EROFS, shared host cache) + RW CoW userdata.img"]
    end

    A1 --> MCP
    A2 --> MCP
    CI --> CLI
    MCP --> DAEMON
    CLI --> DAEMON
    DAEMON --> VZ
    DAEMON --> CROSVM
    DAEMON --> VIEW
    VZ <-->|"virtio-vsock :5555 -> 127.0.0.1:port"| ADBD
    CROSVM <-->|"virtio-vsock :5555 -> 127.0.0.1:port"| ADBD
    VZ <-->|"virtio-vsock :7000 / :7001"| AGENTD
    CROSVM <-->|"virtio-vsock :7000 / :7001"| AGENTD
    VZ <--> NET
    CROSVM <--> NET
    NET <--> KERN
    AGENTD <-->|"Unix socket"| UIBRIDGE
    UIBRIDGE <--> FW
    KERN --- STORAGE
```

---

## 3. Custom Minimal AOSP 16 Image (`device/slim/virtio`)

### 3.1 Base Target & Shared VirtIO Hardware Contract
Rather than inventing custom virtual hardware drivers, our custom AOSP product inherits from AOSP's standard VirtIO device model (the minimal common subset of Cuttlefish `vsoc_arm64` / `vsoc_x86_64` and AVF VirtIO):

- **Product targets**: `slim_virtio_arm64-trunk_staging-userdebug` and `slim_virtio_x86_64-trunk_staging-userdebug`
- **Kernel**: Prebuilt AOSP 16 GKI kernel (`Image` for arm64, `bzImage` for x86_64) + minimal VirtIO kernel modules (`virtio_blk`, `virtio_net`, `virtio_gpu`, `virtio_input`, `virtio_console`, `vmw_vsock_virtio_transport`, `virtio_balloon`, `erofs`, `ext4`, `zram`).
- **Identical VirtIO device map** across macOS `Virtualization.framework` and Linux `crosvm`:
  - `vda`: Read-only `super.img` (EROFS — enables host OS page-cache sharing across all concurrent VMs!)
  - `vdb`: Read-write CoW-cloned `userdata.img` (ext4/f2fs)
  - `vdc`: Read-write CoW-cloned `metadata.img` (16 MB ext4)
  - `virtio-net`: Single NIC (omitted when `--offline` is set)
  - `virtio-vsock`: Host-guest transport for ADB (`:5555`), agent RPC (`:7000`), and on-demand frame stream (`:7001`)
  - `virtio-gpu` (2D mode): Headless virtual display scanout, resolution/DPI passed via `bootconfig` / kernel cmdline (`androidboot.slim.width=720 androidboot.slim.height=1280 androidboot.slim.dpi=320`)
  - `virtio-console`: Early kernel/init serial logs streamed to host log file (disabled/quiet by default after boot)

### 3.2 Strip vs. Keep vs. Stub Matrix

| Category | Keep | Strip Completely | Replace with No-Op AIDL Stub |
|---|---|---|---|
| **Core OS & UI** | `system_server`, `SurfaceFlinger`, `ActivityManager`, `WindowManager`, `PackageManager`, `AccessibilityManager`, `InputManager`, `adbd` | `bootanimation`, live wallpapers, dreams/screensavers, `PrintSpooler`, `ManagedProvisioning`, `SetupWizard`, `EmergencyInfo` | — |
| **Compatibility Apps** | Minimal `SystemUI`, `PermissionController`, `WebView` (`webview.apk`), minimal stub Launcher (empty blank home activity), `SettingsProvider`, `DocumentsUI` (if file picker tests needed) | `Dialer`, `Contacts`, `Messaging`, `Calendar`, `DeskClock`, `Calculator`, `Gallery2`, `Music`, `QuickSearchBox`, `Browser2`, `LatinIME` extras (keep minimal AOSP keyboard stub or direct input) | — |
| **HALs & Subsystems** | `hwcomposer` (DRM/virtio-gpu 2D), `gralloc` (minigbm), `SwiftShader` (ANGLE / Vulkan / GLES 3.0+), `keymint` (software), `gatekeeper` (software), `power` (minimal) | Telephony / RIL / `CarrierConfig`, Bluetooth stack, NFC, UWB, Wi-Fi HAL (use Ethernet-over-virtio-net), Biometrics, IR, TV/Automotive | Audio HAL (null sink), Camera HAL (empty provider), Sensors HAL (static stub), Vibrator HAL (no-op), Health HAL (static 100% AC battery) |
| **Assets & Codecs** | English (`en_US`) + minimal Noto Sans/Roboto fonts, core software codecs (VP8/VP9/AVC minimal if needed by WebView) | All extra system locales, CJK/decorative fonts (optional addon layer), ringtones/alarms/notification audio assets | — |

### 3.3 Build-Time & Runtime Slimness Tuning
Baked directly into `product.prop` / `vendor.prop` and `init.slim.rc`:
- **Zero animations**: `window_animation_scale=0`, `transition_animation_scale=0`, `animator_duration_scale=0`, `ro.boot.nobootanim=1`.
- **Memory budget (512 MB – 1 GB)**:
  - Enable `ro.config.low_ram=true` (optional toggle; test carefully with Compose/WebView — alternatively tune `dalvik.vm.heapsize=256m`, `dalvik.vm.heapgrowthlimit=128m` + 256 MB `zram` so full Android APIs stay enabled while keeping resident RAM low).
  - Disable background dexopt / idle maintenance jobs (`pm.dexopt.bg-dexopt` disabled on ephemeral test images) and crash-dump tombstoning bloat.
  - Disable `verity` / `dm-verity` overhead on mutable partitions (integrity verified at bundle pull time via SHA-256).
- **Pre-authorized ADB**: Bake dev/CI ADB auth bypass (`ro.adb.secure=0` strictly bound to local `virtio-vsock`, never exposed on network interfaces!).

---

## 4. Native Cross-Platform VMM Layer

To keep the host orchestrator clean, both VMMs implement a single Rust trait (`VmmBackend`):

```rust
pub trait VmmBackend: Send + Sync {
    async fn start(&self, cfg: VmConfig) -> Result<VmHandle>;
    async fn save_snapshot(&self, handle: &VmHandle, out_dir: &Path) -> Result<()>;
    async fn restore_snapshot(&self, cfg: VmConfig, snap_dir: &Path) -> Result<VmHandle>;
    async fn stop(&self, handle: &VmHandle) -> Result<()>;
    async fn connect_vsock(&self, handle: &VmHandle, port: u32) -> Result<AsyncStream>;
}
```

### 4.1 macOS Driver (`slim-emu-vz` — Thin Swift Helper)
- Built as a small Swift binary signed with `com.apple.security.virtualization` entitlement, controlled by `slim-emud` over a local JSON-RPC Unix control socket.
- Uses **`VZLinuxBootLoader`** (direct kernel + initramfs + cmdline boot — no UEFI/bootloader delay!).
- **Devices**:
  - `VZVirtioBlockDeviceConfiguration` (RO `super.img` + RW CoW `userdata.img` & `metadata.img`)
  - `VZVirtioSocketDeviceConfiguration` (direct host-to-guest `connect(toPort:)` — zero CID collisions because each `VZVirtualMachine` has an isolated vsock namespace!)
  - `VZVirtioGraphicsDeviceConfiguration` (2D scanout configured to requested `width × height`; headless by default, attachable to an optional native `VZVirtualMachineView` window or frame-grabber on demand)
  - `VZNATNetworkDeviceAttachment` (rootless NAT with outbound internet; omitted in `--offline` mode)
  - `VZVirtioTraditionalMemoryBalloonDeviceConfiguration` (optional memory reclamation for idle VMs)
- **Snapshots (macOS 14+)**: Uses `vm.pause()` → `vm.saveMachineStateTo(url:)` and `vm.restoreMachineStateFrom(url:)` → `vm.resume()`.
- **macOS Gotcha to Handle Explicitly**: `VZVirtioSocketDevice` open connections are severed across save/restore. `slim-emu-vz` drops host sockets before pause and re-establishes fresh vsock connections to `:5555` and `:7000` immediately upon resume; `slim-agentd` inside the guest accepts fresh connections cleanly.

### 4.2 Linux Driver (`crosvm` — Direct Rust Orchestration)
- Spawns `crosvm run` with KVM (`/dev/kvm`) and kernel vhost-vsock (`/dev/vhost-vsock`), direct Linux kernel + initramfs boot, `--mem`, `--cpus`, `--block` (RO `super.img`, RW `userdata.img`, `metadata.img`), `--vsock cid=<unique_cid>`, and `--gpu backend=2d` (or headless virtio-gpu).
- **Rootless Networking**:
  - Avoids TAP / `CAP_NET_ADMIN` by using userspace networking (`vhost-user-net` backed by `gvproxy` or `slirp`/`pasta`), exposing host loopback at `10.0.2.2` and supporting dynamic `host↔guest` port forwards.
  - Passing `--offline` omits the network device entirely for hermetic CI runs.
- **Snapshots**: Uses `crosvm snapshot take <path>` (via control socket) and `crosvm run --restore <path>` with matching CoW disk overlay paths.
- **Unique Vsock CID Allocation**: `slim-emud` allocates unique CIDs (`>= 3`) per running VM instance on Linux, tracked in the lease table.

---

## 5. Lifecycle, CoW Disks & Snapshot Engine

```mermaid
sequenceDiagram
    participant Client as Agent / CI
    participant Daemon as slim-emud
    participant Store as CoW & Snapshot Store
    participant VMM as VZ / crosvm
    participant Guest as AOSP 16 Guest

    Note over Daemon,Guest: One-time local Golden Snapshot (per bundle + host OS/CPU hash)
    Daemon->>Store: Clone blank userdata.img (CoW)
    Daemon->>VMM: Cold boot golden VM (~5-8s)
    Guest-->>Daemon: vsock :7000 Ready (sys.boot_completed=1, idle)
    Daemon->>VMM: Pause & Save Golden Snapshot (mem + device state + userdata)
    Daemon->>VMM: Stop golden VM

    Note over Client,Guest: Fast Session Acquire (~1-2s)
    Client->>Daemon: acquire(session_id, ttl, ram, resolution)
    Daemon->>Store: Zero-copy CoW clone of golden userdata.img + metadata.img
    Daemon->>VMM: Restore Golden Snapshot with cloned disks
    Daemon->>Guest: vsock :7000 SyncClock(host_utc_ns) + HealthCheck
    Daemon->>Daemon: Start ADB TCP->vsock bridge on 127.0.0.1:<port>
    Daemon-->>Client: Lease { id, adb_serial, mcp_endpoint, expires_at }
```

### 5.1 Storage Efficiency
- **Base bundle** (`~/.cache/slim-emu/images/<tag>/`):
  - `super.img` (~300–450 MB EROFS, read-only, shared across every VM on the host!)
  - `Image` / `bzImage` (~15–25 MB) + `initramfs.img` (~5 MB)
  - `userdata-blank.img` (sparse 2 GB ext4, actual disk usage ~10 MB)
- **Per-session CoW disk**:
  - **macOS**: `clonefile(2)` on APFS — instant, zero extra bytes until written.
  - **Linux**: `ioctl(FICLONE)` reflink on btrfs/xfs, falling back cleanly to `qcow2` backing-file overlays (supported natively by `crosvm`) on ext4 CI runners.
- **Mid-Session Checkpoints**:
  - `slim-emu checkpoint save <name>` pauses the leased VM, CoW-clones its current `userdata.img`, saves VM memory state, and resumes — letting an agent or test suite roll back after installing an APK and completing login in `<1s`.
- **Automatic Fallback**:
  - Golden snapshots are keyed by `(image_sha256, host_os_version, cpu_features, ram_mb, display_spec)`. If a host updates macOS/kernel or snapshot restore fails, `slim-emud` transparently falls back to fast cold boot (`~5–8s`) and regenerates the golden snapshot in the background.

---

## 6. Fast Guest Agent Daemon, ADB Bridge & MCP Server

### 6.1 VirtIO-Vsock Port Allocation
| Vsock Port | Service | Purpose |
|---|---|---|
| `5555` | `adbd` (or vsock→local `adbd` forwarder) | Full compatibility with `adb`, Gradle `connectedAndroidTest`, Espresso, Maestro, Logcat, Android Studio |
| `7000` | `slim-agentd` (Rust binary) | Low-latency framed binary RPC (Protobuf or Postcard/CBOR) for agent actions, health, clock sync, shell, file transfer |
| `7001` | `slim-streamd` (inside `slim-agentd`) | On-demand screen frame stream (PNG/JPEG/raw dirty-rect frames) activated **only** when `slim-emu view <id>` is attached |

### 6.2 Inside the Guest: Sub-100ms Agent Execution
Traditional Android automation pays massive per-command overhead (`adb shell` fork + JVM startup for `uiautomator dump` = 1–2s per step). Because we own the AOSP image:

1. **`slim-agentd` (Rust, native `/system_ext/bin/slim-agentd`)**:
   - Started early by `init.slim.rc`, listens on `AF_VSOCK` port `7000`.
   - Handles non-UI ops directly in native Rust: `ping/ready`, `sync_clock`, `exec_shell`, `push_file`/`pull_file`, `logcat_stream`, `install_apk` (streaming directly into `pm install-create` / `install-write` without temp copies).
2. **`SlimUiBridge` (Platform-signed persistent daemon in `/system_ext/priv-app` or `app_process`)**:
   - Runs persistently after boot with platform/shell privileges (`UiAutomation` + `SurfaceControl` + `InputManager`), connected to `slim-agentd` over an abstract Unix socket (`@slim_ui_bridge`).
   - **UI Tree (`<30ms`)**: Queries live `AccessibilityNodeInfo` hierarchy (including Compose `semantics` / `testTag` / resource-id / bounds / clickable / text) and returns compact structured JSON/Protobuf — optionally pruned to interactive/visible nodes to save LLM tokens!
   - **Screenshots (`<50ms`)**: Captures directly from `SurfaceControl` / `ScreenCapture` and encodes PNG/WebP/JPEG (with optional downscaling for LLM vision tokens).
   - **Input (`<10ms`)**: Direct `InputManager.injectInputEvent` for `tap`, `long_press`, `swipe`, `type_text`, and `press_key`.

### 6.3 Host MCP Server & CLI Interface
Each AI agent session connects to `slim-emu mcp` (over stdio):
- **Automatic Session Binding**: On the first tool call (or via explicit `emulator_acquire`), the MCP process leases an exclusive emulator from `slim-emud`, passing its own PID so `slim-emud` automatically destroys the VM if the agent session exits or crashes.
- **Zero ADB Collisions**: Every tool call operates exclusively on that session's leased emulator, and `emulator_info` returns the session-scoped `ANDROID_SERIAL=127.0.0.1:<port>` for running Gradle/ADB commands safely in parallel.
- **Core MCP Tools**:
  - Lifecycle: `emulator_acquire`, `emulator_release`, `emulator_status`, `emulator_checkpoint`, `emulator_rollback`
  - App & Shell: `install_apk`, `launch_app`, `clear_app_data`, `shell`, `logcat`, `set_network`
  - UI & Vision: `screenshot`, `ui_tree`, `tap`, `type_text`, `swipe`, `press_key`, `wait_for_element`

---

## 7. Multi-Session Orchestrator (`slim-emud`) & CI Mode

- **IPC**: Local Unix socket (`$XDG_RUNTIME_DIR/slim-emu.sock` on Linux, `~/Library/Caches/slim-emu/daemon.sock` on macOS), auto-started on demand by `slim-emu` CLI / MCP.
- **Resource Governor**:
  - Configurable `max_instances` and `max_total_ram_mb` (default: `min(8, floor(host_ram * 0.5 / default_vm_ram))`).
  - When capacity is full, `acquire` can either fail fast (`--no-wait`) or queue with a timeout (`--wait 60s`).
- **Auto-Reaping**:
  - Tracks `owner_pid` (checked via `kill(pid, 0)` / kqueue / pidfd) + `idle_ttl` (default e.g. 15 min) + `max_lease_ttl`.
  - Orphaned VMs are cleanly terminated and their CoW overlay directories deleted automatically.
- **CI Standalone Mode (`--ephemeral`)**:
  - `slim-emu run --ephemeral --offline --exec "./gradlew connectedDebugAndroidTest"`
  - Starts a single isolated VM directly (no persistent background daemon needed), exports `ANDROID_SERIAL=127.0.0.1:<port>`, streams logs on failure, and tears down cleanly with the test command's exit code.

---

## 8. Build Pipeline & Bundle Distribution

### 8.1 Self-Hosted Linux Build Server
- **Hardware requirement**: Linux x86_64 host, 32+ vCPUs, 64 GB+ RAM, 500 GB+ NVMe SSD (with `ccache`/Soong cache across builds).
- **Build pipeline** (`aosp/scripts/build.sh`):
  1. Syncs pinned AOSP 16 manifest + overlays `device/slim/virtio` and `packages/services/SlimUiBridge` + cross-compiled Rust `slim-agentd`.
  2. Builds `slim_virtio_arm64` and `slim_virtio_x86_64` (producing minimal EROFS `super.img`, `initramfs.img`, kernel, and sparse blank `userdata.img`/`metadata.img`).
  3. Runs an automated smoke test on the build server via `crosvm` (verifies boot `<10s`, ADB over vsock, `slim-agentd` screenshot + UI tree, sample Compose APK install & test).
  4. Packages deterministic bundles:
     - `slim-android-36-arm64-v<ver>.tar.zst` (target: **~250–400 MB compressed**)
     - `slim-android-36-x86_64-v<ver>.tar.zst` (target: **~250–400 MB compressed**)
     - `manifest.json` (SHA-256 digests, API level, arch, default display/RAM metadata).
  5. Publishes artifacts to GitHub Releases / S3 / internal HTTPS registry.

### 8.2 Client Image Pulling
- `slim-emu image pull android-36` automatically detects host arch (`arm64` on Apple Silicon / ARM Linux, `x86_64` on Intel/AMD Linux), downloads & verifies SHA-256, caches locally, and pre-warms the local golden snapshot on first use.

---

## 9. Proposed Monorepo Layout

```text
slim-emu/
├── Cargo.toml                      # Rust workspace
├── crates/
│   ├── slim-proto/                 # Shared host <-> guest vsock RPC schema (serde/prost)
│   ├── slim-vmm/                   # VmmBackend trait + crosvm driver + macOS VZ IPC client
│   ├── slim-storage/               # APFS clonefile, Linux reflink/qcow2, golden snapshot store
│   ├── slim-daemon/                # slim-emud (lease manager, resource governor, reaper, ADB bridge)
│   ├── slim-mcp/                   # MCP server exposing emulator tools to AI agent sessions
│   ├── slim-cli/                   # Main `slim-emu` CLI binary (run, acquire, view, mcp, image, daemon)
│   └── slim-agentd/                # Cross-compiled static Rust daemon baked into AOSP guest
├── macos/
│   └── slim-emu-vz/                # Swift package (Apple Virtualization.framework runner + optional viewer)
├── aosp/
│   ├── manifest/                   # Local manifest pinning AOSP 16 + our overlay repos
│   ├── device/slim/virtio/         # Custom AOSP 16 VirtIO device tree (arm64 & x86_64), stubs, init.slim.rc
│   ├── packages/SlimUiBridge/      # Platform-signed Java/Kotlin UiAutomation + SurfaceControl service
│   └── scripts/                    # Build, strip-audit, smoke-test, and bundle-packaging scripts
└── docs/
    └── architecture.md
```

---

## 10. Phased Implementation Roadmap & Key Technical Risks

### Phase 1 — VMM & Vsock Foundation (No AOSP Compile Needed Yet)
- Build the Rust workspace (`slim-proto`, `slim-vmm`, `slim-storage`, `slim-cli`) + Swift `slim-emu-vz` helper.
- Validate booting a prebuilt Cuttlefish / stock VirtIO Android `arm64` & `x86_64` image on both Apple `Virtualization.framework` (macOS) and `crosvm` (Linux KVM).
- Prove `virtio-vsock` ADB forwarding (`127.0.0.1:<port>`), rootless NAT + `--offline`, and CoW disk cloning (`clonefile` / reflink-qcow2).
- **Exit criterion**: Two parallel Android VMs boot on macOS Apple Silicon and Linux KVM with isolated ADB serials.

### Phase 2 — Custom Minimal AOSP 16 Image (`device/slim/virtio`)
- Stand up the AOSP 16 build on the self-hosted Linux server for `arm64` & `x86_64`.
- Iteratively strip apps, HALs, locales, and animations; add no-op AIDL stubs; verify `SystemUI`, `PermissionController`, and `WebView` work cleanly under `512 MB – 1 GB` RAM with SwiftShader + 2D VirtIO-GPU.
- Package & publish v0.1 `.tar.zst` bundles with automated size/RAM/boot-time benchmarks.
- **Exit criterion**: Custom image boots in `<8s` cold, runs real-world Compose + WebView instrumentation tests cleanly in `<= 768 MB` RAM, bundle `<400 MB`.

### Phase 3 — Fast Guest Agent Daemon (`slim-agentd` + `SlimUiBridge`) & MCP Server
- Bake `slim-agentd` (vsock `:7000`) and platform-signed `SlimUiBridge` into the custom AOSP 16 image.
- Implement `slim-mcp` and CLI commands (`screenshot`, `ui-tree`, `tap`, `type`, `logcat`).
- **Exit criterion**: End-to-end screenshot `<50ms`, UI tree `<30ms`, verified across 4+ concurrent AI agent MCP sessions.

### Phase 4 — Golden Snapshots, Checkpoints & `slim-emud` Lease Manager
- Implement local golden snapshot generation + restore on `VZVirtualMachine` (macOS 14+) and `crosvm` (Linux), including post-restore vsock reconnect and host-to-guest clock sync.
- Implement `slim-emud` lease manager, PID/TTL auto-reaper, RAM/concurrency governor, and mid-session `checkpoint save/restore`.
- **Exit criterion**: `acquire` returns a ready emulator in `~1–2s`; killing an agent process automatically reaps its VM within seconds.

### Phase 5 — On-Demand Live Viewer & CI Ergonomics
- Implement `:7001` frame streaming + `slim-emu view <id>` (native macOS window or local browser viewer).
- Polish `--ephemeral` CI mode, GitHub Actions / GitLab CI templates, and `slim-emu image pull` registry client.

### Key Technical Risks & Mitigations
1. **macOS `VZVirtualMachine` Snapshot & Vsock Reconnect Quirks**: `VZVirtioSocketDevice` connections break on save/restore, and snapshot files are tied to exact macOS version + VM config. *Mitigation*: Always generate golden snapshots locally per host, hash host OS + config into the snapshot key, disconnect/reconnect vsock cleanly around save/restore, and maintain automatic cold-boot fallback.
2. **SwiftShader Memory & CPU Under 512–768 MB RAM**: Heavy Compose screens + WebView can spike memory under software Vulkan/GLES. *Mitigation*: Default to `720×1280 @ 320dpi`, add 256 MB `zram`, keep RAM configurable per lease (`--ram 768` default, `--ram 1024` for heavy apps), and benchmark real-world apps (e.g., Compose + WebView) in Phase 2 CI gates.
3. **AOSP 16 Stripping Breakages**: Removing certain system packages/HALs can silently stall `SystemServer` or crash `PermissionController`/WebView. *Mitigation*: Start from minimal Cuttlefish VirtIO base and strip incrementally with an automated smoke-test suite (boot + Compose UI + WebView + runtime permission prompt + Espresso test) gating every removal.
4. **Rootless Linux `crosvm` Networking**: Standard `crosvm` TAP networking needs `CAP_NET_ADMIN`. *Mitigation*: Use `vhost-user-net` with userspace `gvproxy`/`slirp` so Linux CI runners work completely rootless (only `/dev/kvm` and `/dev/vhost-vsock` access required).
