//! Low-level Ethernet II, ARP, IPv4, ICMPv4, UDP, and TCP wire frame parsers & builders.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

pub const ETH_HEADER_LEN: usize = 14;
pub const ETH_TYPE_IPV4: u16 = 0x0800;
pub const ETH_TYPE_ARP: u16 = 0x0806;
pub const ETH_TYPE_IPV6: u16 = 0x86DD;
pub const ETH_BROADCAST: [u8; 6] = [0xff; 6];

pub const IP_PROTO_ICMP: u8 = 1;
pub const IP_PROTO_TCP: u8 = 6;
pub const IP_PROTO_UDP: u8 = 17;

pub const DEFAULT_MTU: usize = 1500;

pub const TCP_FIN: u8 = 0x01;
pub const TCP_SYN: u8 = 0x02;
pub const TCP_RST: u8 = 0x04;
pub const TCP_PSH: u8 = 0x08;
pub const TCP_ACK: u8 = 0x10;

const FRAG_TTL: Duration = Duration::from_secs(10);
const MAX_FRAG_FLOWS: usize = 32;
const MAX_FRAG_BYTES: usize = 65_535;

/// Accumulate ones-complement 16-bit big-endian sum for RFC 1071 internet checksums.
pub fn checksum_add(mut acc: u32, data: &[u8]) -> u32 {
    let (chunks, rem) = data.as_chunks::<2>();
    for pair in chunks {
        acc += u16::from_be_bytes(*pair) as u32;
    }
    if let Some(&last) = rem.first() {
        acc += (last as u32) << 8;
    }
    acc
}

/// Fold carry bits and take ones complement.
pub fn checksum_finish(mut acc: u32) -> u16 {
    while (acc >> 16) != 0 {
        acc = (acc & 0xffff) + (acc >> 16);
    }
    !(acc as u16)
}

/// Compute IPv4 header checksum (assumes bytes 10..12 are zeroed or overwritten).
pub fn ipv4_header_checksum(hdr: &[u8]) -> u16 {
    checksum_finish(checksum_add(0, hdr))
}

/// Compute TCP/UDP pseudo-header + payload checksum.
pub fn transport_checksum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, segment: &[u8]) -> u16 {
    let mut acc = 0u32;
    acc = checksum_add(acc, &src.octets());
    acc = checksum_add(acc, &dst.octets());
    acc += proto as u32;
    acc += segment.len() as u32;
    acc = checksum_add(acc, segment);
    checksum_finish(acc)
}

/// Parsed Ethernet II frame view.
#[derive(Debug, Clone, Copy)]
pub struct EthFrame<'a> {
    pub dst_mac: [u8; 6],
    pub src_mac: [u8; 6],
    pub ethertype: u16,
    pub payload: &'a [u8],
}

impl<'a> EthFrame<'a> {
    pub fn parse(buf: &'a [u8]) -> Option<Self> {
        if buf.len() < ETH_HEADER_LEN {
            return None;
        }
        let mut dst_mac = [0u8; 6];
        let mut src_mac = [0u8; 6];
        dst_mac.copy_from_slice(&buf[0..6]);
        src_mac.copy_from_slice(&buf[6..12]);
        let ethertype = u16::from_be_bytes([buf[12], buf[13]]);
        Some(Self {
            dst_mac,
            src_mac,
            ethertype,
            payload: &buf[ETH_HEADER_LEN..],
        })
    }
}

/// Construct a raw Ethernet II frame.
pub fn build_eth_frame(
    dst_mac: [u8; 6],
    src_mac: [u8; 6],
    ethertype: u16,
    payload: &[u8],
) -> Vec<u8> {
    let mut frame = Vec::with_capacity(ETH_HEADER_LEN + payload.len());
    frame.extend_from_slice(&dst_mac);
    frame.extend_from_slice(&src_mac);
    frame.extend_from_slice(&ethertype.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// Parsed Ethernet ARP packet for IPv4.
#[derive(Debug, Clone, Copy)]
pub struct ArpPacket {
    pub oper: u16,
    pub sha: [u8; 6],
    pub spa: Ipv4Addr,
    pub tha: [u8; 6],
    pub tpa: Ipv4Addr,
}

impl ArpPacket {
    pub const LEN: usize = 28;
    pub const OP_REQUEST: u16 = 1;
    pub const OP_REPLY: u16 = 2;

    pub fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::LEN {
            return None;
        }
        let htype = u16::from_be_bytes([buf[0], buf[1]]);
        let ptype = u16::from_be_bytes([buf[2], buf[3]]);
        let hlen = buf[4];
        let plen = buf[5];
        if htype != 1 || ptype != ETH_TYPE_IPV4 || hlen != 6 || plen != 4 {
            return None;
        }
        let oper = u16::from_be_bytes([buf[6], buf[7]]);
        let mut sha = [0u8; 6];
        let mut tha = [0u8; 6];
        sha.copy_from_slice(&buf[8..14]);
        let spa = Ipv4Addr::new(buf[14], buf[15], buf[16], buf[17]);
        tha.copy_from_slice(&buf[18..24]);
        let tpa = Ipv4Addr::new(buf[24], buf[25], buf[26], buf[27]);
        Some(Self {
            oper,
            sha,
            spa,
            tha,
            tpa,
        })
    }
}

/// Build an ARP reply payload (28 bytes).
pub fn build_arp_reply(
    sender_mac: [u8; 6],
    sender_ip: Ipv4Addr,
    target_mac: [u8; 6],
    target_ip: Ipv4Addr,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(ArpPacket::LEN);
    out.extend_from_slice(&1u16.to_be_bytes()); // Ethernet
    out.extend_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
    out.push(6);
    out.push(4);
    out.extend_from_slice(&ArpPacket::OP_REPLY.to_be_bytes());
    out.extend_from_slice(&sender_mac);
    out.extend_from_slice(&sender_ip.octets());
    out.extend_from_slice(&target_mac);
    out.extend_from_slice(&target_ip.octets());
    out
}

/// Parsed IPv4 packet view.
#[derive(Debug, Clone, Copy)]
pub struct Ipv4Packet<'a> {
    pub ihl: usize,
    pub id: u16,
    pub more_fragments: bool,
    pub frag_offset_bytes: usize,
    pub ttl: u8,
    pub protocol: u8,
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub payload: &'a [u8],
}

impl<'a> Ipv4Packet<'a> {
    pub fn parse(buf: &'a [u8]) -> Option<Self> {
        if buf.len() < 20 {
            return None;
        }
        let version = buf[0] >> 4;
        let ihl = ((buf[0] & 0x0f) as usize) * 4;
        if version != 4 || ihl < 20 || buf.len() < ihl {
            return None;
        }
        let total_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if total_len < ihl || total_len > buf.len() {
            return None;
        }
        let id = u16::from_be_bytes([buf[4], buf[5]]);
        let flags_frag = u16::from_be_bytes([buf[6], buf[7]]);
        let more_fragments = (flags_frag & 0x2000) != 0;
        let frag_offset_bytes = ((flags_frag & 0x1fff) as usize) * 8;
        let ttl = buf[8];
        let protocol = buf[9];
        let src = Ipv4Addr::new(buf[12], buf[13], buf[14], buf[15]);
        let dst = Ipv4Addr::new(buf[16], buf[17], buf[18], buf[19]);
        Some(Self {
            ihl,
            id,
            more_fragments,
            frag_offset_bytes,
            ttl,
            protocol,
            src,
            dst,
            payload: &buf[ihl..total_len],
        })
    }
}

/// Construct one or more Ethernet II + IPv4 frames, fragmenting cleanly if `20 + payload.len() > mtu`.
#[allow(clippy::too_many_arguments)]
pub fn build_ipv4_frames(
    dst_mac: [u8; 6],
    src_mac: [u8; 6],
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    protocol: u8,
    ip_id: u16,
    mtu: usize,
    payload: &[u8],
) -> Vec<Vec<u8>> {
    let eff_mtu = mtu.max(68);
    let max_payload = eff_mtu.saturating_sub(20);
    if payload.len() <= max_payload {
        return vec![build_single_ipv4_frame(
            dst_mac, src_mac, src_ip, dst_ip, protocol, ip_id, 0x4000, payload,
        )];
    }

    // Fragment payload on 8-byte boundaries.
    let chunk_size = (max_payload & !7).max(8);
    let mut frames = Vec::with_capacity(payload.len().div_ceil(chunk_size));
    let mut offset = 0usize;
    while offset < payload.len() {
        let end = (offset + chunk_size).min(payload.len());
        let mf = if end < payload.len() { 0x2000u16 } else { 0u16 };
        let frag_units = ((offset / 8) as u16) & 0x1fff;
        frames.push(build_single_ipv4_frame(
            dst_mac,
            src_mac,
            src_ip,
            dst_ip,
            protocol,
            ip_id,
            mf | frag_units,
            &payload[offset..end],
        ));
        offset = end;
    }
    frames
}

#[allow(clippy::too_many_arguments)]
fn build_single_ipv4_frame(
    dst_mac: [u8; 6],
    src_mac: [u8; 6],
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    protocol: u8,
    ip_id: u16,
    flags_frag: u16,
    payload: &[u8],
) -> Vec<u8> {
    let total_len = (20 + payload.len()) as u16;
    let mut out = Vec::with_capacity(ETH_HEADER_LEN + total_len as usize);
    out.extend_from_slice(&dst_mac);
    out.extend_from_slice(&src_mac);
    out.extend_from_slice(&ETH_TYPE_IPV4.to_be_bytes());

    let ip_start = out.len();
    out.push(0x45); // Version 4, IHL 5 (20 bytes)
    out.push(0x00); // DSCP / ECN
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&ip_id.to_be_bytes());
    out.extend_from_slice(&flags_frag.to_be_bytes());
    out.push(64); // TTL
    out.push(protocol);
    out.extend_from_slice(&[0, 0]); // Checksum placeholder
    out.extend_from_slice(&src_ip.octets());
    out.extend_from_slice(&dst_ip.octets());

    let csum = ipv4_header_checksum(&out[ip_start..ip_start + 20]);
    out[ip_start + 10..ip_start + 12].copy_from_slice(&csum.to_be_bytes());

    out.extend_from_slice(payload);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FragKey {
    src: Ipv4Addr,
    dst: Ipv4Addr,
    id: u16,
    proto: u8,
}

struct FragBuffer {
    created_at: Instant,
    total_len: Option<usize>,
    received_bytes: usize,
    holes: Vec<(usize, Vec<u8>)>,
}

/// Bounded IPv4 fragment reassembler for guest-originated fragmented datagrams.
#[derive(Default)]
pub struct FragmentReassembler {
    entries: HashMap<FragKey, FragBuffer>,
}

impl FragmentReassembler {
    pub fn sweep_expired(&mut self, now: Instant) {
        self.entries
            .retain(|_, v| now.saturating_duration_since(v.created_at) < FRAG_TTL);
    }

    /// Feed a parsed IPv4 packet. Returns `(src, dst, protocol, complete_payload)` once complete.
    pub fn process(&mut self, pkt: &Ipv4Packet<'_>, now: Instant) -> Option<Vec<u8>> {
        if !pkt.more_fragments && pkt.frag_offset_bytes == 0 {
            return Some(pkt.payload.to_vec());
        }

        let end = pkt.frag_offset_bytes.checked_add(pkt.payload.len())?;
        if end > MAX_FRAG_BYTES || pkt.payload.is_empty() {
            return None;
        }

        self.sweep_expired(now);

        let key = FragKey {
            src: pkt.src,
            dst: pkt.dst,
            id: pkt.id,
            proto: pkt.protocol,
        };

        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_FRAG_FLOWS {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, b)| b.created_at)
                .map(|(k, _)| *k)
            {
                self.entries.remove(&oldest_key);
            }
        }

        let entry = self.entries.entry(key).or_insert_with(|| FragBuffer {
            created_at: now,
            total_len: None,
            received_bytes: 0,
            holes: Vec::new(),
        });

        if !pkt.more_fragments {
            entry.total_len = Some(end);
        }
        entry.received_bytes = entry.received_bytes.saturating_add(pkt.payload.len());
        if entry.received_bytes > MAX_FRAG_BYTES * 2 {
            self.entries.remove(&key);
            return None;
        }
        entry
            .holes
            .push((pkt.frag_offset_bytes, pkt.payload.to_vec()));

        let expected_len = entry.total_len?;
        if expected_len == 0 || expected_len > MAX_FRAG_BYTES {
            self.entries.remove(&key);
            return None;
        }

        let mut ranges: Vec<(usize, usize)> = entry
            .holes
            .iter()
            .map(|(off, data)| (*off, (*off).saturating_add(data.len())))
            .collect();
        ranges.sort_unstable();

        let mut covered = 0usize;
        for (start, stop) in ranges {
            if start > covered {
                return None;
            }
            if stop > covered {
                covered = stop;
            }
        }
        if covered < expected_len {
            return None;
        }

        let completed = self.entries.remove(&key)?;
        let mut out = vec![0u8; expected_len];
        for (off, data) in completed.holes {
            let copy_end = off.saturating_add(data.len()).min(expected_len);
            if off < copy_end {
                out[off..copy_end].copy_from_slice(&data[..copy_end - off]);
            }
        }
        Some(out)
    }
}

/// Parsed UDP datagram view.
#[derive(Debug, Clone, Copy)]
pub struct UdpPacket<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub payload: &'a [u8],
}

impl<'a> UdpPacket<'a> {
    pub fn parse(buf: &'a [u8]) -> Option<Self> {
        if buf.len() < 8 {
            return None;
        }
        let src_port = u16::from_be_bytes([buf[0], buf[1]]);
        let dst_port = u16::from_be_bytes([buf[2], buf[3]]);
        let len = u16::from_be_bytes([buf[4], buf[5]]) as usize;
        if len < 8 || len > buf.len() {
            return None;
        }
        Some(Self {
            src_port,
            dst_port,
            payload: &buf[8..len],
        })
    }
}

/// Build a UDP segment with RFC 1071 checksum.
pub fn build_udp_packet(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let total_len = (8 + payload.len()) as u16;
    let mut seg = Vec::with_capacity(total_len as usize);
    seg.extend_from_slice(&src_port.to_be_bytes());
    seg.extend_from_slice(&dst_port.to_be_bytes());
    seg.extend_from_slice(&total_len.to_be_bytes());
    seg.extend_from_slice(&[0, 0]);
    seg.extend_from_slice(payload);

    let mut csum = transport_checksum(src_ip, dst_ip, IP_PROTO_UDP, &seg);
    if csum == 0 {
        csum = 0xffff;
    }
    seg[6..8].copy_from_slice(&csum.to_be_bytes());
    seg
}

/// Parsed ICMPv4 Echo packet view.
#[derive(Debug, Clone, Copy)]
pub struct IcmpEcho<'a> {
    pub icmp_type: u8,
    pub code: u8,
    pub identifier: u16,
    pub sequence: u16,
    pub payload: &'a [u8],
}

impl<'a> IcmpEcho<'a> {
    pub const TYPE_ECHO_REPLY: u8 = 0;
    pub const TYPE_ECHO_REQUEST: u8 = 8;

    pub fn parse(buf: &'a [u8]) -> Option<Self> {
        if buf.len() < 8 {
            return None;
        }
        let icmp_type = buf[0];
        let code = buf[1];
        let identifier = u16::from_be_bytes([buf[4], buf[5]]);
        let sequence = u16::from_be_bytes([buf[6], buf[7]]);
        Some(Self {
            icmp_type,
            code,
            identifier,
            sequence,
            payload: &buf[8..],
        })
    }
}

/// Build an ICMP Echo Reply packet (type=0, code=0) with valid checksum.
pub fn build_icmp_echo_reply(identifier: u16, sequence: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.push(IcmpEcho::TYPE_ECHO_REPLY);
    out.push(0);
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&identifier.to_be_bytes());
    out.extend_from_slice(&sequence.to_be_bytes());
    out.extend_from_slice(payload);
    let csum = checksum_finish(checksum_add(0, &out));
    out[2..4].copy_from_slice(&csum.to_be_bytes());
    out
}

/// Parsed TCP segment view.
#[derive(Debug, Clone, Copy)]
pub struct TcpPacket<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub mss: Option<u16>,
    pub wscale: Option<u8>,
    pub payload: &'a [u8],
}

impl<'a> TcpPacket<'a> {
    pub fn parse(buf: &'a [u8]) -> Option<Self> {
        if buf.len() < 20 {
            return None;
        }
        let src_port = u16::from_be_bytes([buf[0], buf[1]]);
        let dst_port = u16::from_be_bytes([buf[2], buf[3]]);
        let seq = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let ack = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let data_offset = ((buf[12] >> 4) as usize) * 4;
        if data_offset < 20 || data_offset > buf.len() {
            return None;
        }
        let flags = buf[13];
        let window = u16::from_be_bytes([buf[14], buf[15]]);

        let mut mss = None;
        let mut wscale = None;
        let mut opts = &buf[20..data_offset];
        while !opts.is_empty() {
            match opts[0] {
                0 => break, // EOL
                1 => {
                    // NOP
                    opts = &opts[1..];
                }
                kind => {
                    if opts.len() < 2 {
                        break;
                    }
                    let opt_len = opts[1] as usize;
                    if opt_len < 2 || opt_len > opts.len() {
                        break;
                    }
                    if kind == 2 && opt_len == 4 {
                        mss = Some(u16::from_be_bytes([opts[2], opts[3]]));
                    } else if kind == 3 && opt_len == 3 {
                        wscale = Some(opts[2].min(14));
                    }
                    opts = &opts[opt_len..];
                }
            }
        }

        Some(Self {
            src_port,
            dst_port,
            seq,
            ack,
            flags,
            window,
            mss,
            wscale,
            payload: &buf[data_offset..],
        })
    }
}

/// Build a TCP segment (including optional MSS & Window Scale options for SYN/SYN-ACK).
#[allow(clippy::too_many_arguments)]
pub fn build_tcp_segment(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
    wscale: Option<u8>,
    payload: &[u8],
) -> Vec<u8> {
    let mut opts = Vec::new();
    if let Some(m) = mss {
        opts.push(2);
        opts.push(4);
        opts.extend_from_slice(&m.to_be_bytes());
    }
    if let Some(ws) = wscale {
        opts.push(1); // NOP for clean alignment
        opts.push(3);
        opts.push(3);
        opts.push(ws.min(14));
    }
    while opts.len() % 4 != 0 {
        opts.push(1); // NOP padding to 4-byte boundary
    }

    let hdr_len = 20 + opts.len();
    let data_offset = ((hdr_len / 4) as u8) << 4;

    let mut seg = Vec::with_capacity(hdr_len + payload.len());
    seg.extend_from_slice(&src_port.to_be_bytes());
    seg.extend_from_slice(&dst_port.to_be_bytes());
    seg.extend_from_slice(&seq.to_be_bytes());
    seg.extend_from_slice(&ack.to_be_bytes());
    seg.push(data_offset);
    seg.push(flags);
    seg.extend_from_slice(&window.to_be_bytes());
    seg.extend_from_slice(&[0, 0]); // Checksum placeholder
    seg.extend_from_slice(&[0, 0]); // Urgent pointer
    seg.extend_from_slice(&opts);
    seg.extend_from_slice(payload);

    let csum = transport_checksum(src_ip, dst_ip, IP_PROTO_TCP, &seg);
    seg[16..18].copy_from_slice(&csum.to_be_bytes());
    seg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_fragmentation_and_reassembly_roundtrip() {
        let src_ip = Ipv4Addr::new(10, 0, 2, 16);
        let dst_ip = Ipv4Addr::new(10, 0, 2, 2);
        let payload: Vec<u8> = (0..3500u32).map(|i| (i & 0xff) as u8).collect();
        let frames = build_ipv4_frames(
            [0x02; 6],
            [0x04; 6],
            src_ip,
            dst_ip,
            IP_PROTO_UDP,
            42,
            DEFAULT_MTU,
            &payload,
        );
        assert_eq!(frames.len(), 3);

        let mut reassembler = FragmentReassembler::default();
        let now = Instant::now();
        // Feed fragments out of order (last, middle, first).
        for idx in [2, 1, 0] {
            let eth = EthFrame::parse(&frames[idx]).unwrap();
            let ip = Ipv4Packet::parse(eth.payload).unwrap();
            let csum = ipv4_header_checksum(&eth.payload[..ip.ihl]);
            assert_eq!(csum, 0, "IPv4 header checksum must verify to 0");
            let res = reassembler.process(&ip, now);
            if idx == 0 {
                assert_eq!(res.as_deref(), Some(payload.as_slice()));
            } else {
                assert!(res.is_none());
            }
        }
    }

    #[test]
    fn tcp_options_parse_and_build() {
        let src = Ipv4Addr::new(10, 0, 2, 2);
        let dst = Ipv4Addr::new(10, 0, 2, 16);
        let raw = build_tcp_segment(
            src,
            dst,
            80,
            54321,
            1000,
            2000,
            TCP_SYN | TCP_ACK,
            65535,
            Some(1460),
            Some(4),
            b"",
        );
        assert_eq!(transport_checksum(src, dst, IP_PROTO_TCP, &raw), 0);
        let parsed = TcpPacket::parse(&raw).unwrap();
        assert_eq!(parsed.mss, Some(1460));
        assert_eq!(parsed.wscale, Some(4));
        assert_eq!(parsed.flags, TCP_SYN | TCP_ACK);
    }
}
