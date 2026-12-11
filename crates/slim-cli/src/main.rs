mod agent_cmds;
mod commands;
mod daemon_cmds;
mod viewer;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use slim_daemon::default_daemon_socket;
use slim_proto::{Arch, DisplaySpec, InputEvent, PortForward, DEFAULT_CPUS};
use slim_storage::{CowStrategy, PullOptions, RegistrySource};
use slim_vmm::BackendKind;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "slim-emu",
    version,
    about = "Slim Android Emulator — lightweight VirtIO AOSP 16 emulator for CI and AI agents"
)]
struct Cli {
    /// Increase log verbosity (`-v` = debug, `-vv` = trace).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    /// Path to the `slim-emud` control socket.
    #[arg(long, global = true, env = "SLIM_EMU_DAEMON_SOCKET")]
    daemon_socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Boot an Android VirtIO VM directly with CoW ephemeral disks and an isolated ADB vsock bridge.
    Run(RunArgs),

    /// Manage the local `slim-emud` lease manager daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonCommands,
    },

    /// Acquire an exclusive emulator lease from `slim-emud` (~1-2s with golden snapshot).
    Acquire {
        #[arg(long, short = 'i')]
        image: String,
        #[arg(long)]
        ram: Option<u32>,
        #[arg(long)]
        cpus: Option<u32>,
        #[arg(long)]
        display: Option<DisplaySpec>,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        ttl: Option<u64>,
        #[arg(long, default_value_t = 0)]
        wait: u64,
        #[arg(long)]
        no_snapshot: bool,
        #[arg(long)]
        json: bool,
    },

    /// Release an active emulator lease by ID.
    Release { lease_id: String },

    /// List active emulator leases managed by `slim-emud`.
    List {
        #[arg(long)]
        json: bool,
    },

    /// Save, roll back, or list mid-session VM checkpoints on an active lease.
    Checkpoint {
        #[command(subcommand)]
        action: CheckpointCommands,
    },

    /// Toggle or inspect guest Ethernet (`eth0`) networking mid-session (`on`, `off`, `status`).
    Network {
        #[command(subcommand)]
        action: NetworkCommands,
    },

    /// Manage local host-generated golden snapshots.
    Snapshot {
        #[command(subcommand)]
        action: SnapshotCommands,
    },

    /// Open an on-demand interactive browser live viewer (`:7001`) for a running lease or stream socket.
    View {
        /// Lease ID managed by `slim-emud` (omitted when `--stream-socket` is provided directly).
        lease_id: Option<String>,
        /// Direct path to a guest `slim-streamd` Unix socket.
        #[arg(long)]
        stream_socket: Option<PathBuf>,
        /// Localhost HTTP port (`0` allocates an unused port).
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Target stream frame rate (1-60 FPS).
        #[arg(long, default_value_t = 24)]
        fps: u8,
        /// Optional maximum display dimension in pixels.
        #[arg(long)]
        max_dimension: Option<u32>,
    },

    /// Start a per-session Model Context Protocol (MCP) stdio server for AI agents.
    Mcp {
        /// Optional direct `slim-agentd` Unix socket (bypasses `slim-emud` when set).
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: Option<PathBuf>,
        /// Default image tag/path when acquiring leases via `slim-emud`.
        #[arg(long, default_value = "android-36")]
        image: String,
        /// Acquire offline VMs by default when using `slim-emud`.
        #[arg(long)]
        offline: bool,
        /// ADB serial exposed via `emulator_info` in direct `--agent-socket` mode.
        #[arg(long, default_value = "127.0.0.1:5555", env = "ANDROID_SERIAL")]
        adb_serial: String,
        /// Lease identifier reported in direct `--agent-socket` mode.
        #[arg(long, default_value = "direct-session")]
        lease_id: String,
    },

    /// Capture a fast (<50ms) guest screenshot via `slim-agentd` + `SlimUiBridge`.
    Screenshot {
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: PathBuf,
        /// Output file path (writes raw image bytes to stdout if omitted).
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Image format (`png`, `jpeg`, `webp`).
        #[arg(long, default_value = "png")]
        format: String,
        /// Optional maximum width/height downscale in pixels.
        #[arg(long)]
        max_dimension: Option<u32>,
    },

    /// Dump the live guest Accessibility & Compose Semantics UI tree (<30ms).
    UiTree {
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: PathBuf,
        /// Include non-interactive layout containers (defaults to interactive/visible pruning).
        #[arg(long)]
        all: bool,
    },

    /// Inject a fast touchscreen tap at `(x, y)`.
    Tap {
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: PathBuf,
        x: i32,
        y: i32,
    },

    /// Type text into the currently focused guest input field.
    Type {
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: PathBuf,
        text: String,
    },

    /// Inject a touchscreen swipe gesture from `(x1, y1)` to `(x2, y2)`.
    Swipe {
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: PathBuf,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        #[arg(long, default_value_t = 250)]
        duration_ms: u32,
    },

    /// Inject an Android KeyEvent keycode (e.g. `4`=BACK, `3`=HOME, `66`=ENTER).
    PressKey {
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: PathBuf,
        keycode: i32,
    },

    /// Execute a shell command inside the guest over fast vsock RPC.
    Shell {
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: PathBuf,
        #[arg(long)]
        timeout_ms: Option<u64>,
        command: String,
    },

    /// Fetch recent guest logcat output via `slim-agentd`.
    Logcat {
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: PathBuf,
        #[arg(long, default_value_t = 200)]
        lines: u32,
        #[arg(long)]
        filter: Option<String>,
    },

    /// Inspect archived logs (`console.log`, `logcat.log`, `vz-stderr.log`, `run.json`) from past runs.
    Logs {
        #[command(subcommand)]
        action: LogsCommands,
    },

    /// Inspect host virtualization, CoW filesystem, networking, and ADB readiness.
    Doctor {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Inspect or initialize local VM image bundles.
    Image {
        #[command(subcommand)]
        action: ImageCommands,
    },

    /// Clone a raw disk image using the host's CoW mechanism (`clonefile` / `FICLONE` / `qcow2`).
    CloneDisk {
        /// Source disk image path.
        src: PathBuf,
        /// Destination path for the cloned/overlay disk.
        dst: PathBuf,
        /// CoW strategy (`auto`, `clonefile`, `reflink`, `qcow2`, `copy`).
        #[arg(long, default_value_t = CowStrategy::Auto)]
        cow: CowStrategy,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCommands {
    /// Run `slim-emud` in the foreground.
    Start {
        #[arg(long)]
        max_instances: Option<usize>,
        #[arg(long)]
        max_total_ram_mb: Option<u32>,
        #[arg(long, default_value_t = BackendKind::Auto)]
        backend: BackendKind,
    },
    /// Gracefully stop a running `slim-emud` instance.
    Stop,
    /// Show `slim-emud` resource usage and lease capacity.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CheckpointCommands {
    /// Pause, save VM state + CoW disks, and resume.
    Save { lease_id: String, name: String },
    /// Roll back a leased VM to a previously saved checkpoint.
    Rollback { lease_id: String, name: String },
    /// List checkpoints saved for a lease.
    List { lease_id: String },
}

#[derive(Debug, Subcommand)]
enum NetworkCommands {
    /// Enable guest Ethernet (`eth0`) networking and restore DHCP connectivity.
    On {
        /// Lease ID managed by `slim-emud` (auto-selected when exactly one lease is active).
        lease_id: Option<String>,
        /// Direct `slim-agentd` Unix socket (bypasses `slim-emud` when set).
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: Option<PathBuf>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Disable guest Ethernet (`eth0`) networking immediately (blocks app TCP/HTTP/DNS traffic).
    Off {
        /// Lease ID managed by `slim-emud` (auto-selected when exactly one lease is active).
        lease_id: Option<String>,
        /// Direct `slim-agentd` Unix socket (bypasses `slim-emud` when set).
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: Option<PathBuf>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show current guest Ethernet (`eth0`) connectivity status and IPv4 address.
    Status {
        /// Lease ID managed by `slim-emud` (auto-selected when exactly one lease is active).
        lease_id: Option<String>,
        /// Direct `slim-agentd` Unix socket (bypasses `slim-emud` when set).
        #[arg(long, env = "SLIM_EMU_AGENT_SOCKET")]
        agent_socket: Option<PathBuf>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SnapshotCommands {
    /// Pre-warm a local host-generated golden snapshot for an image bundle.
    Prewarm {
        #[arg(long, short = 'i')]
        image: String,
        #[arg(long)]
        ram: Option<u32>,
        #[arg(long)]
        cpus: Option<u32>,
        #[arg(long)]
        display: Option<DisplaySpec>,
        /// Pre-warm a hermetic `--offline` golden snapshot (no `virtio-net` device).
        #[arg(long)]
        offline: bool,
    },
}

#[derive(Debug, Subcommand)]
enum LogsCommands {
    /// List archived emulator runs (newest first).
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Display an archived log file (`summary`, `console`, `logcat`, `vz-stderr`) for a run.
    Show {
        /// Run/lease ID, archive directory name, or `latest`.
        #[arg(default_value = "latest")]
        id: String,
        /// Which archived file to print (`summary`, `console`, `logcat`, `vz-stderr`).
        #[arg(long, short = 'f', default_value = "summary")]
        file: String,
        /// Show only the last N lines.
        #[arg(long, short = 'n')]
        tail: Option<usize>,
    },
    /// Print the filesystem path to an archived run's log directory.
    Path {
        #[arg(default_value = "latest")]
        id: String,
    },
    /// Prune older archived run log directories.
    Prune {
        #[arg(long, default_value_t = 10)]
        keep: usize,
    },
}

#[derive(Debug, Subcommand)]
enum ImageCommands {
    /// Pull a versioned image bundle from Cloudflare R2, GitHub Releases, or a custom mirror and verify SHA-256 / Ed25519 integrity.
    Pull {
        /// Image tag (e.g. `android-36`).
        tag: String,
        /// Target architecture (`arm64` or `x86_64`). Defaults to host arch.
        #[arg(long)]
        arch: Option<Arch>,
        /// Built-in image registry source (`r2` default at `images.slimemu.dev`, or `github` mirror).
        #[arg(long)]
        source: Option<RegistrySource>,
        /// Custom registry base URL, alias (`r2`, `github`), or local `file://` mirror path (overrides `--source` and `SLIM_EMU_REGISTRY`).
        #[arg(long)]
        registry: Option<String>,
        /// Optional pinned SHA-256 hex digest of the `.tar.zst` archive (verified before extraction).
        #[arg(long)]
        sha256: Option<String>,
        /// Optional base64-encoded 32-byte Ed25519 public key for verifying `.sha256.sig` sidecars.
        #[arg(long, env = "SLIM_EMU_IMAGE_PUBLIC_KEY")]
        public_key: Option<String>,
        /// Skip Ed25519 signature verification (still verifies `--sha256` and `manifest.json` checksums).
        #[arg(long)]
        insecure_skip_verify: bool,
        /// Pre-warm a local host golden snapshot via `slim-emud` immediately after pull.
        #[arg(long)]
        prewarm: bool,
    },
    /// List locally cached image bundles.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Remove a locally cached image bundle by tag.
    Rm { tag: String },
    /// Inspect an image bundle directory (SlimEmu `manifest.json` or Cuttlefish/VirtIO layout).
    Inspect {
        /// Path to the image directory or cached image tag.
        path: String,
        /// Verify SHA-256 digests listed in `manifest.json`.
        #[arg(long)]
        verify: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Generate a `manifest.json` with SHA-256 checksums for an image directory.
    InitManifest {
        /// Path to the image directory.
        path: PathBuf,
        /// Bundle version string.
        #[arg(long, default_value = "0.1.0")]
        version: String,
        /// Android API level.
        #[arg(long, default_value_t = 36)]
        api_level: u32,
        /// Target guest architecture (`arm64` or `x86_64`). Defaults to host arch.
        #[arg(long)]
        arch: Option<Arch>,
    },
    /// Generate a fresh Ed25519 signing keypair for publishing verified image bundles.
    Keygen {
        /// Output path for the private signing key (written with `0600` permissions; keep off-repo).
        #[arg(long)]
        out: PathBuf,
    },
    /// Hash an image archive into `<archive>.sha256` and sign it into `<archive>.sha256.sig`.
    Sign {
        /// Path to the `.tar.zst` or `.tar.gz` image archive.
        archive: PathBuf,
        /// Path to the Ed25519 private key generated by `slim-emu image keygen`.
        #[arg(long, env = "SLIM_EMU_SIGNING_KEY")]
        key: PathBuf,
    },
}

#[derive(Debug, clap::Args)]
pub struct RunArgs {
    /// Path to a local image bundle directory (or cached tag under `~/.cache/slim-emu/images/`).
    #[arg(long, short = 'i')]
    pub image: String,

    /// Standalone ephemeral CI mode (runs an isolated VM without a persistent daemon and destroys overlays on exit).
    #[arg(long)]
    pub ephemeral: bool,

    /// Optional VM instance identifier (defaults to a random short ID).
    #[arg(long)]
    pub name: Option<String>,

    /// Guest RAM in MiB (defaults to bundle manifest or 768 MiB).
    #[arg(long)]
    pub ram: Option<u32>,

    /// Number of vCPUs.
    #[arg(long, default_value_t = DEFAULT_CPUS)]
    pub cpus: u32,

    /// Virtual display geometry (`WxH@DPI`, e.g. `720x1280@320`).
    #[arg(long)]
    pub display: Option<DisplaySpec>,

    /// Localhost port for the ADB TCP-to-vsock bridge (`0` allocates an unused ephemeral port).
    #[arg(long, default_value_t = 0)]
    pub adb_port: u16,

    /// Hermetic CI mode: omit `virtio-net` so the guest has zero network access.
    #[arg(long)]
    pub offline: bool,

    /// Forward host TCP port to guest TCP port (`HOST:GUEST`, repeatable; ignored with `--offline`).
    #[arg(long = "port-forward")]
    pub port_forwards: Vec<PortForward>,

    /// VMM backend (`auto`, `crosvm`, `vz`).
    #[arg(long, default_value_t = BackendKind::Auto)]
    pub backend: BackendKind,

    /// CoW disk cloning strategy (`auto`, `clonefile`, `reflink`, `qcow2`, `copy`).
    #[arg(long, default_value_t = CowStrategy::Auto)]
    pub cow: CowStrategy,

    /// Additional kernel command-line arguments (repeatable).
    #[arg(long = "cmdline")]
    pub extra_cmdline: Vec<String>,

    /// Maximum seconds to wait for guest ADB (`vsock:5555`) and Android boot completion (`sys.boot_completed=1`).
    #[arg(long, default_value_t = 60)]
    pub boot_timeout: u64,

    /// Ephemeral CI mode: execute this shell command with `ANDROID_SERIAL` set, then tear down VM.
    #[arg(long)]
    pub exec: Option<String>,

    /// Skip waiting for guest vsock port 5555 before reporting ready (useful for kernel bring-up).
    #[arg(long)]
    pub no_wait_adb: bool,

    /// Skip waiting for Android `sys.boot_completed=1` after guest ADB is reachable.
    #[arg(long)]
    pub no_wait_boot: bool,

    /// Skip calling `adb connect 127.0.0.1:<port>` automatically.
    #[arg(long)]
    pub no_adb_connect: bool,

    /// Disable `virtio-balloon` memory reclamation device.
    #[arg(long)]
    pub no_balloon: bool,

    /// Preserve ephemeral CoW overlay disks and logs after exit (for debugging).
    #[arg(long)]
    pub keep_disks: bool,

    /// Verify SHA-256 checksums in `manifest.json` before booting.
    #[arg(long)]
    pub verify: bool,

    /// Print a single machine-readable JSON status object when ready.
    #[arg(long)]
    pub json: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let default_level = match cli.verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let daemon_socket = cli.daemon_socket.unwrap_or_else(default_daemon_socket);

    match cli.command {
        Commands::Run(args) => {
            let code = commands::run_vm(args).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Daemon { action } => match action {
            DaemonCommands::Start {
                max_instances,
                max_total_ram_mb,
                backend,
            } => {
                daemon_cmds::daemon_start(&daemon_socket, max_instances, max_total_ram_mb, backend)
                    .await?;
            }
            DaemonCommands::Stop => {
                daemon_cmds::daemon_stop(&daemon_socket).await?;
            }
            DaemonCommands::Status { json } => {
                daemon_cmds::daemon_status(&daemon_socket, json).await?;
            }
        },
        Commands::Acquire {
            image,
            ram,
            cpus,
            display,
            offline,
            ttl,
            wait,
            no_snapshot,
            json,
        } => {
            daemon_cmds::lease_acquire(
                &daemon_socket,
                image,
                ram,
                cpus,
                display,
                offline,
                ttl,
                wait,
                no_snapshot,
                json,
            )
            .await?;
        }
        Commands::Release { lease_id } => {
            daemon_cmds::lease_release(&daemon_socket, &lease_id).await?;
        }
        Commands::List { json } => {
            daemon_cmds::lease_list(&daemon_socket, json).await?;
        }
        Commands::Checkpoint { action } => match action {
            CheckpointCommands::Save { lease_id, name } => {
                daemon_cmds::checkpoint_save(&daemon_socket, &lease_id, &name).await?;
            }
            CheckpointCommands::Rollback { lease_id, name } => {
                daemon_cmds::checkpoint_rollback(&daemon_socket, &lease_id, &name).await?;
            }
            CheckpointCommands::List { lease_id } => {
                daemon_cmds::checkpoint_list(&daemon_socket, &lease_id).await?;
            }
        },
        Commands::Network { action } => match action {
            NetworkCommands::On {
                lease_id,
                agent_socket,
                json,
            } => {
                if let Some(sock) = agent_socket {
                    agent_cmds::cmd_network_set(&sock, true, json).await?;
                } else {
                    daemon_cmds::network_set(&daemon_socket, lease_id.as_deref(), true, json)
                        .await?;
                }
            }
            NetworkCommands::Off {
                lease_id,
                agent_socket,
                json,
            } => {
                if let Some(sock) = agent_socket {
                    agent_cmds::cmd_network_set(&sock, false, json).await?;
                } else {
                    daemon_cmds::network_set(&daemon_socket, lease_id.as_deref(), false, json)
                        .await?;
                }
            }
            NetworkCommands::Status {
                lease_id,
                agent_socket,
                json,
            } => {
                if let Some(sock) = agent_socket {
                    agent_cmds::cmd_network_status(&sock, json).await?;
                } else {
                    daemon_cmds::network_status(&daemon_socket, lease_id.as_deref(), json).await?;
                }
            }
        },
        Commands::Snapshot { action } => match action {
            SnapshotCommands::Prewarm {
                image,
                ram,
                cpus,
                display,
                offline,
            } => {
                daemon_cmds::snapshot_prewarm(&daemon_socket, image, ram, cpus, display, offline)
                    .await?;
            }
        },
        Commands::View {
            lease_id,
            stream_socket,
            port,
            fps,
            max_dimension,
        } => {
            let resolved_socket = if let Some(sock) = stream_socket {
                sock
            } else if let Some(id) = lease_id {
                let client = slim_daemon::DaemonClient::new(&daemon_socket);
                let info = client.inspect(&id).await?;
                PathBuf::from(info.stream_socket.ok_or_else(|| {
                    anyhow::anyhow!("lease '{id}' has no stream socket configured")
                })?)
            } else {
                anyhow::bail!("provide either <lease_id> or --stream-socket <path>");
            };
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                let _ = tx.send(());
            });
            viewer::run_live_viewer(resolved_socket, port, fps, max_dimension, rx).await?;
        }
        Commands::Mcp {
            agent_socket,
            image,
            offline,
            adb_serial,
            lease_id,
        } => {
            if let Some(sock) = agent_socket {
                agent_cmds::run_mcp(sock, adb_serial, lease_id).await?;
            } else {
                daemon_cmds::run_mcp_via_daemon(&daemon_socket, image, offline).await?;
            }
        }
        Commands::Screenshot {
            agent_socket,
            out,
            format,
            max_dimension,
        } => {
            agent_cmds::cmd_screenshot(&agent_socket, out.as_deref(), &format, max_dimension)
                .await?;
        }
        Commands::UiTree { agent_socket, all } => {
            agent_cmds::cmd_ui_tree(&agent_socket, !all).await?;
        }
        Commands::Tap { agent_socket, x, y } => {
            agent_cmds::cmd_input(&agent_socket, InputEvent::Tap { x, y }).await?;
        }
        Commands::Type { agent_socket, text } => {
            agent_cmds::cmd_input(&agent_socket, InputEvent::TypeText { text }).await?;
        }
        Commands::Swipe {
            agent_socket,
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => {
            agent_cmds::cmd_input(
                &agent_socket,
                InputEvent::Swipe {
                    x1,
                    y1,
                    x2,
                    y2,
                    duration_ms,
                },
            )
            .await?;
        }
        Commands::PressKey {
            agent_socket,
            keycode,
        } => {
            agent_cmds::cmd_input(&agent_socket, InputEvent::PressKey { keycode }).await?;
        }
        Commands::Shell {
            agent_socket,
            timeout_ms,
            command,
        } => {
            let code = agent_cmds::cmd_shell(&agent_socket, &command, timeout_ms).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Logcat {
            agent_socket,
            lines,
            filter,
        } => {
            agent_cmds::cmd_logcat(&agent_socket, lines, filter).await?;
        }
        Commands::Logs { action } => match action {
            LogsCommands::Ls { json } => commands::logs_list(json)?,
            LogsCommands::Show { id, file, tail } => commands::logs_show(&id, &file, tail)?,
            LogsCommands::Path { id } => commands::logs_path(&id)?,
            LogsCommands::Prune { keep } => commands::logs_prune(keep)?,
        },
        Commands::Doctor { json } => commands::run_doctor(json)?,
        Commands::Image { action } => match action {
            ImageCommands::Pull {
                tag,
                arch,
                source,
                registry,
                sha256,
                public_key,
                insecure_skip_verify,
                prewarm,
            } => {
                let pull_opts = PullOptions {
                    expected_sha256: sha256,
                    public_key_base64: public_key,
                    skip_signature_verify: insecure_skip_verify,
                };
                commands::image_pull(&tag, arch, source, registry, &pull_opts)?;
                if prewarm {
                    daemon_cmds::snapshot_prewarm(&daemon_socket, tag, None, None, None, false)
                        .await?;
                }
            }
            ImageCommands::Ls { json } => commands::image_list(json)?,
            ImageCommands::Rm { tag } => commands::image_remove(&tag)?,
            ImageCommands::Inspect { path, verify, json } => {
                commands::inspect_image(&path, verify, json)?;
            }
            ImageCommands::InitManifest {
                path,
                version,
                api_level,
                arch,
            } => {
                commands::init_manifest(&path, &version, api_level, arch)?;
            }
            ImageCommands::Keygen { out } => {
                commands::image_keygen(&out)?;
            }
            ImageCommands::Sign { archive, key } => {
                commands::image_sign(&archive, &key)?;
            }
        },
        Commands::CloneDisk { src, dst, cow } => {
            commands::clone_disk_cmd(&src, &dst, cow)?;
        }
    }

    Ok(())
}
