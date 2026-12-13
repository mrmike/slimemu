use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use slim_proto::{NetworkMode, PortForward};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::time::{sleep, Instant};
use tracing::{debug, info, warn};

use crate::types::{build_kernel_cmdline, default_boot_devices, VmConfig, VmHandle, VmmError};
use crate::{BoxedAsyncStream, VmmBackend};

/// Userspace rootless networking helper for Linux `crosvm` (Section 4.2 & Technical Risk #4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetHelperKind {
    /// Automatically detect `gvproxy` or `slirp-vhost-user` on `PATH`.
    Auto,
    /// `gvproxy` (gvisor-tap-vsock) exposing a `vhost-user-net` Unix socket with `10.0.2.2` host gateway.
    Gvproxy(PathBuf),
    /// Generic `vhost-user-net` daemon (e.g. `slirp-vhost-user` / `pasta` wrapper).
    VhostUserNet(PathBuf),
    /// Disable external helper (only allows `--offline` VMs unless host TAP is externally configured).
    None,
}

/// Configuration for [`CrosvmBackend`].
#[derive(Debug, Clone)]
pub struct CrosvmConfig {
    pub crosvm_bin: PathBuf,
    pub net_helper: NetHelperKind,
    pub disable_sandbox: bool,
    pub start_timeout: Duration,
}

impl Default for CrosvmConfig {
    fn default() -> Self {
        let crosvm_bin = resolve_crosvm_bin().unwrap_or_else(|| PathBuf::from("crosvm"));
        Self {
            crosvm_bin,
            net_helper: NetHelperKind::Auto,
            disable_sandbox: true,
            start_timeout: Duration::from_secs(15),
        }
    }
}

/// Locate the `crosvm` binary:
/// 1. Explicit `SLIM_EMU_CROSVM` environment variable
/// 2. Sibling `crosvm` binary bundled next to the current `slim-emu` / `slim-emud` executable
/// 3. `crosvm` on `PATH`
pub fn resolve_crosvm_bin() -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os("SLIM_EMU_CROSVM") {
        let path = PathBuf::from(env_path);
        if binary_exists(&path) {
            return Some(path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("crosvm");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    find_in_path("crosvm")
}

struct RunningCrosvm {
    child: Child,
    net_helper_child: Option<Child>,
    control_socket: PathBuf,
    vsock_cid: u32,
}

/// Linux KVM VMM backend driving `crosvm` directly from Rust (Section 4.2).
pub struct CrosvmBackend {
    config: CrosvmConfig,
    instances: Arc<Mutex<HashMap<String, RunningCrosvm>>>,
}

impl CrosvmBackend {
    pub fn new(config: CrosvmConfig) -> Self {
        Self {
            config,
            instances: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(CrosvmConfig::default())
    }

    /// Build the exact `crosvm run` argument vector for a given [`VmConfig`].
    ///
    /// Kept pure and public so callers and tests can inspect the exact VirtIO hardware contract.
    pub fn build_run_args(
        &self,
        cfg: &VmConfig,
        control_socket: &Path,
        net_socket: Option<&Path>,
        restore_snapshot: Option<&Path>,
    ) -> Vec<String> {
        let mut args = vec!["run".to_string()];

        if self.config.disable_sandbox {
            args.push("--disable-sandbox".to_string());
        }

        args.push("--mem".to_string());
        args.push(cfg.ram_mb.to_string());

        args.push("--cpus".to_string());
        args.push(cfg.cpus.to_string());

        args.push("--socket".to_string());
        args.push(control_socket.display().to_string());

        // VirtIO-GPU 2D headless scanout (Section 3.1 & 4.2).
        args.push("--gpu".to_string());
        args.push(format!(
            "backend=2d,displays=[[mode=windowed[{},{}],dpi=[{},{}]]]",
            cfg.display.width, cfg.display.height, cfg.display.dpi, cfg.display.dpi
        ));

        // VirtIO-console serial output routed to host log file.
        // Note: crosvm only supports `earlycon=true` on UART (`hardware=serial`),
        // rejecting it on `hardware=virtio-console`.
        args.push("--serial".to_string());
        args.push(format!(
            "type=file,hardware=virtio-console,path={},console=true",
            cfg.serial_log.display()
        ));

        // VirtIO block devices in canonical order: vda (RO super), vdb (RW userdata), vdc (RW metadata).
        for disk in cfg.disks.ordered() {
            args.push("--block".to_string());
            if disk.read_only {
                args.push(format!("path={},ro=true", disk.path.display()));
            } else {
                args.push(format!("path={}", disk.path.display()));
            }
        }

        // VirtIO-vsock with unique guest CID (>= 3).
        args.push("--vsock".to_string());
        args.push(format!("cid={}", cfg.vsock_cid));

        if !cfg.enable_balloon {
            args.push("--no-balloon".to_string());
        }

        // Rootless networking via vhost-user-net (omitted completely when `--offline` is set).
        if let Some(sock) = net_socket {
            args.push("--vhost-user".to_string());
            args.push(format!("net,socket={}", sock.display()));
        }

        if let Some(initramfs) = &cfg.initramfs {
            args.push("--initrd".to_string());
            args.push(initramfs.display().to_string());
        }

        if let Some(snap_path) = restore_snapshot {
            args.push("--restore".to_string());
            args.push(snap_path.display().to_string());
        }

        let cmdline = build_kernel_cmdline(cfg);
        args.push("--params".to_string());
        args.push(cmdline);

        // Positional kernel image path.
        args.push(cfg.kernel.display().to_string());
        args
    }

    fn verify_host_prerequisites(&self) -> Result<(), VmmError> {
        #[cfg(not(target_os = "linux"))]
        {
            Err(VmmError::UnsupportedPlatform(
                "crosvm backend requires Linux KVM".to_string(),
            ))
        }

        #[cfg(target_os = "linux")]
        {
            verify_kvm_at(Path::new("/dev/kvm"))?;
            verify_vhost_vsock_at(Path::new("/dev/vhost-vsock"))?;

            if !binary_exists(&self.config.crosvm_bin) {
                return Err(VmmError::MissingBinary {
                    binary: self.config.crosvm_bin.display().to_string(),
                    hint: "install crosvm or set SLIM_EMU_CROSVM=/path/to/crosvm".to_string(),
                });
            }
            Ok(())
        }
    }

    async fn spawn_net_helper_if_needed(
        &self,
        cfg: &VmConfig,
    ) -> Result<(Option<PathBuf>, Option<Child>), VmmError> {
        let port_forwards: &[PortForward] = match &cfg.network {
            NetworkMode::Offline => return Ok((None, None)),
            NetworkMode::Nat { port_forwards } => port_forwards,
        };

        let helper = match &self.config.net_helper {
            NetHelperKind::None => return Ok((None, None)),
            NetHelperKind::Gvproxy(p) => Some((true, p.clone())),
            NetHelperKind::VhostUserNet(p) => Some((false, p.clone())),
            NetHelperKind::Auto => {
                if let Some(p) = find_in_path("gvproxy") {
                    Some((true, p))
                } else {
                    find_in_path("slirp-vhost-user").map(|p| (false, p))
                }
            }
        };

        let Some((is_gvproxy, bin)) = helper else {
            warn!(
                vm_id = %cfg.id,
                "no rootless vhost-user-net helper (gvproxy / slirp-vhost-user) found on PATH; \
                 booting VM without virtio-net (pass --offline to silence)"
            );
            return Ok((None, None));
        };

        let net_socket = cfg.work_dir.join("vhost-net.sock");
        let _ = std::fs::remove_file(&net_socket);

        let mut cmd = Command::new(&bin);
        if is_gvproxy {
            cmd.arg("-listen-vfkit")
                .arg(format!("unix://{}", net_socket.display()));
            for pf in port_forwards {
                cmd.arg("-forward-sock").arg(format!(
                    "127.0.0.1:{}:192.168.127.2:{}",
                    pf.host_port, pf.guest_port
                ));
            }
        } else {
            cmd.arg("--socket").arg(&net_socket);
            for pf in port_forwards {
                cmd.arg("--port-forward")
                    .arg(format!("{}:{}", pf.host_port, pf.guest_port));
            }
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| VmmError::StartFailed {
            id: cfg.id.clone(),
            message: format!("failed to spawn rootless net helper {}: {e}", bin.display()),
        })?;

        wait_for_socket(
            &net_socket,
            &mut child,
            Duration::from_secs(5),
            "vhost-net socket",
        )
        .await?;

        Ok((Some(net_socket), Some(child)))
    }

    async fn launch(
        &self,
        mut cfg: VmConfig,
        restore_snap: Option<&Path>,
    ) -> Result<VmHandle, VmmError> {
        self.verify_host_prerequisites()?;
        tokio::fs::create_dir_all(&cfg.work_dir).await?;

        if let Some(patched_initramfs) = prepare_crosvm_initramfs(&cfg)? {
            cfg.initramfs = Some(patched_initramfs);
        }

        let control_socket = cfg.work_dir.join("crosvm.sock");
        let _ = std::fs::remove_file(&control_socket);

        let (net_socket, net_helper_child) = self.spawn_net_helper_if_needed(&cfg).await?;
        let args = self.build_run_args(&cfg, &control_socket, net_socket.as_deref(), restore_snap);

        debug!(vm_id = %cfg.id, bin = %self.config.crosvm_bin.display(), ?args, "spawning crosvm");

        let stderr_log = cfg.work_dir.join("crosvm-stderr.log");
        let stderr_file = std::fs::File::create(&stderr_log)?;

        let mut child = Command::new(&self.config.crosvm_bin)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| VmmError::StartFailed {
                id: cfg.id.clone(),
                message: format!("failed to spawn crosvm: {e}"),
            })?;

        let pid = child.id();

        if let Err(err) = wait_for_socket(
            &control_socket,
            &mut child,
            self.config.start_timeout,
            "crosvm control socket",
        )
        .await
        {
            let stderr_hint = std::fs::read_to_string(&stderr_log).unwrap_or_default();
            let _ = child.kill().await;
            if let Some(mut helper) = net_helper_child {
                let _ = helper.kill().await;
            }
            return Err(VmmError::StartFailed {
                id: cfg.id.clone(),
                message: format!("{err}; stderr: {}", stderr_hint.trim()),
            });
        }

        info!(vm_id = %cfg.id, ?pid, cid = cfg.vsock_cid, "crosvm VM started");

        let handle = VmHandle {
            id: cfg.id.clone(),
            backend: self.name().to_string(),
            pid,
            vsock_cid: Some(cfg.vsock_cid),
            control_socket: Some(control_socket.clone()),
            vsock_socket: None,
            work_dir: cfg.work_dir.clone(),
        };

        self.instances.lock().await.insert(
            cfg.id,
            RunningCrosvm {
                child,
                net_helper_child,
                control_socket,
                vsock_cid: cfg.vsock_cid,
            },
        );

        Ok(handle)
    }
}

#[async_trait]
impl VmmBackend for CrosvmBackend {
    fn name(&self) -> &'static str {
        "crosvm"
    }

    async fn start(&self, cfg: VmConfig) -> Result<VmHandle, VmmError> {
        self.launch(cfg, None).await
    }

    async fn save_snapshot(&self, handle: &VmHandle, out_dir: &Path) -> Result<(), VmmError> {
        let control_socket = {
            let guard = self.instances.lock().await;
            let inst = guard.get(&handle.id).ok_or_else(|| VmmError::UnknownVm {
                id: handle.id.clone(),
            })?;
            inst.control_socket.clone()
        };

        tokio::fs::create_dir_all(out_dir).await?;
        let snap_path = out_dir.join("vm.snap");

        let output = Command::new(&self.config.crosvm_bin)
            .arg("snapshot")
            .arg("take")
            .arg(&snap_path)
            .arg(&control_socket)
            .output()
            .await?;

        if !output.status.success() {
            return Err(VmmError::CommandFailed {
                action: "crosvm snapshot take".to_string(),
                message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        Ok(())
    }

    async fn suspend(&self, handle: &VmHandle) -> Result<(), VmmError> {
        let control_socket = {
            let guard = self.instances.lock().await;
            let inst = guard.get(&handle.id).ok_or_else(|| VmmError::UnknownVm {
                id: handle.id.clone(),
            })?;
            inst.control_socket.clone()
        };

        let output = Command::new(&self.config.crosvm_bin)
            .arg("suspend")
            .arg(&control_socket)
            .output()
            .await?;

        if !output.status.success() {
            return Err(VmmError::CommandFailed {
                action: "crosvm suspend".to_string(),
                message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        Ok(())
    }

    async fn resume(&self, handle: &VmHandle) -> Result<(), VmmError> {
        let control_socket = {
            let guard = self.instances.lock().await;
            let inst = guard.get(&handle.id).ok_or_else(|| VmmError::UnknownVm {
                id: handle.id.clone(),
            })?;
            inst.control_socket.clone()
        };

        let output = Command::new(&self.config.crosvm_bin)
            .arg("resume")
            .arg(&control_socket)
            .output()
            .await?;

        if !output.status.success() {
            return Err(VmmError::CommandFailed {
                action: "crosvm resume".to_string(),
                message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        Ok(())
    }

    async fn restore_snapshot(&self, cfg: VmConfig, snap_dir: &Path) -> Result<VmHandle, VmmError> {
        let snap_path = snap_dir.join("vm.snap");
        self.launch(cfg, Some(&snap_path)).await
    }

    async fn stop(&self, handle: &VmHandle) -> Result<(), VmmError> {
        let mut inst = {
            let mut guard = self.instances.lock().await;
            guard
                .remove(&handle.id)
                .ok_or_else(|| VmmError::UnknownVm {
                    id: handle.id.clone(),
                })?
        };

        // Try graceful crosvm stop via control socket first.
        let _ = Command::new(&self.config.crosvm_bin)
            .arg("stop")
            .arg(&inst.control_socket)
            .output()
            .await;

        let graceful = tokio::time::timeout(Duration::from_secs(5), inst.child.wait()).await;
        if graceful.is_err() {
            warn!(vm_id = %handle.id, "crosvm did not exit gracefully; sending SIGKILL");
            let _ = inst.child.kill().await;
            let _ = inst.child.wait().await;
        }

        if let Some(mut helper) = inst.net_helper_child {
            let _ = helper.kill().await;
            let _ = helper.wait().await;
        }

        let _ = std::fs::remove_file(&inst.control_socket);
        info!(vm_id = %handle.id, "crosvm VM stopped");
        Ok(())
    }

    async fn connect_vsock(
        &self,
        handle: &VmHandle,
        port: u32,
    ) -> Result<BoxedAsyncStream, VmmError> {
        let cid = {
            let guard = self.instances.lock().await;
            guard
                .get(&handle.id)
                .map(|i| i.vsock_cid)
                .or(handle.vsock_cid)
                .ok_or_else(|| VmmError::UnknownVm {
                    id: handle.id.clone(),
                })?
        };

        #[cfg(target_os = "linux")]
        {
            let stream = crate::vsock_linux::VsockStream::connect(cid, port).await?;
            Ok(Box::new(stream))
        }

        #[cfg(not(target_os = "linux"))]
        {
            let _ = (cid, port);
            Err(VmmError::UnsupportedPlatform(
                "crosvm AF_VSOCK is only supported on Linux".to_string(),
            ))
        }
    }
}

async fn wait_for_socket(
    path: &Path,
    child: &mut Child,
    timeout: Duration,
    label: &str,
) -> Result<(), VmmError> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            return Err(VmmError::CommandFailed {
                action: label.to_string(),
                message: format!("process exited prematurely with status {status}"),
            });
        }
        sleep(Duration::from_millis(50)).await;
    }
    Err(VmmError::Timeout {
        what: format!("{label} at {}", path.display()),
    })
}

pub fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn verify_kvm_at(kvm_path: &Path) -> Result<(), VmmError> {
    if !kvm_path.exists() {
        return Err(VmmError::KvmUnavailable(format!(
            "{} does not exist (enable KVM virtualization in BIOS/runner)",
            kvm_path.display()
        )));
    }
    if std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(kvm_path)
        .is_err()
    {
        return Err(VmmError::KvmUnavailable(format!(
            "current user lacks read/write access to {} (add user to 'kvm' group)",
            kvm_path.display()
        )));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn verify_vhost_vsock_at(vsock_path: &Path) -> Result<(), VmmError> {
    if !vsock_path.exists() {
        return Err(VmmError::VsockUnavailable(format!(
            "{} does not exist (load the kernel module with 'sudo modprobe vhost_vsock')",
            vsock_path.display()
        )));
    }
    if std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(vsock_path)
        .is_err()
    {
        return Err(VmmError::VsockUnavailable(format!(
            "current user lacks read/write access to {} \
             (add a udev rule such as 'KERNEL==\"vhost-vsock\", GROUP=\"kvm\", MODE=\"0660\"' \
             or run 'sudo chmod 0666 /dev/vhost-vsock' on ephemeral CI runners)",
            vsock_path.display()
        )));
    }
    Ok(())
}

const BOOTCONFIG_MAGIC: &[u8; 12] = b"#BOOTCONFIG\n";
const BOOTCONFIG_TRAILER_LEN: usize = 20;

/// Patch `androidboot.boot_devices` in a trailing Linux `#BOOTCONFIG\n` block if present.
///
/// Android `init` prioritizes `/proc/bootconfig` over `/proc/cmdline`, so an image built with
/// `androidboot.boot_devices = 40000000.pci` (macOS VZ) would otherwise override the `crosvm`
/// PCI slot list passed on the kernel command line.
fn prepare_crosvm_initramfs(cfg: &VmConfig) -> Result<Option<PathBuf>, VmmError> {
    let Some(initramfs_path) = &cfg.initramfs else {
        return Ok(None);
    };
    let raw = std::fs::read(initramfs_path)?;
    let target_boot_devices = cfg
        .extra_cmdline
        .iter()
        .find_map(|arg| arg.strip_prefix("androidboot.boot_devices="))
        .map(str::to_string)
        .unwrap_or_else(|| default_boot_devices(cfg.arch));

    let Some(patched) = patch_initramfs_bootconfig_bytes(&raw, &target_boot_devices) else {
        return Ok(None);
    };

    let out_path = cfg.work_dir.join("initramfs.img");
    std::fs::write(&out_path, patched)?;
    debug!(
        vm_id = %cfg.id,
        src = %initramfs_path.display(),
        dst = %out_path.display(),
        boot_devices = %target_boot_devices,
        "patched initramfs bootconfig androidboot.boot_devices for crosvm"
    );
    Ok(Some(out_path))
}

fn patch_initramfs_bootconfig_bytes(raw: &[u8], target_boot_devices: &str) -> Option<Vec<u8>> {
    if raw.len() < BOOTCONFIG_TRAILER_LEN || !raw.ends_with(BOOTCONFIG_MAGIC) {
        return None;
    }

    let trailer_start = raw.len() - BOOTCONFIG_TRAILER_LEN;
    let bc_size =
        u32::from_le_bytes(raw[trailer_start..trailer_start + 4].try_into().ok()?) as usize;
    if bc_size == 0 || bc_size > trailer_start {
        return None;
    }

    let bc_start = trailer_start - bc_size;
    let bc_raw = &raw[bc_start..trailer_start];
    let bc_trimmed = bc_raw
        .iter()
        .rposition(|&b| b != 0)
        .map(|i| &bc_raw[..=i])
        .unwrap_or(&[]);
    let bc_text = std::str::from_utf8(bc_trimmed).ok()?;

    let desired_line = format!("androidboot.boot_devices = \"{target_boot_devices}\"");
    let mut found = false;
    let mut changed = false;
    let mut new_lines: Vec<String> = Vec::new();
    for line in bc_text.lines() {
        if let Some((key, _)) = line.split_once('=') {
            if key.trim() == "androidboot.boot_devices" {
                found = true;
                if line.trim() != desired_line {
                    changed = true;
                }
                new_lines.push(desired_line.clone());
                continue;
            }
        }
        new_lines.push(line.to_string());
    }

    if !found || !changed {
        return None;
    }

    let mut new_bc_text = new_lines.join("\n");
    new_bc_text.push('\n');
    let mut bc_bytes = new_bc_text.into_bytes();
    let bc_rem = bc_bytes.len() % 4;
    if bc_rem != 0 {
        bc_bytes.resize(bc_bytes.len() + (4 - bc_rem), 0);
    }

    let ramdisks = &raw[..bc_start];
    let mut out = Vec::with_capacity(ramdisks.len() + 4 + bc_bytes.len() + BOOTCONFIG_TRAILER_LEN);
    out.extend_from_slice(ramdisks);
    let ram_rem = out.len() % 4;
    if ram_rem != 0 {
        out.resize(out.len() + (4 - ram_rem), 0);
    }

    let csum = bc_bytes
        .iter()
        .fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
    out.extend_from_slice(&bc_bytes);
    out.extend_from_slice(&(bc_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&csum.to_le_bytes());
    out.extend_from_slice(BOOTCONFIG_MAGIC);
    Some(out)
}

fn binary_exists(bin: &Path) -> bool {
    if bin.is_absolute() || bin.components().count() > 1 {
        bin.is_file()
    } else {
        bin.to_str().and_then(find_in_path).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DiskSpec, VmDisks};
    use slim_proto::{Arch, DiskFormat, DisplaySpec};

    fn test_vm_config(network: NetworkMode) -> VmConfig {
        VmConfig {
            id: "vm-linux-1".into(),
            arch: Arch::X86_64,
            ram_mb: 768,
            cpus: 2,
            display: DisplaySpec {
                width: 720,
                height: 1280,
                dpi: 320,
            },
            kernel: PathBuf::from("/images/bzImage"),
            initramfs: Some(PathBuf::from("/images/initramfs.img")),
            disks: VmDisks {
                super_img: DiskSpec {
                    path: PathBuf::from("/images/super.img"),
                    read_only: true,
                    format: DiskFormat::Raw,
                },
                userdata_img: DiskSpec {
                    path: PathBuf::from("/run/vm-1/userdata.img"),
                    read_only: false,
                    format: DiskFormat::Qcow2,
                },
                metadata_img: Some(DiskSpec {
                    path: PathBuf::from("/run/vm-1/metadata.img"),
                    read_only: false,
                    format: DiskFormat::Raw,
                }),
                extra_disks: Vec::new(),
            },
            network,
            guest_ip: None,
            vsock_cid: 7,
            work_dir: PathBuf::from("/run/vm-1"),
            serial_log: PathBuf::from("/run/vm-1/console.log"),
            enable_balloon: true,
            extra_cmdline: Vec::new(),
        }
    }

    #[test]
    fn build_run_args_offline_and_nat() {
        let backend = CrosvmBackend::with_defaults();
        let cfg_offline = test_vm_config(NetworkMode::Offline);
        let args =
            backend.build_run_args(&cfg_offline, Path::new("/run/vm-1/crosvm.sock"), None, None);

        assert_eq!(args[0], "run");
        assert!(args.contains(&"--mem".to_string()));
        assert!(args.contains(&"768".to_string()));
        assert!(args.contains(&"path=/images/super.img,ro=true".to_string()));
        assert!(args.contains(&"path=/run/vm-1/userdata.img".to_string()));
        assert!(args.contains(&"path=/run/vm-1/metadata.img".to_string()));
        assert!(args.contains(&"cid=7".to_string()));
        assert!(!args.contains(&"--vhost-user".to_string()));
        let serial_arg = args
            .iter()
            .find(|a| a.contains("hardware=virtio-console"))
            .expect("virtio-console serial arg should be present");
        assert!(serial_arg.contains("console=true"));
        assert!(!serial_arg.contains("earlycon"));
        assert_eq!(args.last().unwrap(), "/images/bzImage");

        let cfg_nat = test_vm_config(NetworkMode::default());
        let args_nat = backend.build_run_args(
            &cfg_nat,
            Path::new("/run/vm-1/crosvm.sock"),
            Some(Path::new("/run/vm-1/vhost-net.sock")),
            Some(Path::new("/cache/snap/vm.snap")),
        );
        assert!(args_nat.contains(&"net,socket=/run/vm-1/vhost-net.sock".to_string()));
        assert!(args_nat.contains(&"--restore".to_string()));
        assert!(args_nat.contains(&"/cache/snap/vm.snap".to_string()));
    }

    #[test]
    fn verify_vhost_vsock_reports_missing_and_permission_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("vhost-vsock-missing");
        let err = verify_vhost_vsock_at(&missing).expect_err("missing device should fail");
        match err {
            VmmError::VsockUnavailable(msg) => {
                assert!(
                    msg.contains("modprobe vhost_vsock"),
                    "unexpected msg: {msg}"
                );
            }
            other => panic!("expected VsockUnavailable, got {other:?}"),
        }

        let dev = dir.path().join("vhost-vsock");
        std::fs::write(&dev, b"").expect("create fake device file");
        verify_vhost_vsock_at(&dev).expect("readable/writable device should pass");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Root (uid 0) bypasses 0o000 DAC permissions, so only assert EACCES when non-root.
            let is_root = unsafe { libc::geteuid() == 0 };
            if !is_root {
                std::fs::set_permissions(&dev, std::fs::Permissions::from_mode(0o000))
                    .expect("chmod 000");
                let err = verify_vhost_vsock_at(&dev).expect_err("unreadable device should fail");
                match err {
                    VmmError::VsockUnavailable(msg) => {
                        assert!(
                            msg.contains("chmod 0666 /dev/vhost-vsock"),
                            "unexpected msg: {msg}"
                        );
                    }
                    other => panic!("expected VsockUnavailable, got {other:?}"),
                }
                let _ = std::fs::set_permissions(&dev, std::fs::Permissions::from_mode(0o600));
            }
        }
    }

    #[test]
    fn verify_kvm_reports_missing_device() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("kvm-missing");
        let err = verify_kvm_at(&missing).expect_err("missing kvm should fail");
        assert!(matches!(err, VmmError::KvmUnavailable(_)));
    }

    #[test]
    fn patch_initramfs_bootconfig_replaces_boot_devices_and_updates_checksum() {
        let ramdisk = b"fake-lz4-ramdisk-payload";
        let bc = "androidboot.hardware = cutf_cvm\nandroidboot.boot_devices = 40000000.pci\nandroidboot.selinux = permissive\n";
        let mut bc_bytes = bc.as_bytes().to_vec();
        while !bc_bytes.len().is_multiple_of(4) {
            bc_bytes.push(0);
        }
        let csum = bc_bytes
            .iter()
            .fold(0u32, |acc, &b| acc.wrapping_add(b as u32));

        let mut img = ramdisk.to_vec();
        img.extend_from_slice(&bc_bytes);
        img.extend_from_slice(&(bc_bytes.len() as u32).to_le_bytes());
        img.extend_from_slice(&csum.to_le_bytes());
        img.extend_from_slice(BOOTCONFIG_MAGIC);

        let target = default_boot_devices(Arch::X86_64);
        let patched = patch_initramfs_bootconfig_bytes(&img, &target)
            .expect("should patch mismatched boot_devices");

        assert!(patched.starts_with(ramdisk));
        assert!(patched.ends_with(BOOTCONFIG_MAGIC));

        let trailer_start = patched.len() - BOOTCONFIG_TRAILER_LEN;
        let new_size = u32::from_le_bytes(
            patched[trailer_start..trailer_start + 4]
                .try_into()
                .unwrap(),
        ) as usize;
        let new_csum = u32::from_le_bytes(
            patched[trailer_start + 4..trailer_start + 8]
                .try_into()
                .unwrap(),
        );
        assert_eq!(new_size % 4, 0);
        let new_bc_raw = &patched[trailer_start - new_size..trailer_start];
        let computed_csum = new_bc_raw
            .iter()
            .fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
        assert_eq!(new_csum, computed_csum);

        let new_bc_text = std::str::from_utf8(new_bc_raw)
            .unwrap()
            .trim_end_matches('\0');
        assert!(new_bc_text.contains("androidboot.hardware = cutf_cvm"));
        assert!(new_bc_text.contains(&format!("androidboot.boot_devices = \"{target}\"")));
        assert!(!new_bc_text.contains("40000000.pci"));

        // Re-running on already-patched bytes is a no-op.
        assert!(patch_initramfs_bootconfig_bytes(&patched, &target).is_none());
        // Plain initramfs without #BOOTCONFIG\n is untouched.
        assert!(patch_initramfs_bootconfig_bytes(ramdisk, &target).is_none());
    }
}
