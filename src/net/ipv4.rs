use std::net::{Ipv4Addr, SocketAddrV4};

pub(super) fn ip(data: &[u8]) -> Ipv4Addr {
    Ipv4Addr::from(<[u8; 4]>::try_from(data).unwrap())
}

pub(super) fn be16(data: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes(data[offset..offset + 2].try_into().unwrap())
}

pub(super) fn ether(dest: [u8; 6], source: [u8; 6], kind: u16) -> Vec<u8> {
    [&dest[..], &source, &kind.to_be_bytes()].concat()
}

pub(super) fn checksum(data: &[u8]) -> u16 {
    let mut total: u32 = data
        .chunks(2)
        .map(|chunk| u32::from(chunk[0]) * 256 + u32::from(*chunk.get(1).unwrap_or(&0)))
        .sum();
    while total > 65535 {
        total = (total & 65535) + (total >> 16);
    }
    !(total as u16)
}

pub(super) fn ip_frame(
    dest_mac: [u8; 6],
    source_mac: [u8; 6],
    source: Ipv4Addr,
    dest: Ipv4Addr,
    protocol: u8,
    payload: &[u8],
) -> Vec<u8> {
    let mut frame = ether(dest_mac, source_mac, 0x0800);
    let mut header = [0; 20];
    header[0] = 0x45;
    header[2..4].copy_from_slice(&((20 + payload.len()) as u16).to_be_bytes());
    header[8] = 64;
    header[9] = protocol;
    header[12..16].copy_from_slice(&source.octets());
    header[16..20].copy_from_slice(&dest.octets());
    let sum = checksum(&header);
    header[10..12].copy_from_slice(&sum.to_be_bytes());
    frame.extend(header);
    frame.extend(payload);
    frame
}

pub(super) fn udp_frame(
    dest_mac: [u8; 6],
    source_mac: [u8; 6],
    source: SocketAddrV4,
    dest: SocketAddrV4,
    payload: &[u8],
) -> Vec<u8> {
    let mut data = Vec::with_capacity(8 + payload.len());
    data.extend(source.port().to_be_bytes());
    data.extend(dest.port().to_be_bytes());
    data.extend(((8 + payload.len()) as u16).to_be_bytes());
    data.extend([0, 0]);
    data.extend(payload);
    ip_frame(dest_mac, source_mac, *source.ip(), *dest.ip(), 17, &data)
}

pub(super) fn arp_target(frame: &[u8]) -> Option<Ipv4Addr> {
    (frame.len() >= 42 && frame[12..22] == [8, 6, 0, 1, 8, 0, 6, 4, 0, 1])
        .then(|| ip(&frame[38..42]))
}

pub(super) fn arp_reply(frame: &[u8], source: [u8; 6], address: Ipv4Addr) -> Vec<u8> {
    let mut reply = ether(frame[22..28].try_into().unwrap(), source, 0x0806);
    reply.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 2]);
    reply.extend_from_slice(&source);
    reply.extend_from_slice(&address.octets());
    reply.extend_from_slice(&frame[22..32]);
    reply
}
