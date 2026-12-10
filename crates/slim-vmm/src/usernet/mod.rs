//! Pure-Rust, per-VM userspace NAT gateway (SLIRP-equivalent) over Ethernet II frames.
//!
//! Designed for backing `VZFileHandleNetworkDeviceAttachment` on macOS (over a connected Unix
//! `SOCK_DGRAM` socket pair) so every restored emulator lease gets an isolated L2/L3 network with
//! its own unique IPv4 address, DHCP server (with `DHCPNAK` on stale snapshot IPs), DNS forwarder,
//! stateful TCP/UDP NAT, ICMP echo, and `10.0.2.2 -> 127.0.0.1` host loopback access.

pub mod dhcp;
pub mod dns;
pub mod icmp;
pub mod tcp;
pub mod udp;
pub mod wire;

use std::io::{self, ErrorKind};
use std::net::Ipv4Addr;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UnixDatagram;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use dns::DnsResolver;
use icmp::IcmpNat;
use tcp::{TcpEvent, TcpNat};
use udp::UdpNat;
use wire::{
    build_arp_reply, build_eth_frame, build_ipv4_frames, build_udp_packet, ArpPacket, EthFrame,
    FragmentReassembler, Ipv4Packet, UdpPacket, DEFAULT_MTU, ETH_BROADCAST, ETH_TYPE_ARP,
    ETH_TYPE_IPV4, ETH_TYPE_IPV6, IP_PROTO_ICMP, IP_PROTO_TCP, IP_PROTO_UDP,
};

const TICK_INTERVAL: Duration = Duration::from_millis(50);

/// Configuration for a single-VM [`UserNetGateway`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserNetConfig {
    pub guest_ip: Ipv4Addr,
    pub gateway_ip: Ipv4Addr,
    pub dns_ip: Ipv4Addr,
    pub subnet_mask: Ipv4Addr,
    pub gateway_mac: [u8; 6],
    pub mtu: usize,
}

impl Default for UserNetConfig {
    fn default() -> Self {
        Self {
            guest_ip: Ipv4Addr::new(10, 0, 2, 15),
            gateway_ip: Ipv4Addr::new(10, 0, 2, 2),
            dns_ip: Ipv4Addr::new(10, 0, 2, 3),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            gateway_mac: [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02],
            mtu: DEFAULT_MTU,
        }
    }
}

pub(crate) struct OutboundPacket {
    pub dst_mac: Option<[u8; 6]>,
    pub src_ip: Ipv4Addr,
    pub dst_ip: Ipv4Addr,
    pub proto: u8,
    pub payload: Vec<u8>,
}

/// Handle owning a running [`UserNetGateway`] background task and optional Unix socket path.
pub struct UserNetHandle {
    socket_path: Option<PathBuf>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl UserNetHandle {
    pub fn socket_path(&self) -> Option<&Path> {
        self.socket_path.as_deref()
    }

    /// Gracefully stop the gateway task and remove its bound host socket file.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        if let Some(path) = self.socket_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for UserNetHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(path) = self.socket_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

enum FrameTransport {
    UnixDgram {
        sock: UnixDatagram,
        connected: bool,
    },
    Channels {
        rx: mpsc::Receiver<Vec<u8>>,
        tx: mpsc::Sender<Vec<u8>>,
    },
}

impl FrameTransport {
    async fn recv(&mut self, buf: &mut [u8]) -> io::Result<Option<Vec<u8>>> {
        match self {
            Self::UnixDgram { sock, connected } => {
                if !*connected {
                    let (n, peer) = sock.recv_from(buf).await?;
                    if let Some(peer_path) = peer.as_pathname() {
                        sock.connect(peer_path)?;
                        *connected = true;
                        debug!(peer = %peer_path.display(), "usernet peer datagram socket connected");
                    } else {
                        warn!("usernet received initial datagram from unnamed Unix socket");
                    }
                    if n == 4 && &buf[..4] == b"SLIM" {
                        return Ok(None);
                    }
                    return Ok(Some(buf[..n].to_vec()));
                }
                let n = sock.recv(buf).await?;
                Ok(Some(buf[..n].to_vec()))
            }
            Self::Channels { rx, .. } => match rx.recv().await {
                Some(frame) => Ok(Some(frame)),
                None => Err(io::Error::new(ErrorKind::BrokenPipe, "channel closed")),
            },
        }
    }

    fn send(&mut self, frame: &[u8]) {
        match self {
            Self::UnixDgram { sock, connected } => {
                if !*connected {
                    return;
                }
                match sock.try_send(frame) {
                    Ok(_) => {}
                    Err(e)
                        if e.kind() == ErrorKind::WouldBlock
                            || e.raw_os_error() == Some(libc::ENOBUFS) =>
                    {
                        debug!(error = %e, "usernet dropping frame on saturated dgram socket");
                    }
                    Err(e) => {
                        debug!(error = %e, "usernet dgram send failed");
                    }
                }
            }
            Self::Channels { tx, .. } => {
                let _ = tx.try_send(frame.to_vec());
            }
        }
    }
}

/// Pure-Rust Ethernet II / IPv4 userspace NAT gateway.
pub struct UserNetGateway;

impl UserNetGateway {
    /// Bind a Unix `SOCK_DGRAM` socket at `socket_path` and spawn the NAT gateway event loop.
    pub fn spawn_unix_dgram(
        socket_path: PathBuf,
        config: UserNetConfig,
    ) -> io::Result<UserNetHandle> {
        let _ = std::fs::remove_file(&socket_path);
        let sock = UnixDatagram::bind(&socket_path)?;
        tune_unix_dgram_socket(&sock);

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let transport = FrameTransport::UnixDgram {
            sock,
            connected: false,
        };
        let task = tokio::spawn(run_gateway_loop(config, transport, shutdown_rx));

        Ok(UserNetHandle {
            socket_path: Some(socket_path),
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        })
    }

    /// Spawn a gateway wired to async Ethernet frame channels (ideal for tests and Linux TAP bridges).
    pub fn spawn_channels(
        config: UserNetConfig,
    ) -> (
        mpsc::Sender<Vec<u8>>,
        mpsc::Receiver<Vec<u8>>,
        UserNetHandle,
    ) {
        let (guest_to_gw_tx, guest_to_gw_rx) = mpsc::channel(1024);
        let (gw_to_guest_tx, gw_to_guest_rx) = mpsc::channel(1024);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let transport = FrameTransport::Channels {
            rx: guest_to_gw_rx,
            tx: gw_to_guest_tx,
        };
        let task = tokio::spawn(run_gateway_loop(config, transport, shutdown_rx));
        let handle = UserNetHandle {
            socket_path: None,
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        };
        (guest_to_gw_tx, gw_to_guest_rx, handle)
    }
}

fn tune_unix_dgram_socket(sock: &UnixDatagram) {
    let fd = sock.as_raw_fd();
    for size in [1_048_576i32, 262_144, 65_536] {
        // SAFETY: `fd` is a valid socket fd and `size` is an `i32` for `SO_SNDBUF`.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&size as *const i32).cast(),
                std::mem::size_of::<i32>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            break;
        }
    }
    for size in [4_194_304i32, 1_048_576, 262_144] {
        // SAFETY: `fd` is a valid socket fd and `size` is an `i32` for `SO_RCVBUF`.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&size as *const i32).cast(),
                std::mem::size_of::<i32>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            break;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let one: i32 = 1;
        // SAFETY: `fd` is a valid socket fd and `one` is an `i32` for `SO_NOSIGPIPE`.
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&one as *const i32).cast(),
                std::mem::size_of::<i32>() as libc::socklen_t,
            );
        }
    }
}

async fn run_gateway_loop(
    config: UserNetConfig,
    mut transport: FrameTransport,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let dns = Arc::new(DnsResolver::new());
    let (out_tx, mut out_rx) = mpsc::channel::<OutboundPacket>(4096);
    let (tcp_ev_tx, mut tcp_ev_rx) = mpsc::channel::<TcpEvent>(4096);

    let mut udp_nat = UdpNat::new(config.clone(), Arc::clone(&dns), out_tx.clone());
    let icmp_nat = IcmpNat::new(config.clone(), out_tx.clone());
    let mut tcp_nat = TcpNat::new(config.clone(), dns, out_tx, tcp_ev_tx);
    let mut frag_reassembler = FragmentReassembler::default();

    let mut guest_mac: Option<[u8; 6]> = None;
    let mut ip_id = 1u16;
    let mut rx_buf = vec![0u8; 65_536];
    let mut tick = tokio::time::interval(TICK_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = &mut shutdown_rx => {
                debug!("usernet gateway shutting down");
                break;
            }
            pkt = out_rx.recv() => {
                if let Some(out) = pkt {
                    let dst_mac = out.dst_mac.or(guest_mac).unwrap_or(ETH_BROADCAST);
                    ip_id = ip_id.wrapping_add(1);
                    let frames = build_ipv4_frames(
                        dst_mac,
                        config.gateway_mac,
                        out.src_ip,
                        out.dst_ip,
                        out.proto,
                        ip_id,
                        config.mtu,
                        &out.payload,
                    );
                    for frame in frames {
                        transport.send(&frame);
                    }
                }
            }
            ev = tcp_ev_rx.recv() => {
                if let Some(ev) = ev {
                    tcp_nat.handle_event(ev);
                }
            }
            _ = tick.tick() => {
                let now = Instant::now();
                tcp_nat.tick(now);
                udp_nat.sweep_idle(now);
                frag_reassembler.sweep_expired(now);
            }
            recvd = transport.recv(&mut rx_buf) => {
                match recvd {
                    Ok(None) => {}
                    Ok(Some(raw)) => {
                        let Some(eth) = EthFrame::parse(&raw) else {
                            continue;
                        };
                        if eth.src_mac != config.gateway_mac
                            && (eth.src_mac[0] & 0x01) == 0
                            && eth.src_mac != [0; 6]
                        {
                            guest_mac = Some(eth.src_mac);
                        }

                        match eth.ethertype {
                            ETH_TYPE_ARP => {
                                if let Some(arp) = ArpPacket::parse(eth.payload) {
                                    if arp.oper == ArpPacket::OP_REQUEST
                                        && (arp.tpa == config.gateway_ip || arp.tpa == config.dns_ip)
                                    {
                                        let reply = build_arp_reply(
                                            config.gateway_mac,
                                            arp.tpa,
                                            arp.sha,
                                            arp.spa,
                                        );
                                        let frame = build_eth_frame(
                                            arp.sha,
                                            config.gateway_mac,
                                            ETH_TYPE_ARP,
                                            &reply,
                                        );
                                        transport.send(&frame);
                                    }
                                }
                            }
                            ETH_TYPE_IPV6 => {
                                // IPv6 is intentionally unsupported on this IPv4-only NAT segment.
                            }
                            ETH_TYPE_IPV4 => {
                                let Some(ip) = Ipv4Packet::parse(eth.payload) else {
                                    continue;
                                };
                                let now = Instant::now();
                                let Some(l4_payload) = frag_reassembler.process(&ip, now) else {
                                    continue;
                                };

                                match ip.protocol {
                                    IP_PROTO_UDP => {
                                        let Some(udp) = UdpPacket::parse(&l4_payload) else {
                                            continue;
                                        };
                                        if udp.src_port == 68 && udp.dst_port == 67 {
                                            if let Some(reply) = dhcp::handle_dhcp(udp.payload, &config) {
                                                let udp_seg = build_udp_packet(
                                                    config.gateway_ip,
                                                    reply.dst_ip,
                                                    67,
                                                    68,
                                                    &reply.payload,
                                                );
                                                ip_id = ip_id.wrapping_add(1);
                                                let frames = build_ipv4_frames(
                                                    reply.dst_mac,
                                                    config.gateway_mac,
                                                    config.gateway_ip,
                                                    reply.dst_ip,
                                                    IP_PROTO_UDP,
                                                    ip_id,
                                                    config.mtu,
                                                    &udp_seg,
                                                );
                                                for frame in frames {
                                                    transport.send(&frame);
                                                }
                                            }
                                            continue;
                                        }
                                        if !ip.src.is_unspecified() {
                                            udp_nat
                                                .handle_packet(
                                                    ip.src,
                                                    ip.dst,
                                                    udp.src_port,
                                                    udp.dst_port,
                                                    udp.payload,
                                                )
                                                .await;
                                        }
                                    }
                                    IP_PROTO_TCP => {
                                        if !ip.src.is_unspecified() {
                                            tcp_nat.handle_segment(ip.src, ip.dst, &l4_payload);
                                        }
                                    }
                                    IP_PROTO_ICMP if !ip.src.is_unspecified() => {
                                        icmp_nat.handle_packet(ip.src, ip.dst, &l4_payload);
                                    }
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                    Err(err) => {
                        debug!(error = %err, "usernet transport receive ended");
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usernet::wire::{
        build_tcp_segment, checksum_add, checksum_finish, IcmpEcho, TcpPacket, TCP_ACK, TCP_FIN,
        TCP_PSH, TCP_RST, TCP_SYN,
    };
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UdpSocket};

    fn make_arp_request(src_mac: [u8; 6], src_ip: Ipv4Addr, target_ip: Ipv4Addr) -> Vec<u8> {
        let mut arp = Vec::with_capacity(ArpPacket::LEN);
        arp.extend_from_slice(&1u16.to_be_bytes());
        arp.extend_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
        arp.push(6);
        arp.push(4);
        arp.extend_from_slice(&ArpPacket::OP_REQUEST.to_be_bytes());
        arp.extend_from_slice(&src_mac);
        arp.extend_from_slice(&src_ip.octets());
        arp.extend_from_slice(&[0u8; 6]);
        arp.extend_from_slice(&target_ip.octets());
        build_eth_frame(ETH_BROADCAST, src_mac, ETH_TYPE_ARP, &arp)
    }

    fn make_icmp_echo_request(
        src_mac: [u8; 6],
        gw_mac: [u8; 6],
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        id: u16,
        seq: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut icmp = Vec::with_capacity(8 + payload.len());
        icmp.push(IcmpEcho::TYPE_ECHO_REQUEST);
        icmp.push(0);
        icmp.extend_from_slice(&[0, 0]);
        icmp.extend_from_slice(&id.to_be_bytes());
        icmp.extend_from_slice(&seq.to_be_bytes());
        icmp.extend_from_slice(payload);
        let csum = checksum_finish(checksum_add(0, &icmp));
        icmp[2..4].copy_from_slice(&csum.to_be_bytes());
        build_ipv4_frames(
            gw_mac,
            src_mac,
            src_ip,
            dst_ip,
            IP_PROTO_ICMP,
            1,
            DEFAULT_MTU,
            &icmp,
        )
        .into_iter()
        .next()
        .unwrap()
    }

    #[tokio::test]
    async fn arp_and_icmp_echo_to_gateway_and_dns() {
        let cfg = UserNetConfig {
            guest_ip: Ipv4Addr::new(10, 0, 2, 22),
            ..UserNetConfig::default()
        };
        let guest_mac = [0x02, 0x53, 0x4c, 0x00, 0x00, 0x16];
        let (tx, mut rx, handle) = UserNetGateway::spawn_channels(cfg.clone());

        // 1. ARP request for 10.0.2.2
        tx.send(make_arp_request(guest_mac, cfg.guest_ip, cfg.gateway_ip))
            .await
            .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let eth = EthFrame::parse(&frame).unwrap();
        assert_eq!(eth.ethertype, ETH_TYPE_ARP);
        let arp = ArpPacket::parse(eth.payload).unwrap();
        assert_eq!(arp.oper, ArpPacket::OP_REPLY);
        assert_eq!(arp.spa, cfg.gateway_ip);
        assert_eq!(arp.sha, cfg.gateway_mac);
        assert_eq!(arp.tha, guest_mac);

        // 2. ICMP echo request to 10.0.2.3 (DNS IP)
        tx.send(make_icmp_echo_request(
            guest_mac,
            cfg.gateway_mac,
            cfg.guest_ip,
            cfg.dns_ip,
            0x42,
            7,
            b"slim-ping",
        ))
        .await
        .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let eth = EthFrame::parse(&frame).unwrap();
        assert_eq!(eth.dst_mac, guest_mac);
        let ip = Ipv4Packet::parse(eth.payload).unwrap();
        assert_eq!(ip.src, cfg.dns_ip);
        assert_eq!(ip.dst, cfg.guest_ip);
        let icmp = IcmpEcho::parse(ip.payload).unwrap();
        assert_eq!(icmp.icmp_type, IcmpEcho::TYPE_ECHO_REPLY);
        assert_eq!(icmp.identifier, 0x42);
        assert_eq!(icmp.sequence, 7);
        assert_eq!(icmp.payload, b"slim-ping");

        handle.shutdown().await;
    }

    #[tokio::test]
    async fn unix_dgram_slim_handshake_and_udp_gateway_echo() {
        let dir = tempdir().unwrap();
        let host_sock = dir.path().join("nh.sock");
        let guest_sock = dir.path().join("ng.sock");
        let cfg = UserNetConfig {
            guest_ip: Ipv4Addr::new(10, 0, 2, 19),
            ..UserNetConfig::default()
        };
        let handle = UserNetGateway::spawn_unix_dgram(host_sock.clone(), cfg.clone()).unwrap();

        // Start a real localhost UDP echo server.
        let udp_srv = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = udp_srv.local_addr().unwrap().port();
        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let (n, peer) = udp_srv.recv_from(&mut buf).await.unwrap();
            udp_srv.send_to(&buf[..n], peer).await.unwrap();
        });

        let guest = UnixDatagram::bind(&guest_sock).unwrap();
        guest.connect(&host_sock).unwrap();
        guest.send(b"SLIM").await.unwrap();

        let guest_mac = [0x02, 0x53, 0x4c, 0xaa, 0xbb, 0x13];
        let udp_seg = build_udp_packet(
            cfg.guest_ip,
            cfg.gateway_ip,
            40000,
            udp_port,
            b"hello-usernet",
        );
        let frame = build_ipv4_frames(
            cfg.gateway_mac,
            guest_mac,
            cfg.guest_ip,
            cfg.gateway_ip,
            IP_PROTO_UDP,
            10,
            DEFAULT_MTU,
            &udp_seg,
        )
        .into_iter()
        .next()
        .unwrap();
        guest.send(&frame).await.unwrap();

        let mut resp = [0u8; 2048];
        let n = tokio::time::timeout(Duration::from_secs(2), guest.recv(&mut resp))
            .await
            .unwrap()
            .unwrap();
        let eth = EthFrame::parse(&resp[..n]).unwrap();
        assert_eq!(eth.dst_mac, guest_mac);
        let ip = Ipv4Packet::parse(eth.payload).unwrap();
        assert_eq!(ip.src, cfg.gateway_ip);
        assert_eq!(ip.dst, cfg.guest_ip);
        let udp = UdpPacket::parse(ip.payload).unwrap();
        assert_eq!(udp.src_port, udp_port);
        assert_eq!(udp.dst_port, 40000);
        assert_eq!(udp.payload, b"hello-usernet");

        srv_task.await.unwrap();
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn tcp_nat_handshake_data_ooo_fin_and_refused_rst() {
        let cfg = UserNetConfig {
            guest_ip: Ipv4Addr::new(10, 0, 2, 18),
            ..UserNetConfig::default()
        };
        let guest_mac = [0x02, 0x53, 0x4c, 0x00, 0x00, 0x12];
        let (tx, mut rx, handle) = UserNetGateway::spawn_channels(cfg.clone());

        // Start a real localhost TCP server that reads 10 bytes and echoes them back + closes.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open_port = listener.local_addr().unwrap().port();
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);

        let srv_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 10];
            sock.read_exact(&mut buf).await.unwrap();
            sock.write_all(&buf).await.unwrap();
            sock.shutdown().await.unwrap();
        });

        // 1. Connection to closed port returns RST|ACK.
        let rst_syn = build_tcp_segment(
            cfg.guest_ip,
            cfg.gateway_ip,
            41000,
            closed_port,
            500,
            0,
            TCP_SYN,
            65535,
            Some(1460),
            None,
            &[],
        );
        let frame = build_ipv4_frames(
            cfg.gateway_mac,
            guest_mac,
            cfg.guest_ip,
            cfg.gateway_ip,
            IP_PROTO_TCP,
            1,
            DEFAULT_MTU,
            &rst_syn,
        )
        .into_iter()
        .next()
        .unwrap();
        tx.send(frame).await.unwrap();

        let resp = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let tcp_rst = TcpPacket::parse(
            Ipv4Packet::parse(EthFrame::parse(&resp).unwrap().payload)
                .unwrap()
                .payload,
        )
        .unwrap();
        assert_eq!(tcp_rst.flags & (TCP_RST | TCP_ACK), TCP_RST | TCP_ACK);
        assert_eq!(tcp_rst.ack, 501);

        // 2. Full connection to open_port with out-of-order segment test.
        let guest_isn = 10_000u32;
        let syn = build_tcp_segment(
            cfg.guest_ip,
            cfg.gateway_ip,
            41001,
            open_port,
            guest_isn,
            0,
            TCP_SYN,
            65535,
            Some(1460),
            Some(4),
            &[],
        );
        tx.send(
            build_ipv4_frames(
                cfg.gateway_mac,
                guest_mac,
                cfg.guest_ip,
                cfg.gateway_ip,
                IP_PROTO_TCP,
                2,
                DEFAULT_MTU,
                &syn,
            )
            .into_iter()
            .next()
            .unwrap(),
        )
        .await
        .unwrap();

        let syn_ack_frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let syn_ack = TcpPacket::parse(
            Ipv4Packet::parse(EthFrame::parse(&syn_ack_frame).unwrap().payload)
                .unwrap()
                .payload,
        )
        .unwrap();
        assert_eq!(syn_ack.flags & (TCP_SYN | TCP_ACK), TCP_SYN | TCP_ACK);
        assert_eq!(syn_ack.ack, guest_isn + 1);
        let host_seq = syn_ack.seq + 1;

        // Send 3rd ACK.
        let ack3 = build_tcp_segment(
            cfg.guest_ip,
            cfg.gateway_ip,
            41001,
            open_port,
            guest_isn + 1,
            host_seq,
            TCP_ACK,
            65535,
            None,
            None,
            &[],
        );
        tx.send(
            build_ipv4_frames(
                cfg.gateway_mac,
                guest_mac,
                cfg.guest_ip,
                cfg.gateway_ip,
                IP_PROTO_TCP,
                3,
                DEFAULT_MTU,
                &ack3,
            )
            .into_iter()
            .next()
            .unwrap(),
        )
        .await
        .unwrap();

        // Send second 5 bytes + FIN OUT OF ORDER first (seq = guest_isn + 6), then first 5 bytes!
        let part2 = build_tcp_segment(
            cfg.guest_ip,
            cfg.gateway_ip,
            41001,
            open_port,
            guest_isn + 6,
            host_seq,
            TCP_ACK | TCP_PSH | TCP_FIN,
            65535,
            None,
            None,
            b"world",
        );
        tx.send(
            build_ipv4_frames(
                cfg.gateway_mac,
                guest_mac,
                cfg.guest_ip,
                cfg.gateway_ip,
                IP_PROTO_TCP,
                4,
                DEFAULT_MTU,
                &part2,
            )
            .into_iter()
            .next()
            .unwrap(),
        )
        .await
        .unwrap();

        let part1 = build_tcp_segment(
            cfg.guest_ip,
            cfg.gateway_ip,
            41001,
            open_port,
            guest_isn + 1,
            host_seq,
            TCP_ACK | TCP_PSH,
            65535,
            None,
            None,
            b"hello",
        );
        tx.send(
            build_ipv4_frames(
                cfg.gateway_mac,
                guest_mac,
                cfg.guest_ip,
                cfg.gateway_ip,
                IP_PROTO_TCP,
                5,
                DEFAULT_MTU,
                &part1,
            )
            .into_iter()
            .next()
            .unwrap(),
        )
        .await
        .unwrap();

        // Collect echoed bytes and FIN from host server.
        let mut echoed = Vec::new();
        let mut saw_fin = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !(echoed == b"helloworld" && saw_fin) {
            if let Ok(Some(f)) = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
                let tcp = TcpPacket::parse(
                    Ipv4Packet::parse(EthFrame::parse(&f).unwrap().payload)
                        .unwrap()
                        .payload,
                )
                .unwrap();
                if !tcp.payload.is_empty() {
                    echoed.extend_from_slice(tcp.payload);
                }
                if (tcp.flags & TCP_FIN) != 0 {
                    saw_fin = true;
                }
            }
        }

        assert_eq!(echoed, b"helloworld");
        assert!(saw_fin);
        srv_task.await.unwrap();
        handle.shutdown().await;
    }
}
