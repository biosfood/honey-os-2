use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;

use honeyos_net::{
    build_ipv4_packet, build_udp_segment, parse_ipv4, parse_ipv4_packet, parse_udp_segment,
    resolve_route, transport_checksum, IP_PROTO_UDP,
};
use honeyos_userfs::{FileType, OpenReply, Request, UserFsMount, UserFsResponder};

const ENOENT: i32 = 2;
const EBADF: i32 = 9;
const EINVAL: i32 = 22;
const EDESTADDRREQ: i32 = 89;
const EADDRINUSE: i32 = 98;
const ENETUNREACH: i32 = 101;

struct UdpSocket {
    local_port: u16,
    local_ip: Option<[u8; 4]>,
    remote_peer: Option<([u8; 4], u16)>,
    is_listener: bool,
    rx_queue: VecDeque<Vec<u8>>,
    pending_reads: VecDeque<(u32, u32)>,
}

enum UdpHandle {
    Root,
    Status,
    Socket(u64),
}

struct UdpState {
    next_ip_id: u16,
    next_ephemeral: u16,
    next_sock_id: u64,
    sockets: HashMap<u64, UdpSocket>,
    rx_datagrams: u64,
    tx_datagrams: u64,
}

impl UdpState {
    fn new() -> Self {
        Self {
            next_ip_id: 1,
            next_ephemeral: 40000,
            next_sock_id: 1,
            sockets: HashMap::new(),
            rx_datagrams: 0,
            tx_datagrams: 0,
        }
    }

    fn alloc_ip_id(&mut self) -> u16 {
        let id = self.next_ip_id;
        self.next_ip_id = self.next_ip_id.wrapping_add(1);
        id
    }

    fn port_in_use(&self, port: u16) -> bool {
        self.sockets.values().any(|s| s.local_port == port)
    }

    fn alloc_ephemeral_port(&mut self) -> u16 {
        for _ in 0..20000 {
            let p = self.next_ephemeral;
            self.next_ephemeral = if self.next_ephemeral >= 60000 {
                40000
            } else {
                self.next_ephemeral + 1
            };
            if !self.port_in_use(p) {
                return p;
            }
        }
        self.next_ephemeral
    }

    fn status_text(&self) -> String {
        format!(
            "sockets: {}\nrx_datagrams: {}\ntx_datagrams: {}\n",
            self.sockets.len(),
            self.rx_datagrams,
            self.tx_datagrams
        )
    }
}

fn send_ip(ip_tx: &Arc<Mutex<File>>, pkt: &[u8]) {
    if let Ok(mut f) = ip_tx.lock() {
        let _ = f.write_all(pkt);
    }
}

fn main() {
    println!("Starting udpd on /net/ip/{{rx,tx}}");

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

    let mut mount = UserFsMount::mount("/net/udp").expect("Failed to mount /net/udp");
    let responder = mount.responder();
    let state = Arc::new(Mutex::new(UdpState::new()));

    // RX thread: reads fan-out IPv4 packets from /net/ip/rx and delivers matching UDP datagrams
    let rx_state = Arc::clone(&state);
    let rx_resp: UserFsResponder = responder.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        loop {
            match ip_rx.read(&mut buf) {
                Ok(n) if n >= 20 => {
                    let Some((ip_hdr, ip_payload)) = parse_ipv4_packet(&buf[..n]) else {
                        continue;
                    };
                    if ip_hdr.proto != IP_PROTO_UDP {
                        continue;
                    }
                    let Some((udp_hdr, udp_payload)) = parse_udp_segment(ip_payload) else {
                        continue;
                    };
                    // Validate UDP checksum if non-zero
                    let raw_csum = u16::from_be_bytes([ip_payload[6], ip_payload[7]]);
                    if raw_csum != 0
                        && transport_checksum(
                            ip_hdr.src_ip,
                            ip_hdr.dst_ip,
                            IP_PROTO_UDP,
                            &ip_payload[..udp_hdr.length as usize],
                        ) != 0
                    {
                        continue;
                    }

                    let mut st = rx_state.lock().unwrap();
                    st.rx_datagrams += 1;

                    // Prefer exact connected socket match, else fall back to listener on dst_port
                    let mut target_id = None;
                    for (&sid, sock) in &st.sockets {
                        if sock.local_port == udp_hdr.dst_port && !sock.is_listener {
                            if sock.remote_peer == Some((ip_hdr.src_ip, udp_hdr.src_port)) {
                                target_id = Some(sid);
                                break;
                            }
                        }
                    }
                    if target_id.is_none() {
                        for (&sid, sock) in &st.sockets {
                            if sock.local_port == udp_hdr.dst_port && sock.is_listener {
                                target_id = Some(sid);
                                break;
                            }
                        }
                    }

                    if let Some(sid) = target_id {
                        if let Some(sock) = st.sockets.get_mut(&sid) {
                            if sock.is_listener {
                                sock.remote_peer = Some((ip_hdr.src_ip, udp_hdr.src_port));
                                sock.local_ip = Some(ip_hdr.dst_ip);
                            }
                            if let Some((req_id, max_size)) = sock.pending_reads.pop_front() {
                                let len = udp_payload.len().min(max_size as usize);
                                let _ = rx_resp.reply_read(req_id, &udp_payload[..len]);
                            } else if sock.rx_queue.len() < 64 {
                                sock.rx_queue.push_back(udp_payload.to_vec());
                            }
                        }
                    }
                }
                _ => {
                    thread::yield_now();
                }
            }
        }
    });

    println!("Mounted /net/udp");
    println!("ready");

    let mut next_handle: u64 = 1;
    let mut handles: HashMap<u64, UdpHandle> = HashMap::new();

    loop {
        let req = match mount.next_request() {
            Ok(r) => r,
            Err(e) => {
                println!("udpd userfs error: {}", e);
                break;
            }
        };

        match req {
            Request::Open { req_id, path, .. } => {
                if path == "/" {
                    let h = next_handle;
                    next_handle += 1;
                    handles.insert(h, UdpHandle::Root);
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
                    handles.insert(h, UdpHandle::Status);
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
                        let mut st = state.lock().unwrap();
                        if st.port_in_use(port) {
                            let _ = responder.reply_err(req_id, EADDRINUSE);
                            continue;
                        }
                        let sid = st.next_sock_id;
                        st.next_sock_id += 1;
                        st.sockets.insert(
                            sid,
                            UdpSocket {
                                local_port: port,
                                local_ip: None,
                                remote_peer: None,
                                is_listener: true,
                                rx_queue: VecDeque::new(),
                                pending_reads: VecDeque::new(),
                            },
                        );
                        let h = next_handle;
                        next_handle += 1;
                        handles.insert(h, UdpHandle::Socket(sid));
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
                    // /<dst_ip>/<dst_port> or /<dst_ip>/<dst_port>/<local_port>
                    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
                    if parts.len() == 2 || parts.len() == 3 {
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
                        let mut st = state.lock().unwrap();
                        let local_port = if parts.len() == 3 {
                            match parts[2].parse::<u16>() {
                                Ok(p) if p > 0 && !st.port_in_use(p) => p,
                                Ok(_) => {
                                    let _ = responder.reply_err(req_id, EADDRINUSE);
                                    continue;
                                }
                                Err(_) => {
                                    let _ = responder.reply_err(req_id, EINVAL);
                                    continue;
                                }
                            }
                        } else {
                            st.alloc_ephemeral_port()
                        };
                        let sid = st.next_sock_id;
                        st.next_sock_id += 1;
                        st.sockets.insert(
                            sid,
                            UdpSocket {
                                local_port,
                                local_ip: Some(route.src_ip),
                                remote_peer: Some((dst_ip, dst_port)),
                                is_listener: false,
                                rx_queue: VecDeque::new(),
                                pending_reads: VecDeque::new(),
                            },
                        );
                        let h = next_handle;
                        next_handle += 1;
                        handles.insert(h, UdpHandle::Socket(sid));
                        let _ = responder.reply_open(
                            req_id,
                            OpenReply {
                                handle: h,
                                file_type: FileType::File,
                                file_size: 0,
                            },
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
            } => match handles.get(&handle) {
                Some(UdpHandle::Status) => {
                    let text = state.lock().unwrap().status_text();
                    let bytes = text.as_bytes();
                    let start = (offset as usize).min(bytes.len());
                    let end = (start + size as usize).min(bytes.len());
                    let _ = responder.reply_read(req_id, &bytes[start..end]);
                }
                Some(UdpHandle::Socket(sid)) => {
                    let mut st = state.lock().unwrap();
                    if let Some(sock) = st.sockets.get_mut(sid) {
                        if let Some(dgram) = sock.rx_queue.pop_front() {
                            let len = dgram.len().min(size as usize);
                            let _ = responder.reply_read(req_id, &dgram[..len]);
                        } else {
                            sock.pending_reads.push_back((req_id, size));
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
                Some(UdpHandle::Socket(sid)) => {
                    let send_info = {
                        let mut st = state.lock().unwrap();
                        let ip_id = st.alloc_ip_id();
                        st.sockets.get(sid).map(|sock| {
                            (sock.local_port, sock.local_ip, sock.remote_peer, ip_id)
                        })
                    };
                    match send_info {
                        Some((local_port, local_ip_opt, Some((dst_ip, dst_port)), ip_id)) => {
                            let src_ip = match local_ip_opt {
                                Some(ip) => ip,
                                None => match resolve_route(dst_ip) {
                                    Ok(r) => r.src_ip,
                                    Err(_) => {
                                        let _ = responder.reply_err(req_id, ENETUNREACH);
                                        continue;
                                    }
                                },
                            };
                            let udp =
                                build_udp_segment(src_ip, dst_ip, local_port, dst_port, &data);
                            let pkt =
                                build_ipv4_packet(src_ip, dst_ip, ip_id, IP_PROTO_UDP, &udp);
                            send_ip(&ip_tx, &pkt);
                            state.lock().unwrap().tx_datagrams += 1;
                            let _ = responder.reply_write(req_id, data.len() as u32);
                        }
                        Some((_, _, None, _)) => {
                            let _ = responder.reply_err(req_id, EDESTADDRREQ);
                        }
                        None => {
                            let _ = responder.reply_err(req_id, EBADF);
                        }
                    }
                }
                _ => {
                    let _ = responder.reply_err(req_id, EBADF);
                }
            },
            Request::Close { handle, .. } => {
                if let Some(UdpHandle::Socket(sid)) = handles.remove(&handle) {
                    state.lock().unwrap().sockets.remove(&sid);
                }
            }
        }
    }
}
