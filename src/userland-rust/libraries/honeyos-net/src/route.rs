use std::fs::File;
use std::io::{self, Read};

use crate::ipv4::{format_ip, parse_ipv4};

#[derive(Debug, Clone)]
pub struct RouteInfo {
    pub iface: String,
    pub src_ip: [u8; 4],
    pub next_hop: [u8; 4],
}

/// Query `/net/route/<dst_ip>` from `ipd` to determine outgoing interface and source IP.
pub fn resolve_route(dst_ip: [u8; 4]) -> io::Result<RouteInfo> {
    let path = format!("/net/route/{}", format_ip(dst_ip));
    let mut f = File::open(&path)?;
    let mut buf = [0u8; 128];
    let n = f.read(&mut buf)?;
    let s = String::from_utf8_lossy(&buf[..n]);
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid route response: {}", s.trim()),
        ));
    }
    let src_ip = parse_ipv4(parts[1])
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad src_ip in route"))?;
    let next_hop = parse_ipv4(parts[2])
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad next_hop in route"))?;
    Ok(RouteInfo {
        iface: parts[0].to_string(),
        src_ip,
        next_hop,
    })
}
