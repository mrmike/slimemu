use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use slim_proto::{
    AcquireRequest, AgentRequest, AgentResponse, DaemonStatus, DiskFormat, DisplaySpec, LeaseInfo,
    NetworkMode, DEFAULT_CPUS, VSOCK_PORT_ADB, VSOCK_PORT_AGENT, VSOCK_PORT_STREAM,
};
use slim_storage::{
    archive_run_logs, clone_disk, host_os_version, max_log_archives, now_unix_secs,
    CheckpointStore, GoldenSnapshotMeta, GoldenSnapshotStore, ImageBundle, InstanceWorkspace,
    RunSummary, SnapshotKey,
};
use slim_vmm::{
    adb_connect, adb_disconnect, wait_for_vsock_port, AdbBridge, AgentClient, AgentEndpoint,
    CidAllocator, CidLease, DiskSpec, VmConfig, VmDisks, VmHandle, VmmBackend, VsockUnixBridge,
};
use tokio::sync::{Mutex, Notify};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::config::DaemonConfig;
use crate::reaper::is_pid_alive;

const GOLDEN_GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const GATEWAY_IP_STR: &str = "10.0.2.2";
const LEASE_IP_OCTET_MIN: u8 = 16;
const LEASE_IP_OCTET_MAX: u8 = 250;

const VZ_MAC_MODE_PROBE: u8 = 0;
const VZ_MAC_MODE_MAC_AND_IP: u8 = 1;
const VZ_MAC_MODE_IP_ONLY: u8 = 2;

struct IpPool {
    in_use: Arc<std::sync::Mutex<HashSet<u8>>>,
}

impl IpPool {
    fn new() -> Self {
        Self {
            in_use: Arc::new(std::sync::Mutex::new(HashSet::new())),
        }
    }

    fn allocate(&self) -> Result<IpLease> {
        let mut guard = self
            .in_use
            .lock()
            .map_err(|_| anyhow::anyhow!("IP pool lock poisoned"))?;
        for octet in LEASE_IP_OCTET_MIN..=LEASE_IP_OCTET_MAX {
            if guard.insert(octet) {
                return Ok(IpLease {
                    octet,
                    in_use: Arc::clone(&self.in_use),
                });
            }
        }
        bail!(
            "lease IPv4 pool exhausted (10.0.2.{LEASE_IP_OCTET_MIN}..=10.0.2.{LEASE_IP_OCTET_MAX})"
        )
    }
}

struct IpLease {
    octet: u8,
    in_use: Arc<std::sync::Mutex<HashSet<u8>>>,
}

impl IpLease {
    fn ip(&self) -> Ipv4Addr {
        Ipv4Addr::new(10, 0, 2, self.octet)
    }
}

impl Drop for IpLease {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.in_use.lock() {
            guard.remove(&self.octet);
        }
    }
}

struct ActiveLease {
    info: LeaseInfo,
    vm_config: VmConfig,
    handle: VmHandle,
    adb_bridge: AdbBridge,
    agent_bridge: VsockUnixBridge,
    stream_bridge: VsockUnixBridge,
    _cid_lease: CidLease,
    _ip_lease: Option<IpLease>,
    work_dir: PathBuf,
    started_at: Instant,
    boot_ready_ms: u64,
    idle_ttl: Duration,
    max_deadline: Instant,
    last_touched: Instant,
}

/// Core multi-session orchestrator managing leases, capacity governance, golden snapshots,
/// mid-session checkpoints, and orphan reaping.
pub struct LeaseManager {
    config: DaemonConfig,
    backend: Arc<dyn VmmBackend>,
    snapshots: GoldenSnapshotStore,
    cid_allocator: CidAllocator,
    ip_pool: IpPool,
    vz_guest_mac_mode: AtomicU8,
    leases: Mutex<HashMap<String, ActiveLease>>,
    capacity_notify: Notify,
}

impl LeaseManager {
    pub fn new(config: DaemonConfig, backend: Arc<dyn VmmBackend>) -> Self {
        let snapshots = GoldenSnapshotStore::new(config.paths.clone());
        let cid_allocator = CidAllocator::new(config.paths.cids_dir());
        Self {
            config,
            backend,
            snapshots,
            cid_allocator,
            ip_pool: IpPool::new(),
            vz_guest_mac_mode: AtomicU8::new(VZ_MAC_MODE_PROBE),
            leases: Mutex::new(HashMap::new()),
            capacity_notify: Notify::new(),
        }
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.config
    }

    /// Return current orchestrator resource usage and capacity metrics.
    pub async fn status(&self) -> DaemonStatus {
        let guard = self.leases.lock().await;
        let used_ram_mb: u32 = guard.values().map(|l| l.info.ram_mb).sum();
        DaemonStatus {
            pid: std::process::id(),
            socket_path: self.config.socket_path.display().to_string(),
            active_leases: guard.len(),
            max_instances: self.config.max_instances,
            used_ram_mb,
            max_total_ram_mb: self.config.max_total_ram_mb,
            golden_snapshots: self.snapshots.count(),
        }
    }

    pub async fn list(&self) -> Vec<LeaseInfo> {
        let guard = self.leases.lock().await;
        let mut out: Vec<LeaseInfo> = guard.values().map(|l| l.info.clone()).collect();
        out.sort_by_key(|a| a.created_at_unix);
        out
    }

    pub async fn inspect(&self, lease_id: &str) -> Result<LeaseInfo> {
        let guard = self.leases.lock().await;
        guard
            .get(lease_id)
            .map(|l| l.info.clone())
            .ok_or_else(|| anyhow::anyhow!("unknown lease '{lease_id}'"))
    }

    pub async fn touch(&self, lease_id: &str) -> Result<()> {
        let mut guard = self.leases.lock().await;
        let lease = guard
            .get_mut(lease_id)
            .ok_or_else(|| anyhow::anyhow!("unknown lease '{lease_id}'"))?;
        lease.last_touched = Instant::now();
        lease.info.expires_at_unix = now_unix_secs() + lease.idle_ttl.as_secs();
        Ok(())
    }

    /// Wait until host capacity permits another VM of `ram_mb`, honoring `wait_timeout_secs`.
    async fn wait_for_capacity(&self, ram_mb: u32, wait_timeout_secs: u64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(wait_timeout_secs);
        loop {
            // Reap any dead/expired leases opportunistically before checking capacity.
            self.reap_expired().await;

            {
                let guard = self.leases.lock().await;
                let active = guard.len();
                let used_ram: u32 = guard.values().map(|l| l.info.ram_mb).sum();
                if active < self.config.max_instances
                    && used_ram.saturating_add(ram_mb) <= self.config.max_total_ram_mb
                {
                    return Ok(());
                }
            }

            if wait_timeout_secs == 0 || Instant::now() >= deadline {
                let st = self.status().await;
                bail!(
                    "capacity exhausted ({}/{} instances, {}/{} MiB RAM in use)",
                    st.active_leases,
                    st.max_instances,
                    st.used_ram_mb,
                    st.max_total_ram_mb
                );
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(
                remaining.min(Duration::from_millis(500)),
                self.capacity_notify.notified(),
            )
            .await;
        }
    }

    /// Acquire an exclusive emulator lease, restoring from a local golden snapshot when available
    /// and falling back transparently to fast cold boot (Section 5).
    pub async fn acquire(&self, req: AcquireRequest) -> Result<LeaseInfo> {
        let image_path = self.config.paths.resolve_image_path(&req.image);
        let bundle = ImageBundle::open(&image_path)
            .with_context(|| format!("failed to open image '{}'", req.image))?;

        let ram_mb = req.ram_mb.unwrap_or(bundle.default_ram_mb);
        let cpus = req.cpus.unwrap_or(DEFAULT_CPUS);
        let display = req.display.unwrap_or(bundle.default_display);

        self.wait_for_capacity(ram_mb, req.wait_timeout_secs)
            .await?;

        let started_at = Instant::now();
        let lease_id = format!("lease-{}", &Uuid::new_v4().to_string()[..8]);
        let cid_lease = self.cid_allocator.allocate()?;
        let ip_lease = if req.offline {
            None
        } else {
            Some(self.ip_pool.allocate()?)
        };
        let guest_ip = ip_lease.as_ref().map(IpLease::ip);
        let fingerprint = bundle.fingerprint()?;
        let snap_key = SnapshotKey::compute_for_vm(
            &fingerprint,
            &host_os_version(),
            bundle.arch,
            ram_mb,
            cpus,
            display,
            req.offline,
        );

        let work_dir = self.config.paths.instances_dir().join(&lease_id);
        let serial_log = work_dir.join("console.log");

        let network = if req.offline {
            NetworkMode::Offline
        } else {
            NetworkMode::default()
        };

        let mut restored_from_snapshot = false;
        let (vm_cfg, handle) = if req.use_golden_snapshot {
            if let Some(golden) = self.snapshots.lookup(&snap_key) {
                info!(lease_id = %lease_id, snapshot = %snap_key.0, ?guest_ip, "restoring lease from golden snapshot");
                let (ud, md) = self.snapshots.clone_disks_for_restore(
                    &golden,
                    &work_dir,
                    self.config.cow_strategy,
                )?;
                let cfg = build_vm_config(
                    &lease_id,
                    &bundle,
                    ram_mb,
                    cpus,
                    display,
                    ud.path,
                    ud.format,
                    md.map(|m| (m.path, m.format)),
                    network.clone(),
                    guest_ip,
                    cid_lease.cid(),
                    work_dir.clone(),
                    serial_log.clone(),
                );
                match self
                    .backend
                    .restore_snapshot(cfg.clone(), &golden.vm_state_dir)
                    .await
                {
                    Ok(h) => {
                        restored_from_snapshot = true;
                        (cfg, h)
                    }
                    Err(err) => {
                        warn!(
                            lease_id = %lease_id,
                            snapshot = %snap_key.0,
                            error = %err,
                            "golden snapshot restore failed; invalidating snapshot and falling back to cold boot"
                        );
                        let _ = self.snapshots.invalidate(&snap_key);
                        self.cold_boot_instance(
                            &lease_id,
                            &bundle,
                            ram_mb,
                            cpus,
                            display,
                            network,
                            guest_ip,
                            cid_lease.cid(),
                        )
                        .await?
                    }
                }
            } else {
                self.cold_boot_instance(
                    &lease_id,
                    &bundle,
                    ram_mb,
                    cpus,
                    display,
                    network,
                    guest_ip,
                    cid_lease.cid(),
                )
                .await?
            }
        } else {
            self.cold_boot_instance(
                &lease_id,
                &bundle,
                ram_mb,
                cpus,
                display,
                network,
                guest_ip,
                cid_lease.cid(),
            )
            .await?
        };

        // Start ADB TCP->vsock bridge (:5555), agent Unix->vsock bridge (:7000), and stream bridge (:7001).
        let adb_bridge = AdbBridge::start(Arc::clone(&self.backend), handle.clone(), 0).await?;
        let agent_socket = work_dir.join("agent.sock");
        let agent_bridge = VsockUnixBridge::start(
            Arc::clone(&self.backend),
            handle.clone(),
            &agent_socket,
            VSOCK_PORT_AGENT,
        )
        .await?;
        let stream_socket = work_dir.join("stream.sock");
        let stream_bridge = VsockUnixBridge::start(
            Arc::clone(&self.backend),
            handle.clone(),
            &stream_socket,
            VSOCK_PORT_STREAM,
        )
        .await?;

        if !self.config.skip_guest_probes {
            let _ = wait_for_vsock_port(
                self.backend.as_ref(),
                &handle,
                VSOCK_PORT_ADB,
                self.config.boot_timeout,
            )
            .await;

            let _ = adb_connect(&adb_bridge.adb_serial()).await;

            // Post-boot / post-restore clock sync over vsock :7000 + Android TIME_SET broadcast.
            let client = AgentClient::new(AgentEndpoint::from_unix_socket(&agent_socket));
            sync_guest_clock(&client, &adb_bridge.adb_serial(), &lease_id).await;

            if !restored_from_snapshot {
                let remaining = self
                    .config
                    .boot_timeout
                    .saturating_sub(started_at.elapsed());
                wait_for_boot_completed(
                    Some(&client),
                    Some(&adb_bridge.adb_serial()),
                    remaining.max(Duration::from_secs(10)),
                    &lease_id,
                )
                .await;
                let _ = exec_guest_shell(
                    Some(&client),
                    Some(&adb_bridge.adb_serial()),
                    GUEST_PREPARE_AWAKE_CMD,
                    Duration::from_secs(3),
                )
                .await;
                ensure_awake_and_unlocked(
                    Some(&client),
                    Some(&adb_bridge.adb_serial()),
                    Duration::from_secs(10),
                    2,
                )
                .await;
                sync_guest_clock(&client, &adb_bridge.adb_serial(), &lease_id).await;
                clear_guest_logcat(Some(&client), Some(&adb_bridge.adb_serial())).await;
            } else {
                if !req.offline && self.backend.name() == "vz" {
                    if let Some(ip) = vm_cfg.guest_ip {
                        self.refresh_restored_guest_network(
                            &lease_id,
                            &client,
                            &adb_bridge.adb_serial(),
                            ip,
                        )
                        .await;
                    }
                }

                ensure_awake_and_unlocked(
                    Some(&client),
                    Some(&adb_bridge.adb_serial()),
                    Duration::from_secs(5),
                    1,
                )
                .await;
                clear_guest_logcat(Some(&client), Some(&adb_bridge.adb_serial())).await;
            }
        }

        let idle_ttl = req
            .idle_ttl_secs
            .map(Duration::from_secs)
            .unwrap_or(self.config.default_idle_ttl);
        let max_ttl = req
            .max_lease_ttl_secs
            .map(Duration::from_secs)
            .unwrap_or(self.config.default_max_lease_ttl);

        let now = now_unix_secs();
        let info = LeaseInfo {
            lease_id: lease_id.clone(),
            image: req.image,
            backend: self.backend.name().to_string(),
            adb_serial: adb_bridge.adb_serial(),
            adb_port: adb_bridge.port(),
            agent_socket: agent_socket.display().to_string(),
            stream_socket: Some(stream_socket.display().to_string()),
            vsock_cid: handle.vsock_cid,
            ram_mb,
            owner_pid: req.owner_pid,
            restored_from_snapshot,
            created_at_unix: now,
            expires_at_unix: now + idle_ttl.as_secs(),
            checkpoints: Vec::new(),
        };

        let boot_ready_ms = started_at.elapsed().as_millis() as u64;
        let active = ActiveLease {
            info: info.clone(),
            vm_config: vm_cfg,
            handle,
            adb_bridge,
            agent_bridge,
            stream_bridge,
            _cid_lease: cid_lease,
            _ip_lease: ip_lease,
            work_dir,
            started_at,
            boot_ready_ms,
            idle_ttl,
            max_deadline: Instant::now() + max_ttl,
            last_touched: Instant::now(),
        };

        self.leases.lock().await.insert(lease_id, active);
        Ok(info)
    }

    async fn refresh_restored_guest_network(
        &self,
        lease_id: &str,
        client: &AgentClient,
        adb_serial: &str,
        lease_ip: Ipv4Addr,
    ) {
        let orig_mac = exec_guest_shell(
            Some(client),
            Some(adb_serial),
            "cat /sys/class/net/eth0/address",
            Duration::from_secs(2),
        )
        .await
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

        let mode = self.vz_guest_mac_mode.load(Ordering::Relaxed);
        if mode != VZ_MAC_MODE_IP_ONLY {
            if let Some(ref old_mac) = orig_mac {
                let lease_mac = generate_lease_mac();
                let cmd = format!(
                    "ip link set dev eth0 down && ip addr flush dev eth0 && ip link set dev eth0 address {lease_mac} && ip link set dev eth0 up"
                );
                let _ =
                    exec_guest_shell(Some(client), Some(adb_serial), &cmd, Duration::from_secs(3))
                        .await;

                let got_ip = wait_for_guest_eth0_ip(
                    Some(client),
                    Some(adb_serial),
                    Some(lease_ip),
                    Duration::from_secs(5),
                )
                .await;

                if got_ip == Some(lease_ip) {
                    let ping_ok =
                        probe_guest_gateway(Some(client), Some(adb_serial), Duration::from_secs(3))
                            .await;

                    if ping_ok {
                        record_vz_mac_probe_result(&self.vz_guest_mac_mode, true);
                        info!(
                            lease_id = %lease_id,
                            guest_ip = %lease_ip,
                            guest_mac = %lease_mac,
                            "refreshed restored VZ lease network with unique MAC and IPv4"
                        );
                        return;
                    }
                }

                warn!(
                    lease_id = %lease_id,
                    guest_ip = %lease_ip,
                    %lease_mac,
                    %old_mac,
                    "guest MAC change did not pass unicast connectivity probe; reverting to original MAC with unique IPv4"
                );
                record_vz_mac_probe_result(&self.vz_guest_mac_mode, false);

                let revert_cmd = format!(
                    "ip link set dev eth0 down && ip addr flush dev eth0 && ip link set dev eth0 address {old_mac} && ip link set dev eth0 up"
                );
                let _ = exec_guest_shell(
                    Some(client),
                    Some(adb_serial),
                    &revert_cmd,
                    Duration::from_secs(3),
                )
                .await;
            } else {
                let _ = exec_guest_shell(
                    Some(client),
                    Some(adb_serial),
                    "ip link set dev eth0 down && ip addr flush dev eth0 && sleep 0.2 && ip link set dev eth0 up",
                    Duration::from_secs(3),
                )
                .await;
            }
        } else {
            let _ = exec_guest_shell(
                Some(client),
                Some(adb_serial),
                "ip link set dev eth0 down && ip addr flush dev eth0 && sleep 0.2 && ip link set dev eth0 up",
                Duration::from_secs(3),
            )
            .await;
        }

        let got_ip = wait_for_guest_eth0_ip(
            Some(client),
            Some(adb_serial),
            Some(lease_ip),
            Duration::from_secs(5),
        )
        .await;

        if got_ip != Some(lease_ip) {
            warn!(
                lease_id = %lease_id,
                expected_ip = %lease_ip,
                ?got_ip,
                "DHCP did not assign expected unique lease IP in time; applying static fallback"
            );
            let fallback_cmd = format!(
                "ip addr replace {lease_ip}/24 dev eth0 && ip link set dev eth0 up && ip route replace default via {GATEWAY_IP_STR} dev eth0"
            );
            let _ = exec_guest_shell(
                Some(client),
                Some(adb_serial),
                &fallback_cmd,
                Duration::from_secs(3),
            )
            .await;
        }

        let ping_ok =
            probe_guest_gateway(Some(client), Some(adb_serial), Duration::from_secs(2)).await;
        info!(
            lease_id = %lease_id,
            guest_ip = %lease_ip,
            ping_ok,
            "refreshed restored VZ lease network with unique IPv4"
        );
    }

    #[allow(clippy::too_many_arguments)]
    async fn cold_boot_instance(
        &self,
        lease_id: &str,
        bundle: &ImageBundle,
        ram_mb: u32,
        cpus: u32,
        display: DisplaySpec,
        network: NetworkMode,
        guest_ip: Option<Ipv4Addr>,
        cid: u32,
    ) -> Result<(VmConfig, VmHandle)> {
        let ws = InstanceWorkspace::prepare(
            &self.config.paths,
            bundle,
            lease_id,
            self.config.cow_strategy,
        )?;
        let cfg = build_vm_config(
            lease_id,
            bundle,
            ram_mb,
            cpus,
            display,
            ws.userdata.path,
            ws.userdata.format,
            ws.metadata.map(|m| (m.path, m.format)),
            network,
            guest_ip,
            cid,
            ws.work_dir,
            ws.serial_log,
        );
        let handle = self.backend.start(cfg.clone()).await?;
        Ok((cfg, handle))
    }

    /// Generate a local golden snapshot for `image` (one-time full cold boot -> unlock -> save -> stop, Section 5).
    pub async fn prewarm_golden(
        &self,
        image: &str,
        ram_mb: Option<u32>,
        cpus: Option<u32>,
        display: Option<DisplaySpec>,
        offline: bool,
    ) -> Result<(String, PathBuf)> {
        let image_path = self.config.paths.resolve_image_path(image);
        let bundle = ImageBundle::open(&image_path)?;
        let ram = ram_mb.unwrap_or(bundle.default_ram_mb);
        let cpus = cpus.unwrap_or(DEFAULT_CPUS);
        let disp = display.unwrap_or(bundle.default_display);
        let fingerprint = bundle.fingerprint()?;
        let os_ver = host_os_version();
        let key = SnapshotKey::compute_for_vm(
            &fingerprint,
            &os_ver,
            bundle.arch,
            ram,
            cpus,
            disp,
            offline,
        );

        let (network, guest_ip) = if offline {
            (NetworkMode::Offline, None)
        } else {
            (NetworkMode::default(), Some(GOLDEN_GUEST_IP))
        };

        let temp_id = format!("golden-{}", &Uuid::new_v4().to_string()[..8]);
        let cid_lease = self.cid_allocator.allocate()?;
        let started_at_unix = now_unix_secs();
        let boot_started = Instant::now();
        let (cfg, handle) = self
            .cold_boot_instance(
                &temp_id,
                &bundle,
                ram,
                cpus,
                disp,
                network,
                guest_ip,
                cid_lease.cid(),
            )
            .await?;

        let result: Result<(String, PathBuf)> = async {
            if !self.config.skip_guest_probes {
                wait_for_vsock_port(
                    self.backend.as_ref(),
                    &handle,
                    VSOCK_PORT_ADB,
                    self.config.boot_timeout,
                )
                .await
                .context("timed out waiting for guest ADB vsock during golden prewarm")?;

                // Probe `slim-agentd` (:7000) so custom SlimEmu images can report boot status
                // and run shell commands over vsock without an intermediate ADB bridge.
                let has_agent = wait_for_vsock_port(
                    self.backend.as_ref(),
                    &handle,
                    VSOCK_PORT_AGENT,
                    self.config.boot_timeout.min(Duration::from_secs(10)),
                )
                .await
                .is_ok();

                let agent_client = has_agent.then(|| {
                    AgentClient::new(AgentEndpoint::from_vmm(
                        Arc::clone(&self.backend),
                        handle.clone(),
                    ))
                });

                let temp_adb = if !has_agent {
                    match AdbBridge::start(Arc::clone(&self.backend), handle.clone(), 0).await {
                        Ok(bridge) => {
                            let _ = adb_connect(&bridge.adb_serial()).await;
                            Some(bridge)
                        }
                        Err(err) => {
                            warn!(error = %err, "failed to start temporary ADB bridge for prewarm");
                            None
                        }
                    }
                } else {
                    None
                };
                let temp_serial = temp_adb.as_ref().map(AdbBridge::adb_serial);

                // Wait for full Android boot completion (`sys.boot_completed == 1`) before
                // snapshotting so restored leases wake up ready with zero boot contention.
                let remaining = self
                    .config
                    .boot_timeout
                    .saturating_sub(boot_started.elapsed());
                wait_for_boot_completed(
                    agent_client.as_ref(),
                    temp_serial.as_deref(),
                    remaining.max(Duration::from_secs(10)),
                    &key.0,
                )
                .await;

                // Wait briefly for eth0 DHCP address when online.
                if !offline {
                    let _ = exec_guest_shell(
                        agent_client.as_ref(),
                        temp_serial.as_deref(),
                        "ip link set dev eth0 up 2>/dev/null || true",
                        Duration::from_secs(2),
                    )
                    .await;
                    let _ = wait_for_guest_eth0_ip(
                        agent_client.as_ref(),
                        temp_serial.as_deref(),
                        None,
                        Duration::from_secs(10),
                    )
                    .await;
                }

                // Disable animations & screen timeout, then verify lock screen is dismissed
                // across two consecutive checks before freezing VM memory.
                let _ = exec_guest_shell(
                    agent_client.as_ref(),
                    temp_serial.as_deref(),
                    GUEST_PREPARE_AWAKE_CMD,
                    Duration::from_secs(3),
                )
                .await;

                ensure_awake_and_unlocked(
                    agent_client.as_ref(),
                    temp_serial.as_deref(),
                    Duration::from_secs(10),
                    2,
                )
                .await;

                // Clear boot-time logcat/crash buffers so golden snapshots start clean.
                clear_guest_logcat(agent_client.as_ref(), temp_serial.as_deref()).await;

                if let Some(bridge) = temp_adb {
                    adb_disconnect(&bridge.adb_serial()).await;
                    bridge.shutdown().await;
                }

                // Brief settle so SystemUI and SlimUiBridge finish post-boot quiescing.
                tokio::time::sleep(Duration::from_secs(2)).await;
            }

            let staging_state = cfg.work_dir.join("golden_state");
            self.backend.suspend(&handle).await?;
            self.backend.save_snapshot(&handle, &staging_state).await?;

            let meta = GoldenSnapshotMeta {
                key: key.0.clone(),
                image_fingerprint: fingerprint,
                host_os: std::env::consts::OS.to_string(),
                host_os_version: os_ver,
                arch: bundle.arch,
                ram_mb: ram,
                display: disp,
                created_at_unix: now_unix_secs(),
            };

            let entry = self.snapshots.commit(
                &key,
                meta,
                &staging_state,
                &cfg.disks.userdata_img.path,
                cfg.disks.metadata_img.as_ref().map(|d| d.path.as_path()),
                self.config.cow_strategy,
            )?;

            info!(key = %key.0, dir = %entry.dir.display(), "committed local golden snapshot");
            Ok((key.0.clone(), entry.dir))
        }
        .await;

        let _ = self.backend.stop(&handle).await;

        let result = match result {
            Ok(ok) => Ok(ok),
            Err(err) => {
                let mut summary = RunSummary {
                    id: temp_id.clone(),
                    mode: "golden_prewarm".to_string(),
                    image: image.to_string(),
                    backend: handle.backend.clone(),
                    ram_mb: ram,
                    cpus,
                    offline,
                    restored_from_snapshot: false,
                    started_at_unix,
                    ended_at_unix: now_unix_secs(),
                    duration_ms: boot_started.elapsed().as_millis() as u64,
                    boot_ready_ms: 0,
                    teardown_reason: "prewarm_failed".to_string(),
                    exit_code: None,
                    checkpoints: Vec::new(),
                    archived_files: Vec::new(),
                };
                let archive_hint = match archive_run_logs(
                    &self.config.paths,
                    &cfg.work_dir,
                    &mut summary,
                    None,
                    max_log_archives(),
                ) {
                    Ok(dir) => {
                        info!(
                            vm_id = %temp_id,
                            archive = %dir.display(),
                            files = ?summary.archived_files,
                            "archived failed prewarm logs"
                        );
                        format!(" (logs archived at {})", dir.display())
                    }
                    Err(archive_err) => {
                        warn!(
                            vm_id = %temp_id,
                            error = %archive_err,
                            "failed to archive prewarm logs"
                        );
                        String::new()
                    }
                };

                let console_tail = read_log_tail(&cfg.serial_log, 20)
                    .or_else(|| read_log_tail(&cfg.work_dir.join("crosvm-stderr.log"), 20));
                let enriched = match console_tail {
                    Some(tail) => {
                        anyhow::anyhow!("{err}{archive_hint}\n--- guest log tail ---\n{tail}")
                    }
                    None => anyhow::anyhow!("{err}{archive_hint}"),
                };
                Err(enriched)
            }
        };

        let _ = std::fs::remove_dir_all(&cfg.work_dir);
        drop(cid_lease);
        result
    }

    /// Save a named mid-session checkpoint (VM memory state + CoW disks) for a leased VM.
    pub async fn checkpoint_save(&self, lease_id: &str, name: &str) -> Result<PathBuf> {
        let mut guard = self.leases.lock().await;
        let lease = guard
            .get_mut(lease_id)
            .ok_or_else(|| anyhow::anyhow!("unknown lease '{lease_id}'"))?;

        let cp_dir = CheckpointStore::checkpoint_dir(&lease.work_dir, name);
        let vm_state_dir = cp_dir.join("vm_state");
        self.backend.suspend(&lease.handle).await?;
        let save_result: Result<_> = async {
            self.backend
                .save_snapshot(&lease.handle, &vm_state_dir)
                .await?;

            let entry = CheckpointStore::save_disks(
                &lease.work_dir,
                name,
                &lease.vm_config.disks.userdata_img.path,
                lease
                    .vm_config
                    .disks
                    .metadata_img
                    .as_ref()
                    .map(|m| m.path.as_path()),
                self.config.cow_strategy,
            )?;
            Ok(entry)
        }
        .await;
        let resume_res = self.backend.resume(&lease.handle).await;
        let entry = save_result?;
        resume_res?;

        lease.info.checkpoints = CheckpointStore::list(&lease.work_dir);
        lease.last_touched = Instant::now();

        if !self.config.skip_guest_probes {
            // `save_snapshot` severs active vsock connections before pausing the VM; refresh the
            // host adb connection so `ANDROID_SERIAL` does not stay marked `offline`.
            let _ = wait_for_vsock_port(
                self.backend.as_ref(),
                &lease.handle,
                VSOCK_PORT_ADB,
                Duration::from_secs(5),
            )
            .await;
            adb_disconnect(&lease.info.adb_serial).await;
            let _ = adb_connect(&lease.info.adb_serial).await;
        }

        info!(lease_id, checkpoint = name, "saved mid-session checkpoint");
        Ok(entry.dir)
    }

    /// Roll back a leased VM to a named mid-session checkpoint while preserving its `ANDROID_SERIAL`
    /// and `agent_socket`.
    pub async fn checkpoint_rollback(&self, lease_id: &str, name: &str) -> Result<PathBuf> {
        let mut guard = self.leases.lock().await;
        let lease = guard
            .get_mut(lease_id)
            .ok_or_else(|| anyhow::anyhow!("unknown lease '{lease_id}'"))?;

        let entry = CheckpointStore::lookup(&lease.work_dir, name).ok_or_else(|| {
            anyhow::anyhow!("checkpoint '{name}' not found on lease '{lease_id}'")
        })?;

        // Stop current running VM, replace mutable disks with fresh CoW clones from checkpoint,
        // restore VM memory state, and swap bridge handles atomically.
        self.backend.stop(&lease.handle).await?;

        clone_disk(
            &entry.userdata_img,
            &lease.vm_config.disks.userdata_img.path,
            self.config.cow_strategy,
        )?;
        if let (Some(src_meta), Some(dst_meta)) =
            (&entry.metadata_img, &lease.vm_config.disks.metadata_img)
        {
            clone_disk(src_meta, &dst_meta.path, self.config.cow_strategy)?;
        }

        let new_handle = self
            .backend
            .restore_snapshot(lease.vm_config.clone(), &entry.vm_state_dir)
            .await?;

        lease.adb_bridge.update_handle(new_handle.clone()).await;
        lease.agent_bridge.update_handle(new_handle.clone()).await;
        lease.stream_bridge.update_handle(new_handle.clone()).await;
        lease.handle = new_handle;
        lease.last_touched = Instant::now();

        if !self.config.skip_guest_probes {
            let _ = wait_for_vsock_port(
                self.backend.as_ref(),
                &lease.handle,
                VSOCK_PORT_ADB,
                Duration::from_secs(10),
            )
            .await;
            // Refresh host adb connection so `ANDROID_SERIAL` recovers cleanly after VM restart.
            adb_disconnect(&lease.info.adb_serial).await;
            let _ = adb_connect(&lease.info.adb_serial).await;

            let client =
                AgentClient::new(AgentEndpoint::from_unix_socket(&lease.info.agent_socket));
            sync_guest_clock(&client, &lease.info.adb_serial, lease_id).await;
            ensure_unlocked_after_restore(Some(&client), Some(&lease.info.adb_serial)).await;
        }

        info!(lease_id, checkpoint = name, "rolled back VM to checkpoint");
        Ok(entry.dir)
    }

    pub async fn checkpoint_list(&self, lease_id: &str) -> Result<Vec<String>> {
        let guard = self.leases.lock().await;
        let lease = guard
            .get(lease_id)
            .ok_or_else(|| anyhow::anyhow!("unknown lease '{lease_id}'"))?;
        Ok(CheckpointStore::list(&lease.work_dir))
    }

    /// Toggle guest Ethernet (`eth0`) networking online or offline on a live lease.
    pub async fn set_network(
        &self,
        lease_id: &str,
        online: bool,
    ) -> Result<(bool, Option<String>)> {
        let (agent_socket, lease_ip, started_offline) = {
            let mut guard = self.leases.lock().await;
            let lease = guard
                .get_mut(lease_id)
                .ok_or_else(|| anyhow::anyhow!("unknown lease '{lease_id}'"))?;
            lease.last_touched = Instant::now();
            lease.info.expires_at_unix = now_unix_secs() + lease.idle_ttl.as_secs();
            (
                lease.info.agent_socket.clone(),
                lease._ip_lease.as_ref().map(IpLease::ip),
                matches!(lease.vm_config.network, NetworkMode::Offline),
            )
        };

        if online && started_offline {
            bail!(
                "cannot enable networking on lease '{lease_id}': VM was acquired with --offline (no eth0 interface attached)"
            );
        }

        let client = AgentClient::new(AgentEndpoint::from_unix_socket(&agent_socket));
        match client.set_network_with_fallback(online, lease_ip).await? {
            AgentResponse::NetworkStatus { online, ipv4 } => {
                info!(lease_id, online, ?ipv4, "updated lease network state");
                Ok((online, ipv4))
            }
            AgentResponse::Error { code, message } => bail!("{code}: {message}"),
            other => bail!("unexpected agent response to set_network: {other:?}"),
        }
    }

    /// Inspect current guest Ethernet (`eth0`) link and IPv4 state on a live lease.
    pub async fn network_status(&self, lease_id: &str) -> Result<(bool, Option<String>)> {
        let agent_socket = {
            let guard = self.leases.lock().await;
            let lease = guard
                .get(lease_id)
                .ok_or_else(|| anyhow::anyhow!("unknown lease '{lease_id}'"))?;
            lease.info.agent_socket.clone()
        };

        let client = AgentClient::new(AgentEndpoint::from_unix_socket(&agent_socket));
        match client.network_status().await? {
            AgentResponse::NetworkStatus { online, ipv4 } => Ok((online, ipv4)),
            AgentResponse::Error { code, message } => bail!("{code}: {message}"),
            other => bail!("unexpected agent response to network_status: {other:?}"),
        }
    }

    /// Destroy a leased VM and clean up its bridges, CID lock, and ephemeral overlay disks.
    pub async fn release(&self, lease_id: &str) -> Result<()> {
        let lease = {
            let mut guard = self.leases.lock().await;
            guard
                .remove(lease_id)
                .ok_or_else(|| anyhow::anyhow!("unknown lease '{lease_id}'"))?
        };
        self.teardown_lease(lease, "released").await;
        self.capacity_notify.notify_waiters();
        Ok(())
    }

    /// Release all active leases cleanly (called during daemon shutdown).
    pub async fn release_all(&self) {
        let leases: Vec<ActiveLease> = {
            let mut guard = self.leases.lock().await;
            guard.drain().map(|(_, v)| v).collect()
        };
        for lease in leases {
            self.teardown_lease(lease, "daemon_shutdown").await;
        }
        self.capacity_notify.notify_waiters();
    }

    /// Sweep any leases whose `owner_pid` has exited or whose idle/max TTL has elapsed.
    pub async fn reap_expired(&self) -> Vec<String> {
        let now = Instant::now();
        let to_reap: Vec<(ActiveLease, &'static str)> = {
            let mut guard = self.leases.lock().await;
            let expired: Vec<(String, &'static str)> = guard
                .iter()
                .filter_map(|(id, lease)| {
                    let pid_dead = lease
                        .info
                        .owner_pid
                        .map(|pid| !is_pid_alive(pid))
                        .unwrap_or(false);
                    let idle_expired = now.duration_since(lease.last_touched) >= lease.idle_ttl;
                    let max_expired = now >= lease.max_deadline;
                    if pid_dead {
                        Some((id.clone(), "pid_reaped"))
                    } else if idle_expired {
                        Some((id.clone(), "idle_ttl_expired"))
                    } else if max_expired {
                        Some((id.clone(), "max_ttl_expired"))
                    } else {
                        None
                    }
                })
                .collect();

            expired
                .into_iter()
                .filter_map(|(id, reason)| guard.remove(&id).map(|lease| (lease, reason)))
                .collect()
        };

        let mut reaped_ids = Vec::with_capacity(to_reap.len());
        for (lease, reason) in to_reap {
            reaped_ids.push(lease.info.lease_id.clone());
            self.teardown_lease(lease, reason).await;
        }
        if !reaped_ids.is_empty() {
            self.capacity_notify.notify_waiters();
        }
        reaped_ids
    }

    async fn teardown_lease(&self, lease: ActiveLease, reason: &str) {
        let id = lease.info.lease_id.clone();

        // Capture a bounded final guest logcat dump before shutting down bridges & VM.
        let logcat_lines = if !self.config.skip_guest_probes {
            capture_final_logcat(&lease.info.agent_socket, &lease.info.adb_serial).await
        } else {
            None
        };

        if !self.config.skip_guest_probes {
            adb_disconnect(&lease.info.adb_serial).await;
        }
        lease.adb_bridge.shutdown().await;
        lease.agent_bridge.shutdown().await;
        lease.stream_bridge.shutdown().await;
        if let Err(err) = self.backend.stop(&lease.handle).await {
            warn!(lease_id = %id, error = %err, "error stopping VM during teardown");
        }

        // Persist console.log, vz-stderr.log, logcat.log, and run.json before removing overlays.
        let mut summary = RunSummary {
            id: id.clone(),
            mode: "daemon_lease".to_string(),
            image: lease.info.image.clone(),
            backend: lease.info.backend.clone(),
            ram_mb: lease.info.ram_mb,
            cpus: lease.vm_config.cpus,
            offline: matches!(lease.vm_config.network, NetworkMode::Offline),
            restored_from_snapshot: lease.info.restored_from_snapshot,
            started_at_unix: lease.info.created_at_unix,
            ended_at_unix: now_unix_secs(),
            duration_ms: lease.started_at.elapsed().as_millis() as u64,
            boot_ready_ms: lease.boot_ready_ms,
            teardown_reason: reason.to_string(),
            exit_code: None,
            checkpoints: lease.info.checkpoints.clone(),
            archived_files: Vec::new(),
        };
        match archive_run_logs(
            &self.config.paths,
            &lease.work_dir,
            &mut summary,
            logcat_lines.as_deref(),
            max_log_archives(),
        ) {
            Ok(dir) => info!(
                lease_id = %id,
                reason,
                archive = %dir.display(),
                files = ?summary.archived_files,
                "archived emulator run logs"
            ),
            Err(err) => warn!(lease_id = %id, error = %err, "failed to archive emulator run logs"),
        }

        let _ = std::fs::remove_dir_all(&lease.work_dir);
        info!(lease_id = %id, reason, "released and cleaned up emulator lease");
    }
}

fn read_log_tail(path: &std::path::Path, max_lines: usize) -> Option<String> {
    let contents = std::fs::read_to_string(path).ok()?;
    let mut tail: Vec<&str> = contents
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(max_lines)
        .collect();
    if tail.is_empty() {
        return None;
    }
    tail.reverse();
    Some(tail.join("\n"))
}

fn generate_lease_mac() -> String {
    let bytes = Uuid::new_v4().into_bytes();
    format!(
        "02:53:4c:{:02x}:{:02x}:{:02x}",
        bytes[0], bytes[1], bytes[2]
    )
}

/// Extract the first non-loopback IPv4 address from `ip -4 -o addr show dev eth0` output
/// without invoking `awk` inside the guest (minimal AOSP toybox may omit `awk`).
fn parse_eth0_ipv4(output: &str) -> Option<Ipv4Addr> {
    let mut tokens = output.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == "inet" {
            if let Some(cidr) = tokens.next() {
                if let Some(ip_str) = cidr.split('/').next() {
                    if let Ok(ip) = ip_str.parse::<Ipv4Addr>() {
                        if !ip.is_loopback() && !ip.is_unspecified() {
                            return Some(ip);
                        }
                    }
                }
            }
        }
    }
    None
}

const GUEST_PREPARE_AWAKE_CMD: &str = "settings put global window_animation_scale 0 2>/dev/null; settings put global transition_animation_scale 0 2>/dev/null; settings put global animator_duration_scale 0 2>/dev/null; settings put system screen_off_timeout 1800000 2>/dev/null; svc power stayon true 2>/dev/null; locksettings set-disabled true 2>/dev/null || true";
const GUEST_WAKE_UNLOCK_CMD: &str = "input keyevent 224 2>/dev/null; locksettings set-disabled true 2>/dev/null; wm dismiss-keyguard 2>/dev/null; input keyevent 82 2>/dev/null || true";
const GUEST_CLEAR_LOGCAT_CMD: &str =
    "logcat -b all -c 2>/dev/null || logcat -c 2>/dev/null || true";

/// Build a guest shell command that sets UTC wall-clock time via toybox `date -u` and broadcasts
/// `android.intent.action.TIME_SET` so SystemUI, AlarmManager, and apps immediately reflect the
/// synced host time (instead of remaining stuck on the snapshot timestamp).
fn build_guest_clock_sync_cmd(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    let android_date = format!("{month:02}{day:02}{hour:02}{minute:02}{year:04}.{second:02}");
    format!(
        "date -u {android_date} >/dev/null 2>&1 || date -u @{secs} >/dev/null 2>&1 || true; \
         am broadcast -a android.intent.action.TIME_SET >/dev/null 2>&1 || true"
    )
}

/// Synchronize guest wall-clock time to the host UTC clock via `slim-agentd` (`clock_settime`),
/// falling back to `date -u` and always broadcasting `android.intent.action.TIME_SET` so Android
/// SystemUI, logcat timestamps, and TLS/token checks see the real time immediately after restore.
async fn sync_guest_clock(client: &AgentClient, adb_serial: &str, label: &str) {
    let mut rpc_synced = false;
    for _ in 0..10 {
        match tokio::time::timeout(Duration::from_secs(2), client.sync_clock_now()).await {
            Ok(Ok(AgentResponse::Ok)) => {
                rpc_synced = true;
                break;
            }
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    if !rpc_synced {
        warn!(target = %label, "vsock SyncClock RPC did not complete; using shell clock sync fallback");
    }

    let cmd = build_guest_clock_sync_cmd(SystemTime::now());
    let _ = exec_guest_shell(Some(client), Some(adb_serial), &cmd, Duration::from_secs(3)).await;
}

/// Clear all guest logcat buffers (`main`, `system`, `crash`, `events`, etc.) so fresh leases
/// and prewarmed snapshots do not carry boot-time noise or system crash entries.
async fn clear_guest_logcat(client: Option<&AgentClient>, adb_serial: Option<&str>) {
    let _ = exec_guest_shell(
        client,
        adb_serial,
        GUEST_CLEAR_LOGCAT_CMD,
        Duration::from_secs(3),
    )
    .await;
}

/// Inspect `dumpsys window policy` output across Android 14-16 to detect an active keyguard.
fn is_keyguard_showing(dumpsys_policy: &str) -> bool {
    dumpsys_policy
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '(' | ')' | ';'))
        .any(|tok| {
            matches!(
                tok,
                "isKeyguardShowing=true"
                    | "mShowingLockscreen=true"
                    | "mDreamingLockscreen=true"
                    | "isStatusBarKeyguard=true"
                    | "showing=true"
                    | "mIsShowing=true"
            )
        })
}

/// Returns `true` when `dumpsys window policy` indicates the keyguard is showing or the
/// display is currently asleep/non-interactive.
fn needs_wake_or_unlock(dumpsys_policy: &str) -> bool {
    if is_keyguard_showing(dumpsys_policy) {
        return true;
    }
    dumpsys_policy
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '(' | ')' | ';'))
        .any(|tok| {
            matches!(
                tok,
                "mAwake=false"
                    | "mInteractive=false"
                    | "screenState=SCREEN_STATE_OFF"
                    | "mScreenOnFully=false"
            )
        })
}

async fn exec_guest_shell(
    client: Option<&AgentClient>,
    adb_serial: Option<&str>,
    command: &str,
    timeout: Duration,
) -> Option<String> {
    let timeout_ms = timeout.as_millis().clamp(100, u64::MAX as u128) as u64;
    if let Some(c) = client {
        if let Ok(Ok(AgentResponse::ShellResult {
            exit_code, stdout, ..
        })) = tokio::time::timeout(timeout, c.exec_shell(command, Some(timeout_ms))).await
        {
            if exit_code == 0 {
                return Some(stdout);
            }
            debug!(command, exit_code, "agent ExecShell exited non-zero");
            return None;
        }
    }
    if let Some(serial) = adb_serial {
        let fut = tokio::process::Command::new("adb")
            .args(["-s", serial, "shell", command])
            .output();
        if let Ok(Ok(out)) = tokio::time::timeout(timeout, fut).await {
            if out.status.success() {
                return Some(String::from_utf8_lossy(&out.stdout).into_owned());
            }
        }
    }
    None
}

fn record_vz_mac_probe_result(mode: &AtomicU8, mac_probe_ok: bool) {
    if mac_probe_ok {
        mode.store(VZ_MAC_MODE_MAC_AND_IP, Ordering::Relaxed);
    } else {
        // Only latch IP-only mode while still probing; once unicast MAC changes have been
        // proven to work on this host, a transient timeout under concurrency must not
        // permanently downgrade future leases.
        let _ = mode.compare_exchange(
            VZ_MAC_MODE_PROBE,
            VZ_MAC_MODE_IP_ONLY,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

/// Probe gateway reachability over `eth0`, retrying briefly so Android's `netd` has time to
/// install policy routes after DHCP assigns a new IPv4 address (which otherwise causes a
/// transient `ping` exit code 2 / `ENETUNREACH` under parallel restore load).
async fn probe_guest_gateway(
    client: Option<&AgentClient>,
    adb_serial: Option<&str>,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let cmd = format!("ping -I eth0 -c 1 -W 1 {GATEWAY_IP_STR}");
    loop {
        if exec_guest_shell(client, adb_serial, &cmd, Duration::from_secs(2))
            .await
            .is_some()
        {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn wait_for_guest_eth0_ip(
    client: Option<&AgentClient>,
    adb_serial: Option<&str>,
    expected_ip: Option<Ipv4Addr>,
    timeout: Duration,
) -> Option<Ipv4Addr> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_seen = None;
    loop {
        if let Some(out) = exec_guest_shell(
            client,
            adb_serial,
            "ip -4 -o addr show dev eth0",
            Duration::from_secs(2),
        )
        .await
        {
            if let Some(ip) = parse_eth0_ipv4(&out) {
                last_seen = Some(ip);
                if expected_ip.is_none_or(|want| want == ip) {
                    return Some(ip);
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return last_seen;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn wait_for_boot_completed(
    client: Option<&AgentClient>,
    adb_serial: Option<&str>,
    timeout: Duration,
    label: &str,
) {
    let boot_deadline = tokio::time::Instant::now() + timeout;
    loop {
        let booted = if let Some(c) = client {
            if matches!(
                tokio::time::timeout(Duration::from_secs(2), c.ping()).await,
                Ok(Ok(AgentResponse::Pong {
                    boot_completed: true,
                    ..
                }))
            ) {
                true
            } else if let Some(serial) = adb_serial {
                exec_guest_shell(
                    None,
                    Some(serial),
                    "getprop sys.boot_completed",
                    Duration::from_secs(2),
                )
                .await
                .is_some_and(|out| out.trim() == "1")
            } else {
                false
            }
        } else if let Some(serial) = adb_serial {
            exec_guest_shell(
                None,
                Some(serial),
                "getprop sys.boot_completed",
                Duration::from_secs(2),
            )
            .await
            .is_some_and(|out| out.trim() == "1")
        } else {
            true
        };

        if booted {
            return;
        }
        if tokio::time::Instant::now() >= boot_deadline {
            warn!(target = %label, "timed out waiting for sys.boot_completed=1; continuing");
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn ensure_awake_and_unlocked(
    client: Option<&AgentClient>,
    adb_serial: Option<&str>,
    timeout: Duration,
    required_streak: u8,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut unlocked_streak = 0u8;
    let target_streak = required_streak.max(1);
    loop {
        let policy = exec_guest_shell(
            client,
            adb_serial,
            "dumpsys window policy",
            Duration::from_secs(2),
        )
        .await
        .unwrap_or_default();

        if !policy.trim().is_empty() && !needs_wake_or_unlock(&policy) {
            unlocked_streak += 1;
            if unlocked_streak >= target_streak {
                return;
            }
        } else {
            unlocked_streak = 0;
            let _ = exec_guest_shell(
                client,
                adb_serial,
                GUEST_WAKE_UNLOCK_CMD,
                Duration::from_secs(2),
            )
            .await;
        }

        if tokio::time::Instant::now() >= deadline {
            warn!("display still asleep or keyguard showing after unlock retries");
            return;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

async fn ensure_unlocked_after_restore(client: Option<&AgentClient>, adb_serial: Option<&str>) {
    ensure_awake_and_unlocked(client, adb_serial, Duration::from_secs(5), 1).await;
}

/// Best-effort bounded capture of recent Android logcat lines prior to VM shutdown.
async fn capture_final_logcat(agent_socket: &str, adb_serial: &str) -> Option<Vec<String>> {
    const MAX_LINES: u32 = 2000;
    const TIMEOUT: Duration = Duration::from_secs(2);

    // 1. Prefer fast in-guest `slim-agentd` over vsock :7000 when available.
    let client = AgentClient::new(AgentEndpoint::from_unix_socket(agent_socket));
    if let Ok(Ok(AgentResponse::Logcat { lines })) = tokio::time::timeout(
        TIMEOUT,
        client.call(&AgentRequest::Logcat {
            lines: MAX_LINES,
            filter: None,
        }),
    )
    .await
    {
        if !lines.is_empty() {
            return Some(lines);
        }
    }

    // 2. Fall back to `adb -s <serial> logcat -d -t 2000` for stock images without `slim-agentd`.
    let fut = tokio::process::Command::new("adb")
        .args([
            "-s",
            adb_serial,
            "logcat",
            "-d",
            "-t",
            &MAX_LINES.to_string(),
        ])
        .output();
    if let Ok(Ok(out)) = tokio::time::timeout(TIMEOUT, fut).await {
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

#[allow(clippy::too_many_arguments)]
fn build_vm_config(
    id: &str,
    bundle: &ImageBundle,
    ram_mb: u32,
    cpus: u32,
    display: DisplaySpec,
    userdata_path: PathBuf,
    userdata_format: DiskFormat,
    metadata: Option<(PathBuf, DiskFormat)>,
    network: NetworkMode,
    guest_ip: Option<Ipv4Addr>,
    vsock_cid: u32,
    work_dir: PathBuf,
    serial_log: PathBuf,
) -> VmConfig {
    VmConfig {
        id: id.to_string(),
        arch: bundle.arch,
        ram_mb,
        cpus,
        display,
        kernel: bundle.kernel.clone(),
        initramfs: bundle.initramfs.clone(),
        disks: VmDisks {
            super_img: DiskSpec {
                path: bundle.super_img.clone(),
                read_only: true,
                format: DiskFormat::Raw,
            },
            userdata_img: DiskSpec {
                path: userdata_path,
                read_only: false,
                format: userdata_format,
            },
            metadata_img: metadata.map(|(path, format)| DiskSpec {
                path,
                read_only: false,
                format,
            }),
            extra_disks: Vec::new(),
        },
        network,
        guest_ip,
        vsock_cid,
        work_dir,
        serial_log,
        enable_balloon: true,
        extra_cmdline: bundle.extra_cmdline.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slim_storage::{CowStrategy, StoragePaths};
    use slim_vmm::mock::MockVmmBackend;
    use tempfile::tempdir;

    fn make_mock_bundle(dir: &std::path::Path) -> PathBuf {
        let img = dir.join("android-36");
        std::fs::create_dir_all(&img).unwrap();
        std::fs::write(img.join("Image"), b"kernel").unwrap();
        std::fs::write(img.join("super.img"), b"super").unwrap();
        std::fs::write(img.join("userdata-blank.img"), b"blank-userdata").unwrap();
        img
    }

    #[test]
    fn ip_pool_allocates_unique_ips_and_recycles_on_drop() {
        let pool = IpPool::new();
        let l1 = pool.allocate().unwrap();
        let l2 = pool.allocate().unwrap();
        let l3 = pool.allocate().unwrap();
        assert_eq!(l1.ip(), Ipv4Addr::new(10, 0, 2, 16));
        assert_eq!(l2.ip(), Ipv4Addr::new(10, 0, 2, 17));
        assert_eq!(l3.ip(), Ipv4Addr::new(10, 0, 2, 18));

        drop(l2);
        let l_reused = pool.allocate().unwrap();
        assert_eq!(l_reused.ip(), Ipv4Addr::new(10, 0, 2, 17));
    }

    #[test]
    fn generate_lease_mac_is_locally_administered_unicast_and_unique() {
        let mut seen = HashSet::new();
        for _ in 0..32 {
            let mac = generate_lease_mac();
            let octets: Vec<u8> = mac
                .split(':')
                .map(|b| u8::from_str_radix(b, 16).unwrap())
                .collect();
            assert_eq!(octets.len(), 6);
            assert_eq!(octets[0] & 0b0000_0011, 0b0000_0010);
            assert!(seen.insert(mac));
        }
    }

    #[test]
    fn vz_mac_probe_mode_never_downgrades_after_success() {
        let mode = AtomicU8::new(VZ_MAC_MODE_PROBE);
        record_vz_mac_probe_result(&mode, false);
        assert_eq!(mode.load(Ordering::Relaxed), VZ_MAC_MODE_IP_ONLY);

        // A concurrent lease succeeding still promotes to MAC+IP mode.
        record_vz_mac_probe_result(&mode, true);
        assert_eq!(mode.load(Ordering::Relaxed), VZ_MAC_MODE_MAC_AND_IP);

        // Once proven working, a transient timeout never downgrades back to IP-only.
        record_vz_mac_probe_result(&mode, false);
        assert_eq!(mode.load(Ordering::Relaxed), VZ_MAC_MODE_MAC_AND_IP);
    }

    #[test]
    fn parse_eth0_ipv4_extracts_address_from_ip_output() {
        let sample = "2: eth0    inet 10.0.2.23/24 brd 10.0.2.255 scope global dynamic eth0\\       valid_lft 86395sec";
        assert_eq!(parse_eth0_ipv4(sample), Some(Ipv4Addr::new(10, 0, 2, 23)));
        assert_eq!(
            parse_eth0_ipv4("1: lo    inet 127.0.0.1/8 scope host lo"),
            None
        );
        assert_eq!(parse_eth0_ipv4("Device \"eth0\" does not exist."), None);
    }

    #[test]
    fn is_keyguard_showing_parses_android_16_dumpsys_policy() {
        assert!(!is_keyguard_showing(
            "KeyguardServiceDelegate\n  showing=false\n  mIsShowing=false\n  showingAndNotOccluded=false\n  isKeyguardShowing=false"
        ));
        assert!(is_keyguard_showing(
            "KeyguardServiceDelegate\n  showing=true\n  occluded=false"
        ));
        assert!(is_keyguard_showing("  mIsShowing=true"));
        assert!(is_keyguard_showing("  isKeyguardShowing=true"));
        assert!(is_keyguard_showing("  mShowingLockscreen=true"));
        assert!(!is_keyguard_showing(
            "  showingAndNotOccluded=true\n  showing=false"
        ));
        assert!(needs_wake_or_unlock("mAwake=false showing=false"));
        assert!(needs_wake_or_unlock(
            "screenState=SCREEN_STATE_OFF showing=false"
        ));
        assert!(!needs_wake_or_unlock(
            "mAwake=true screenState=SCREEN_STATE_ON showing=false mIsShowing=false"
        ));
    }

    #[tokio::test]
    async fn parallel_restored_leases_receive_distinct_guest_ips() {
        let tmp = tempdir().unwrap();
        let img = make_mock_bundle(tmp.path());

        let cfg = DaemonConfig {
            socket_path: tmp.path().join("daemon.sock"),
            paths: StoragePaths {
                cache_dir: tmp.path().join("cache"),
                runtime_dir: tmp.path().join("run"),
            },
            cow_strategy: CowStrategy::FullCopy,
            max_instances: 8,
            max_total_ram_mb: 8192,
            default_idle_ttl: Duration::from_secs(60),
            default_max_lease_ttl: Duration::from_secs(300),
            reap_interval: Duration::from_millis(100),
            boot_timeout: Duration::from_secs(5),
            skip_guest_probes: true,
            ..DaemonConfig::default()
        };

        let mgr = Arc::new(LeaseManager::new(cfg, Arc::new(MockVmmBackend::new())));
        let _ = mgr
            .prewarm_golden(img.to_str().unwrap(), Some(768), Some(2), None, false)
            .await
            .unwrap();

        let mut futs = Vec::new();
        for _ in 0..8 {
            let mgr_c = Arc::clone(&mgr);
            let img_s = img.to_str().unwrap().to_string();
            futs.push(tokio::spawn(async move {
                mgr_c
                    .acquire(AcquireRequest {
                        image: img_s,
                        ram_mb: Some(768),
                        use_golden_snapshot: true,
                        ..Default::default()
                    })
                    .await
                    .unwrap()
            }));
        }

        let mut lease_ids = Vec::new();
        for f in futs {
            let info = f.await.unwrap();
            assert!(info.restored_from_snapshot);
            lease_ids.push(info.lease_id);
        }

        let ips: HashSet<Ipv4Addr> = {
            let guard = mgr.leases.lock().await;
            lease_ids
                .iter()
                .map(|id| guard.get(id).unwrap().vm_config.guest_ip.unwrap())
                .collect()
        };
        assert_eq!(ips.len(), 8);
        assert!(!ips.contains(&GOLDEN_GUEST_IP));

        mgr.release_all().await;
    }

    #[tokio::test]
    async fn golden_snapshot_checkpoint_capacity_and_pid_reaper_flow() {
        let tmp = tempdir().unwrap();
        let img = make_mock_bundle(tmp.path());

        let cfg = DaemonConfig {
            socket_path: tmp.path().join("daemon.sock"),
            paths: StoragePaths {
                cache_dir: tmp.path().join("cache"),
                runtime_dir: tmp.path().join("run"),
            },
            cow_strategy: CowStrategy::FullCopy,
            max_instances: 2,
            max_total_ram_mb: 1600,
            default_idle_ttl: Duration::from_secs(60),
            default_max_lease_ttl: Duration::from_secs(300),
            reap_interval: Duration::from_millis(100),
            boot_timeout: Duration::from_secs(5),
            skip_guest_probes: true,
            ..DaemonConfig::default()
        };

        let mgr = Arc::new(LeaseManager::new(cfg, Arc::new(MockVmmBackend::new())));

        // 1. Prewarm golden snapshot.
        let (key, _dir) = mgr
            .prewarm_golden(img.to_str().unwrap(), Some(768), Some(2), None, false)
            .await
            .unwrap();
        assert_eq!(key.len(), 24);
        assert_eq!(mgr.status().await.golden_snapshots, 1);

        // 2. Acquire lease 1 -> restored from golden snapshot!
        let l1 = mgr
            .acquire(AcquireRequest {
                image: img.to_str().unwrap().into(),
                ram_mb: Some(768),
                use_golden_snapshot: true,
                owner_pid: Some(std::process::id()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(l1.restored_from_snapshot);

        // 3. Save & rollback mid-session checkpoint while preserving ANDROID_SERIAL.
        let orig_serial = l1.adb_serial.clone();
        mgr.checkpoint_save(&l1.lease_id, "logged-in")
            .await
            .unwrap();
        assert_eq!(
            mgr.checkpoint_list(&l1.lease_id).await.unwrap(),
            vec!["logged-in".to_string()]
        );
        mgr.checkpoint_rollback(&l1.lease_id, "logged-in")
            .await
            .unwrap();
        assert_eq!(
            mgr.inspect(&l1.lease_id).await.unwrap().adb_serial,
            orig_serial
        );

        // 4. Acquire lease 2 bound to a short-lived child PID.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        let _ = child.wait();

        let l2 = mgr
            .acquire(AcquireRequest {
                image: img.to_str().unwrap().into(),
                ram_mb: Some(768),
                use_golden_snapshot: true,
                owner_pid: Some(dead_pid),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_ne!(l1.adb_port, l2.adb_port);

        // 5. Reaping dead PID automatically destroys l2 and frees capacity!
        let l2_id = l2.lease_id.clone();
        let reaped = mgr.reap_expired().await;
        assert_eq!(reaped, vec![l2_id.clone()]);
        assert_eq!(mgr.status().await.active_leases, 1);

        // Verify persistent run log archive was written with `pid_reaped` reason.
        let archived = slim_storage::find_run_log(&mgr.config().paths, &l2_id).unwrap();
        assert_eq!(archived.summary.teardown_reason, "pid_reaped");
        assert!(archived.archive_dir.join("run.json").is_file());

        // 6. Capacity cap enforcement when 2nd slot is occupied by a live PID.
        let _l3 = mgr
            .acquire(AcquireRequest {
                image: img.to_str().unwrap().into(),
                ram_mb: Some(768),
                owner_pid: Some(std::process::id()),
                ..Default::default()
            })
            .await
            .unwrap();
        let cap_err = mgr
            .acquire(AcquireRequest {
                image: img.to_str().unwrap().into(),
                ram_mb: Some(768),
                wait_timeout_secs: 0,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(cap_err.to_string().contains("capacity exhausted"));

        mgr.release_all().await;
        assert_eq!(mgr.status().await.active_leases, 0);

        // 7. Offline golden snapshots are isolated from NAT golden snapshots.
        let l_offline_cold = mgr
            .acquire(AcquireRequest {
                image: img.to_str().unwrap().into(),
                ram_mb: Some(768),
                offline: true,
                use_golden_snapshot: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!l_offline_cold.restored_from_snapshot);
        mgr.release(&l_offline_cold.lease_id).await.unwrap();

        let (off_key, _) = mgr
            .prewarm_golden(img.to_str().unwrap(), Some(768), Some(2), None, true)
            .await
            .unwrap();
        assert_ne!(off_key, key);
        assert_eq!(mgr.status().await.golden_snapshots, 2);

        let l_offline_warm = mgr
            .acquire(AcquireRequest {
                image: img.to_str().unwrap().into(),
                ram_mb: Some(768),
                offline: true,
                use_golden_snapshot: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(l_offline_warm.restored_from_snapshot);
        mgr.release_all().await;
    }

    #[test]
    fn build_guest_clock_sync_cmd_formats_utc_date_and_broadcast() {
        // 2026-12-11 14:15:46 UTC = 1797000946
        let ts = UNIX_EPOCH + Duration::from_secs(1_797_000_946);
        let cmd = build_guest_clock_sync_cmd(ts);
        assert!(
            cmd.contains("date -u 121114552026.46") || cmd.contains("date -u @1797000946"),
            "unexpected clock sync cmd: {cmd}"
        );
        assert!(cmd.contains("am broadcast -a android.intent.action.TIME_SET"));
    }
}
