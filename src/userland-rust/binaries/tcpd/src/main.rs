use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;

use honeyos_net::{
    build_ipv4_packet, build_tcp_segment, format_ip, parse_ipv4, parse_ipv4_packet,
    parse_tcp_segment, resolve_route, IP_PROTO_TCP, TCP_ACK, TCP_FIN, TCP_PSH, TCP_RST, TCP_SYN,
};
use honeyos_userfs::{FileType, OpenReply, Request, UserFsMount, UserFsResponder};

const ENOENT: i32 = 2;
const EBADF: i32 = 9;
const EINVAL: i32 = 22;
const EPIPE: i32 = 32;
const ENETUNREACH: i32 = 101;
const ECONNRESET: i32 = 104;
const ETIMEDOUT: i32 = 110;
const ECONNREFUSED: i32 = 111;

const TCP_MSS: usize = 1460;
const TCP_WINDOW: u16 = 16384;
const RETRANSMIT_MS: u64 = 300;
const MAX_RETRIES: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TcpState {
    SynSent,
    SynReceived,
    Established,
    CloseWait,
    FinWait1,
    FinWait2,
    LastAck,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FourTuple {
    local_ip: [u8; 4],
    local_port: u16,
    remote_ip: [u8; 4],
    remote_port: u16,
}

struct RetxSegment {
    seq: u32,
    end_seq: u32,
    flags: u8,
    mss: Option<u16>,
    payload: Vec<u8>,
    last_sent_ms: u64,
    retries: u8,
}

struct TcpConn {
    handle: u64,
    tuple: FourTuple,
    state: TcpState,
    snd_una: u32,
    snd_nxt: u32,
    rcv_nxt: u32,
    peer_fin: bool,
    closed_by_user: bool,
    open_req_id: Option<u32>,
    rx_buf: VecDeque<u8>,
    pending_reads: VecDeque<(u32, u32)>,
    retx_queue: VecDeque<RetxSegment>,
    closed_at_ms: Option<u64>,
}

struct TcpListener {
    pending_accepts: VecDeque<u32>,
    ready_conns: VecDeque<u64>,
}

enum TcpHandle {
    Root,
    Status,
}

struct TcpManager {
    now_ms: u64,
    next_ip_id: u16,
    next_ephemeral: u16,
    next_isn: u32,
    next_handle: u64,
    conns: HashMap<u64, TcpConn>,
    tuple_to_handle: HashMap<FourTuple, u64>,
    listeners: HashMap<u16, TcpListener>,
    rx_segments: u64,
    tx_segments: u64,
}

impl TcpManager {
    fn new() -> Self {
        Self {
            now_ms: 0,
            next_ip_id: 1,
            next_ephemeral: 50000,
            next_isn: 0x1020_3040,
            next_handle: 100,
            conns: HashMap::new(),
            tuple_to_handle: HashMap::new(),
            listeners: HashMap::new(),
            rx_segments: 0,
            tx_segments: 0,
        }
    }

    fn alloc_ip_id(&mut self) -> u16 {
        let id = self.next_ip_id;
        self.next_ip_id = self.next_ip_id.wrapping_add(1);
        id
    }

    fn alloc_isn(&mut self) -> u32 {
        let isn = self.next_isn;
        self.next_isn = self.next_isn.wrapping_add(64000);
        isn
    }

    fn alloc_handle(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle += 1;
        h
    }

    fn alloc_ephemeral_port(&mut self) -> u16 {
        for _ in 0..15000 {
            let p = self.next_ephemeral;
            self.next_ephemeral = if self.next_ephemeral >= 65000 {
                50000
            } else {
                self.next_ephemeral + 1
            };
            let used = self.listeners.contains_key(&p)
                || self.conns.values().any(|c| c.tuple.local_port == p);
            if !used {
                return p;
            }
        }
        self.next_ephemeral
    }

    fn send_raw_segment(
        &mut self,
        ip_tx: &Arc<Mutex<File>>,
        tuple: FourTuple,
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
        mss: Option<u16>,
        payload: &[u8],
    ) {
        let ip_id = self.alloc_ip_id();
        let tcp = build_tcp_segment(
            tuple.local_ip,
            tuple.remote_ip,
            tuple.local_port,
            tuple.remote_port,
            seq,
            ack,
            flags,
            window,
            mss,
            payload,
        );
        let pkt = build_ipv4_packet(tuple.local_ip, tuple.remote_ip, ip_id, IP_PROTO_TCP, &tcp);
        if let Ok(mut f) = ip_tx.lock() {
            let _ = f.write_all(&pkt);
        }
        self.tx_segments += 1;
    }

    fn status_text(&self) -> String {
        let mut out = format!(
            "connections: {}\nlisteners: {}\nrx_segments: {}\ntx_segments: {}\n",
            self.conns.len(),
            self.listeners.len(),
            self.rx_segments,
            self.tx_segments
        );
        for c in self.conns.values() {
            out.push_str(&format!(
                "  {}:{} <-> {}:{} {:?}\n",
                format_ip(c.tuple.local_ip),
                c.tuple.local_port,
                format_ip(c.tuple.remote_ip),
                c.tuple.remote_port,
                c.state
            ));
        }
        out
    }
}

#[inline]
fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

fn wake_conn_readers(conn: &mut TcpConn, responder: &UserFsResponder) {
    while !conn.pending_reads.is_empty() {
        if !conn.rx_buf.is_empty() {
            let (req_id, max_size) = conn.pending_reads.pop_front().unwrap();
            let take = conn.rx_buf.len().min(max_size as usize);
            let mut out = Vec::with_capacity(take);
            for _ in 0..take {
                if let Some(b) = conn.rx_buf.pop_front() {
                    out.push(b);
                }
            }
            let _ = responder.reply_read(req_id, &out);
        } else if conn.peer_fin || conn.state == TcpState::Closed {
            let (req_id, _) = conn.pending_reads.pop_front().unwrap();
            let _ = responder.reply_read(req_id, &[]);
        } else {
            break;
        }
    }
}

fn handle_incoming_tcp(
    mgr: &mut TcpManager,
    ip_tx: &Arc<Mutex<File>>,
    responder: &UserFsResponder,
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    seg_bytes: &[u8],
) {
    let Some((hdr, payload)) = parse_tcp_segment(src_ip, dst_ip, seg_bytes) else {
        return;
    };
    mgr.rx_segments += 1;

    let tuple = FourTuple {
        local_ip: dst_ip,
        local_port: hdr.dst_port,
        remote_ip: src_ip,
        remote_port: hdr.src_port,
    };

    if let Some(&handle) = mgr.tuple_to_handle.get(&tuple) {
        let mut send_ack = false;
        let mut ack_tuple = tuple;
        let mut ack_seq = 0u32;
        let mut ack_num = 0u32;
        let mut ack_win = TCP_WINDOW;
        let mut newly_established_listener_port: Option<u16> = None;

        if let Some(conn) = mgr.conns.get_mut(&handle) {
            if (hdr.flags & TCP_RST) != 0 {
                if let Some(open_req) = conn.open_req_id.take() {
                    let _ = responder.reply_err(open_req, ECONNREFUSED);
                }
                while let Some((req_id, _)) = conn.pending_reads.pop_front() {
                    let _ = responder.reply_err(req_id, ECONNRESET);
                }
                conn.retx_queue.clear();
                conn.state = TcpState::Closed;
                conn.closed_at_ms = Some(mgr.now_ms);
                return;
            }

            // Process ACK advancement
            if (hdr.flags & TCP_ACK) != 0
                && seq_lt(conn.snd_una, hdr.ack)
                && seq_le(hdr.ack, conn.snd_nxt)
            {
                conn.snd_una = hdr.ack;
                while let Some(front) = conn.retx_queue.front() {
                    if seq_le(front.end_seq, conn.snd_una) {
                        conn.retx_queue.pop_front();
                    } else {
                        break;
                    }
                }
            }

            match conn.state {
                TcpState::SynSent => {
                    if (hdr.flags & (TCP_SYN | TCP_ACK)) == (TCP_SYN | TCP_ACK)
                        && hdr.ack == conn.snd_nxt
                    {
                        conn.rcv_nxt = hdr.seq.wrapping_add(1);
                        conn.state = TcpState::Established;
                        send_ack = true;
                        ack_seq = conn.snd_nxt;
                        ack_num = conn.rcv_nxt;
                        if let Some(open_req) = conn.open_req_id.take() {
                            let _ = responder.reply_open(
                                open_req,
                                OpenReply {
                                    handle: conn.handle,
                                    file_type: FileType::File,
                                    file_size: 0,
                                },
                            );
                        }
                    }
                }
                TcpState::SynReceived => {
                    if (hdr.flags & TCP_ACK) != 0 && hdr.ack == conn.snd_nxt {
                        conn.state = TcpState::Established;
                        newly_established_listener_port = Some(conn.tuple.local_port);
                        // Also process any piggybacked data or FIN on the 3rd handshake ACK
                        if !payload.is_empty() && hdr.seq == conn.rcv_nxt {
                            conn.rx_buf.extend(payload);
                            conn.rcv_nxt = conn.rcv_nxt.wrapping_add(payload.len() as u32);
                            send_ack = true;
                            ack_seq = conn.snd_nxt;
                            ack_num = conn.rcv_nxt;
                        }
                        if (hdr.flags & TCP_FIN) != 0
                            && hdr.seq.wrapping_add(payload.len() as u32) == conn.rcv_nxt
                        {
                            conn.rcv_nxt = conn.rcv_nxt.wrapping_add(1);
                            conn.peer_fin = true;
                            conn.state = TcpState::CloseWait;
                            send_ack = true;
                            ack_seq = conn.snd_nxt;
                            ack_num = conn.rcv_nxt;
                        }
                    }
                }
                TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2 => {
                    // Handle in-order data
                    if !payload.is_empty() {
                        if hdr.seq == conn.rcv_nxt {
                            conn.rx_buf.extend(payload);
                            conn.rcv_nxt = conn.rcv_nxt.wrapping_add(payload.len() as u32);
                            send_ack = true;
                            ack_seq = conn.snd_nxt;
                            ack_num = conn.rcv_nxt;
                        } else if seq_lt(hdr.seq, conn.rcv_nxt) {
                            // Duplicate or partially overlapping segment
                            let overlap = conn.rcv_nxt.wrapping_sub(hdr.seq) as usize;
                            if overlap < payload.len() {
                                let fresh = &payload[overlap..];
                                conn.rx_buf.extend(fresh);
                                conn.rcv_nxt = conn.rcv_nxt.wrapping_add(fresh.len() as u32);
                            }
                            send_ack = true;
                            ack_seq = conn.snd_nxt;
                            ack_num = conn.rcv_nxt;
                        } else {
                            // Out-of-order: send duplicate ACK so peer retransmits
                            send_ack = true;
                            ack_seq = conn.snd_nxt;
                            ack_num = conn.rcv_nxt;
                        }
                    }

                    // Check if our FIN in FinWait1 was ACKed
                    if conn.state == TcpState::FinWait1 && conn.snd_una == conn.snd_nxt {
                        conn.state = TcpState::FinWait2;
                    }

                    // Handle incoming FIN
                    if (hdr.flags & TCP_FIN) != 0
                        && hdr.seq.wrapping_add(payload.len() as u32) == conn.rcv_nxt
                    {
                        conn.rcv_nxt = conn.rcv_nxt.wrapping_add(1);
                        conn.peer_fin = true;
                        send_ack = true;
                        ack_seq = conn.snd_nxt;
                        ack_num = conn.rcv_nxt;
                        match conn.state {
                            TcpState::Established => conn.state = TcpState::CloseWait,
                            TcpState::FinWait1 | TcpState::FinWait2 => {
                                conn.state = TcpState::Closed;
                                conn.closed_at_ms = Some(mgr.now_ms);
                            }
                            _ => {}
                        }
                    }

                    ack_win = TCP_WINDOW.saturating_sub(conn.rx_buf.len().min(TCP_WINDOW as usize) as u16);
                    wake_conn_readers(conn, responder);
                }
                TcpState::LastAck => {
                    if (hdr.flags & TCP_ACK) != 0 && conn.snd_una == conn.snd_nxt {
                        conn.state = TcpState::Closed;
                        conn.closed_at_ms = Some(mgr.now_ms);
                    }
                }
                TcpState::CloseWait | TcpState::Closed => {
                    if (hdr.flags & TCP_FIN) != 0 {
                        send_ack = true;
                        ack_seq = conn.snd_nxt;
                        ack_num = conn.rcv_nxt;
                    }
                }
            }
            ack_tuple = conn.tuple;
        }

        if send_ack {
            mgr.send_raw_segment(ip_tx, ack_tuple, ack_seq, ack_num, TCP_ACK, ack_win, None, &[]);
        }

        if let Some(port) = newly_established_listener_port {
            if let Some(listener) = mgr.listeners.get_mut(&port) {
                if let Some(open_req) = listener.pending_accepts.pop_front() {
                    let _ = responder.reply_open(
                        open_req,
                        OpenReply {
                            handle,
                            file_type: FileType::File,
                            file_size: 0,
                        },
                    );
                } else if listener.ready_conns.len() < 16 {
                    listener.ready_conns.push_back(handle);
                }
            }
        }
        return;
    }

    // No existing connection for this 4-tuple
    if (hdr.flags & TCP_SYN) != 0 && (hdr.flags & TCP_ACK) == 0 {
        if mgr.listeners.contains_key(&hdr.dst_port) {
            let handle = mgr.alloc_handle();
            let isn = mgr.alloc_isn();
            let rcv_nxt = hdr.seq.wrapping_add(1);
            let mut retx_queue = VecDeque::new();
            retx_queue.push_back(RetxSegment {
                seq: isn,
                end_seq: isn.wrapping_add(1),
                flags: TCP_SYN | TCP_ACK,
                mss: Some(TCP_MSS as u16),
                payload: Vec::new(),
                last_sent_ms: mgr.now_ms,
                retries: 0,
            });
            let conn = TcpConn {
                handle,
                tuple,
                state: TcpState::SynReceived,
                snd_una: isn,
                snd_nxt: isn.wrapping_add(1),
                rcv_nxt,
                peer_fin: false,
                closed_by_user: false,
                open_req_id: None,
                rx_buf: VecDeque::new(),
                pending_reads: VecDeque::new(),
                retx_queue,
                closed_at_ms: None,
            };
            mgr.conns.insert(handle, conn);
            mgr.tuple_to_handle.insert(tuple, handle);
            mgr.send_raw_segment(
                ip_tx,
                tuple,
                isn,
                rcv_nxt,
                TCP_SYN | TCP_ACK,
                TCP_WINDOW,
                Some(TCP_MSS as u16),
                &[],
            );
            return;
        }
    }

    // Send RST for unsolicited non-RST segments on closed ports
    if (hdr.flags & TCP_RST) == 0 {
        let (rst_seq, rst_ack, rst_flags) = if (hdr.flags & TCP_ACK) != 0 {
            (hdr.ack, 0, TCP_RST)
        } else {
            let seg_len = payload.len() as u32
                + if (hdr.flags & TCP_SYN) != 0 { 1 } else { 0 }
                + if (hdr.flags & TCP_FIN) != 0 { 1 } else { 0 };
            (0, hdr.seq.wrapping_add(seg_len), TCP_RST | TCP_ACK)
        };
        mgr.send_raw_segment(ip_tx, tuple, rst_seq, rst_ack, rst_flags, 0, None, &[]);
    }
}

fn run_timer_tick(
    mgr: &mut TcpManager,
    ip_tx: &Arc<Mutex<File>>,
    responder: &UserFsResponder,
    elapsed_ms: u64,
) {
    mgr.now_ms = mgr.now_ms.saturating_add(elapsed_ms);
    let now = mgr.now_ms;

    let mut to_send: Vec<(FourTuple, u32, u32, u8, u16, Option<u16>, Vec<u8>)> = Vec::new();
    let mut to_gc: Vec<(u64, FourTuple)> = Vec::new();

    for (&handle, conn) in &mut mgr.conns {
        if conn.state == TcpState::Closed {
            if conn.closed_by_user {
                if let Some(t) = conn.closed_at_ms {
                    if now.saturating_sub(t) >= 2000 {
                        to_gc.push((handle, conn.tuple));
                    }
                }
            }
            continue;
        }

        if let Some(seg) = conn.retx_queue.front_mut() {
            if now.saturating_sub(seg.last_sent_ms) >= RETRANSMIT_MS {
                if seg.retries >= MAX_RETRIES {
                    if let Some(open_req) = conn.open_req_id.take() {
                        let _ = responder.reply_err(open_req, ETIMEDOUT);
                    }
                    while let Some((req_id, _)) = conn.pending_reads.pop_front() {
                        let _ = responder.reply_err(req_id, ETIMEDOUT);
                    }
                    conn.retx_queue.clear();
                    conn.state = TcpState::Closed;
                    conn.closed_at_ms = Some(now);
                } else {
                    seg.retries += 1;
                    seg.last_sent_ms = now;
                    let ack = if (seg.flags & TCP_ACK) != 0 {
                        conn.rcv_nxt
                    } else {
                        0
                    };
                    let win = TCP_WINDOW
                        .saturating_sub(conn.rx_buf.len().min(TCP_WINDOW as usize) as u16);
                    to_send.push((
                        conn.tuple,
                        seg.seq,
                        ack,
                        seg.flags,
                        win,
                        seg.mss,
                        seg.payload.clone(),
                    ));
                }
            }
        }
    }

    for (tuple, seq, ack, flags, win, mss, payload) in to_send {
        mgr.send_raw_segment(ip_tx, tuple, seq, ack, flags, win, mss, &payload);
    }
    for (handle, tuple) in to_gc {
        mgr.conns.remove(&handle);
        if mgr.tuple_to_handle.get(&tuple) == Some(&handle) {
            mgr.tuple_to_handle.remove(&tuple);
        }
    }
}

fn main() {
    println!("Starting tcpd on /net/ip/{{rx,tx}}");

    let mut ip_rx = loop {
        if let Ok(f) = OpenOptions::new().read(true).open("/net/ip/rx") {
            break f;
        }
        thread::yield_now();
    };
    let ip_tx = Arc::new(Mutex::new(loop {
        if let Ok(f) = OpenOptions::new().write(true).open("/net/ip/tx") {
            break f;
        }
        thread::yield_now();
    }));

    let mut mount = UserFsMount::mount("/net/tcp").expect("Failed to mount /net/tcp");
    let responder = mount.responder();
    let mgr = Arc::new(Mutex::new(TcpManager::new()));

    // RX thread: reads fan-out IPv4 packets from /net/ip/rx and drives TCP state machines
    let rx_mgr = Arc::clone(&mgr);
    let rx_ip_tx = Arc::clone(&ip_tx);
    let rx_resp = responder.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        loop {
            match ip_rx.read(&mut buf) {
                Ok(n) if n >= 20 => {
                    let Some((ip_hdr, ip_payload)) = parse_ipv4_packet(&buf[..n]) else {
                        continue;
                    };
                    if ip_hdr.proto != IP_PROTO_TCP {
                        continue;
                    }
                    let mut m = rx_mgr.lock().unwrap();
                    handle_incoming_tcp(
                        &mut m,
                        &rx_ip_tx,
                        &rx_resp,
                        ip_hdr.src_ip,
                        ip_hdr.dst_ip,
                        ip_payload,
                    );
                }
                _ => {
                    thread::yield_now();
                }
            }
        }
    });

    // Timer thread: blocks on PIT IRQ 0 fan-out FIFO (/dev/pic/0, 1000 Hz) for ~50ms ticks
    let timer_mgr = Arc::clone(&mgr);
    let timer_ip_tx = Arc::clone(&ip_tx);
    let timer_resp = responder.clone();
    thread::spawn(move || {
        let mut pic0 = loop {
            if let Ok(f) = OpenOptions::new().read(true).open("/dev/pic/0") {
                break f;
            }
            thread::yield_now();
        };
        let mut tick_buf = [0u8; 64];
        let mut acc_ms: u64 = 0;
        loop {
            match pic0.read(&mut tick_buf) {
                Ok(n) if n > 0 => {
                    acc_ms += n as u64;
                    if acc_ms >= 50 {
                        let step = acc_ms;
                        acc_ms = 0;
                        let mut m = timer_mgr.lock().unwrap();
                        run_timer_tick(&mut m, &timer_ip_tx, &timer_resp, step);
                    }
                }
                _ => {
                    thread::yield_now();
                }
            }
        }
    });

    println!("Mounted /net/tcp");
    println!("ready");

    let mut handles: HashMap<u64, TcpHandle> = HashMap::new();

    loop {
        let req = match mount.next_request() {
            Ok(r) => r,
            Err(e) => {
                println!("tcpd userfs error: {}", e);
                break;
            }
        };

        match req {
            Request::Open { req_id, path, .. } => {
                if path == "/" {
                    let h = mgr.lock().unwrap().alloc_handle();
                    handles.insert(h, TcpHandle::Root);
                    let _ = responder.reply_open(
                        req_id,
                        OpenReply {
                            handle: h,
                            file_type: FileType::Directory,
                            file_size: 0,
                        },
                    );
                } else if path == "/status" {
                    let (h, len) = {
                        let mut m = mgr.lock().unwrap();
                        (m.alloc_handle(), m.status_text().len() as u32)
                    };
                    handles.insert(h, TcpHandle::Status);
                    let _ = responder.reply_open(
                        req_id,
                        OpenReply {
                            handle: h,
                            file_type: FileType::File,
                            file_size: len,
                        },
                    );
                } else if let Some(port_str) = path.strip_prefix("/listen/") {
                    if let Ok(port) = port_str.parse::<u16>() {
                        if port == 0 {
                            let _ = responder.reply_err(req_id, EINVAL);
                            continue;
                        }
                        let mut m = mgr.lock().unwrap();
                        let listener = m.listeners.entry(port).or_insert_with(|| TcpListener {
                            pending_accepts: VecDeque::new(),
                            ready_conns: VecDeque::new(),
                        });
                        if let Some(conn_handle) = listener.ready_conns.pop_front() {
                            let _ = responder.reply_open(
                                req_id,
                                OpenReply {
                                    handle: conn_handle,
                                    file_type: FileType::File,
                                    file_size: 0,
                                },
                            );
                        } else {
                            // Parks OP_OPEN until a client completes the 3-way handshake!
                            listener.pending_accepts.push_back(req_id);
                        }
                    } else {
                        let _ = responder.reply_err(req_id, EINVAL);
                    }
                } else {
                    // Client connect: /<dst_ip>/<dst_port>
                    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
                    if parts.len() == 2 {
                        let Some(dst_ip) = parse_ipv4(parts[0]) else {
                            let _ = responder.reply_err(req_id, EINVAL);
                            continue;
                        };
                        let Ok(dst_port) = parts[1].parse::<u16>() else {
                            let _ = responder.reply_err(req_id, EINVAL);
                            continue;
                        };
                        let route = match resolve_route(dst_ip) {
                            Ok(r) => r,
                            Err(_) => {
                                let _ = responder.reply_err(req_id, ENETUNREACH);
                                continue;
                            }
                        };
                        let mut m = mgr.lock().unwrap();
                        let local_port = m.alloc_ephemeral_port();
                        let handle = m.alloc_handle();
                        let isn = m.alloc_isn();
                        let tuple = FourTuple {
                            local_ip: route.src_ip,
                            local_port,
                            remote_ip: dst_ip,
                            remote_port: dst_port,
                        };
                        let mut retx_queue = VecDeque::new();
                        retx_queue.push_back(RetxSegment {
                            seq: isn,
                            end_seq: isn.wrapping_add(1),
                            flags: TCP_SYN,
                            mss: Some(TCP_MSS as u16),
                            payload: Vec::new(),
                            last_sent_ms: m.now_ms,
                            retries: 0,
                        });
                        let conn = TcpConn {
                            handle,
                            tuple,
                            state: TcpState::SynSent,
                            snd_una: isn,
                            snd_nxt: isn.wrapping_add(1),
                            rcv_nxt: 0,
                            peer_fin: false,
                            closed_by_user: false,
                            open_req_id: Some(req_id),
                            rx_buf: VecDeque::new(),
                            pending_reads: VecDeque::new(),
                            retx_queue,
                            closed_at_ms: None,
                        };
                        m.conns.insert(handle, conn);
                        m.tuple_to_handle.insert(tuple, handle);
                        m.send_raw_segment(
                            &ip_tx,
                            tuple,
                            isn,
                            0,
                            TCP_SYN,
                            TCP_WINDOW,
                            Some(TCP_MSS as u16),
                            &[],
                        );
                    } else {
                        let _ = responder.reply_err(req_id, ENOENT);
                    }
                }
            }
            Request::Read {
                req_id,
                handle,
                offset,
                size,
            } => {
                if let Some(TcpHandle::Status) = handles.get(&handle) {
                    let text = mgr.lock().unwrap().status_text();
                    let bytes = text.as_bytes();
                    let start = (offset as usize).min(bytes.len());
                    let end = (start + size as usize).min(bytes.len());
                    let _ = responder.reply_read(req_id, &bytes[start..end]);
                    continue;
                }
                let mut m = mgr.lock().unwrap();
                if let Some(conn) = m.conns.get_mut(&handle) {
                    if !conn.rx_buf.is_empty() {
                        let take = conn.rx_buf.len().min(size as usize);
                        let mut out = Vec::with_capacity(take);
                        for _ in 0..take {
                            if let Some(b) = conn.rx_buf.pop_front() {
                                out.push(b);
                            }
                        }
                        let _ = responder.reply_read(req_id, &out);
                    } else if conn.peer_fin || conn.state == TcpState::Closed {
                        let _ = responder.reply_read(req_id, &[]);
                    } else {
                        conn.pending_reads.push_back((req_id, size));
                    }
                } else {
                    let _ = responder.reply_err(req_id, EBADF);
                }
            }
            Request::Write {
                req_id,
                handle,
                data,
                ..
            } => {
                let mut m = mgr.lock().unwrap();
                let now = m.now_ms;
                let mut segments_to_send: Vec<(FourTuple, u32, u32, u16, Vec<u8>)> = Vec::new();
                let res = if let Some(conn) = m.conns.get_mut(&handle) {
                    if conn.state != TcpState::Established && conn.state != TcpState::CloseWait {
                        Err(EPIPE)
                    } else {
                        let win = TCP_WINDOW
                            .saturating_sub(conn.rx_buf.len().min(TCP_WINDOW as usize) as u16);
                        for chunk in data.chunks(TCP_MSS) {
                            let seq = conn.snd_nxt;
                            let end_seq = seq.wrapping_add(chunk.len() as u32);
                            conn.snd_nxt = end_seq;
                            conn.retx_queue.push_back(RetxSegment {
                                seq,
                                end_seq,
                                flags: TCP_PSH | TCP_ACK,
                                mss: None,
                                payload: chunk.to_vec(),
                                last_sent_ms: now,
                                retries: 0,
                            });
                            segments_to_send.push((
                                conn.tuple,
                                seq,
                                conn.rcv_nxt,
                                win,
                                chunk.to_vec(),
                            ));
                        }
                        Ok(data.len() as u32)
                    }
                } else {
                    Err(EBADF)
                };

                for (tuple, seq, ack, win, payload) in segments_to_send {
                    m.send_raw_segment(
                        &ip_tx,
                        tuple,
                        seq,
                        ack,
                        TCP_PSH | TCP_ACK,
                        win,
                        None,
                        &payload,
                    );
                }
                drop(m);

                match res {
                    Ok(n) => {
                        let _ = responder.reply_write(req_id, n);
                    }
                    Err(e) => {
                        let _ = responder.reply_err(req_id, e);
                    }
                }
            }
            Request::Close { handle, .. } => {
                if handles.remove(&handle).is_some() {
                    continue;
                }
                let mut m = mgr.lock().unwrap();
                let now = m.now_ms;
                let fin_info = if let Some(conn) = m.conns.get_mut(&handle) {
                    conn.closed_by_user = true;
                    match conn.state {
                        TcpState::Established | TcpState::CloseWait => {
                            let seq = conn.snd_nxt;
                            conn.snd_nxt = seq.wrapping_add(1);
                            conn.state = if conn.state == TcpState::Established {
                                TcpState::FinWait1
                            } else {
                                TcpState::LastAck
                            };
                            conn.retx_queue.push_back(RetxSegment {
                                seq,
                                end_seq: conn.snd_nxt,
                                flags: TCP_FIN | TCP_ACK,
                                mss: None,
                                payload: Vec::new(),
                                last_sent_ms: now,
                                retries: 0,
                            });
                            Some((conn.tuple, seq, conn.rcv_nxt))
                        }
                        _ => {
                            if conn.closed_at_ms.is_none() {
                                conn.closed_at_ms = Some(now);
                            }
                            None
                        }
                    }
                } else {
                    None
                };

                if let Some((tuple, seq, ack)) = fin_info {
                    m.send_raw_segment(
                        &ip_tx,
                        tuple,
                        seq,
                        ack,
                        TCP_FIN | TCP_ACK,
                        TCP_WINDOW,
                        None,
                        &[],
                    );
                }
            }
        }
    }
}
