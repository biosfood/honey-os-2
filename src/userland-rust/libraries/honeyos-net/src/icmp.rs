use crate::internet_checksum;

pub const ICMP_ECHO_REPLY: u8 = 0;
pub const ICMP_ECHO_REQUEST: u8 = 8;

pub fn build_icmp_echo(
    icmp_type: u8,
    icmp_code: u8,
    icmp_id: u16,
    icmp_seq: u16,
    payload: &[u8],
) -> Vec<u8> {
    let mut icmp = vec![0u8; 8 + payload.len()];
    icmp[0] = icmp_type;
    icmp[1] = icmp_code;
    icmp[4..6].copy_from_slice(&icmp_id.to_be_bytes());
    icmp[6..8].copy_from_slice(&icmp_seq.to_be_bytes());
    icmp[8..].copy_from_slice(payload);
    let csum = internet_checksum(&icmp);
    icmp[2..4].copy_from_slice(&csum.to_be_bytes());
    icmp
}
