//! ICMPv4 Echo Request handler (synthetic gateway/DNS replies + best-effort unprivileged external ping).

use std::net::Ipv4Addr;
use std::os::unix::io::RawFd;
use std::sync::Arc;

use tokio::sync::{mpsc, Semaphore};
use tracing::debug;

use super::wire::{build_icmp_echo_reply, checksum_add, checksum_finish, IcmpEcho, IP_PROTO_ICMP};
use super::{OutboundPacket, UserNetConfig};

const MAX_CONCURRENT_PINGS: usize = 32;

struct OwnedFd(RawFd);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` is an open file descriptor owned exclusively by this wrapper.
            unsafe { libc::close(self.0) };
        }
    }
}

/// Handles guest ICMPv4 Echo Requests.
pub(crate) struct IcmpNat {
    config: UserNetConfig,
    permits: Arc<Semaphore>,
    out_tx: mpsc::Sender<OutboundPacket>,
}

impl IcmpNat {
    pub fn new(config: UserNetConfig, out_tx: mpsc::Sender<OutboundPacket>) -> Self {
        Self {
            config,
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_PINGS)),
            out_tx,
        }
    }

    pub fn handle_packet(&self, guest_ip: Ipv4Addr, dst_ip: Ipv4Addr, raw_icmp: &[u8]) {
        let Some(echo) = IcmpEcho::parse(raw_icmp) else {
            return;
        };
        if echo.icmp_type != IcmpEcho::TYPE_ECHO_REQUEST || echo.code != 0 {
            return;
        }

        if dst_ip == self.config.gateway_ip || dst_ip == self.config.dns_ip {
            let reply = build_icmp_echo_reply(echo.identifier, echo.sequence, echo.payload);
            let _ = self.out_tx.try_send(OutboundPacket {
                dst_mac: None,
                src_ip: dst_ip,
                dst_ip: guest_ip,
                proto: IP_PROTO_ICMP,
                payload: reply,
            });
            return;
        }

        if dst_ip.is_multicast() || dst_ip.is_broadcast() || dst_ip.is_unspecified() {
            return;
        }

        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            return;
        };
        let tx = self.out_tx.clone();
        let req_bytes = raw_icmp.to_vec();
        let guest_ident = echo.identifier;
        let req_seq = echo.sequence;

        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if let Some(reply) = external_icmp_echo(dst_ip, &req_bytes, guest_ident, req_seq) {
                let _ = tx.blocking_send(OutboundPacket {
                    dst_mac: None,
                    src_ip: dst_ip,
                    dst_ip: guest_ip,
                    proto: IP_PROTO_ICMP,
                    payload: reply,
                });
            }
        });
    }
}

fn external_icmp_echo(
    dst_ip: Ipv4Addr,
    req_bytes: &[u8],
    guest_ident: u16,
    req_seq: u16,
) -> Option<Vec<u8>> {
    // SAFETY: Standard POSIX socket creation for unprivileged ICMP datagram.
    let raw_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_ICMP) };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        debug!(%dst_ip, error = %err, "unprivileged ICMP socket unavailable");
        return None;
    }
    let fd = OwnedFd(raw_fd);

    let tv = libc::timeval {
        tv_sec: 2,
        tv_usec: 0,
    };
    // SAFETY: `tv` matches `timeval` layout required for `SO_RCVTIMEO`.
    unsafe {
        libc::setsockopt(
            fd.0,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }

    // Build request copy with valid ICMP checksum.
    let mut pkt = req_bytes.to_vec();
    if pkt.len() < 8 {
        return None;
    }
    pkt[2] = 0;
    pkt[3] = 0;
    let csum = checksum_finish(checksum_add(0, &pkt));
    pkt[2..4].copy_from_slice(&csum.to_be_bytes());

    // SAFETY: Zeroed `sockaddr_in` populated with target IPv4 address.
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    #[cfg(target_os = "macos")]
    {
        addr.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    }
    addr.sin_family = libc::AF_INET as libc::sa_family_t;
    addr.sin_port = 0;
    addr.sin_addr = libc::in_addr {
        s_addr: u32::from_ne_bytes(dst_ip.octets()),
    };

    // SAFETY: Valid buffer pointer and `sockaddr_in` size passed to `sendto`.
    let sent = unsafe {
        libc::sendto(
            fd.0,
            pkt.as_ptr().cast(),
            pkt.len(),
            0,
            (&addr as *const libc::sockaddr_in).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if sent < 0 {
        return None;
    }

    let mut recv_buf = [0u8; 2048];
    // SAFETY: Valid mutable buffer passed to `recv`.
    let recvd = unsafe { libc::recv(fd.0, recv_buf.as_mut_ptr().cast(), recv_buf.len(), 0) };
    if recvd < 8 {
        return None;
    }
    let slice = &recv_buf[..recvd as usize];
    // On macOS, DGRAM ICMP recv may include the 20-byte IPv4 header; strip it if present.
    let icmp_slice = if (slice[0] >> 4) == 4 && slice.len() >= 28 {
        let ihl = ((slice[0] & 0x0f) as usize) * 4;
        if ihl >= 20 && slice.len() >= ihl + 8 {
            &slice[ihl..]
        } else {
            slice
        }
    } else {
        slice
    };

    let echo = IcmpEcho::parse(icmp_slice)?;
    if echo.icmp_type != IcmpEcho::TYPE_ECHO_REPLY || echo.sequence != req_seq {
        return None;
    }
    Some(build_icmp_echo_reply(guest_ident, req_seq, echo.payload))
}
