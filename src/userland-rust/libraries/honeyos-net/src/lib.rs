pub mod arp;
pub mod ethernet;
pub mod icmp;
pub mod ipv4;
pub mod route;
pub mod tcp;
pub mod udp;

use std::ffi::CString;
use std::path::Path;

pub use arp::*;
pub use ethernet::*;
pub use icmp::*;
pub use ipv4::*;
pub use route::*;
pub use tcp::*;
pub use udp::*;

extern "C" {
    fn mkdir(path: *const u8, mode: u32) -> i32;
    fn mkfifo(path: *const u8, mode: u32) -> i32;
}

/// Create each directory component top-down (HoneyOS mkdir returns -1 instead of -ENOENT,
/// so std::fs::create_dir_all won't recurse on missing parents).
pub fn ensure_dir_all(path: &str) {
    let mut current = String::new();
    for part in path.split('/').filter(|s| !s.is_empty()) {
        current.push('/');
        current.push_str(part);
        if let Ok(cpath) = CString::new(current.as_str()) {
            unsafe {
                mkdir(cpath.as_ptr() as *const u8, 0);
            }
        }
    }
}

/// Ensure parent directories exist and create a named FIFO at `path` (idempotent).
pub fn ensure_fifo(path: &str) {
    if let Some(parent) = Path::new(path).parent() {
        if let Some(parent_str) = parent.to_str() {
            ensure_dir_all(parent_str);
        }
    }
    if let Ok(cpath) = CString::new(path) {
        unsafe {
            mkfifo(cpath.as_ptr() as *const u8, 0);
        }
    }
}

pub fn internet_checksum(data: &[u8]) -> u16 {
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

pub fn transport_checksum(
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    proto: u8,
    transport_segment: &[u8],
) -> u16 {
    let mut sum: u32 = 0;
    sum += u16::from_be_bytes([src_ip[0], src_ip[1]]) as u32;
    sum += u16::from_be_bytes([src_ip[2], src_ip[3]]) as u32;
    sum += u16::from_be_bytes([dst_ip[0], dst_ip[1]]) as u32;
    sum += u16::from_be_bytes([dst_ip[2], dst_ip[3]]) as u32;
    sum += proto as u32;
    sum += (transport_segment.len() as u16) as u32;

    let mut chunks = transport_segment.chunks_exact(2);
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
