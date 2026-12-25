use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;

use honeyos_net::{ensure_fifo, format_ip, ip_to_u32, parse_ipv4, parse_ipv4_packet};
use honeyos_userfs::{FileType, OpenReply, Request, UserFsMount};

const ENOENT: i32 = 2;
const EBADF: i32 = 9;
const EINVAL: i32 = 22;
const ENETUNREACH: i32 = 101;

struct RouteEntry {
    iface: String,
    network: [u8; 4],
    netmask: [u8; 4],
    prefix_len: u32,
    src_ip: [u8; 4],
    gateway: [u8; 4],
    is_loopback: bool,
    tx_fifo_path: String,
    tx_fifo: Option<File>,
}

struct RoutingTable {
    routes: Vec<RouteEntry>,
    rx_packets: u64,
    tx_packets: u64,
    tx_dropped: u64,
}

impl RoutingTable {
    fn new() -> Self {
        let mut routes = Vec::new();
        // Built-in loopback interface (127.0.0.0/8)
        routes.push(RouteEntry {
            iface: "lo".to_string(),
            network: [127, 0, 0, 0],
            netmask: [255, 0, 0, 0],
            prefix_len: 8,
            src_ip: [127, 0, 0, 1],
            gateway: [0, 0, 0, 0],
            is_loopback: true,
            tx_fifo_path: "loopback".to_string(),
            tx_fifo: None,
        });
        Self {
            routes,
            rx_packets: 0,
            tx_packets: 0,
            tx_dropped: 0,
        }
    }

    fn lookup_index(&self, dst_ip: [u8; 4]) -> Option<usize> {
        let dst = ip_to_u32(dst_ip);
        let mut best: Option<(usize, u32)> = None;
        for (idx, r) in self.routes.iter().enumerate() {
            let mask = ip_to_u32(r.netmask);
            let net = ip_to_u32(r.network) & mask;
            if (dst & mask) == net {
                match best {
                    None => best = Some((idx, r.prefix_len)),
                    Some((_, best_len)) if r.prefix_len > best_len => {
                        best = Some((idx, r.prefix_len));
                    }
                    _ => {}
                }
            }
        }
        best.map(|(i, _)| i)
    }

    fn add_route(
        &mut self,
        iface: String,
        network: [u8; 4],
        netmask: [u8; 4],
        src_ip: [u8; 4],
        gateway: [u8; 4],
        tx_fifo_path: String,
    ) -> Result<(), i32> {
        let tx_fifo = OpenOptions::new()
            .write(true)
            .open(&tx_fifo_path)
            .map_err(|_| ENOENT)?;
        let prefix_len = ip_to_u32(netmask).count_ones();
        // Replace existing identical (iface, network, netmask) entry if present
        self.routes.retain(|r| {
            !(r.iface == iface && r.network == network && r.netmask == netmask)
        });
        println!(
            "Route added: {}/{} via {} dev {} (src {})",
            format_ip(network),
            prefix_len,
            format_ip(gateway),
            iface,
            format_ip(src_ip)
        );
        self.routes.push(RouteEntry {
            iface,
            network,
            netmask,
            prefix_len,
            src_ip,
            gateway,
            is_loopback: false,
            tx_fifo_path,
            tx_fifo: Some(tx_fifo),
        });
        Ok(())
    }

    fn del_iface(&mut self, iface: &str) {
        self.routes.retain(|r| r.is_loopback || r.iface != iface);
    }

    fn table_text(&self) -> String {
        let mut out = String::new();
        for r in &self.routes {
            out.push_str(&format!(
                "{}/{} via {} dev {} src {} ({})\n",
                format_ip(r.network),
                r.prefix_len,
                format_ip(r.gateway),
                r.iface,
                format_ip(r.src_ip),
                r.tx_fifo_path
            ));
        }
        out.push_str(&format!(
            "stats: tx={} dropped={}\n",
            self.tx_packets, self.tx_dropped
        ));
        out
    }
}

enum RouteHandle {
    Root,
    Static(Vec<u8>),
    Register,
}

fn handle_register_cmd(table: &mut RoutingTable, data: &[u8]) -> Result<(), i32> {
    let text = String::from_utf8_lossy(data);
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        match parts[0] {
            "add" if parts.len() == 7 => {
                let iface = parts[1].to_string();
                let network = parse_ipv4(parts[2]).ok_or(EINVAL)?;
                let netmask = parse_ipv4(parts[3]).ok_or(EINVAL)?;
                let src_ip = parse_ipv4(parts[4]).ok_or(EINVAL)?;
                let gateway = parse_ipv4(parts[5]).ok_or(EINVAL)?;
                let tx_fifo_path = parts[6].to_string();
                table.add_route(iface, network, netmask, src_ip, gateway, tx_fifo_path)?;
            }
            "del" if parts.len() == 2 => {
                table.del_iface(parts[1]);
            }
            _ => return Err(EINVAL),
        }
    }
    Ok(())
}

fn main() {
    println!("Starting ipd (L3 IP pipe & routing daemon)");

    ensure_fifo("/net/ip/rx");
    ensure_fifo("/net/ip/tx");

    let mut ip_tx_reader = OpenOptions::new()
        .read(true)
        .open("/net/ip/tx")
        .expect("Failed to open /net/ip/tx for read");
    let mut ip_rx_writer = OpenOptions::new()
        .write(true)
        .open("/net/ip/rx")
        .expect("Failed to open /net/ip/rx for write");

    let mut mount = UserFsMount::mount("/net/route").expect("Failed to mount /net/route");
    let table = Arc::new(Mutex::new(RoutingTable::new()));

    // Routing thread: reads outgoing raw IPv4 packets from /net/ip/tx and dispatches to winning interface
    let tx_table = Arc::clone(&table);
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        loop {
            match ip_tx_reader.read(&mut buf) {
                Ok(n) if n > 0 => {
                    let pkt = &buf[..n];
                    let Some((hdr, _)) = parse_ipv4_packet(pkt) else {
                        continue;
                    };
                    let mut tbl = tx_table.lock().unwrap();
                    if let Some(idx) = tbl.lookup_index(hdr.dst_ip) {
                        tbl.tx_packets += 1;
                        if tbl.routes[idx].is_loopback {
                            tbl.rx_packets += 1;
                            drop(tbl);
                            let _ = ip_rx_writer.write_all(pkt);
                        } else if let Some(ref mut fifo) = tbl.routes[idx].tx_fifo {
                            let _ = fifo.write_all(pkt);
                        }
                    } else {
                        tbl.tx_dropped += 1;
                    }
                }
                _ => {
                    thread::yield_now();
                }
            }
        }
    });

    println!("IP pipes ready at /net/ip/{{rx,tx}}, routing table mounted at /net/route");
    println!("ready");

    let mut next_handle: u64 = 1;
    let mut handles: HashMap<u64, RouteHandle> = HashMap::new();

    loop {
        let req = match mount.next_request() {
            Ok(r) => r,
            Err(e) => {
                println!("ipd userfs error: {}", e);
                break;
            }
        };

        match req {
            Request::Open { req_id, path, .. } => {
                if path == "/" {
                    let h = next_handle;
                    next_handle += 1;
                    handles.insert(h, RouteHandle::Root);
                    let _ = mount.reply_open(
                        req_id,
                        OpenReply {
                            handle: h,
                            file_type: FileType::Directory,
                            file_size: 0,
                        },
                    );
                } else if path == "/table" {
                    let data = table.lock().unwrap().table_text().into_bytes();
                    let len = data.len() as u32;
                    let h = next_handle;
                    next_handle += 1;
                    handles.insert(h, RouteHandle::Static(data));
                    let _ = mount.reply_open(
                        req_id,
                        OpenReply {
                            handle: h,
                            file_type: FileType::File,
                            file_size: len,
                        },
                    );
                } else if path == "/register" {
                    let h = next_handle;
                    next_handle += 1;
                    handles.insert(h, RouteHandle::Register);
                    let _ = mount.reply_open(
                        req_id,
                        OpenReply {
                            handle: h,
                            file_type: FileType::File,
                            file_size: 0,
                        },
                    );
                } else if let Some(dst_str) = path.strip_prefix('/') {
                    if let Some(dst_ip) = parse_ipv4(dst_str) {
                        let tbl = table.lock().unwrap();
                        if let Some(idx) = tbl.lookup_index(dst_ip) {
                            let r = &tbl.routes[idx];
                            let next_hop = if r.gateway == [0, 0, 0, 0] {
                                dst_ip
                            } else {
                                r.gateway
                            };
                            let resp = format!(
                                "{} {} {}\n",
                                r.iface,
                                format_ip(r.src_ip),
                                format_ip(next_hop)
                            )
                            .into_bytes();
                            let len = resp.len() as u32;
                            let h = next_handle;
                            next_handle += 1;
                            handles.insert(h, RouteHandle::Static(resp));
                            let _ = mount.reply_open(
                                req_id,
                                OpenReply {
                                    handle: h,
                                    file_type: FileType::File,
                                    file_size: len,
                                },
                            );
                        } else {
                            let _ = mount.reply_err(req_id, ENETUNREACH);
                        }
                    } else {
                        let _ = mount.reply_err(req_id, ENOENT);
                    }
                } else {
                    let _ = mount.reply_err(req_id, ENOENT);
                }
            }
            Request::Read {
                req_id,
                handle,
                offset,
                size,
            } => match handles.get(&handle) {
                Some(RouteHandle::Static(data)) => {
                    let start = (offset as usize).min(data.len());
                    let end = (start + size as usize).min(data.len());
                    let _ = mount.reply_read(req_id, &data[start..end]);
                }
                _ => {
                    let _ = mount.reply_err(req_id, EBADF);
                }
            },
            Request::Write {
                req_id,
                handle,
                data,
                ..
            } => match handles.get(&handle) {
                Some(RouteHandle::Register) => {
                    let res = handle_register_cmd(&mut table.lock().unwrap(), &data);
                    match res {
                        Ok(()) => {
                            let _ = mount.reply_write(req_id, data.len() as u32);
                        }
                        Err(e) => {
                            let _ = mount.reply_err(req_id, e);
                        }
                    }
                }
                _ => {
                    let _ = mount.reply_err(req_id, EBADF);
                }
            },
            Request::Close { handle, .. } => {
                handles.remove(&handle);
            }
        }
    }
}
