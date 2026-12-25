use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;

use honeyos_userfs::{FileType, OpenReply, Request, UserFsMount, UserFsResponder};

const ENOENT: i32 = 2;
const EBADF: i32 = 9;
const EINVAL: i32 = 22;

const ETH_HEADER_LEN: usize = 14;
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;

const ARP_OP_REQUEST: u16 = 1;
const ARP_OP_REPLY: u16 = 2;

const IP_PROTO_ICMP: u8 = 1;
const ICMP_ECHO_REPLY: u8 = 0;
const ICMP_ECHO_REQUEST: u8 = 8;

const BROADCAST_MAC: [u8; 6] = [0xFF; 6];

// Default QEMU user-mode (slirp) network configuration
const DEFAULT_LOCAL_IP: [u8; 4] = [10, 0, 2, 15];
const DEFAULT_NETMASK: [u8; 4] = [255, 255, 255, 0];
const DEFAULT_GATEWAY: [u8; 4] = [10, 0, 2, 2];

fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut chunks = data.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += (last as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        mac[i] = u8::from_str_radix(part, 16).ok()?;
    }
    Some(mac)
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let parts: Vec<&str> = s.trim().split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut ip = [0u8; 4];
    for (i, part) in parts.iter().enumerate() {
        ip[i] = part.parse::<u8>().ok()?;
    }
    Some(ip)
}

fn format_ip(ip: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
}

fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

fn build_eth_frame(dst: [u8; 6], src: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(ETH_HEADER_LEN + payload.len());
    frame.extend_from_slice(&dst);
    frame.extend_from_slice(&src);
    frame.extend_from_slice(&ethertype.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn build_arp_packet(
    oper: u16,
    sha: [u8; 6],
    spa: [u8; 4],
    tha: [u8; 6],
    tpa: [u8; 4],
) -> [u8; 28] {
    let mut pkt = [0u8; 28];
    pkt[0..2].copy_from_slice(&1u16.to_be_bytes()); // Ethernet
    pkt[2..4].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
    pkt[4] = 6;
    pkt[5] = 4;
    pkt[6..8].copy_from_slice(&oper.to_be_bytes());
    pkt[8..14].copy_from_slice(&sha);
    pkt[14..18].copy_from_slice(&spa);
    pkt[18..24].copy_from_slice(&tha);
    pkt[24..28].copy_from_slice(&tpa);
    pkt
}

fn build_ipv4_icmp(
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    ip_id: u16,
    icmp_type: u8,
    icmp_code: u8,
    icmp_id: u16,
    icmp_seq: u16,
    payload: &[u8],
) -> Vec<u8> {
    let icmp_len = 8 + payload.len();
    let total_len = 20 + icmp_len;
    let mut pkt = vec![0u8; total_len];

    // IPv4 header
    pkt[0] = 0x45; // Version 4, IHL 5 (20 bytes)
    pkt[1] = 0x00;
    pkt[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    pkt[4..6].copy_from_slice(&ip_id.to_be_bytes());
    pkt[6..8].copy_from_slice(&0x4000u16.to_be_bytes()); // Don't Fragment
    pkt[8] = 64; // TTL
    pkt[9] = IP_PROTO_ICMP;
    pkt[10..12].copy_from_slice(&0u16.to_be_bytes());
    pkt[12..16].copy_from_slice(&src_ip);
    pkt[16..20].copy_from_slice(&dst_ip);
    let ip_csum = internet_checksum(&pkt[0..20]);
    pkt[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    // ICMP header + payload
    pkt[20] = icmp_type;
    pkt[21] = icmp_code;
    pkt[22..24].copy_from_slice(&0u16.to_be_bytes());
    pkt[24..26].copy_from_slice(&icmp_id.to_be_bytes());
    pkt[26..28].copy_from_slice(&icmp_seq.to_be_bytes());
    pkt[28..].copy_from_slice(payload);
    let icmp_csum = internet_checksum(&pkt[20..]);
    pkt[22..24].copy_from_slice(&icmp_csum.to_be_bytes());

    pkt
}

struct IcmpSession {
    dst_ip: [u8; 4],
    icmp_id: u16,
    next_seq: u16,
    rx_replies: VecDeque<Vec<u8>>,
    pending_reads: VecDeque<(u32, u32)>,
}

enum NetHandle {
    Root,
    Status,
    Arp,
    Icmp(u16), // maps to icmp_id in NetState::icmp_sessions
}

struct NetState {
    dev_path: String,
    mac: [u8; 6],
    local_ip: [u8; 4],
    netmask: [u8; 4],
    gateway: [u8; 4],
    next_ip_id: u16,
    next_icmp_id: u16,
    arp_cache: HashMap<[u8; 4], [u8; 6]>,
    pending_arp_tx: HashMap<[u8; 4], VecDeque<Vec<u8>>>,
    icmp_sessions: HashMap<u16, IcmpSession>,
    rx_frames: u64,
    tx_frames: u64,
    arp_replies_sent: u64,
    icmp_echo_requests_rx: u64,
    icmp_echo_replies_tx: u64,
    icmp_echo_replies_rx: u64,
}

impl NetState {
    fn new(dev_path: String, mac: [u8; 6]) -> Self {
        Self {
            dev_path,
            mac,
            local_ip: DEFAULT_LOCAL_IP,
            netmask: DEFAULT_NETMASK,
            gateway: DEFAULT_GATEWAY,
            next_ip_id: 1,
            next_icmp_id: 0x1000,
            arp_cache: HashMap::new(),
            pending_arp_tx: HashMap::new(),
            icmp_sessions: HashMap::new(),
            rx_frames: 0,
            tx_frames: 0,
            arp_replies_sent: 0,
            icmp_echo_requests_rx: 0,
            icmp_echo_replies_tx: 0,
            icmp_echo_replies_rx: 0,
        }
    }

    fn next_hop(&self, dst_ip: [u8; 4]) -> [u8; 4] {
        for i in 0..4 {
            if (dst_ip[i] & self.netmask[i]) != (self.local_ip[i] & self.netmask[i]) {
                return self.gateway;
            }
        }
        dst_ip
    }

    fn alloc_ip_id(&mut self) -> u16 {
        let id = self.next_ip_id;
        self.next_ip_id = self.next_ip_id.wrapping_add(1);
        id
    }

    fn status_text(&self) -> String {
        format!(
            "device: {}\nmac: {}\nip: {}\nnetmask: {}\ngateway: {}\nrx_frames: {}\ntx_frames: {}\narp_replies_sent: {}\nicmp_echo_req_rx: {}\nicmp_echo_rep_tx: {}\nicmp_echo_rep_rx: {}\n",
            self.dev_path,
            format_mac(self.mac),
            format_ip(self.local_ip),
            format_ip(self.netmask),
            format_ip(self.gateway),
            self.rx_frames,
            self.tx_frames,
            self.arp_replies_sent,
            self.icmp_echo_requests_rx,
            self.icmp_echo_replies_tx,
            self.icmp_echo_replies_rx,
        )
    }

    fn arp_text(&self) -> String {
        let mut out = String::new();
        for (ip, mac) in &self.arp_cache {
            out.push_str(&format!("{} {}\n", format_ip(*ip), format_mac(*mac)));
        }
        out
    }
}

fn tx_raw_frame(tx_file: &Arc<Mutex<File>>, state: &mut NetState, frame: &[u8]) {
    if let Ok(mut f) = tx_file.lock() {
        if f.write_all(frame).is_ok() {
            state.tx_frames += 1;
        }
    }
}

fn send_ipv4_packet(
    tx_file: &Arc<Mutex<File>>,
    state: &mut NetState,
    dst_ip: [u8; 4],
    ipv4_pkt: Vec<u8>,
) {
    let next_hop = state.next_hop(dst_ip);
    if let Some(&dst_mac) = state.arp_cache.get(&next_hop) {
        let frame = build_eth_frame(dst_mac, state.mac, ETHERTYPE_IPV4, &ipv4_pkt);
        tx_raw_frame(tx_file, state, &frame);
    } else {
        let queue = state.pending_arp_tx.entry(next_hop).or_default();
        if queue.len() < 16 {
            queue.push_back(ipv4_pkt);
        }
        let arp = build_arp_packet(
            ARP_OP_REQUEST,
            state.mac,
            state.local_ip,
            [0u8; 6],
            next_hop,
        );
        let frame = build_eth_frame(BROADCAST_MAC, state.mac, ETHERTYPE_ARP, &arp);
        tx_raw_frame(tx_file, state, &frame);
    }
}

fn handle_rx_frame(
    frame: &[u8],
    state: &mut NetState,
    tx_file: &Arc<Mutex<File>>,
    responder: &UserFsResponder,
) {
    if frame.len() < ETH_HEADER_LEN {
        return;
    }
    state.rx_frames += 1;

    let mut src_mac = [0u8; 6];
    src_mac.copy_from_slice(&frame[6..12]);
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    let payload = &frame[ETH_HEADER_LEN..];

    match ethertype {
        ETHERTYPE_ARP => handle_arp(payload, state, tx_file),
        ETHERTYPE_IPV4 => handle_ipv4(src_mac, payload, state, tx_file, responder),
        _ => {}
    }
}

fn handle_arp(pkt: &[u8], state: &mut NetState, tx_file: &Arc<Mutex<File>>) {
    if pkt.len() < 28 {
        return;
    }
    let htype = u16::from_be_bytes([pkt[0], pkt[1]]);
    let ptype = u16::from_be_bytes([pkt[2], pkt[3]]);
    let hlen = pkt[4];
    let plen = pkt[5];
    let oper = u16::from_be_bytes([pkt[6], pkt[7]]);
    if htype != 1 || ptype != ETHERTYPE_IPV4 || hlen != 6 || plen != 4 {
        return;
    }

    let mut sha = [0u8; 6];
    let mut spa = [0u8; 4];
    let mut tpa = [0u8; 4];
    sha.copy_from_slice(&pkt[8..14]);
    spa.copy_from_slice(&pkt[14..18]);
    tpa.copy_from_slice(&pkt[24..28]);

    // Learn sender's MAC -> IP mapping
    state.arp_cache.insert(spa, sha);

    // Flush any queued IPv4 packets waiting for this IP
    if let Some(mut queued) = state.pending_arp_tx.remove(&spa) {
        while let Some(ipv4_pkt) = queued.pop_front() {
            let frame = build_eth_frame(sha, state.mac, ETHERTYPE_IPV4, &ipv4_pkt);
            tx_raw_frame(tx_file, state, &frame);
        }
    }

    if oper == ARP_OP_REQUEST && tpa == state.local_ip {
        let reply = build_arp_packet(ARP_OP_REPLY, state.mac, state.local_ip, sha, spa);
        let frame = build_eth_frame(sha, state.mac, ETHERTYPE_ARP, &reply);
        tx_raw_frame(tx_file, state, &frame);
        state.arp_replies_sent += 1;
        println!(
            "ARP reply: {} is at {} (to {})",
            format_ip(state.local_ip),
            format_mac(state.mac),
            format_ip(spa)
        );
    }
}

fn handle_ipv4(
    src_mac: [u8; 6],
    pkt: &[u8],
    state: &mut NetState,
    tx_file: &Arc<Mutex<File>>,
    responder: &UserFsResponder,
) {
    if pkt.len() < 20 {
        return;
    }
    let version = pkt[0] >> 4;
    let ihl = ((pkt[0] & 0x0F) as usize) * 4;
    if version != 4 || ihl < 20 || pkt.len() < ihl {
        return;
    }
    let total_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    if total_len < ihl || total_len > pkt.len() {
        return;
    }

    let proto = pkt[9];
    let mut src_ip = [0u8; 4];
    let mut dst_ip = [0u8; 4];
    src_ip.copy_from_slice(&pkt[12..16]);
    dst_ip.copy_from_slice(&pkt[16..20]);

    if dst_ip != state.local_ip {
        return;
    }

    // Opportunistically cache sender MAC
    state.arp_cache.insert(src_ip, src_mac);

    if proto == IP_PROTO_ICMP {
        handle_icmp(src_mac, src_ip, &pkt[ihl..total_len], state, tx_file, responder);
    }
}

fn handle_icmp(
    src_mac: [u8; 6],
    src_ip: [u8; 4],
    icmp: &[u8],
    state: &mut NetState,
    tx_file: &Arc<Mutex<File>>,
    responder: &UserFsResponder,
) {
    if icmp.len() < 8 {
        return;
    }
    let icmp_type = icmp[0];
    let icmp_code = icmp[1];
    let icmp_id = u16::from_be_bytes([icmp[4], icmp[5]]);
    let icmp_seq = u16::from_be_bytes([icmp[6], icmp[7]]);
    let payload = &icmp[8..];

    if icmp_type == ICMP_ECHO_REQUEST && icmp_code == 0 {
        state.icmp_echo_requests_rx += 1;
        let ip_id = state.alloc_ip_id();
        let reply_ipv4 = build_ipv4_icmp(
            state.local_ip,
            src_ip,
            ip_id,
            ICMP_ECHO_REPLY,
            0,
            icmp_id,
            icmp_seq,
            payload,
        );
        let frame = build_eth_frame(src_mac, state.mac, ETHERTYPE_IPV4, &reply_ipv4);
        tx_raw_frame(tx_file, state, &frame);
        state.icmp_echo_replies_tx += 1;
        println!(
            "ICMP echo request from {} id={} seq={} len={} -> replied",
            format_ip(src_ip),
            icmp_id,
            icmp_seq,
            payload.len()
        );
    } else if icmp_type == ICMP_ECHO_REPLY && icmp_code == 0 {
        state.icmp_echo_replies_rx += 1;
        println!(
            "ICMP echo reply from {} id={} seq={} len={}",
            format_ip(src_ip),
            icmp_id,
            icmp_seq,
            payload.len()
        );
        if let Some(session) = state.icmp_sessions.get_mut(&icmp_id) {
            if let Some((req_id, max_size)) = session.pending_reads.pop_front() {
                let len = payload.len().min(max_size as usize);
                let _ = responder.reply_read(req_id, &payload[..len]);
            } else if session.rx_replies.len() < 32 {
                session.rx_replies.push_back(payload.to_vec());
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dev_path = if args.len() >= 2 {
        args[1].clone()
    } else {
        "/dev/net/eth0".to_string()
    };

    println!("Starting netd on {}", dev_path);

    let mac_path = format!("{}/mac", dev_path);
    let mac = loop {
        if let Ok(mut f) = File::open(&mac_path) {
            let mut s = String::new();
            if f.read_to_string(&mut s).is_ok() {
                if let Some(m) = parse_mac(&s) {
                    break m;
                }
            }
        }
        thread::yield_now();
    };

    let frames_path = format!("{}/frames", dev_path);
    let mut rx_file = match OpenOptions::new().read(true).open(&frames_path) {
        Ok(f) => f,
        Err(e) => {
            println!("Failed to open {} for RX: {}", frames_path, e);
            return;
        }
    };
    let tx_file = match OpenOptions::new().write(true).open(&frames_path) {
        Ok(f) => Arc::new(Mutex::new(f)),
        Err(e) => {
            println!("Failed to open {} for TX: {}", frames_path, e);
            return;
        }
    };

    let mut mount = match UserFsMount::mount("/net") {
        Ok(m) => m,
        Err(e) => {
            println!("Failed to mount /net: {}", e);
            return;
        }
    };
    let responder = mount.responder();

    let state = Arc::new(Mutex::new(NetState::new(dev_path.clone(), mac)));

    println!(
        "Configured {} with IP {} (MAC {}, GW {})",
        dev_path,
        format_ip(DEFAULT_LOCAL_IP),
        format_mac(mac),
        format_ip(DEFAULT_GATEWAY)
    );

    // Background RX thread: reads raw Ethernet frames from e1000 and handles ARP / ICMP
    let rx_state = Arc::clone(&state);
    let rx_tx_file = Arc::clone(&tx_file);
    let rx_responder = responder.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        loop {
            match rx_file.read(&mut buf) {
                Ok(n) if n > 0 => {
                    let mut st = rx_state.lock().unwrap();
                    handle_rx_frame(&buf[..n], &mut st, &rx_tx_file, &rx_responder);
                }
                Ok(_) => {
                    thread::yield_now();
                }
                Err(e) => {
                    println!("netd RX error: {}", e);
                    break;
                }
            }
        }
    });

    println!("Mounted /net");
    println!("ready");

    let mut next_handle: u64 = 1;
    let mut handles: HashMap<u64, NetHandle> = HashMap::new();

    loop {
        let req = match mount.next_request() {
            Ok(r) => r,
            Err(e) => {
                println!("netd userfs error: {}", e);
                break;
            }
        };

        match req {
            Request::Open { req_id, path, .. } => {
                if path == "/" {
                    let h = next_handle;
                    next_handle += 1;
                    handles.insert(h, NetHandle::Root);
                    let _ = responder.reply_open(
                        req_id,
                        OpenReply {
                            handle: h,
                            file_type: FileType::Directory,
                            file_size: 0,
                        },
                    );
                } else if path == "/status" {
                    let len = state.lock().unwrap().status_text().len() as u32;
                    let h = next_handle;
                    next_handle += 1;
                    handles.insert(h, NetHandle::Status);
                    let _ = responder.reply_open(
                        req_id,
                        OpenReply {
                            handle: h,
                            file_type: FileType::File,
                            file_size: len,
                        },
                    );
                } else if path == "/arp" {
                    let len = state.lock().unwrap().arp_text().len() as u32;
                    let h = next_handle;
                    next_handle += 1;
                    handles.insert(h, NetHandle::Arp);
                    let _ = responder.reply_open(
                        req_id,
                        OpenReply {
                            handle: h,
                            file_type: FileType::File,
                            file_size: len,
                        },
                    );
                } else if let Some(ip_str) = path.strip_prefix("/icmp/") {
                    if let Some(dst_ip) = parse_ipv4(ip_str) {
                        let mut st = state.lock().unwrap();
                        let icmp_id = st.next_icmp_id;
                        st.next_icmp_id = st.next_icmp_id.wrapping_add(1);
                        st.icmp_sessions.insert(
                            icmp_id,
                            IcmpSession {
                                dst_ip,
                                icmp_id,
                                next_seq: 1,
                                rx_replies: VecDeque::new(),
                                pending_reads: VecDeque::new(),
                            },
                        );
                        let h = next_handle;
                        next_handle += 1;
                        handles.insert(h, NetHandle::Icmp(icmp_id));
                        let _ = responder.reply_open(
                            req_id,
                            OpenReply {
                                handle: h,
                                file_type: FileType::File,
                                file_size: 0,
                            },
                        );
                    } else {
                        let _ = responder.reply_err(req_id, EINVAL);
                    }
                } else {
                    let _ = responder.reply_err(req_id, ENOENT);
                }
            }
            Request::Read {
                req_id,
                handle,
                offset,
                size,
            } => match handles.get(&handle) {
                Some(NetHandle::Status) => {
                    let text = state.lock().unwrap().status_text();
                    let bytes = text.as_bytes();
                    let start = (offset as usize).min(bytes.len());
                    let end = (start + size as usize).min(bytes.len());
                    let _ = responder.reply_read(req_id, &bytes[start..end]);
                }
                Some(NetHandle::Arp) => {
                    let text = state.lock().unwrap().arp_text();
                    let bytes = text.as_bytes();
                    let start = (offset as usize).min(bytes.len());
                    let end = (start + size as usize).min(bytes.len());
                    let _ = responder.reply_read(req_id, &bytes[start..end]);
                }
                Some(NetHandle::Icmp(icmp_id)) => {
                    let mut st = state.lock().unwrap();
                    if let Some(session) = st.icmp_sessions.get_mut(icmp_id) {
                        if let Some(payload) = session.rx_replies.pop_front() {
                            let len = payload.len().min(size as usize);
                            let _ = responder.reply_read(req_id, &payload[..len]);
                        } else {
                            session.pending_reads.push_back((req_id, size));
                        }
                    } else {
                        let _ = responder.reply_err(req_id, EBADF);
                    }
                }
                _ => {
                    let _ = responder.reply_err(req_id, EBADF);
                }
            },
            Request::Write {
                req_id,
                handle,
                data,
                ..
            } => match handles.get(&handle) {
                Some(NetHandle::Icmp(icmp_id)) => {
                    let mut st = state.lock().unwrap();
                    let req_info = st.icmp_sessions.get_mut(icmp_id).map(|session| {
                        let seq = session.next_seq;
                        session.next_seq = session.next_seq.wrapping_add(1);
                        (session.dst_ip, session.icmp_id, seq)
                    });
                    if let Some((dst_ip, id, seq)) = req_info {
                        let ip_id = st.alloc_ip_id();
                        let pkt = build_ipv4_icmp(
                            st.local_ip,
                            dst_ip,
                            ip_id,
                            ICMP_ECHO_REQUEST,
                            0,
                            id,
                            seq,
                            &data,
                        );
                        send_ipv4_packet(&tx_file, &mut st, dst_ip, pkt);
                        let _ = responder.reply_write(req_id, data.len() as u32);
                    } else {
                        let _ = responder.reply_err(req_id, EBADF);
                    }
                }
                _ => {
                    let _ = responder.reply_err(req_id, EBADF);
                }
            },
            Request::Close { handle, .. } => {
                if let Some(NetHandle::Icmp(icmp_id)) = handles.remove(&handle) {
                    let mut st = state.lock().unwrap();
                    st.icmp_sessions.remove(&icmp_id);
                }
            }
        }
    }
}
