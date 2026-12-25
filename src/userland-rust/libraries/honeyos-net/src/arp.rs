use crate::ethernet::ETHERTYPE_IPV4;

pub const ARP_OP_REQUEST: u16 = 1;
pub const ARP_OP_REPLY: u16 = 2;

pub fn build_arp_packet(
    oper: u16,
    sha: [u8; 6],
    spa: [u8; 4],
    tha: [u8; 6],
    tpa: [u8; 4],
) -> [u8; 28] {
    let mut pkt = [0u8; 28];
    pkt[0..2].copy_from_slice(&1u16.to_be_bytes());
    pkt[2..4].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
    pkt[4] = 6;
    pkt[5] = 4;
    pkt[6..8].copy_from_slice(&oper.to_be_bytes());
    pkt[8..14].copy_from_slice(&sha);
    pkt[14..18].copy_from_slice(&spa);
    pkt[18..24].copy_from_slice(&tha);
    pkt[24..28].copy_from_slice(&tpa);
    pkt
}
