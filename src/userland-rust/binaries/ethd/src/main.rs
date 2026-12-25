use std::collections::{HashMap, VecDeque};
use std::ffi::{c_void, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;

extern "C" {
    fn pipe(fds: *mut i32) -> i32;
    fn fork() -> i32;
    fn dup2(oldfd: i32, newfd: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
    fn execv(path: *const u8, argv: *const *const u8) -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn _exit(status: i32) -> !;
}

use honeyos_net::{
    build_arp_packet, build_eth_frame, ensure_fifo, format_ip, format_mac, ip_to_u32, parse_ipv4,
    parse_ipv4_packet, parse_mac, ARP_OP_REPLY, ARP_OP_REQUEST, BROADCAST_MAC, ETHERTYPE_ARP,
    ETHERTYPE_IPV4, ETH_HEADER_LEN,
};

#[derive(Debug, Clone, Copy)]
struct Ipv4Config {
    ip: [u8; 4],
    netmask: [u8; 4],
    gateway: [u8; 4],
}

#[derive(Debug, Clone)]
enum IfacePolicy {
    Static(Ipv4Config),
    Dhcp { fallback: Option<Ipv4Config> },
}

fn parse_net_conf(iface: &str) -> Option<IfacePolicy> {
    let content = fs::read_to_string("/etc/net.conf").ok()?;
    let mut wildcard: Option<IfacePolicy> = None;

    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let target = parts[0];
        let policy = match parts[1] {
            "static" if parts.len() == 5 => {
                let (Some(ip), Some(netmask), Some(gateway)) = (
                    parse_ipv4(parts[2]),
                    parse_ipv4(parts[3]),
                    parse_ipv4(parts[4]),
                ) else {
                    continue;
                };
                IfacePolicy::Static(Ipv4Config {
                    ip,
                    netmask,
                    gateway,
                })
            }
            "dhcp" if parts.len() == 2 => IfacePolicy::Dhcp { fallback: None },
            "dhcp" if parts.len() == 6 && parts[2] == "fallback" => {
                let (Some(ip), Some(netmask), Some(gateway)) = (
                    parse_ipv4(parts[3]),
                    parse_ipv4(parts[4]),
                    parse_ipv4(parts[5]),
                ) else {
                    continue;
                };
                IfacePolicy::Dhcp {
                    fallback: Some(Ipv4Config {
                        ip,
                        netmask,
                        gateway,
                    }),
                }
            }
            _ => continue,
        };

        if target == iface {
            return Some(policy);
        } else if target == "*" && wildcard.is_none() {
            wildcard = Some(policy);
        }
    }

    wildcard
}

fn run_dhcpc(dev_path: &str) -> Option<Ipv4Config> {
    let mut fds = [0i32; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } < 0 {
        println!("ethd: pipe() failed for dhcpc");
        return None;
    }

    let pid = unsafe { fork() };
    if pid < 0 {
        unsafe {
            close(fds[0]);
            close(fds[1]);
        }
        println!("ethd: fork() failed for dhcpc");
        return None;
    }

    if pid == 0 {
        unsafe {
            close(fds[0]);
            dup2(fds[1], 1);
            close(fds[1]);

            let prog = CString::new("/bin/dhcpc").unwrap();
            let arg1 = CString::new(dev_path).unwrap();
            let argv = [
                prog.as_ptr() as *const u8,
                arg1.as_ptr() as *const u8,
                std::ptr::null(),
            ];
            execv(prog.as_ptr() as *const u8, argv.as_ptr());
            _exit(127);
        }
    }

    unsafe {
        close(fds[1]);
    }

    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = unsafe { read(fds[0], buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    unsafe {
        close(fds[0]);
    }

    let mut status: i32 = -1;
    unsafe {
        waitpid(pid, &mut status, 0);
    }
    if status != 0 {
        return None;
    }

    let text = String::from_utf8_lossy(&out);
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() < 3 {
        return None;
    }
    Some(Ipv4Config {
        ip: parse_ipv4(parts[0])?,
        netmask: parse_ipv4(parts[1])?,
        gateway: parse_ipv4(parts[2])?,
    })
}

fn resolve_interface_config(iface: &str, dev_path: &str) -> Option<Ipv4Config> {
    let policy = match parse_net_conf(iface) {
        Some(p) => p,
        None => {
            println!("No /etc/net.conf rule for '{}', trying DHCP", iface);
            IfacePolicy::Dhcp { fallback: None }
        }
    };

    match policy {
        IfacePolicy::Static(cfg) => {
            println!(
                "Loaded static config from /etc/net.conf for {}: {}/{} gw {}",
                iface,
                format_ip(cfg.ip),
                ip_to_u32(cfg.netmask).count_ones(),
                format_ip(cfg.gateway)
            );
            Some(cfg)
        }
        IfacePolicy::Dhcp { fallback } => {
            println!("Running one-shot /bin/dhcpc on {}...", dev_path);
            if let Some(lease) = run_dhcpc(dev_path) {
                println!(
                    "DHCP lease acquired for {}: {}/{} gw {}",
                    iface,
                    format_ip(lease.ip),
                    ip_to_u32(lease.netmask).count_ones(),
                    format_ip(lease.gateway)
                );
                Some(lease)
            } else if let Some(fb) = fallback {
                println!(
                    "DHCP timed out on {}, using fallback static config: {}/{} gw {}",
                    iface,
                    format_ip(fb.ip),
                    ip_to_u32(fb.netmask).count_ones(),
                    format_ip(fb.gateway)
                );
                Some(fb)
            } else {
                println!("DHCP failed on {} and no fallback configured", iface);
                None
            }
        }
    }
}

struct EthLinkState {
    mac: [u8; 6],
    local_ip: [u8; 4],
    netmask: [u8; 4],
    gateway: [u8; 4],
    arp_cache: HashMap<[u8; 4], [u8; 6]>,
    pending_arp_tx: HashMap<[u8; 4], VecDeque<Vec<u8>>>,
}

impl EthLinkState {
    fn new(mac: [u8; 6], cfg: Ipv4Config) -> Self {
        Self {
            mac,
            local_ip: cfg.ip,
            netmask: cfg.netmask,
            gateway: cfg.gateway,
            arp_cache: HashMap::new(),
            pending_arp_tx: HashMap::new(),
        }
    }

    fn is_in_local_subnet(&self, ip: [u8; 4]) -> bool {
        let mask = ip_to_u32(self.netmask);
        (ip_to_u32(ip) & mask) == (ip_to_u32(self.local_ip) & mask)
    }

    fn next_hop(&self, dst_ip: [u8; 4]) -> [u8; 4] {
        if self.is_in_local_subnet(dst_ip) || self.gateway == [0, 0, 0, 0] {
            dst_ip
        } else {
            self.gateway
        }
    }
}

fn tx_eth_frame(eth_tx: &Arc<Mutex<File>>, frame: &[u8]) {
    if let Ok(mut f) = eth_tx.lock() {
        let _ = f.write_all(frame);
    }
}

fn handle_arp(pkt: &[u8], st: &mut EthLinkState, eth_tx: &Arc<Mutex<File>>) {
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

    st.arp_cache.insert(spa, sha);

    if let Some(mut queued) = st.pending_arp_tx.remove(&spa) {
        while let Some(ipv4_pkt) = queued.pop_front() {
            let frame = build_eth_frame(sha, st.mac, ETHERTYPE_IPV4, &ipv4_pkt);
            tx_eth_frame(eth_tx, &frame);
        }
    }

    if oper == ARP_OP_REQUEST && tpa == st.local_ip {
        let reply = build_arp_packet(ARP_OP_REPLY, st.mac, st.local_ip, sha, spa);
        let frame = build_eth_frame(sha, st.mac, ETHERTYPE_ARP, &reply);
        tx_eth_frame(eth_tx, &frame);
        println!(
            "ARP reply: {} is at {} (to {})",
            format_ip(st.local_ip),
            format_mac(st.mac),
            format_ip(spa)
        );
    }
}

fn register_routes_with_ipd(iface: &str, cfg: Ipv4Config, ip_tx_path: &str) {
    let network = [
        cfg.ip[0] & cfg.netmask[0],
        cfg.ip[1] & cfg.netmask[1],
        cfg.ip[2] & cfg.netmask[2],
        cfg.ip[3] & cfg.netmask[3],
    ];
    let mut cmds = format!(
        "add {} {} {} {} 0.0.0.0 {}\n",
        iface,
        format_ip(network),
        format_ip(cfg.netmask),
        format_ip(cfg.ip),
        ip_tx_path,
    );
    if cfg.gateway != [0, 0, 0, 0] {
        cmds.push_str(&format!(
            "add {} 0.0.0.0 0.0.0.0 {} {} {}\n",
            iface,
            format_ip(cfg.ip),
            format_ip(cfg.gateway),
            ip_tx_path
        ));
    }
    loop {
        if let Ok(mut f) = OpenOptions::new().write(true).open("/net/route/register") {
            if f.write_all(cmds.as_bytes()).is_ok() {
                return;
            }
        }
        thread::yield_now();
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dev_path = if args.len() >= 2 {
        args[1].clone()
    } else {
        "/dev/net/eth0".to_string()
    };
    let iface = dev_path
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("eth0")
        .to_string();

    println!("Starting ethd bridge for {} ({})", iface, dev_path);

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

    let Some(cfg) = resolve_interface_config(&iface, &dev_path) else {
        return;
    };

    let eth_rx_path = format!("{}/rx", dev_path);
    let eth_tx_path = format!("{}/tx", dev_path);
    let mut eth_rx = OpenOptions::new()
        .read(true)
        .open(&eth_rx_path)
        .expect("Failed to open NIC rx FIFO");
    let eth_tx = Arc::new(Mutex::new(
        OpenOptions::new()
            .write(true)
            .open(&eth_tx_path)
            .expect("Failed to open NIC tx FIFO"),
    ));

    let ip_if_tx_path = format!("/net/if/{}/tx", iface);
    ensure_fifo(&ip_if_tx_path);
    let mut ip_if_tx_reader = OpenOptions::new()
        .read(true)
        .open(&ip_if_tx_path)
        .expect("Failed to open per-interface IP tx FIFO");

    let mut ip_rx_writer = loop {
        if let Ok(f) = OpenOptions::new().write(true).open("/net/ip/rx") {
            break f;
        }
        thread::yield_now();
    };

    register_routes_with_ipd(&iface, cfg, &ip_if_tx_path);

    let state = Arc::new(Mutex::new(EthLinkState::new(mac, cfg)));

    println!(
        "Bridged {} ({}, IP {}/{}, GW {}) <-> /net/ip/{{rx,tx}}",
        iface,
        format_mac(mac),
        format_ip(cfg.ip),
        ip_to_u32(cfg.netmask).count_ones(),
        format_ip(cfg.gateway)
    );

    // RX thread: Ethernet frame -> ARP handling or strip L2 header -> /net/ip/rx
    let rx_state = Arc::clone(&state);
    let rx_eth_tx = Arc::clone(&eth_tx);
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        loop {
            match eth_rx.read(&mut buf) {
                Ok(n) if n >= ETH_HEADER_LEN => {
                    let frame = &buf[..n];
                    let mut src_mac = [0u8; 6];
                    src_mac.copy_from_slice(&frame[6..12]);
                    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
                    let payload = &frame[ETH_HEADER_LEN..];

                    match ethertype {
                        ETHERTYPE_ARP => {
                            let mut st = rx_state.lock().unwrap();
                            handle_arp(payload, &mut st, &rx_eth_tx);
                        }
                        ETHERTYPE_IPV4 => {
                            if let Some((hdr, _)) = parse_ipv4_packet(payload) {
                                let mut st = rx_state.lock().unwrap();
                                if hdr.dst_ip != st.local_ip {
                                    continue;
                                }
                                if st.is_in_local_subnet(hdr.src_ip) {
                                    st.arp_cache.insert(hdr.src_ip, src_mac);
                                    if let Some(mut queued) = st.pending_arp_tx.remove(&hdr.src_ip)
                                    {
                                        while let Some(ipv4_pkt) = queued.pop_front() {
                                            let out = build_eth_frame(
                                                src_mac,
                                                st.mac,
                                                ETHERTYPE_IPV4,
                                                &ipv4_pkt,
                                            );
                                            tx_eth_frame(&rx_eth_tx, &out);
                                        }
                                    }
                                }
                                drop(st);
                                let _ = ip_rx_writer.write_all(payload);
                            }
                        }
                        _ => {}
                    }
                }
                _ => {
                    thread::yield_now();
                }
            }
        }
    });

    println!("ready");

    // TX loop: read routed IPv4 packets from /net/if/<iface>/tx -> resolve ARP -> prepend Ethernet -> NIC tx
    let mut buf = [0u8; 2048];
    loop {
        match ip_if_tx_reader.read(&mut buf) {
            Ok(n) if n >= 20 => {
                let pkt = &buf[..n];
                let Some((hdr, _)) = parse_ipv4_packet(pkt) else {
                    continue;
                };
                let mut st = state.lock().unwrap();
                let next_hop = st.next_hop(hdr.dst_ip);
                if let Some(&dst_mac) = st.arp_cache.get(&next_hop) {
                    let frame = build_eth_frame(dst_mac, st.mac, ETHERTYPE_IPV4, pkt);
                    drop(st);
                    tx_eth_frame(&eth_tx, &frame);
                } else {
                    let q = st.pending_arp_tx.entry(next_hop).or_default();
                    if q.len() < 32 {
                        q.push_back(pkt.to_vec());
                    }
                    let arp = build_arp_packet(
                        ARP_OP_REQUEST,
                        st.mac,
                        st.local_ip,
                        [0u8; 6],
                        next_hop,
                    );
                    let frame = build_eth_frame(BROADCAST_MAC, st.mac, ETHERTYPE_ARP, &arp);
                    drop(st);
                    tx_eth_frame(&eth_tx, &frame);
                }
            }
            _ => {
                thread::yield_now();
            }
        }
    }
}
