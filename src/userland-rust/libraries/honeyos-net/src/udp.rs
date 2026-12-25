use crate::ipv4::IP_PROTO_UDP;
use crate::transport_checksum;

#[derive(Debug, Clone, Copy)]
pub struct UdpHeader {
    pub src_port: u16,
    pub dst_port: u16,
    pub length: u16,
}

pub fn parse_udp_segment(seg: &[u8]) -> Option<(UdpHeader, &[u8])> {
    if seg.len() < 8 {
        return None;
    }
    let src_port = u16::from_be_bytes([seg[0], seg[1]]);
    let dst_port = u16::from_be_bytes([seg[2], seg[3]]);
    let length = u16::from_be_bytes([seg[4], seg[5]]) as usize;
    if length < 8 || length > seg.len() {
        return None;
    }
    Some((
        UdpHeader {
            src_port,
            dst_port,
            length: length as u16,
        },
        &seg[8..length],
    ))
}

pub fn build_udp_segment(
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let len = (8 + payload.len()) as u16;
    let mut seg = vec![0u8; len as usize];
    seg[0..2].copy_from_slice(&src_port.to_be_bytes());
    seg[2..4].copy_from_slice(&dst_port.to_be_bytes());
    seg[4..6].copy_from_slice(&len.to_be_bytes());
    seg[6..8].copy_from_slice(&0u16.to_be_bytes());
    seg[8..].copy_from_slice(payload);
    let mut csum = transport_checksum(src_ip, dst_ip, IP_PROTO_UDP, &seg);
    if csum == 0 {
        csum = 0xFFFF;
    }
    seg[6..8].copy_from_slice(&csum.to_be_bytes());
    seg
}
