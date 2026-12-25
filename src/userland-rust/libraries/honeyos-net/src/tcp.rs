use crate::ipv4::IP_PROTO_TCP;
use crate::transport_checksum;

pub const TCP_FIN: u8 = 0x01;
pub const TCP_SYN: u8 = 0x02;
pub const TCP_RST: u8 = 0x04;
pub const TCP_PSH: u8 = 0x08;
pub const TCP_ACK: u8 = 0x10;

#[derive(Debug, Clone, Copy)]
pub struct TcpHeader {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub data_offset: usize,
    pub flags: u8,
    pub window: u16,
}

pub fn parse_tcp_segment(
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    seg: &[u8],
) -> Option<(TcpHeader, &[u8])> {
    if seg.len() < 20 {
        return None;
    }
    let data_offset = ((seg[12] >> 4) as usize) * 4;
    if data_offset < 20 || data_offset > seg.len() {
        return None;
    }
    if transport_checksum(src_ip, dst_ip, IP_PROTO_TCP, seg) != 0 {
        return None;
    }
    Some((
        TcpHeader {
            src_port: u16::from_be_bytes([seg[0], seg[1]]),
            dst_port: u16::from_be_bytes([seg[2], seg[3]]),
            seq: u32::from_be_bytes([seg[4], seg[5], seg[6], seg[7]]),
            ack: u32::from_be_bytes([seg[8], seg[9], seg[10], seg[11]]),
            data_offset,
            flags: seg[13],
            window: u16::from_be_bytes([seg[14], seg[15]]),
        },
        &seg[data_offset..],
    ))
}

pub fn build_tcp_segment(
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
    payload: &[u8],
) -> Vec<u8> {
    let hdr_len = if mss.is_some() { 24 } else { 20 };
    let mut seg = vec![0u8; hdr_len + payload.len()];
    seg[0..2].copy_from_slice(&src_port.to_be_bytes());
    seg[2..4].copy_from_slice(&dst_port.to_be_bytes());
    seg[4..8].copy_from_slice(&seq.to_be_bytes());
    seg[8..12].copy_from_slice(&ack.to_be_bytes());
    seg[12] = ((hdr_len / 4) as u8) << 4;
    seg[13] = flags;
    seg[14..16].copy_from_slice(&window.to_be_bytes());
    seg[16..18].copy_from_slice(&0u16.to_be_bytes());
    seg[18..20].copy_from_slice(&0u16.to_be_bytes());
    if let Some(m) = mss {
        seg[20] = 2; // MSS option kind
        seg[21] = 4; // length
        seg[22..24].copy_from_slice(&m.to_be_bytes());
    }
    seg[hdr_len..].copy_from_slice(payload);
    let csum = transport_checksum(src_ip, dst_ip, IP_PROTO_TCP, &seg);
    seg[16..18].copy_from_slice(&csum.to_be_bytes());
    seg
}
