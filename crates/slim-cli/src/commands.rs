use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;
use slim_proto::{AgentResponse, Arch, DiskFormat, NetworkMode, VSOCK_PORT_ADB};
use slim_storage::{
    archive_run_logs, clone_disk, find_run_log, generate_manifest, list_run_logs, max_log_archives,
    now_unix_secs, probe_cow_support, prune_run_logs, CowCapabilities, CowStrategy, ImageBundle,
    InstanceWorkspace, RunSummary, StoragePaths,
};
use slim_vmm::crosvm::{find_in_path, resolve_crosvm_bin};
use slim_vmm::{
    adb_connect, adb_disconnect, wait_for_vsock_port, AdbBridge, AgentClient, AgentEndpoint,
    BackendKind, CidAllocator, CrosvmBackend, DiskSpec, VmConfig, VmDisks, VmmBackend, VzBackend,
};
use tokio::process::Command;
use tracing::{info, warn};
use uuid::Uuid;

use crate::RunArgs;

#[derive(Debug, Serialize)]
struct ReadyEvent {
    id: String,
    backend: String,
    adb_serial: String,
    adb_port: u16,
    vsock_cid: Option<u32>,
    serial_log: String,
    userdata_method: String,
    offline: bool,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    os: String,
    arch: String,
    default_backend: String,
    kvm_available: bool,
    vhost_vsock_available: bool,
    crosvm_path: Option<String>,
    vz_helper_path: Option<String>,
    gvproxy_path: Option<String>,
    slirp_vhost_user_path: Option<String>,
    qemu_img_path: Option<String>,
    adb_path: Option<String>,
    cow: CowCapabilities,
    cache_dir: String,
    runtime_dir: String,
    logs_dir: String,
}

pub async fn run_vm(args: RunArgs) -> Result<i32> {
    let paths = StoragePaths::discover();
    let started_at = Instant::now();
    let started_at_unix = now_unix_secs();
    let image_arg = args.image.clone();
    let image_path = paths.resolve_image_path(&args.image);
    let bundle = ImageBundle::open(&image_path)
        .with_context(|| format!("failed to open image bundle at {}", image_path.display()))?;

    if args.verify {
        let reports = bundle.verify_checksums()?;
        info!(files = reports.len(), "image bundle checksums verified");
    }

    let vm_id = args
        .name
        .unwrap_or_else(|| format!("vm-{}", &Uuid::new_v4().to_string()[..8]));

    let backend_kind = args.backend.resolve()?;
    let backend: Arc<dyn VmmBackend> = match backend_kind {
        BackendKind::Crosvm => Arc::new(CrosvmBackend::with_defaults()),
        BackendKind::Vz => Arc::new(VzBackend::with_defaults()),
        BackendKind::Auto => unreachable!("resolved above"),
    };

    // Provision isolated CoW overlay disks in `<runtime_dir>/instances/<vm_id>/`.
    let workspace = InstanceWorkspace::prepare(&paths, &bundle, &vm_id, args.cow)?;

    // Allocate a unique cross-process vsock CID (used on Linux KVM; harmless on macOS VZ).
    let cid_allocator = CidAllocator::new(paths.cids_dir());
    let cid_lease = cid_allocator.allocate()?;

    let mut extra_cmdline = bundle.extra_cmdline.clone();
    extra_cmdline.extend(args.extra_cmdline.iter().cloned());

    let network = if args.offline {
        NetworkMode::Offline
    } else {
        NetworkMode::Nat {
            port_forwards: args.port_forwards.clone(),
        }
    };

    let vm_cfg = VmConfig {
        id: vm_id.clone(),
        arch: bundle.arch,
        ram_mb: args.ram.unwrap_or(bundle.default_ram_mb),
        cpus: args.cpus,
        display: args.display.unwrap_or(bundle.default_display),
        kernel: bundle.kernel.clone(),
        initramfs: bundle.initramfs.clone(),
        disks: VmDisks {
            super_img: DiskSpec {
                path: workspace.super_img_ro.clone(),
                read_only: true,
                format: DiskFormat::Raw,
            },
            userdata_img: DiskSpec {
                path: workspace.userdata.path.clone(),
                read_only: false,
                format: workspace.userdata.format,
            },
            metadata_img: workspace.metadata.as_ref().map(|m| DiskSpec {
                path: m.path.clone(),
                read_only: false,
                format: m.format,
            }),
            extra_disks: Vec::new(),
        },
        network,
        guest_ip: None,
        vsock_cid: cid_lease.cid(),
        work_dir: workspace.work_dir.clone(),
        serial_log: workspace.serial_log.clone(),
        enable_balloon: !args.no_balloon,
        extra_cmdline,
    };

    let handle = match backend.start(vm_cfg).await {
        Ok(h) => h,
        Err(err) => {
            if !args.keep_disks {
                let _ = workspace.cleanup();
            }
            return Err(err.into());
        }
    };

    // Start localhost TCP -> guest vsock :5555 bridge immediately so ADB connections work as soon as
    // `adbd` comes up inside the guest.
    let bridge = match AdbBridge::start(Arc::clone(&backend), handle.clone(), args.adb_port).await {
        Ok(b) => b,
        Err(err) => {
            let _ = backend.stop(&handle).await;
            if !args.keep_disks {
                let _ = workspace.cleanup();
            }
            return Err(err.into());
        }
    };

    let adb_serial = bridge.adb_serial();

    if !args.no_wait_adb {
        let boot_budget = Duration::from_secs(args.boot_timeout);
        info!(
            vm_id = %vm_id,
            timeout_s = args.boot_timeout,
            "waiting for guest adbd on virtio-vsock:5555"
        );
        if let Err(err) =
            wait_for_vsock_port(backend.as_ref(), &handle, VSOCK_PORT_ADB, boot_budget).await
        {
            warn!(vm_id = %vm_id, error = %err, "timed out waiting for guest ADB; check serial log at {}", workspace.serial_log.display());
            bridge.shutdown().await;
            let _ = backend.stop(&handle).await;
            archive_failed_boot(
                &paths,
                &workspace,
                &vm_id,
                &image_arg,
                backend.name(),
                args.ram.unwrap_or(bundle.default_ram_mb),
                args.cpus,
                args.offline,
                started_at_unix,
                started_at.elapsed().as_millis() as u64,
                None,
                args.keep_disks,
            );
            return Err(err.into());
        }

        let mut adb_connected = false;
        if !args.no_adb_connect {
            match adb_connect(&adb_serial).await {
                Ok(msg) => {
                    adb_connected = true;
                    info!(adb_serial = %adb_serial, response = %msg, "connected adb");
                }
                Err(err) => {
                    warn!(adb_serial = %adb_serial, error = %err, "adb connect failed (continuing)")
                }
            }
        }

        if !args.no_wait_boot {
            let remaining = boot_budget.saturating_sub(started_at.elapsed());
            info!(
                vm_id = %vm_id,
                remaining_s = remaining.as_secs(),
                "waiting for guest sys.boot_completed=1"
            );
            let agent_client = AgentClient::new(AgentEndpoint::from_vmm(
                Arc::clone(&backend),
                handle.clone(),
            ));
            let adb_for_poll = (!args.no_adb_connect).then_some(adb_serial.as_str());
            if let Err(err) =
                wait_for_boot_completed(Some(&agent_client), adb_for_poll, remaining, &vm_id).await
            {
                warn!(
                    vm_id = %vm_id,
                    error = %err,
                    "timed out waiting for sys.boot_completed=1; check serial log at {}",
                    workspace.serial_log.display()
                );
                let logcat_lines = if !args.no_adb_connect {
                    capture_adb_logcat(&adb_serial).await
                } else {
                    None
                };
                if !args.no_adb_connect {
                    adb_disconnect(&adb_serial).await;
                }
                bridge.shutdown().await;
                let _ = backend.stop(&handle).await;
                archive_failed_boot(
                    &paths,
                    &workspace,
                    &vm_id,
                    &image_arg,
                    backend.name(),
                    args.ram.unwrap_or(bundle.default_ram_mb),
                    args.cpus,
                    args.offline,
                    started_at_unix,
                    started_at.elapsed().as_millis() as u64,
                    logcat_lines.as_deref(),
                    args.keep_disks,
                );
                return Err(err);
            }

            // Ensure `adb` is connected after boot completes if the initial connect ran before
            // `adbd` finished initializing.
            if !args.no_adb_connect && !adb_connected {
                match adb_connect(&adb_serial).await {
                    Ok(msg) => {
                        info!(adb_serial = %adb_serial, response = %msg, "connected adb");
                    }
                    Err(err) => {
                        warn!(adb_serial = %adb_serial, error = %err, "adb connect failed (continuing)")
                    }
                }
            }
        }
    }

    let boot_ready_ms = started_at.elapsed().as_millis() as u64;
    let event = ReadyEvent {
        id: vm_id.clone(),
        backend: backend.name().to_string(),
        adb_serial: adb_serial.clone(),
        adb_port: bridge.port(),
        vsock_cid: handle.vsock_cid,
        serial_log: workspace.serial_log.display().to_string(),
        userdata_method: workspace.userdata.method.to_string(),
        offline: args.offline,
    };

    if args.json {
        println!("{}", serde_json::to_string(&event)?);
    } else {
        println!("VM ready: {}", event.id);
        println!("  Backend:    {}", event.backend);
        println!("  ADB Serial: {}", event.adb_serial);
        if let Some(cid) = event.vsock_cid {
            println!("  Vsock CID:  {cid}");
        }
        println!("  CoW Disk:   {}", event.userdata_method);
        println!("  Serial Log: {}", event.serial_log);
        println!("  Export:     export ANDROID_SERIAL={}", event.adb_serial);
    }

    let (exit_code, teardown_reason) = if let Some(cmd_str) = args.exec {
        info!(vm_id = %vm_id, command = %cmd_str, "executing ephemeral command");
        let status = Command::new("sh")
            .arg("-c")
            .arg(&cmd_str)
            .env("ANDROID_SERIAL", &adb_serial)
            .env("SLIM_EMU_ID", &vm_id)
            .status()
            .await
            .with_context(|| format!("failed to execute --exec command: {cmd_str}"))?;
        let code = status.code().unwrap_or(1);
        if code != 0 {
            if let Ok(serial_contents) = std::fs::read_to_string(&workspace.serial_log) {
                let tail: Vec<&str> = serial_contents.lines().rev().take(60).collect();
                if !tail.is_empty() {
                    eprintln!(
                        "--- Guest serial log tail ({}) ---",
                        workspace.serial_log.display()
                    );
                    for line in tail.into_iter().rev() {
                        eprintln!("{line}");
                    }
                    eprintln!("--- End serial log tail ---");
                }
            }
        }
        (code, format!("exec_exit_{code}"))
    } else {
        if !args.json {
            println!("Press Ctrl+C to stop the VM...");
        }
        wait_for_shutdown_signal().await;
        (0, "signal_stop".to_string())
    };

    // Capture a bounded final guest logcat dump before stopping the VM.
    let logcat_lines = if !args.no_wait_adb && !args.no_adb_connect {
        capture_adb_logcat(&adb_serial).await
    } else {
        None
    };

    // Clean teardown.
    if !args.no_adb_connect {
        adb_disconnect(&adb_serial).await;
    }
    bridge.shutdown().await;
    if let Err(err) = backend.stop(&handle).await {
        warn!(vm_id = %vm_id, error = %err, "error stopping VM");
    }
    drop(cid_lease);

    // Archive console.log, vz-stderr.log, logcat.log, and run.json before cleaning overlays.
    let mut summary = RunSummary {
        id: vm_id.clone(),
        mode: "ephemeral_run".to_string(),
        image: image_arg,
        backend: backend.name().to_string(),
        ram_mb: args.ram.unwrap_or(bundle.default_ram_mb),
        cpus: args.cpus,
        offline: args.offline,
        restored_from_snapshot: false,
        started_at_unix,
        ended_at_unix: now_unix_secs(),
        duration_ms: started_at.elapsed().as_millis() as u64,
        boot_ready_ms,
        teardown_reason,
        exit_code: Some(exit_code),
        checkpoints: Vec::new(),
        archived_files: Vec::new(),
    };
    match archive_run_logs(
        &paths,
        &workspace.work_dir,
        &mut summary,
        logcat_lines.as_deref(),
        max_log_archives(),
    ) {
        Ok(dir) => info!(
            vm_id = %vm_id,
            archive = %dir.display(),
            files = ?summary.archived_files,
            "archived run logs"
        ),
        Err(err) => warn!(vm_id = %vm_id, error = %err, "failed to archive run logs"),
    }

    if args.keep_disks {
        info!(dir = %workspace.work_dir.display(), "keeping ephemeral overlay directory (--keep-disks)");
    } else if let Err(err) = workspace.cleanup() {
        warn!(dir = %workspace.work_dir.display(), error = %err, "failed to clean up overlay directory");
    }

    Ok(exit_code)
}

#[allow(clippy::too_many_arguments)]
fn archive_failed_boot(
    paths: &StoragePaths,
    workspace: &InstanceWorkspace,
    vm_id: &str,
    image_arg: &str,
    backend_name: &str,
    ram_mb: u32,
    cpus: u32,
    offline: bool,
    started_at_unix: u64,
    elapsed_ms: u64,
    logcat_lines: Option<&[String]>,
    keep_disks: bool,
) {
    let mut summary = RunSummary {
        id: vm_id.to_string(),
        mode: "ephemeral_run".to_string(),
        image: image_arg.to_string(),
        backend: backend_name.to_string(),
        ram_mb,
        cpus,
        offline,
        restored_from_snapshot: false,
        started_at_unix,
        ended_at_unix: now_unix_secs(),
        duration_ms: elapsed_ms,
        boot_ready_ms: elapsed_ms,
        teardown_reason: "boot_timeout".to_string(),
        exit_code: None,
        checkpoints: Vec::new(),
        archived_files: Vec::new(),
    };
    if let Ok(dir) = archive_run_logs(
        paths,
        &workspace.work_dir,
        &mut summary,
        logcat_lines,
        max_log_archives(),
    ) {
        info!(vm_id = %vm_id, archive = %dir.display(), "archived failed boot logs");
    }
    if !keep_disks {
        let _ = workspace.cleanup();
    }
}

async fn wait_for_boot_completed(
    agent_client: Option<&AgentClient>,
    adb_serial: Option<&str>,
    timeout: Duration,
    vm_id: &str,
) -> Result<()> {
    wait_for_boot_completed_with_adb(
        agent_client,
        adb_serial,
        "adb",
        timeout,
        Duration::from_millis(250),
        vm_id,
    )
    .await
}

async fn wait_for_boot_completed_with_adb(
    agent_client: Option<&AgentClient>,
    adb_serial: Option<&str>,
    adb_bin: &str,
    timeout: Duration,
    poll_interval: Duration,
    vm_id: &str,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut adb_connected = adb_serial.is_some();

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for sys.boot_completed=1 on VM '{vm_id}'");
        }

        let probe_timeout = remaining.min(Duration::from_secs(2));
        let mut agent_answered_not_ready = false;

        if let Some(client) = agent_client {
            if let Ok(Ok(AgentResponse::Pong { boot_completed, .. })) =
                tokio::time::timeout(probe_timeout, client.ping()).await
            {
                if boot_completed {
                    return Ok(());
                }
                agent_answered_not_ready = true;
            }
        }

        // Fall back to `adb shell getprop sys.boot_completed` while `slim-agentd` is still
        // starting or when running stock VirtIO images that do not ship `slim-agentd`.
        if !agent_answered_not_ready {
            if let Some(serial) = adb_serial {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    anyhow::bail!("timed out waiting for sys.boot_completed=1 on VM '{vm_id}'");
                }
                let adb_timeout = remaining.min(Duration::from_secs(2));
                if !adb_connected {
                    let connect_fut = Command::new(adb_bin).args(["connect", serial]).output();
                    if matches!(
                        tokio::time::timeout(adb_timeout, connect_fut).await,
                        Ok(Ok(out)) if out.status.success()
                    ) {
                        adb_connected = true;
                    }
                }
                let fut = Command::new(adb_bin)
                    .args(["-s", serial, "shell", "getprop", "sys.boot_completed"])
                    .output();
                match tokio::time::timeout(adb_timeout, fut).await {
                    Ok(Ok(out)) if out.status.success() => {
                        if String::from_utf8_lossy(&out.stdout).trim() == "1" {
                            return Ok(());
                        }
                    }
                    Ok(Ok(_)) => {
                        adb_connected = false;
                    }
                    _ => {}
                }
            }
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for sys.boot_completed=1 on VM '{vm_id}'");
        }
        tokio::time::sleep(poll_interval.min(remaining)).await;
    }
}

async fn capture_adb_logcat(adb_serial: &str) -> Option<Vec<String>> {
    let fut = Command::new("adb")
        .args(["-s", adb_serial, "logcat", "-d", "-t", "2000"])
        .output();
    if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(2), fut).await {
        if out.status.success() {
            let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(ToOwned::to_owned)
                .collect();
            if !lines.is_empty() {
                return Some(lines);
            }
        }
    }
    None
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub fn run_doctor(as_json: bool) -> Result<()> {
    let paths = StoragePaths::discover();
    let cow = probe_cow_support(&paths.cache_dir)?;

    let kvm_available = Path::new("/dev/kvm").exists()
        && std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok();

    let vhost_vsock_available = Path::new("/dev/vhost-vsock").exists()
        && std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/vhost-vsock")
            .is_ok();

    let vz_helper_path = VzBackend::with_defaults()
        .resolve_helper_bin()
        .ok()
        .map(|p| p.display().to_string());

    let report = DoctorReport {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        default_backend: BackendKind::Auto
            .resolve()
            .map(|b| b.to_string())
            .unwrap_or_else(|_| "unsupported".to_string()),
        kvm_available,
        vhost_vsock_available,
        crosvm_path: resolve_crosvm_bin().map(|p| p.display().to_string()),
        vz_helper_path,
        gvproxy_path: find_in_path("gvproxy").map(|p| p.display().to_string()),
        slirp_vhost_user_path: find_in_path("slirp-vhost-user").map(|p| p.display().to_string()),
        qemu_img_path: find_in_path("qemu-img").map(|p| p.display().to_string()),
        adb_path: find_in_path("adb").map(|p| p.display().to_string()),
        cow,
        cache_dir: paths.cache_dir.display().to_string(),
        runtime_dir: paths.runtime_dir.display().to_string(),
        logs_dir: paths.logs_dir().display().to_string(),
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("Slim Android Emulator — Host Diagnostics");
    println!("  OS / Arch:         {} / {}", report.os, report.arch);
    println!("  Default Backend:   {}", report.default_backend);
    println!("  /dev/kvm (r/w):    {}", yes_no(report.kvm_available));
    println!(
        "  /dev/vhost-vsock:  {}",
        yes_no(report.vhost_vsock_available)
    );
    println!(
        "  crosvm:            {}",
        report.crosvm_path.as_deref().unwrap_or("not found")
    );
    println!(
        "  slim-emu-vz:       {}",
        report.vz_helper_path.as_deref().unwrap_or("not found")
    );
    println!(
        "  gvproxy:           {}",
        report.gvproxy_path.as_deref().unwrap_or("not found")
    );
    println!(
        "  slirp-vhost-user:  {}",
        report
            .slirp_vhost_user_path
            .as_deref()
            .unwrap_or("not found")
    );
    println!(
        "  qemu-img:          {}",
        report.qemu_img_path.as_deref().unwrap_or("not found")
    );
    println!(
        "  adb:               {}",
        report.adb_path.as_deref().unwrap_or("not found")
    );
    println!(
        "  CoW Cloning:       recommended={} (apfs={}, reflink={}, qcow2={})",
        report.cow.recommended,
        yes_no(report.cow.apfs_clonefile),
        yes_no(report.cow.linux_reflink),
        yes_no(report.cow.qcow2_overlay)
    );
    println!("  Cache Dir:         {}", report.cache_dir);
    println!("  Runtime Dir:       {}", report.runtime_dir);
    println!("  Logs Dir:          {}", report.logs_dir);
    Ok(())
}

pub fn logs_list(as_json: bool) -> Result<()> {
    let paths = StoragePaths::discover();
    let runs = list_run_logs(&paths);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&runs)?);
        return Ok(());
    }
    if runs.is_empty() {
        println!(
            "No archived run logs found in {}",
            paths.logs_dir().display()
        );
        return Ok(());
    }
    for run in runs {
        let s = &run.summary;
        println!(
            "{}  mode={}  backend={}  snap={}  boot={}ms  dur={}ms  reason={}  files={:?}",
            s.id,
            s.mode,
            s.backend,
            s.restored_from_snapshot,
            s.boot_ready_ms,
            s.duration_ms,
            s.teardown_reason,
            s.archived_files
        );
    }
    Ok(())
}

pub fn logs_show(selector: &str, file: &str, tail: Option<usize>) -> Result<()> {
    let paths = StoragePaths::discover();
    let run = find_run_log(&paths, selector)
        .ok_or_else(|| anyhow::anyhow!("no archived run log matching '{selector}'"))?;

    let filename = match file {
        "console" | "console.log" => "console.log",
        "logcat" | "logcat.log" => "logcat.log",
        "vz-stderr" | "vz-stderr.log" => "vz-stderr.log",
        "crosvm-stderr" | "crosvm-stderr.log" => "crosvm-stderr.log",
        "summary" | "run.json" => "run.json",
        other => other,
    };

    let target = run.archive_dir.join(filename);
    let content = std::fs::read_to_string(&target).with_context(|| {
        format!(
            "archived file '{}' not found for {}",
            filename, run.summary.id
        )
    })?;

    if let Some(n) = tail {
        let lines: Vec<&str> = content.lines().collect();
        let start = lines.len().saturating_sub(n);
        for line in &lines[start..] {
            println!("{line}");
        }
    } else {
        print!("{content}");
        if !content.is_empty() && !content.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

pub fn logs_path(selector: &str) -> Result<()> {
    let paths = StoragePaths::discover();
    let run = find_run_log(&paths, selector)
        .ok_or_else(|| anyhow::anyhow!("no archived run log matching '{selector}'"))?;
    println!("{}", run.archive_dir.display());
    Ok(())
}

pub fn logs_prune(keep: usize) -> Result<()> {
    let paths = StoragePaths::discover();
    let removed = prune_run_logs(&paths, keep)?;
    println!("Pruned {removed} archived run log(s) (kept newest {keep}).");
    Ok(())
}

pub fn inspect_image(path_or_tag: &str, verify: bool, as_json: bool) -> Result<()> {
    let paths = StoragePaths::discover();
    let resolved = paths.resolve_image_path(path_or_tag);
    let bundle = ImageBundle::open(&resolved)
        .with_context(|| format!("failed to open image bundle at {}", resolved.display()))?;

    let checksums = if verify {
        Some(bundle.verify_checksums()?)
    } else {
        None
    };

    if as_json {
        let out = serde_json::json!({
            "bundle": bundle,
            "checksums": checksums,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!("Image Bundle: {}", bundle.root.display());
    println!("  Arch:           {}", bundle.arch);
    println!("  Kernel:         {}", bundle.kernel.display());
    println!(
        "  Initramfs:      {}",
        bundle
            .initramfs
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(none)".to_string())
    );
    println!("  Super (RO):     {}", bundle.super_img.display());
    println!("  Userdata Blank: {}", bundle.userdata_blank.display());
    println!(
        "  Metadata Blank: {}",
        bundle
            .metadata_blank
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(none)".to_string())
    );
    println!("  Default RAM:    {} MiB", bundle.default_ram_mb);
    println!("  Default Display: {}", bundle.default_display);
    println!(
        "  Manifest:       {}",
        if bundle.manifest.is_some() {
            "manifest.json"
        } else {
            "auto-detected (Cuttlefish/VirtIO layout)"
        }
    );
    if let Some(reports) = checksums {
        println!("  Checksums Verified ({} files):", reports.len());
        for r in reports {
            println!("    OK {} ({})", r.file, &r.sha256[..12]);
        }
    }
    Ok(())
}

pub fn init_manifest(dir: &Path, version: &str, api_level: u32, arch: Option<Arch>) -> Result<()> {
    let target_arch = match arch {
        Some(a) => a,
        None => Arch::host()?,
    };
    let manifest = generate_manifest(dir, version, api_level, target_arch)?;
    let out_path = dir.join("manifest.json");
    std::fs::write(&out_path, serde_json::to_string_pretty(&manifest)?)?;
    println!("Wrote {}", out_path.display());
    Ok(())
}

pub fn clone_disk_cmd(src: &Path, dst: &Path, strategy: CowStrategy) -> Result<()> {
    let cloned = clone_disk(src, dst, strategy)?;
    println!(
        "Cloned {} -> {} (method={}, format={:?})",
        src.display(),
        cloned.path.display(),
        cloned.method,
        cloned.format
    );
    Ok(())
}

pub fn image_pull(
    tag: &str,
    arch: Option<Arch>,
    source: Option<slim_storage::RegistrySource>,
    registry: Option<String>,
    opts: &slim_storage::PullOptions,
) -> Result<slim_storage::ImageBundle> {
    let paths = StoragePaths::discover();
    let target_arch = match arch {
        Some(a) => a,
        None => Arch::host()?,
    };
    let env_registry = std::env::var("SLIM_EMU_REGISTRY").ok();
    let registry_url =
        slim_storage::resolve_registry_url(source, registry.as_deref(), env_registry.as_deref());

    let bundle = slim_storage::pull_image_bundle_with_options(
        &paths,
        tag,
        target_arch,
        &registry_url,
        opts,
    )?;
    println!(
        "Pulled '{}' ({}) from {} into {}",
        tag,
        bundle.arch,
        registry_url,
        bundle.root.display()
    );
    Ok(bundle)
}

pub fn image_keygen(out: &Path) -> Result<()> {
    let kp = slim_storage::generate_signing_keypair(out)?;
    println!(
        "Wrote Ed25519 private key (0600): {}",
        kp.private_key_path.display()
    );
    println!("Public key (base64):              {}", kp.public_key_base64);
    println!();
    println!(
        "Keep the private key off-repo (e.g. ~/.config/slim-emu/release.key + password manager)."
    );
    println!(
        "Embed or export the public key via DEFAULT_IMAGE_PUBLIC_KEY or SLIM_EMU_IMAGE_PUBLIC_KEY."
    );
    Ok(())
}

pub fn image_sign(archive: &Path, key: &Path) -> Result<()> {
    let report = slim_storage::sign_image_archive(archive, key)?;
    println!("Signed {}", report.archive_path.display());
    println!("  SHA-256:    {}", report.sha256);
    println!("  Checksum:   {}", report.sha256_path.display());
    println!("  Signature:  {}", report.sig_path.display());
    println!("  Public Key: {}", report.public_key_base64);
    Ok(())
}

pub fn image_list(as_json: bool) -> Result<()> {
    let paths = StoragePaths::discover();
    let images = slim_storage::list_cached_images(&paths);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&images)?);
        return Ok(());
    }
    if images.is_empty() {
        println!("No cached images in {}.", paths.images_dir().display());
        return Ok(());
    }
    for img in images {
        println!(
            "{}  arch={}  version={}  path={}",
            img.tag,
            img.arch,
            img.version.as_deref().unwrap_or("unversioned"),
            img.path.display()
        );
    }
    Ok(())
}

pub fn image_remove(tag: &str) -> Result<()> {
    let paths = StoragePaths::discover();
    slim_storage::remove_cached_image(&paths, tag)?;
    println!("Removed cached image '{tag}'");
    Ok(())
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use slim_proto::{read_json_frame, write_json_frame, AgentRequest, AgentResponse};
    use tempfile::tempdir;
    use tokio::net::UnixListener;

    use super::*;

    async fn spawn_mock_agent(
        sock_path: &Path,
        ready_after_pings: usize,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(sock_path).unwrap();
        let pings = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let pings = Arc::clone(&pings);
                tokio::spawn(async move {
                    if let Ok(AgentRequest::Ping) = read_json_frame(&mut stream).await {
                        let count = pings.fetch_add(1, Ordering::SeqCst) + 1;
                        let resp = AgentResponse::Pong {
                            uptime_ms: 100,
                            boot_completed: count >= ready_after_pings,
                        };
                        let _ = write_json_frame(&mut stream, &resp).await;
                    }
                });
            }
        })
    }

    #[tokio::test]
    async fn wait_for_boot_completed_polls_agent_until_ready() {
        let dir = tempdir().unwrap();
        let sock = dir.path().join("agent.sock");
        let server = spawn_mock_agent(&sock, 3).await;

        let client = AgentClient::new(AgentEndpoint::from_unix_socket(&sock));
        let res = wait_for_boot_completed_with_adb(
            Some(&client),
            None,
            "adb",
            Duration::from_secs(2),
            Duration::from_millis(20),
            "vm-test-agent",
        )
        .await;

        server.abort();
        assert!(res.is_ok(), "expected boot completion, got: {res:?}");
    }

    #[tokio::test]
    async fn wait_for_boot_completed_times_out_when_never_ready() {
        let dir = tempdir().unwrap();
        let sock = dir.path().join("agent.sock");
        let server = spawn_mock_agent(&sock, usize::MAX).await;

        let client = AgentClient::new(AgentEndpoint::from_unix_socket(&sock));
        let err = wait_for_boot_completed_with_adb(
            Some(&client),
            None,
            "adb",
            Duration::from_millis(120),
            Duration::from_millis(20),
            "vm-test-timeout",
        )
        .await
        .unwrap_err();

        server.abort();
        assert!(
            err.to_string().contains("sys.boot_completed=1"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wait_for_boot_completed_falls_back_to_adb_when_agent_unavailable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let missing_sock = dir.path().join("missing-agent.sock");
        let counter_file = dir.path().join("adb_calls");
        let fake_adb = dir.path().join("fake-adb");

        let script = format!(
            "#!/usr/bin/env sh\n\
             set -eu\n\
             COUNT_FILE=\"{}\"\n\
             if [ \"${{1:-}}\" = \"connect\" ]; then\n\
               exit 0\n\
             fi\n\
             N=0\n\
             if [ -f \"$COUNT_FILE\" ]; then\n\
               N=$(cat \"$COUNT_FILE\")\n\
             fi\n\
             N=$((N + 1))\n\
             echo \"$N\" > \"$COUNT_FILE\"\n\
             if [ \"$N\" -ge 2 ]; then\n\
               echo \"1\"\n\
             else\n\
               echo \"\"\n\
             fi\n",
            counter_file.display()
        );
        std::fs::write(&fake_adb, script).unwrap();
        let mut perms = std::fs::metadata(&fake_adb).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_adb, perms).unwrap();

        let client = AgentClient::new(AgentEndpoint::from_unix_socket(&missing_sock));
        let res = wait_for_boot_completed_with_adb(
            Some(&client),
            Some("127.0.0.1:5555"),
            fake_adb.to_str().unwrap(),
            Duration::from_secs(2),
            Duration::from_millis(20),
            "vm-test-adb-fallback",
        )
        .await;

        assert!(
            res.is_ok(),
            "expected adb fallback to succeed, got: {res:?}"
        );
    }
}
