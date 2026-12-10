//! RFC-compliant userspace TCP NAT engine mapping guest TCP connections to host `TcpStream`s.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinHandle;
use tracing::debug;

use super::dns::DnsResolver;
use super::wire::{
    build_tcp_segment, TcpPacket, IP_PROTO_TCP, TCP_ACK, TCP_FIN, TCP_PSH, TCP_RST, TCP_SYN,
};
use super::{OutboundPacket, UserNetConfig};

const MAX_TCP_FLOWS: usize = 256;
const DEFAULT_MSS: usize = 1460;
const RECV_BUF_CAP: usize = 256 * 1024;
const SEND_BUF_CAP: usize = 512 * 1024;
const READ_CHUNK_SIZE: usize = 16 * 1024;
const MAX_OOO_SEGMENTS: usize = 32;
const MAX_OOO_BYTES: usize = 64 * 1024;
const LOCAL_WSCALE: u8 = 4;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_RTO: Duration = Duration::from_millis(250);
const MAX_RTO: Duration = Duration::from_secs(8);
const MAX_RETRIES: u32 = 10;
const INITIAL_PERSIST_INTERVAL: Duration = Duration::from_millis(500);
const MAX_PERSIST_INTERVAL: Duration = Duration::from_secs(5);
const TIME_WAIT_TTL: Duration = Duration::from_secs(2);
const IDLE_ESTABLISHED_TTL: Duration = Duration::from_secs(300);
const IDLE_CLOSING_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TcpKey {
    pub guest_ip: Ipv4Addr,
    pub guest_port: u16,
    pub remote_ip: Ipv4Addr,
    pub remote_port: u16,
}

enum WriterCmd {
    Data(Vec<u8>),
    Shutdown,
}

pub(crate) enum TcpEvent {
    ConnectOk {
        key: TcpKey,
        conn_id: u64,
        stream: TcpStream,
    },
    ConnectErr {
        key: TcpKey,
        conn_id: u64,
    },
    HostData {
        key: TcpKey,
        conn_id: u64,
        data: Vec<u8>,
    },
    HostEof {
        key: TcpKey,
        conn_id: u64,
    },
    HostError {
        key: TcpKey,
        conn_id: u64,
    },
    HostWrote {
        key: TcpKey,
        conn_id: u64,
        bytes: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TcpState {
    Connecting,
    SynReceived,
    Active,
    TimeWait(Instant),
}

struct TcpFlow {
    id: u64,
    state: TcpState,
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_wnd: u32,
    snd_wscale: u8,
    rcv_nxt: u32,
    rcv_wscale: u8,
    mss: usize,
    last_adv_wnd: usize,
    send_buf: VecDeque<u8>,
    read_budget: Arc<Semaphore>,
    unflushed_rx_bytes: usize,
    ooo: BTreeMap<u32, Vec<u8>>,
    ooo_bytes: usize,
    pending_fin_seq: Option<u32>,
    guest_fin_recvd: bool,
    host_eof: bool,
    fin_sent: bool,
    fin_acked: bool,
    dup_acks: u32,
    rto: Duration,
    rto_deadline: Option<Instant>,
    retransmit_count: u32,
    persist_interval: Duration,
    persist_deadline: Option<Instant>,
    last_activity: Instant,
    writer_tx: Option<mpsc::UnboundedSender<WriterCmd>>,
    tasks: Vec<JoinHandle<()>>,
}

impl TcpFlow {
    fn abort_tasks(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.writer_tx = None;
    }

    fn advertised_window(&self) -> (u16, usize) {
        let used = self.unflushed_rx_bytes.saturating_add(self.ooo_bytes);
        let avail = RECV_BUF_CAP.saturating_sub(used);
        let scaled = (avail >> self.rcv_wscale).min(u16::MAX as usize) as u16;
        (scaled, avail)
    }
}

impl Drop for TcpFlow {
    fn drop(&mut self) {
        self.abort_tasks();
    }
}

/// Userspace TCP NAT state machine.
pub(crate) struct TcpNat {
    config: UserNetConfig,
    dns: Arc<DnsResolver>,
    out_tx: mpsc::Sender<OutboundPacket>,
    event_tx: mpsc::Sender<TcpEvent>,
    flows: HashMap<TcpKey, TcpFlow>,
    next_id: u64,
    isn_counter: u32,
}

impl TcpNat {
    pub fn new(
        config: UserNetConfig,
        dns: Arc<DnsResolver>,
        out_tx: mpsc::Sender<OutboundPacket>,
        event_tx: mpsc::Sender<TcpEvent>,
    ) -> Self {
        Self {
            config,
            dns,
            out_tx,
            event_tx,
            flows: HashMap::new(),
            next_id: 1,
            isn_counter: 0x1020_3040,
        }
    }

    fn next_iss(&mut self) -> u32 {
        self.isn_counter = self.isn_counter.wrapping_add(64_001);
        self.isn_counter
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_segment(
        &self,
        key: TcpKey,
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
        mss: Option<u16>,
        wscale: Option<u8>,
        payload: &[u8],
    ) {
        let seg = build_tcp_segment(
            key.remote_ip,
            key.guest_ip,
            key.remote_port,
            key.guest_port,
            seq,
            ack,
            flags,
            window,
            mss,
            wscale,
            payload,
        );
        let _ = self.out_tx.try_send(OutboundPacket {
            dst_mac: None,
            src_ip: key.remote_ip,
            dst_ip: key.guest_ip,
            proto: IP_PROTO_TCP,
            payload: seg,
        });
    }

    fn emit_rst_for_unknown(&self, key: TcpKey, seg: &TcpPacket<'_>) {
        if (seg.flags & TCP_RST) != 0 {
            return;
        }
        if (seg.flags & TCP_ACK) != 0 {
            self.emit_segment(key, seg.ack, 0, TCP_RST, 0, None, None, &[]);
        } else {
            let seg_len = (seg.payload.len() as u32)
                .wrapping_add(u32::from((seg.flags & (TCP_SYN | TCP_FIN)) != 0));
            self.emit_segment(
                key,
                0,
                seg.seq.wrapping_add(seg_len),
                TCP_RST | TCP_ACK,
                0,
                None,
                None,
                &[],
            );
        }
    }

    pub fn handle_segment(&mut self, guest_ip: Ipv4Addr, remote_ip: Ipv4Addr, raw_tcp: &[u8]) {
        let Some(pkt) = TcpPacket::parse(raw_tcp) else {
            return;
        };
        if pkt.src_port == 0 || pkt.dst_port == 0 {
            return;
        }
        if remote_ip.is_multicast() || remote_ip.is_broadcast() || remote_ip.is_unspecified() {
            return;
        }

        let key = TcpKey {
            guest_ip,
            guest_port: pkt.src_port,
            remote_ip,
            remote_port: pkt.dst_port,
        };

        if !self.flows.contains_key(&key) {
            if (pkt.flags & TCP_SYN) != 0 && (pkt.flags & (TCP_ACK | TCP_RST)) == 0 {
                self.start_connection(key, &pkt);
            } else {
                self.emit_rst_for_unknown(key, &pkt);
            }
            return;
        }

        if (pkt.flags & TCP_RST) != 0 {
            self.flows.remove(&key);
            return;
        }

        let now = Instant::now();
        let state = self.flows.get(&key).map(|f| f.state);
        match state {
            Some(TcpState::Connecting) => {
                // Guest retransmitted SYN while connect() is still in flight; ignore cleanly.
            }
            Some(TcpState::SynReceived) => {
                if (pkt.flags & TCP_SYN) != 0 && (pkt.flags & TCP_ACK) == 0 {
                    // Retransmitted SYN: resend SYN|ACK.
                    let (iss, rcv_nxt, wnd, mss, ws_opt) = {
                        let flow = self.flows.get(&key).expect("flow exists");
                        let (w, _) = flow.advertised_window();
                        let ws = if flow.rcv_wscale > 0 {
                            Some(flow.rcv_wscale)
                        } else {
                            None
                        };
                        (flow.iss, flow.rcv_nxt, w, flow.mss as u16, ws)
                    };
                    self.emit_segment(
                        key,
                        iss,
                        rcv_nxt,
                        TCP_SYN | TCP_ACK,
                        wnd,
                        Some(mss),
                        ws_opt,
                        &[],
                    );
                    return;
                }

                if (pkt.flags & TCP_ACK) != 0 {
                    let ack_ok = {
                        let flow = self.flows.get(&key).expect("flow exists");
                        pkt.ack == flow.snd_nxt
                    };
                    if ack_ok {
                        {
                            let flow = self.flows.get_mut(&key).expect("flow exists");
                            flow.state = TcpState::Active;
                            flow.snd_una = pkt.ack;
                            flow.snd_wnd =
                                ((pkt.window as u32) << flow.snd_wscale).min(4 * 1024 * 1024);
                            flow.rto_deadline = None;
                            flow.retransmit_count = 0;
                            flow.last_activity = now;
                        }
                        self.process_active_segment(key, &pkt, now);
                    }
                }
            }
            Some(TcpState::Active) => {
                self.process_active_segment(key, &pkt, now);
            }
            Some(TcpState::TimeWait(_)) => {
                // Re-starting a connection on same 4-tuple with fresh SYN during TIME_WAIT.
                if (pkt.flags & TCP_SYN) != 0 && (pkt.flags & TCP_ACK) == 0 {
                    self.flows.remove(&key);
                    self.start_connection(key, &pkt);
                } else {
                    let (snd_nxt, rcv_nxt, wnd) = {
                        let flow = self.flows.get(&key).expect("flow exists");
                        let (w, _) = flow.advertised_window();
                        (flow.snd_nxt, flow.rcv_nxt, w)
                    };
                    self.emit_segment(key, snd_nxt, rcv_nxt, TCP_ACK, wnd, None, None, &[]);
                }
            }
            None => {}
        }
    }

    fn start_connection(&mut self, key: TcpKey, syn: &TcpPacket<'_>) {
        if self.flows.len() >= MAX_TCP_FLOWS {
            self.evict_oldest_flow();
        }

        let conn_id = self.next_id;
        self.next_id += 1;
        let iss = self.next_iss();
        let mss = syn
            .mss
            .map(|m| (m as usize).clamp(536, DEFAULT_MSS))
            .unwrap_or(DEFAULT_MSS);
        let (snd_wscale, rcv_wscale) = match syn.wscale {
            Some(ws) => (ws.min(14), LOCAL_WSCALE),
            None => (0, 0),
        };
        let init_wnd = (syn.window as u32).min(65_535);
        let rcv_nxt = syn.seq.wrapping_add(1);

        let target: SocketAddr = if key.remote_ip == self.config.gateway_ip {
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, key.remote_port))
        } else if key.remote_ip == self.config.dns_ip && key.remote_port == 53 {
            SocketAddr::new(self.dns.primary_upstream(), 53)
        } else {
            SocketAddr::V4(SocketAddrV4::new(key.remote_ip, key.remote_port))
        };

        let event_tx = self.event_tx.clone();
        let connect_task = tokio::spawn(async move {
            let res = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(target)).await;
            match res {
                Ok(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    let _ = event_tx
                        .send(TcpEvent::ConnectOk {
                            key,
                            conn_id,
                            stream,
                        })
                        .await;
                }
                Ok(Err(err)) => {
                    debug!(%target, error = %err, "TCP NAT connect failed");
                    let _ = event_tx.send(TcpEvent::ConnectErr { key, conn_id }).await;
                }
                Err(_) => {
                    debug!(%target, "TCP NAT connect timed out");
                    let _ = event_tx.send(TcpEvent::ConnectErr { key, conn_id }).await;
                }
            }
        });

        self.flows.insert(
            key,
            TcpFlow {
                id: conn_id,
                state: TcpState::Connecting,
                iss,
                snd_una: iss,
                snd_nxt: iss,
                snd_wnd: init_wnd,
                snd_wscale,
                rcv_nxt,
                rcv_wscale,
                mss,
                last_adv_wnd: RECV_BUF_CAP,
                send_buf: VecDeque::new(),
                read_budget: Arc::new(Semaphore::new(SEND_BUF_CAP)),
                unflushed_rx_bytes: 0,
                ooo: BTreeMap::new(),
                ooo_bytes: 0,
                pending_fin_seq: None,
                guest_fin_recvd: false,
                host_eof: false,
                fin_sent: false,
                fin_acked: false,
                dup_acks: 0,
                rto: INITIAL_RTO,
                rto_deadline: None,
                retransmit_count: 0,
                persist_interval: INITIAL_PERSIST_INTERVAL,
                persist_deadline: None,
                last_activity: Instant::now(),
                writer_tx: None,
                tasks: vec![connect_task],
            },
        );
    }

    pub fn handle_event(&mut self, ev: TcpEvent) {
        let now = Instant::now();
        match ev {
            TcpEvent::ConnectOk {
                key,
                conn_id,
                stream,
            } => {
                let (iss, rcv_nxt, mss, rcv_wscale, wnd, read_budget) = {
                    let Some(flow) = self.flows.get_mut(&key) else {
                        return;
                    };
                    if flow.id != conn_id || flow.state != TcpState::Connecting {
                        return;
                    }
                    flow.tasks.clear();
                    flow.state = TcpState::SynReceived;
                    flow.snd_nxt = flow.iss.wrapping_add(1);
                    flow.rto = INITIAL_RTO;
                    flow.rto_deadline = Some(now + INITIAL_RTO);
                    flow.last_activity = now;
                    let (w, avail) = flow.advertised_window();
                    flow.last_adv_wnd = avail;
                    (
                        flow.iss,
                        flow.rcv_nxt,
                        flow.mss as u16,
                        flow.rcv_wscale,
                        w,
                        Arc::clone(&flow.read_budget),
                    )
                };

                let (mut reader, mut writer) = stream.into_split();
                let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<WriterCmd>();

                let ev_tx_read = self.event_tx.clone();
                let reader_task = tokio::spawn(async move {
                    let mut buf = vec![0u8; READ_CHUNK_SIZE];
                    loop {
                        let Ok(permit) = read_budget
                            .clone()
                            .acquire_many_owned(READ_CHUNK_SIZE as u32)
                            .await
                        else {
                            break;
                        };
                        match reader.read(&mut buf).await {
                            Ok(0) => {
                                drop(permit);
                                let _ = ev_tx_read.send(TcpEvent::HostEof { key, conn_id }).await;
                                break;
                            }
                            Ok(n) => {
                                permit.forget();
                                if READ_CHUNK_SIZE > n {
                                    read_budget.add_permits(READ_CHUNK_SIZE - n);
                                }
                                if ev_tx_read
                                    .send(TcpEvent::HostData {
                                        key,
                                        conn_id,
                                        data: buf[..n].to_vec(),
                                    })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Err(_) => {
                                drop(permit);
                                let _ = ev_tx_read.send(TcpEvent::HostError { key, conn_id }).await;
                                break;
                            }
                        }
                    }
                });

                let ev_tx_write = self.event_tx.clone();
                let writer_task = tokio::spawn(async move {
                    while let Some(cmd) = writer_rx.recv().await {
                        match cmd {
                            WriterCmd::Data(data) => {
                                let len = data.len();
                                if writer.write_all(&data).await.is_err() {
                                    let _ = ev_tx_write
                                        .send(TcpEvent::HostError { key, conn_id })
                                        .await;
                                    break;
                                }
                                let _ = ev_tx_write
                                    .send(TcpEvent::HostWrote {
                                        key,
                                        conn_id,
                                        bytes: len,
                                    })
                                    .await;
                            }
                            WriterCmd::Shutdown => {
                                let _ = writer.shutdown().await;
                                break;
                            }
                        }
                    }
                });

                if let Some(flow) = self.flows.get_mut(&key) {
                    flow.writer_tx = Some(writer_tx);
                    flow.tasks.push(reader_task);
                    flow.tasks.push(writer_task);
                }

                let ws_opt = if rcv_wscale > 0 {
                    Some(rcv_wscale)
                } else {
                    None
                };
                self.emit_segment(
                    key,
                    iss,
                    rcv_nxt,
                    TCP_SYN | TCP_ACK,
                    wnd,
                    Some(mss),
                    ws_opt,
                    &[],
                );
            }

            TcpEvent::ConnectErr { key, conn_id } => {
                let Some(flow) = self.flows.get(&key) else {
                    return;
                };
                if flow.id != conn_id {
                    return;
                }
                let rcv_nxt = flow.rcv_nxt;
                self.flows.remove(&key);
                self.emit_segment(key, 0, rcv_nxt, TCP_RST | TCP_ACK, 0, None, None, &[]);
            }

            TcpEvent::HostData { key, conn_id, data } => {
                let Some(flow) = self.flows.get_mut(&key) else {
                    return;
                };
                if flow.id != conn_id {
                    return;
                }
                flow.send_buf.extend(data);
                flow.last_activity = now;
                if flow.state == TcpState::Active {
                    self.flush_tx(key, now, false);
                }
            }

            TcpEvent::HostEof { key, conn_id } => {
                let Some(flow) = self.flows.get_mut(&key) else {
                    return;
                };
                if flow.id != conn_id {
                    return;
                }
                flow.host_eof = true;
                flow.last_activity = now;
                if flow.state == TcpState::Active {
                    self.flush_tx(key, now, false);
                }
            }

            TcpEvent::HostError { key, conn_id } => {
                let Some(flow) = self.flows.get(&key) else {
                    return;
                };
                if flow.id != conn_id {
                    return;
                }
                let (snd_nxt, rcv_nxt) = (flow.snd_nxt, flow.rcv_nxt);
                self.flows.remove(&key);
                self.emit_segment(key, snd_nxt, rcv_nxt, TCP_RST | TCP_ACK, 0, None, None, &[]);
            }

            TcpEvent::HostWrote {
                key,
                conn_id,
                bytes,
            } => {
                let send_wnd_update = {
                    let Some(flow) = self.flows.get_mut(&key) else {
                        return;
                    };
                    if flow.id != conn_id {
                        return;
                    }
                    flow.unflushed_rx_bytes = flow.unflushed_rx_bytes.saturating_sub(bytes);
                    let (wnd, avail) = flow.advertised_window();
                    if flow.state == TcpState::Active
                        && flow.last_adv_wnd < 16 * 1024
                        && avail >= 64 * 1024
                    {
                        flow.last_adv_wnd = avail;
                        Some((flow.snd_nxt, flow.rcv_nxt, wnd))
                    } else {
                        None
                    }
                };
                if let Some((seq, ack, wnd)) = send_wnd_update {
                    self.emit_segment(key, seq, ack, TCP_ACK, wnd, None, None, &[]);
                }
            }
        }
    }

    fn process_active_segment(&mut self, key: TcpKey, pkt: &TcpPacket<'_>, now: Instant) {
        let mut need_ack = false;
        let mut fast_retransmit: Option<(u32, u32, Vec<u8>, u16)> = None;
        let mut entered_time_wait = false;

        {
            let Some(flow) = self.flows.get_mut(&key) else {
                return;
            };
            flow.last_activity = now;

            let new_wnd = ((pkt.window as u32) << flow.snd_wscale).min(4 * 1024 * 1024);

            // 1. Process incoming ACK.
            if (pkt.flags & TCP_ACK) != 0 {
                let old_una = flow.snd_una;
                let data_end = flow.snd_una.wrapping_add(flow.send_buf.len() as u32);
                if seq_gt(pkt.ack, old_una) && seq_le(pkt.ack, flow.snd_nxt) {
                    let acked_fin =
                        flow.fin_sent && !flow.fin_acked && pkt.ack == data_end.wrapping_add(1);
                    let data_ack = if acked_fin || seq_gt(pkt.ack, data_end) {
                        data_end
                    } else {
                        pkt.ack
                    };
                    let acked_bytes = data_ack.wrapping_sub(old_una) as usize;
                    if acked_bytes > 0 {
                        flow.send_buf.drain(..acked_bytes);
                        flow.read_budget.add_permits(acked_bytes);
                    }
                    if acked_fin {
                        flow.fin_acked = true;
                    }
                    flow.snd_una = pkt.ack;
                    flow.dup_acks = 0;
                    flow.retransmit_count = 0;
                    flow.rto = INITIAL_RTO;
                    if flow.snd_una == flow.snd_nxt {
                        flow.rto_deadline = None;
                    } else {
                        flow.rto_deadline = Some(now + flow.rto);
                    }
                } else if pkt.ack == old_una
                    && pkt.payload.is_empty()
                    && (pkt.flags & TCP_FIN) == 0
                    && new_wnd == flow.snd_wnd
                    && !flow.send_buf.is_empty()
                {
                    flow.dup_acks = flow.dup_acks.saturating_add(1);
                    if flow.dup_acks == 3 {
                        let len = flow.send_buf.len().min(flow.mss);
                        let seg_data: Vec<u8> = flow.send_buf.iter().take(len).copied().collect();
                        let (wnd, avail) = flow.advertised_window();
                        flow.last_adv_wnd = avail;
                        fast_retransmit = Some((flow.snd_una, flow.rcv_nxt, seg_data, wnd));
                    }
                }
                flow.snd_wnd = new_wnd;
                if flow.snd_wnd > 0 {
                    flow.persist_deadline = None;
                    flow.persist_interval = INITIAL_PERSIST_INTERVAL;
                }
            }

            // 2. Process incoming guest payload and out-of-order reassembly.
            if !pkt.payload.is_empty() && !flow.guest_fin_recvd {
                let (_, avail) = flow.advertised_window();
                if seq_le(pkt.seq, flow.rcv_nxt) {
                    let overlap = flow.rcv_nxt.wrapping_sub(pkt.seq) as usize;
                    if overlap < pkt.payload.len() && avail > 0 {
                        let fresh = &pkt.payload[overlap..];
                        let take = fresh.len().min(avail);
                        if take > 0 {
                            if let Some(tx) = &flow.writer_tx {
                                let _ = tx.send(WriterCmd::Data(fresh[..take].to_vec()));
                            }
                            flow.unflushed_rx_bytes += take;
                            flow.rcv_nxt = flow.rcv_nxt.wrapping_add(take as u32);
                            need_ack = true;
                        }
                    } else if overlap < pkt.payload.len() {
                        // Window full: send ACK with current window.
                        need_ack = true;
                    } else {
                        // Duplicate already-received data: re-ACK so peer advances.
                        need_ack = true;
                    }
                } else {
                    // Out-of-order segment: cache within bounded limits and send dup ACK.
                    let dist = pkt.seq.wrapping_sub(flow.rcv_nxt) as usize;
                    if dist <= avail
                        && flow.ooo.len() < MAX_OOO_SEGMENTS
                        && flow.ooo_bytes + pkt.payload.len() <= MAX_OOO_BYTES
                    {
                        if let Some(old) = flow.ooo.insert(pkt.seq, pkt.payload.to_vec()) {
                            flow.ooo_bytes = flow.ooo_bytes.saturating_sub(old.len());
                        }
                        flow.ooo_bytes += pkt.payload.len();
                    }
                    need_ack = true;
                }

                // Drain contiguous out-of-order chunks.
                loop {
                    let next_key = flow.ooo.keys().next().copied();
                    let Some(entry_seq) = next_key else {
                        break;
                    };
                    if seq_gt(entry_seq, flow.rcv_nxt) {
                        break;
                    }
                    let chunk = flow.ooo.remove(&entry_seq).expect("key exists");
                    flow.ooo_bytes = flow.ooo_bytes.saturating_sub(chunk.len());
                    let overlap = flow.rcv_nxt.wrapping_sub(entry_seq) as usize;
                    if overlap < chunk.len() {
                        let fresh = &chunk[overlap..];
                        if let Some(tx) = &flow.writer_tx {
                            let _ = tx.send(WriterCmd::Data(fresh.to_vec()));
                        }
                        flow.unflushed_rx_bytes += fresh.len();
                        flow.rcv_nxt = flow.rcv_nxt.wrapping_add(fresh.len() as u32);
                        need_ack = true;
                    }
                }
            }

            // 3. Process guest FIN.
            if (pkt.flags & TCP_FIN) != 0 && !flow.guest_fin_recvd {
                let fin_seq = pkt.seq.wrapping_add(pkt.payload.len() as u32);
                if fin_seq == flow.rcv_nxt {
                    flow.rcv_nxt = flow.rcv_nxt.wrapping_add(1);
                    flow.guest_fin_recvd = true;
                    if let Some(tx) = &flow.writer_tx {
                        let _ = tx.send(WriterCmd::Shutdown);
                    }
                    need_ack = true;
                } else if seq_gt(fin_seq, flow.rcv_nxt) {
                    flow.pending_fin_seq = Some(fin_seq);
                    need_ack = true;
                }
            } else if !flow.guest_fin_recvd && flow.pending_fin_seq == Some(flow.rcv_nxt) {
                flow.rcv_nxt = flow.rcv_nxt.wrapping_add(1);
                flow.guest_fin_recvd = true;
                flow.pending_fin_seq = None;
                if let Some(tx) = &flow.writer_tx {
                    let _ = tx.send(WriterCmd::Shutdown);
                }
                need_ack = true;
            }

            if flow.fin_acked && flow.guest_fin_recvd {
                flow.state = TcpState::TimeWait(now + TIME_WAIT_TTL);
                entered_time_wait = true;
            }
        }

        if let Some((seq, ack, payload, wnd)) = fast_retransmit {
            self.emit_segment(key, seq, ack, TCP_ACK | TCP_PSH, wnd, None, None, &payload);
        }

        if entered_time_wait {
            if need_ack {
                if let Some(flow) = self.flows.get(&key) {
                    let (wnd, _) = flow.advertised_window();
                    self.emit_segment(
                        key,
                        flow.snd_nxt,
                        flow.rcv_nxt,
                        TCP_ACK,
                        wnd,
                        None,
                        None,
                        &[],
                    );
                }
            }
            return;
        }

        self.flush_tx(key, now, need_ack);
    }

    fn flush_tx(&mut self, key: TcpKey, now: Instant, force_ack: bool) {
        let mut ack_needed = force_ack;
        let mut to_send: Vec<(u32, u32, u8, u16, Vec<u8>)> = Vec::new();

        {
            let Some(flow) = self.flows.get_mut(&key) else {
                return;
            };
            if flow.state != TcpState::Active {
                return;
            }

            let data_in_flight = flow.snd_nxt.wrapping_sub(flow.snd_una) as usize;
            let unsent_avail = flow.send_buf.len().saturating_sub(data_in_flight);
            let wnd_avail = (flow.snd_wnd as usize).saturating_sub(data_in_flight);

            if unsent_avail > 0 && wnd_avail == 0 {
                if flow.persist_deadline.is_none() {
                    flow.persist_deadline = Some(now + flow.persist_interval);
                }
            } else {
                let mut can_send = unsent_avail.min(wnd_avail);
                let mut offset = data_in_flight;
                let (wnd, avail) = flow.advertised_window();
                flow.last_adv_wnd = avail;

                while can_send > 0 {
                    let chunk_len = can_send.min(flow.mss);
                    let chunk: Vec<u8> = flow
                        .send_buf
                        .range(offset..offset + chunk_len)
                        .copied()
                        .collect();
                    let seq = flow.snd_nxt;
                    flow.snd_nxt = flow.snd_nxt.wrapping_add(chunk_len as u32);
                    offset += chunk_len;
                    can_send -= chunk_len;
                    let flags = if can_send == 0 {
                        TCP_ACK | TCP_PSH
                    } else {
                        TCP_ACK
                    };
                    to_send.push((seq, flow.rcv_nxt, flags, wnd, chunk));
                    ack_needed = false;
                }
            }

            // Send FIN once host EOF is reached and all buffered data has been queued for TX.
            let remaining_unsent = flow
                .send_buf
                .len()
                .saturating_sub(flow.snd_nxt.wrapping_sub(flow.snd_una) as usize);
            if flow.host_eof && !flow.fin_sent && remaining_unsent == 0 {
                let (wnd, avail) = flow.advertised_window();
                flow.last_adv_wnd = avail;
                let fin_seq = flow.snd_nxt;
                flow.snd_nxt = flow.snd_nxt.wrapping_add(1);
                flow.fin_sent = true;
                to_send.push((fin_seq, flow.rcv_nxt, TCP_FIN | TCP_ACK, wnd, Vec::new()));
                ack_needed = false;
            }

            if !to_send.is_empty() && flow.rto_deadline.is_none() {
                flow.rto_deadline = Some(now + flow.rto);
            }

            if ack_needed {
                let (wnd, avail) = flow.advertised_window();
                flow.last_adv_wnd = avail;
                to_send.push((flow.snd_nxt, flow.rcv_nxt, TCP_ACK, wnd, Vec::new()));
            }
        }

        for (seq, ack, flags, wnd, payload) in to_send {
            self.emit_segment(key, seq, ack, flags, wnd, None, None, &payload);
        }
    }

    pub fn tick(&mut self, now: Instant) {
        struct PendingTcpEmit {
            key: TcpKey,
            seq: u32,
            ack: u32,
            flags: u8,
            window: u16,
            mss: Option<u16>,
            wscale: Option<u8>,
            payload: Vec<u8>,
        }

        let keys: Vec<TcpKey> = self.flows.keys().copied().collect();
        let mut to_remove: Vec<TcpKey> = Vec::new();
        let mut rsts: Vec<(TcpKey, u32, u32)> = Vec::new();
        let mut emits: Vec<PendingTcpEmit> = Vec::new();

        for key in keys {
            let Some(flow) = self.flows.get_mut(&key) else {
                continue;
            };
            match flow.state {
                TcpState::TimeWait(deadline) => {
                    if now >= deadline {
                        to_remove.push(key);
                    }
                    continue;
                }
                TcpState::Connecting => {
                    if now.saturating_duration_since(flow.last_activity) > IDLE_CLOSING_TTL {
                        to_remove.push(key);
                    }
                    continue;
                }
                TcpState::SynReceived => {
                    if let Some(deadline) = flow.rto_deadline {
                        if now >= deadline {
                            flow.retransmit_count += 1;
                            if flow.retransmit_count > MAX_RETRIES {
                                rsts.push((key, 0, flow.rcv_nxt));
                                to_remove.push(key);
                                continue;
                            }
                            flow.rto = (flow.rto * 2).min(MAX_RTO);
                            flow.rto_deadline = Some(now + flow.rto);
                            let (wnd, _) = flow.advertised_window();
                            let ws_opt = (flow.rcv_wscale > 0).then_some(flow.rcv_wscale);
                            emits.push(PendingTcpEmit {
                                key,
                                seq: flow.iss,
                                ack: flow.rcv_nxt,
                                flags: TCP_SYN | TCP_ACK,
                                window: wnd,
                                mss: Some(flow.mss as u16),
                                wscale: ws_opt,
                                payload: Vec::new(),
                            });
                        }
                    }
                    continue;
                }
                TcpState::Active => {
                    let idle_limit = if flow.fin_sent || flow.guest_fin_recvd {
                        IDLE_CLOSING_TTL
                    } else {
                        IDLE_ESTABLISHED_TTL
                    };
                    if now.saturating_duration_since(flow.last_activity) > idle_limit {
                        rsts.push((key, flow.snd_nxt, flow.rcv_nxt));
                        to_remove.push(key);
                        continue;
                    }
                }
            }

            // Active state retransmissions & zero-window persist probe.
            if let Some(deadline) = flow.rto_deadline {
                if now >= deadline && seq_gt(flow.snd_nxt, flow.snd_una) {
                    flow.retransmit_count += 1;
                    if flow.retransmit_count > MAX_RETRIES {
                        rsts.push((key, flow.snd_nxt, flow.rcv_nxt));
                        to_remove.push(key);
                        continue;
                    }
                    flow.rto = (flow.rto * 2).min(MAX_RTO);
                    flow.rto_deadline = Some(now + flow.rto);
                    let (wnd, avail) = flow.advertised_window();
                    flow.last_adv_wnd = avail;
                    if !flow.send_buf.is_empty() {
                        let len = flow.send_buf.len().min(flow.mss);
                        let payload: Vec<u8> = flow.send_buf.iter().take(len).copied().collect();
                        emits.push(PendingTcpEmit {
                            key,
                            seq: flow.snd_una,
                            ack: flow.rcv_nxt,
                            flags: TCP_ACK | TCP_PSH,
                            window: wnd,
                            mss: None,
                            wscale: None,
                            payload,
                        });
                    } else if flow.fin_sent && !flow.fin_acked {
                        emits.push(PendingTcpEmit {
                            key,
                            seq: flow.snd_una,
                            ack: flow.rcv_nxt,
                            flags: TCP_FIN | TCP_ACK,
                            window: wnd,
                            mss: None,
                            wscale: None,
                            payload: Vec::new(),
                        });
                    }
                }
            } else if let Some(p_deadline) = flow.persist_deadline {
                if now >= p_deadline && !flow.send_buf.is_empty() && flow.snd_wnd == 0 {
                    flow.persist_interval = (flow.persist_interval * 2).min(MAX_PERSIST_INTERVAL);
                    flow.persist_deadline = Some(now + flow.persist_interval);
                    let (wnd, _) = flow.advertised_window();
                    // Zero-window probe: 1 byte behind snd_una triggers an updated window ACK.
                    emits.push(PendingTcpEmit {
                        key,
                        seq: flow.snd_una.wrapping_sub(1),
                        ack: flow.rcv_nxt,
                        flags: TCP_ACK,
                        window: wnd,
                        mss: None,
                        wscale: None,
                        payload: Vec::new(),
                    });
                }
            }
        }

        for k in to_remove {
            self.flows.remove(&k);
        }
        for (key, seq, ack) in rsts {
            self.emit_segment(key, seq, ack, TCP_RST | TCP_ACK, 0, None, None, &[]);
        }
        for seg in emits {
            self.emit_segment(
                seg.key,
                seg.seq,
                seg.ack,
                seg.flags,
                seg.window,
                seg.mss,
                seg.wscale,
                &seg.payload,
            );
        }
    }

    fn evict_oldest_flow(&mut self) {
        if let Some(oldest) = self
            .flows
            .iter()
            .min_by_key(|(_, f)| f.last_activity)
            .map(|(k, _)| *k)
        {
            self.flows.remove(&oldest);
        }
    }
}

#[cfg(test)]
#[inline]
fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

#[inline]
fn seq_gt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_wraparound_helpers_handle_u32_boundary() {
        assert!(seq_lt(u32::MAX - 5, 10));
        assert!(seq_le(u32::MAX, 0));
        assert!(seq_gt(10, u32::MAX - 5));
        assert!(!seq_lt(10, u32::MAX - 5));
    }
}
