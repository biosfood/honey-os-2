use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;

use honeyos_net::{
    build_eth_frame, build_ipv4_packet, build_udp_segment, format_ip, parse_ipv4_packet, parse_mac,
    parse_udp_segment, BROADCAST_MAC, ETHERTYPE_IPV4, ETH_HEADER_LEN, IP_PROTO_UDP,
};

const DHCP_CLIENT_PORT: u16 = 68;
const DHCP_SERVER_PORT: u16 = 67;
const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];

const DHCP_MSG_DISCOVER: u8 = 1;
const DHCP_MSG_OFFER: u8 = 2;
const DHCP_MSG_REQUEST: u8 = 3;
const DHCP_MSG_ACK: u8 = 5;
const DHCP_MSG_NAK: u8 = 6;

const DISCOVER_RETRY_MS: u64 = 600;
const TOTAL_TIMEOUT_MS: u64 = 1500;

#[derive(Debug, Clone, Copy)]
struct DhcpLease {
    ip: [u8; 4],
    netmask: [u8; 4],
    gateway: [u8; 4],
    dns: [u8; 4],
}

#[derive(Debug)]
struct ParsedDhcp {
    msg_type: u8,
    yiaddr: [u8; 4],
    server_id: Option<[u8; 4]>,
    netmask: Option<[u8; 4]>,
    gateway: Option<[u8; 4]>,
    dns: Option<[u8; 4]>,
}

fn build_dhcp_frame(
    mac: [u8; 6],
    xid: u32,
    msg_type: u8,
    requested_ip: Option<[u8; 4]>,
    server_id: Option<[u8; 4]>,
) -> Vec<u8> {
    let mut dhcp = vec![0u8; 300];
    dhcp[0] = 1; // BOOTREQUEST
    dhcp[1] = 1; // Ethernet
    dhcp[2] = 6; // HLEN
    dhcp[3] = 0; // HOPS
    dhcp[4..8].copy_from_slice(&xid.to_be_bytes());
    dhcp[10..12].copy_from_slice(&0x8000u16.to_be_bytes()); // Broadcast flag
    dhcp[28..34].copy_from_slice(&mac);
    dhcp[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);

    let mut pos = 240;
    // Option 53: DHCP Message Type
    dhcp[pos] = 53;
    dhcp[pos + 1] = 1;
    dhcp[pos + 2] = msg_type;
    pos += 3;

    if let Some(ip) = requested_ip {
        // Option 50: Requested IP Address
        dhcp[pos] = 50;
        dhcp[pos + 1] = 4;
        dhcp[pos + 2..pos + 6].copy_from_slice(&ip);
        pos += 6;
    }

    if let Some(sid) = server_id {
        // Option 54: Server Identifier
        dhcp[pos] = 54;
        dhcp[pos + 1] = 4;
        dhcp[pos + 2..pos + 6].copy_from_slice(&sid);
        pos += 6;
    }

    // Option 55: Parameter Request List (Subnet Mask, Router, DNS)
    dhcp[pos] = 55;
    dhcp[pos + 1] = 3;
    dhcp[pos + 2] = 1;
    dhcp[pos + 3] = 3;
    dhcp[pos + 4] = 6;
    pos += 5;

    // Option 255: End
    dhcp[pos] = 255;

    let src_ip = [0, 0, 0, 0];
    let dst_ip = [255, 255, 255, 255];
    let udp = build_udp_segment(src_ip, dst_ip, DHCP_CLIENT_PORT, DHCP_SERVER_PORT, &dhcp);
    let ip = build_ipv4_packet(src_ip, dst_ip, (xid & 0xFFFF) as u16, IP_PROTO_UDP, &udp);
    build_eth_frame(BROADCAST_MAC, mac, ETHERTYPE_IPV4, &ip)
}

fn parse_dhcp_reply(payload: &[u8], expected_xid: u32, expected_mac: [u8; 6]) -> Option<ParsedDhcp> {
    if payload.len() < 244 {
        return None;
    }
    if payload[0] != 2 {
        return None; // BOOTREPLY
    }
    let xid = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    if xid != expected_xid {
        return None;
    }
    if payload[28..34] != expected_mac {
        return None;
    }
    if payload[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }

    let mut yiaddr = [0u8; 4];
    yiaddr.copy_from_slice(&payload[16..20]);

    let mut msg_type = 0u8;
    let mut server_id = None;
    let mut netmask = None;
    let mut gateway = None;
    let mut dns = None;

    let mut i = 240;
    while i < payload.len() {
        let opt = payload[i];
        i += 1;
        if opt == 0 {
            continue;
        }
        if opt == 255 {
            break;
        }
        if i >= payload.len() {
            break;
        }
        let len = payload[i] as usize;
        i += 1;
        if i + len > payload.len() {
            break;
        }
        let val = &payload[i..i + len];
        match opt {
            53 if len >= 1 => msg_type = val[0],
            1 if len >= 4 => netmask = Some([val[0], val[1], val[2], val[3]]),
            3 if len >= 4 => gateway = Some([val[0], val[1], val[2], val[3]]),
            6 if len >= 4 => dns = Some([val[0], val[1], val[2], val[3]]),
            54 if len >= 4 => server_id = Some([val[0], val[1], val[2], val[3]]),
            _ => {}
        }
        i += len;
    }

    if msg_type == 0 {
        return None;
    }
    Some(ParsedDhcp {
        msg_type,
        yiaddr,
        server_id,
        netmask,
        gateway,
        dns,
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: dhcpc <net_dev_path>");
        std::process::exit(2);
    }
    let dev_path = &args[1];

    let mac_path = format!("{}/mac", dev_path);
    let mac = match File::open(&mac_path).and_then(|mut f| {
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        Ok(s)
    }) {
        Ok(s) => match parse_mac(&s) {
            Some(m) => m,
            None => {
                eprintln!("dhcpc: invalid MAC in {}", mac_path);
                std::process::exit(1);
            }
        },
        Err(e) => {
            eprintln!("dhcpc: failed to read {}: {}", mac_path, e);
            std::process::exit(1);
        }
    };

    let rx_path = format!("{}/rx", dev_path);
    let tx_path = format!("{}/tx", dev_path);

    let mut rx_file = match OpenOptions::new().read(true).open(&rx_path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("dhcpc: failed to open {}: {}", rx_path, e);
            std::process::exit(1);
        }
    };
    let tx_file = Arc::new(Mutex::new(match OpenOptions::new().write(true).open(&tx_path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("dhcpc: failed to open {}: {}", tx_path, e);
            std::process::exit(1);
        }
    }));

    let xid: u32 = 0x484E_0000
        ^ ((mac[2] as u32) << 24)
        ^ ((mac[3] as u32) << 16)
        ^ ((mac[4] as u32) << 8)
        ^ (mac[5] as u32);

    let result: Arc<Mutex<Option<DhcpLease>>> = Arc::new(Mutex::new(None));
    let offered_seen: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));

    let rx_res = Arc::clone(&result);
    let rx_offered = Arc::clone(&offered_seen);
    let rx_tx = Arc::clone(&tx_file);

    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let mut requested = false;
        loop {
            let n = match rx_file.read(&mut buf) {
                Ok(n) if n >= ETH_HEADER_LEN => n,
                _ => {
                    thread::yield_now();
                    continue;
                }
            };
            let frame = &buf[..n];
            let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
            if ethertype != ETHERTYPE_IPV4 {
                continue;
            }
            let Some((ip_hdr, ip_payload)) = parse_ipv4_packet(&frame[ETH_HEADER_LEN..]) else {
                continue;
            };
            if ip_hdr.proto != IP_PROTO_UDP {
                continue;
            }
            let Some((udp_hdr, udp_payload)) = parse_udp_segment(ip_payload) else {
                continue;
            };
            if udp_hdr.src_port != DHCP_SERVER_PORT || udp_hdr.dst_port != DHCP_CLIENT_PORT {
                continue;
            }
            let Some(msg) = parse_dhcp_reply(udp_payload, xid, mac) else {
                continue;
            };

            if msg.msg_type == DHCP_MSG_OFFER && !requested {
                requested = true;
                *rx_offered.lock().unwrap() = true;
                let server_id = msg.server_id.unwrap_or(ip_hdr.src_ip);
                let req_frame = build_dhcp_frame(
                    mac,
                    xid,
                    DHCP_MSG_REQUEST,
                    Some(msg.yiaddr),
                    Some(server_id),
                );
                if let Ok(mut tx) = rx_tx.lock() {
                    let _ = tx.write_all(&req_frame);
                }
            } else if msg.msg_type == DHCP_MSG_ACK {
                let lease = DhcpLease {
                    ip: msg.yiaddr,
                    netmask: msg.netmask.unwrap_or([255, 255, 255, 0]),
                    gateway: msg.gateway.unwrap_or([0, 0, 0, 0]),
                    dns: msg.dns.unwrap_or([0, 0, 0, 0]),
                };
                *rx_res.lock().unwrap() = Some(lease);
                return;
            } else if msg.msg_type == DHCP_MSG_NAK {
                requested = false;
                *rx_offered.lock().unwrap() = false;
            }
        }
    });

    // Send initial DHCPDISCOVER
    let discover = build_dhcp_frame(mac, xid, DHCP_MSG_DISCOVER, None, None);
    if let Ok(mut tx) = tx_file.lock() {
        let _ = tx.write_all(&discover);
    }

    // Wait using 1000 Hz PIT tick FIFO (/dev/pic/0) so timeout is real wall-clock ms
    let mut pic0 = OpenOptions::new().read(true).open("/dev/pic/0").ok();
    let mut tick_buf = [0u8; 32];
    let mut elapsed_ms: u64 = 0;
    let mut next_retry_ms: u64 = DISCOVER_RETRY_MS;

    loop {
        if let Some(lease) = *result.lock().unwrap() {
            println!(
                "{} {} {} {}",
                format_ip(lease.ip),
                format_ip(lease.netmask),
                format_ip(lease.gateway),
                format_ip(lease.dns)
            );
            let _ = std::io::stdout().flush();
            std::process::exit(0);
        }

        if elapsed_ms >= TOTAL_TIMEOUT_MS {
            std::process::exit(1);
        }

        if elapsed_ms >= next_retry_ms && !*offered_seen.lock().unwrap() {
            next_retry_ms += DISCOVER_RETRY_MS;
            if let Ok(mut tx) = tx_file.lock() {
                let _ = tx.write_all(&discover);
            }
        }

        if let Some(ref mut f) = pic0 {
            if let Ok(n) = f.read(&mut tick_buf) {
                elapsed_ms += n.max(1) as u64;
            } else {
                elapsed_ms += 10;
                thread::yield_now();
            }
        } else {
            elapsed_ms += 10;
            thread::yield_now();
        }
    }
}
