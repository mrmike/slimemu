//! Stateful UDP NAT engine mapping guest flows to host `UdpSocket`s and DNS forwarder.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinHandle;
use tracing::debug;

use super::dns::DnsResolver;
use super::wire::{build_udp_packet, IP_PROTO_UDP};
use super::{OutboundPacket, UserNetConfig};

const MAX_UDP_FLOWS: usize = 256;
const MAX_CONCURRENT_DNS: usize = 64;
const UDP_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UdpKey {
    guest_ip: Ipv4Addr,
    guest_port: u16,
}

struct UdpFlow {
    sock: Arc<UdpSocket>,
    gateway_ports: Arc<Mutex<HashSet<u16>>>,
    recv_task: JoinHandle<()>,
    last_active: Instant,
}

impl Drop for UdpFlow {
    fn drop(&mut self) {
        self.recv_task.abort();
    }
}

/// Manages guest UDP NAT flows and `dns_ip:53` forwarding.
pub(crate) struct UdpNat {
    config: UserNetConfig,
    dns: Arc<DnsResolver>,
    dns_permits: Arc<Semaphore>,
    out_tx: mpsc::Sender<OutboundPacket>,
    flows: HashMap<UdpKey, UdpFlow>,
}

impl UdpNat {
    pub fn new(
        config: UserNetConfig,
        dns: Arc<DnsResolver>,
        out_tx: mpsc::Sender<OutboundPacket>,
    ) -> Self {
        Self {
            config,
            dns,
            dns_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_DNS)),
            out_tx,
            flows: HashMap::new(),
        }
    }

    pub async fn handle_packet(
        &mut self,
        guest_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
    ) {
        if src_port == 0 || dst_port == 0 {
            return;
        }

        // Route DNS queries sent to configured gateway DNS IP directly through host resolver.
        if dst_ip == self.config.dns_ip && dst_port == 53 {
            let Ok(permit) = self.dns_permits.clone().try_acquire_owned() else {
                debug!("dropping DNS query: concurrency limit reached");
                return;
            };
            let dns = Arc::clone(&self.dns);
            let tx = self.out_tx.clone();
            let dns_ip = self.config.dns_ip;
            let query = payload.to_vec();
            tokio::spawn(async move {
                let _permit = permit;
                if let Some(resp) = dns.forward_udp_query(&query).await {
                    let udp_seg = build_udp_packet(dns_ip, guest_ip, 53, src_port, &resp);
                    let _ = tx
                        .send(OutboundPacket {
                            dst_mac: None,
                            src_ip: dns_ip,
                            dst_ip: guest_ip,
                            proto: IP_PROTO_UDP,
                            payload: udp_seg,
                        })
                        .await;
                }
            });
            return;
        }

        // Ignore broadcast / multicast traffic.
        if dst_ip.is_multicast()
            || dst_ip.is_broadcast()
            || dst_ip == subnet_broadcast(self.config.guest_ip, self.config.subnet_mask)
        {
            return;
        }

        let key = UdpKey {
            guest_ip,
            guest_port: src_port,
        };

        if !self.flows.contains_key(&key) {
            if self.flows.len() >= MAX_UDP_FLOWS {
                self.evict_oldest();
            }
            let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
                return;
            };
            let sock = Arc::new(sock);
            let gateway_ports = Arc::new(Mutex::new(HashSet::new()));
            let recv_sock = Arc::clone(&sock);
            let recv_gw_ports = Arc::clone(&gateway_ports);
            let tx = self.out_tx.clone();
            let gw_ip = self.config.gateway_ip;

            let recv_task = tokio::spawn(async move {
                let mut buf = vec![0u8; 65_535];
                loop {
                    match recv_sock.recv_from(&mut buf).await {
                        Ok((n, SocketAddr::V4(peer))) => {
                            let peer_ip = *peer.ip();
                            let src_ip = if peer_ip == Ipv4Addr::LOCALHOST
                                && recv_gw_ports
                                    .lock()
                                    .map(|s| s.contains(&peer.port()))
                                    .unwrap_or(false)
                            {
                                gw_ip
                            } else {
                                peer_ip
                            };
                            let udp_seg = build_udp_packet(
                                src_ip,
                                guest_ip,
                                peer.port(),
                                src_port,
                                &buf[..n],
                            );
                            if tx
                                .send(OutboundPacket {
                                    dst_mac: None,
                                    src_ip,
                                    dst_ip: guest_ip,
                                    proto: IP_PROTO_UDP,
                                    payload: udp_seg,
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok((_, SocketAddr::V6(_))) => {}
                        Err(_) => break,
                    }
                }
            });

            self.flows.insert(
                key,
                UdpFlow {
                    sock,
                    gateway_ports,
                    recv_task,
                    last_active: Instant::now(),
                },
            );
        }

        if let Some(flow) = self.flows.get_mut(&key) {
            flow.last_active = Instant::now();
            let target_ip = if dst_ip == self.config.gateway_ip {
                if let Ok(mut set) = flow.gateway_ports.lock() {
                    set.insert(dst_port);
                }
                Ipv4Addr::LOCALHOST
            } else {
                dst_ip
            };
            let target = SocketAddr::V4(SocketAddrV4::new(target_ip, dst_port));
            if let Err(err) = flow.sock.send_to(payload, target).await {
                debug!(%target, error = %err, "UDP forward send_to failed");
            }
        }
    }

    pub fn sweep_idle(&mut self, now: Instant) {
        self.flows
            .retain(|_, flow| now.saturating_duration_since(flow.last_active) < UDP_IDLE_TIMEOUT);
    }

    fn evict_oldest(&mut self) {
        if let Some(oldest_key) = self
            .flows
            .iter()
            .min_by_key(|(_, f)| f.last_active)
            .map(|(k, _)| *k)
        {
            self.flows.remove(&oldest_key);
        }
    }
}

fn subnet_broadcast(ip: Ipv4Addr, mask: Ipv4Addr) -> Ipv4Addr {
    let ip_u = u32::from(ip);
    let mask_u = u32::from(mask);
    Ipv4Addr::from((ip_u & mask_u) | !mask_u)
}
