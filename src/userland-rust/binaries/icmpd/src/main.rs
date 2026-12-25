use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;

use honeyos_net::{
    build_icmp_echo, build_ipv4_packet, format_ip, parse_ipv4, parse_ipv4_packet, resolve_route,
    ICMP_ECHO_REPLY, ICMP_ECHO_REQUEST, IP_PROTO_ICMP,
};
use honeyos_userfs::{FileType, OpenReply, Request, UserFsMount, UserFsResponder};

const ENOENT: i32 = 2;
const EBADF: i32 = 9;
const EINVAL: i32 = 22;
const ENETUNREACH: i32 = 101;

struct IcmpSession {
    dst_ip: [u8; 4],
    icmp_id: u16,
    next_seq: u16,
    rx_replies: VecDeque<Vec<u8>>,
    pending_reads: VecDeque<(u32, u32)>,
}

enum IcmpHandle {
    Root,
    Status,
    Session(u16),
}

struct IcmpState {
    next_ip_id: u16,
    next_icmp_id: u16,
    sessions: HashMap<u16, IcmpSession>,
    echo_req_rx: u64,
    echo_rep_tx: u64,
    echo_rep_rx: u64,
}

impl IcmpState {
    fn new() -> Self {
        Self {
            next_ip_id: 1,
            next_icmp_id: 0x2000,
            sessions: HashMap::new(),
            echo_req_rx: 0,
            echo_rep_tx: 0,
            echo_rep_rx: 0,
        }
    }

    fn alloc_ip_id(&mut self) -> u16 {
        let id = self.next_ip_id;
        self.next_ip_id = self.next_ip_id.wrapping_add(1);
        id
    }

    fn status_text(&self) -> String {
        format!(
            "echo_req_rx: {}\necho_rep_tx: {}\necho_rep_rx: {}\nactive_sessions: {}\n",
            self.echo_req_rx,
            self.echo_rep_tx,
            self.echo_rep_rx,
            self.sessions.len()
        )
    }
}

fn send_ip(ip_tx: &Arc<Mutex<File>>, pkt: &[u8]) {
    if let Ok(mut f) = ip_tx.lock() {
        let _ = f.write_all(pkt);
    }
}

fn main() {
    println!("Starting icmpd on /net/ip/{{rx,tx}}");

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

    let mut mount = UserFsMount::mount("/net/icmp").expect("Failed to mount /net/icmp");
    let responder = mount.responder();
    let state = Arc::new(Mutex::new(IcmpState::new()));

    // RX thread: reads fan-out IPv4 packets from /net/ip/rx and processes ICMP
    let rx_state = Arc::clone(&state);
    let rx_ip_tx = Arc::clone(&ip_tx);
    let rx_resp: UserFsResponder = responder.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        loop {
            match ip_rx.read(&mut buf) {
                Ok(n) if n >= 20 => {
                    let Some((hdr, payload)) = parse_ipv4_packet(&buf[..n]) else {
                        continue;
                    };
                    if hdr.proto != IP_PROTO_ICMP || payload.len() < 8 {
                        continue;
                    }
                    let icmp_type = payload[0];
                    let icmp_code = payload[1];
                    let icmp_id = u16::from_be_bytes([payload[4], payload[5]]);
                    let icmp_seq = u16::from_be_bytes([payload[6], payload[7]]);
                    let body = &payload[8..];

                    if icmp_type == ICMP_ECHO_REQUEST && icmp_code == 0 {
                        let ip_id = {
                            let mut st = rx_state.lock().unwrap();
                            st.echo_req_rx += 1;
                            st.echo_rep_tx += 1;
                            st.alloc_ip_id()
                        };
                        let icmp_reply =
                            build_icmp_echo(ICMP_ECHO_REPLY, 0, icmp_id, icmp_seq, body);
                        let ipv4_reply = build_ipv4_packet(
                            hdr.dst_ip,
                            hdr.src_ip,
                            ip_id,
                            IP_PROTO_ICMP,
                            &icmp_reply,
                        );
                        send_ip(&rx_ip_tx, &ipv4_reply);
                        println!(
                            "ICMP echo request from {} -> {} id={} seq={} len={} (replied)",
                            format_ip(hdr.src_ip),
                            format_ip(hdr.dst_ip),
                            icmp_id,
                            icmp_seq,
                            body.len()
                        );
                    } else if icmp_type == ICMP_ECHO_REPLY && icmp_code == 0 {
                        let mut st = rx_state.lock().unwrap();
                        st.echo_rep_rx += 1;
                        if let Some(sess) = st.sessions.get_mut(&icmp_id) {
                            if let Some((req_id, max_size)) = sess.pending_reads.pop_front() {
                                let len = body.len().min(max_size as usize);
                                let _ = rx_resp.reply_read(req_id, &body[..len]);
                            } else if sess.rx_replies.len() < 32 {
                                sess.rx_replies.push_back(body.to_vec());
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

    println!("Mounted /net/icmp");
    println!("ready");

    let mut next_handle: u64 = 1;
    let mut handles: HashMap<u64, IcmpHandle> = HashMap::new();

    loop {
        let req = match mount.next_request() {
            Ok(r) => r,
            Err(e) => {
                println!("icmpd userfs error: {}", e);
                break;
            }
        };

        match req {
            Request::Open { req_id, path, .. } => {
                if path == "/" {
                    let h = next_handle;
                    next_handle += 1;
                    handles.insert(h, IcmpHandle::Root);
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
                    handles.insert(h, IcmpHandle::Status);
                    let _ = responder.reply_open(
                        req_id,
                        OpenReply {
                            handle: h,
                            file_type: FileType::File,
                            file_size: len,
                        },
                    );
                } else if let Some(ip_str) = path.strip_prefix('/') {
                    if let Some(dst_ip) = parse_ipv4(ip_str) {
                        let mut st = state.lock().unwrap();
                        let icmp_id = st.next_icmp_id;
                        st.next_icmp_id = st.next_icmp_id.wrapping_add(1);
                        st.sessions.insert(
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
                        handles.insert(h, IcmpHandle::Session(icmp_id));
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
                Some(IcmpHandle::Status) => {
                    let text = state.lock().unwrap().status_text();
                    let bytes = text.as_bytes();
                    let start = (offset as usize).min(bytes.len());
                    let end = (start + size as usize).min(bytes.len());
                    let _ = responder.reply_read(req_id, &bytes[start..end]);
                }
                Some(IcmpHandle::Session(icmp_id)) => {
                    let mut st = state.lock().unwrap();
                    if let Some(sess) = st.sessions.get_mut(icmp_id) {
                        if let Some(body) = sess.rx_replies.pop_front() {
                            let len = body.len().min(size as usize);
                            let _ = responder.reply_read(req_id, &body[..len]);
                        } else {
                            sess.pending_reads.push_back((req_id, size));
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
                Some(IcmpHandle::Session(icmp_id)) => {
                    let info = {
                        let mut st = state.lock().unwrap();
                        let ip_id = st.alloc_ip_id();
                        st.sessions.get_mut(icmp_id).map(|sess| {
                            let seq = sess.next_seq;
                            sess.next_seq = sess.next_seq.wrapping_add(1);
                            (sess.dst_ip, sess.icmp_id, seq, ip_id)
                        })
                    };
                    if let Some((dst_ip, id, seq, ip_id)) = info {
                        match resolve_route(dst_ip) {
                            Ok(route) => {
                                let icmp = build_icmp_echo(ICMP_ECHO_REQUEST, 0, id, seq, &data);
                                let pkt = build_ipv4_packet(
                                    route.src_ip,
                                    dst_ip,
                                    ip_id,
                                    IP_PROTO_ICMP,
                                    &icmp,
                                );
                                send_ip(&ip_tx, &pkt);
                                let _ = responder.reply_write(req_id, data.len() as u32);
                            }
                            Err(_) => {
                                let _ = responder.reply_err(req_id, ENETUNREACH);
                            }
                        }
                    } else {
                        let _ = responder.reply_err(req_id, EBADF);
                    }
                }
                _ => {
                    let _ = responder.reply_err(req_id, EBADF);
                }
            },
            Request::Close { handle, .. } => {
                if let Some(IcmpHandle::Session(icmp_id)) = handles.remove(&handle) {
                    state.lock().unwrap().sessions.remove(&icmp_id);
                }
            }
        }
    }
}
