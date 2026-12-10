//! Minimal RFC 2131 DHCPv4 server assigning per-VM unique IPs and rejecting stale snapshot IPs.

use std::net::Ipv4Addr;

use super::wire::ETH_BROADCAST;
use super::UserNetConfig;

const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
const BOOTP_FIXED_LEN: usize = 236;
const DHCP_MIN_HEADER_LEN: usize = BOOTP_FIXED_LEN + 4;
const DHCP_LEASE_SECS: u32 = 86_400;

const OP_BOOTREQUEST: u8 = 1;
const OP_BOOTREPLY: u8 = 2;

const MSG_DISCOVER: u8 = 1;
const MSG_OFFER: u8 = 2;
const MSG_REQUEST: u8 = 3;
const MSG_ACK: u8 = 5;
const MSG_NAK: u8 = 6;
const MSG_INFORM: u8 = 8;

/// Reply produced by [`handle_dhcp`].
#[derive(Debug, Clone)]
pub(crate) struct DhcpReply {
    pub dst_mac: [u8; 6],
    pub dst_ip: Ipv4Addr,
    pub payload: Vec<u8>,
}

/// Process a DHCPv4 UDP payload from `(guest:68 -> *:67)` and return a serialized reply if valid.
pub(crate) fn handle_dhcp(udp_payload: &[u8], config: &UserNetConfig) -> Option<DhcpReply> {
    if udp_payload.len() < DHCP_MIN_HEADER_LEN {
        return None;
    }
    if udp_payload[0] != OP_BOOTREQUEST || udp_payload[1] != 1 || udp_payload[2] != 6 {
        return None;
    }
    if udp_payload[BOOTP_FIXED_LEN..DHCP_MIN_HEADER_LEN] != DHCP_MAGIC_COOKIE {
        return None;
    }

    let xid = &udp_payload[4..8];
    let flags = u16::from_be_bytes([udp_payload[10], udp_payload[11]]);
    let ciaddr = Ipv4Addr::new(
        udp_payload[12],
        udp_payload[13],
        udp_payload[14],
        udp_payload[15],
    );
    let giaddr = &udp_payload[24..28];
    let mut chaddr = [0u8; 16];
    chaddr.copy_from_slice(&udp_payload[28..44]);
    let client_mac: [u8; 6] = chaddr[..6].try_into().ok()?;

    let mut msg_type: Option<u8> = None;
    let mut req_ip: Option<Ipv4Addr> = None;
    let mut server_id: Option<Ipv4Addr> = None;

    let opts = &udp_payload[DHCP_MIN_HEADER_LEN..];
    let mut idx = 0usize;
    while idx < opts.len() {
        let code = opts[idx];
        idx += 1;
        if code == 0 {
            continue;
        }
        if code == 255 {
            break;
        }
        if idx >= opts.len() {
            break;
        }
        let len = opts[idx] as usize;
        idx += 1;
        if idx + len > opts.len() {
            break;
        }
        let val = &opts[idx..idx + len];
        idx += len;

        match code {
            53 if val.len() == 1 => msg_type = Some(val[0]),
            50 if val.len() == 4 => {
                req_ip = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3]));
            }
            54 if val.len() == 4 => {
                server_id = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3]));
            }
            _ => {}
        }
    }

    let msg = msg_type?;
    let broadcast_flag = (flags & 0x8000) != 0;

    match msg {
        MSG_DISCOVER => {
            let reply = build_bootp_reply(
                xid,
                flags,
                Ipv4Addr::UNSPECIFIED,
                config.guest_ip,
                config.gateway_ip,
                giaddr,
                &chaddr,
                MSG_OFFER,
                config,
                true,
            );
            Some(target_reply(
                broadcast_flag,
                client_mac,
                Ipv4Addr::UNSPECIFIED,
                config.guest_ip,
                reply,
            ))
        }
        MSG_REQUEST => {
            if let Some(sid) = server_id {
                if sid != config.gateway_ip {
                    return None;
                }
            }
            let requested = req_ip.or_else(|| (!ciaddr.is_unspecified()).then_some(ciaddr));
            if let Some(rip) = requested {
                if rip != config.guest_ip {
                    // Reject stale golden-snapshot IP (e.g. 10.0.2.15) so guest transitions cleanly.
                    let reply = build_nak_reply(xid, flags, giaddr, &chaddr, config.gateway_ip);
                    return Some(DhcpReply {
                        dst_mac: ETH_BROADCAST,
                        dst_ip: Ipv4Addr::BROADCAST,
                        payload: reply,
                    });
                }
            }
            let reply = build_bootp_reply(
                xid,
                flags,
                Ipv4Addr::UNSPECIFIED,
                config.guest_ip,
                config.gateway_ip,
                giaddr,
                &chaddr,
                MSG_ACK,
                config,
                true,
            );
            Some(target_reply(
                broadcast_flag,
                client_mac,
                ciaddr,
                config.guest_ip,
                reply,
            ))
        }
        MSG_INFORM => {
            let reply = build_bootp_reply(
                xid,
                flags,
                ciaddr,
                Ipv4Addr::UNSPECIFIED,
                config.gateway_ip,
                giaddr,
                &chaddr,
                MSG_ACK,
                config,
                false,
            );
            let dst_ip = if broadcast_flag || ciaddr.is_unspecified() {
                Ipv4Addr::BROADCAST
            } else {
                ciaddr
            };
            let dst_mac = if dst_ip.is_broadcast() {
                ETH_BROADCAST
            } else {
                client_mac
            };
            Some(DhcpReply {
                dst_mac,
                dst_ip,
                payload: reply,
            })
        }
        _ => None,
    }
}

fn target_reply(
    broadcast_flag: bool,
    client_mac: [u8; 6],
    ciaddr: Ipv4Addr,
    yiaddr: Ipv4Addr,
    payload: Vec<u8>,
) -> DhcpReply {
    if broadcast_flag {
        DhcpReply {
            dst_mac: ETH_BROADCAST,
            dst_ip: Ipv4Addr::BROADCAST,
            payload,
        }
    } else if !ciaddr.is_unspecified() {
        DhcpReply {
            dst_mac: client_mac,
            dst_ip: ciaddr,
            payload,
        }
    } else {
        DhcpReply {
            dst_mac: client_mac,
            dst_ip: yiaddr,
            payload,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_bootp_reply(
    xid: &[u8],
    flags: u16,
    ciaddr: Ipv4Addr,
    yiaddr: Ipv4Addr,
    siaddr: Ipv4Addr,
    giaddr: &[u8],
    chaddr: &[u8; 16],
    msg_type: u8,
    config: &UserNetConfig,
    include_lease_timers: bool,
) -> Vec<u8> {
    let mut out = vec![0u8; DHCP_MIN_HEADER_LEN];
    out[0] = OP_BOOTREPLY;
    out[1] = 1; // Ethernet
    out[2] = 6; // MAC len
    out[3] = 0; // hops
    out[4..8].copy_from_slice(xid);
    out[10..12].copy_from_slice(&flags.to_be_bytes());
    out[12..16].copy_from_slice(&ciaddr.octets());
    out[16..20].copy_from_slice(&yiaddr.octets());
    out[20..24].copy_from_slice(&siaddr.octets());
    out[24..28].copy_from_slice(giaddr);
    out[28..44].copy_from_slice(chaddr);
    out[BOOTP_FIXED_LEN..DHCP_MIN_HEADER_LEN].copy_from_slice(&DHCP_MAGIC_COOKIE);

    // 53: DHCP Message Type
    out.extend_from_slice(&[53, 1, msg_type]);
    // 54: Server Identifier
    out.extend_from_slice(&[54, 4]);
    out.extend_from_slice(&config.gateway_ip.octets());

    if include_lease_timers {
        // 51: Lease Time (86400s)
        out.extend_from_slice(&[51, 4]);
        out.extend_from_slice(&DHCP_LEASE_SECS.to_be_bytes());
        // 58: Renewal (T1)
        out.extend_from_slice(&[58, 4]);
        out.extend_from_slice(&(DHCP_LEASE_SECS / 2).to_be_bytes());
        // 59: Rebinding (T2)
        out.extend_from_slice(&[59, 4]);
        out.extend_from_slice(&((DHCP_LEASE_SECS * 7) / 8).to_be_bytes());
    }

    // 1: Subnet Mask
    out.extend_from_slice(&[1, 4]);
    out.extend_from_slice(&config.subnet_mask.octets());
    // 3: Router
    out.extend_from_slice(&[3, 4]);
    out.extend_from_slice(&config.gateway_ip.octets());
    // 6: DNS Server
    out.extend_from_slice(&[6, 4]);
    out.extend_from_slice(&config.dns_ip.octets());
    // 26: Interface MTU
    out.extend_from_slice(&[26, 2]);
    out.extend_from_slice(&(config.mtu as u16).to_be_bytes());
    // 28: Broadcast Address
    let bcast = subnet_broadcast(config.guest_ip, config.subnet_mask);
    out.extend_from_slice(&[28, 4]);
    out.extend_from_slice(&bcast.octets());
    // 255: End
    out.push(255);

    if out.len() < 300 {
        out.resize(300, 0);
    }
    out
}

fn build_nak_reply(
    xid: &[u8],
    flags: u16,
    giaddr: &[u8],
    chaddr: &[u8; 16],
    server_ip: Ipv4Addr,
) -> Vec<u8> {
    let mut out = vec![0u8; DHCP_MIN_HEADER_LEN];
    out[0] = OP_BOOTREPLY;
    out[1] = 1;
    out[2] = 6;
    out[4..8].copy_from_slice(xid);
    // Keep broadcast flag on NAK so unconfigured clients receive it reliably.
    let nak_flags = flags | 0x8000;
    out[10..12].copy_from_slice(&nak_flags.to_be_bytes());
    out[24..28].copy_from_slice(giaddr);
    out[28..44].copy_from_slice(chaddr);
    out[BOOTP_FIXED_LEN..DHCP_MIN_HEADER_LEN].copy_from_slice(&DHCP_MAGIC_COOKIE);

    out.extend_from_slice(&[53, 1, MSG_NAK]);
    out.extend_from_slice(&[54, 4]);
    out.extend_from_slice(&server_ip.octets());
    out.push(255);

    if out.len() < 300 {
        out.resize(300, 0);
    }
    out
}

fn subnet_broadcast(ip: Ipv4Addr, mask: Ipv4Addr) -> Ipv4Addr {
    let ip_u = u32::from(ip);
    let mask_u = u32::from(mask);
    Ipv4Addr::from((ip_u & mask_u) | !mask_u)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_dhcp_packet(
        msg_type: u8,
        ciaddr: Ipv4Addr,
        req_ip: Option<Ipv4Addr>,
        server_id: Option<Ipv4Addr>,
        broadcast: bool,
    ) -> Vec<u8> {
        let mut pkt = vec![0u8; DHCP_MIN_HEADER_LEN];
        pkt[0] = OP_BOOTREQUEST;
        pkt[1] = 1;
        pkt[2] = 6;
        pkt[4..8].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        if broadcast {
            pkt[10..12].copy_from_slice(&0x8000u16.to_be_bytes());
        }
        pkt[12..16].copy_from_slice(&ciaddr.octets());
        pkt[28..34].copy_from_slice(&[0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        pkt[BOOTP_FIXED_LEN..DHCP_MIN_HEADER_LEN].copy_from_slice(&DHCP_MAGIC_COOKIE);
        pkt.extend_from_slice(&[53, 1, msg_type]);
        if let Some(ip) = req_ip {
            pkt.extend_from_slice(&[50, 4]);
            pkt.extend_from_slice(&ip.octets());
        }
        if let Some(sid) = server_id {
            pkt.extend_from_slice(&[54, 4]);
            pkt.extend_from_slice(&sid.octets());
        }
        pkt.push(255);
        pkt
    }

    fn extract_msg_type(pkt: &[u8]) -> u8 {
        assert_eq!(pkt[BOOTP_FIXED_LEN..DHCP_MIN_HEADER_LEN], DHCP_MAGIC_COOKIE);
        assert_eq!(pkt[DHCP_MIN_HEADER_LEN], 53);
        pkt[DHCP_MIN_HEADER_LEN + 2]
    }

    #[test]
    fn dhcp_discover_request_and_stale_ip_nak() {
        let cfg = UserNetConfig {
            guest_ip: Ipv4Addr::new(10, 0, 2, 42),
            ..UserNetConfig::default()
        };

        // 1. DISCOVER -> OFFER 10.0.2.42
        let discover = sample_dhcp_packet(MSG_DISCOVER, Ipv4Addr::UNSPECIFIED, None, None, false);
        let offer = handle_dhcp(&discover, &cfg).unwrap();
        assert_eq!(extract_msg_type(&offer.payload), MSG_OFFER);
        assert_eq!(&offer.payload[16..20], &[10, 0, 2, 42]);
        assert_eq!(offer.dst_ip, Ipv4Addr::new(10, 0, 2, 42));

        // 2. REQUEST stale 10.0.2.15 (restored snapshot IP) -> NAK
        let stale_req = sample_dhcp_packet(
            MSG_REQUEST,
            Ipv4Addr::UNSPECIFIED,
            Some(Ipv4Addr::new(10, 0, 2, 15)),
            None,
            false,
        );
        let nak = handle_dhcp(&stale_req, &cfg).unwrap();
        assert_eq!(extract_msg_type(&nak.payload), MSG_NAK);
        assert_eq!(nak.dst_mac, ETH_BROADCAST);
        assert_eq!(nak.dst_ip, Ipv4Addr::BROADCAST);

        // 3. REQUEST 10.0.2.42 with matching server id + broadcast flag -> broadcast ACK
        let good_req = sample_dhcp_packet(
            MSG_REQUEST,
            Ipv4Addr::UNSPECIFIED,
            Some(Ipv4Addr::new(10, 0, 2, 42)),
            Some(cfg.gateway_ip),
            true,
        );
        let ack = handle_dhcp(&good_req, &cfg).unwrap();
        assert_eq!(extract_msg_type(&ack.payload), MSG_ACK);
        assert_eq!(&ack.payload[16..20], &[10, 0, 2, 42]);
        assert_eq!(ack.dst_mac, ETH_BROADCAST);
        assert_eq!(ack.dst_ip, Ipv4Addr::BROADCAST);

        // 4. REQUEST with mismatched server id -> ignored
        let other_srv = sample_dhcp_packet(
            MSG_REQUEST,
            Ipv4Addr::UNSPECIFIED,
            Some(Ipv4Addr::new(10, 0, 2, 42)),
            Some(Ipv4Addr::new(10, 0, 2, 99)),
            false,
        );
        assert!(handle_dhcp(&other_srv, &cfg).is_none());
    }
}
