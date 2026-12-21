//! A resumed service retains its guest-side IPv4 identity. Translate only
//! its own address on the LAN boundary, including DHCP renewal and ARP.
use super::{ipv4, lan_mac};
use std::net::Ipv4Addr;

pub(super) struct CloneAddress {
    guest: [u8; 4],
    external: [u8; 4],
    guest_mac: [u8; 6],
    external_mac: [u8; 6],
}

impl CloneAddress {
    pub(super) fn new(guest: Ipv4Addr, external: Ipv4Addr) -> Self {
        Self {
            guest: guest.octets(),
            external: external.octets(),
            guest_mac: lan_mac(guest),
            external_mac: lan_mac(external),
        }
    }

    pub(super) fn outbound(&self, frame: &mut [u8]) -> bool {
        self.translate(frame, true)
    }

    pub(super) fn inbound(&self, frame: &mut [u8]) -> bool {
        self.translate(frame, false)
    }

    fn translate(&self, frame: &mut [u8], outbound: bool) -> bool {
        if frame.len() < 14 {
            return false;
        }
        let (old, new, old_mac, new_mac) = if outbound {
            (self.guest, self.external, self.guest_mac, self.external_mac)
        } else {
            (self.external, self.guest, self.external_mac, self.guest_mac)
        };
        let mac_offset = if outbound { 6 } else { 0 };
        if frame[mac_offset..mac_offset + 6] == old_mac {
            frame[mac_offset..mac_offset + 6].copy_from_slice(&new_mac);
        } else if outbound || frame[..6] != [255; 6] {
            return false;
        }
        match ipv4::be16(frame, 12) {
            0x0806 => {
                if frame.len() < 42 || frame[14..20] != [0, 1, 8, 0, 6, 4] {
                    return false;
                }
                let (mac, ip) = if outbound { (22, 28) } else { (32, 38) };
                if outbound && frame[mac..mac + 6] != old_mac {
                    return false;
                }
                if frame[ip..ip + 4] != old && !(outbound && frame[ip..ip + 4] == [0; 4]) {
                    return false;
                }
                if frame[ip..ip + 4] == old {
                    frame[ip..ip + 4].copy_from_slice(&new);
                }
                if frame[mac..mac + 6] == old_mac {
                    frame[mac..mac + 6].copy_from_slice(&new_mac);
                }
                true
            }
            0x0800 => translate_ipv4(&mut frame[14..], outbound, old, new, old_mac, new_mac),
            _ => false,
        }
    }
}

fn translate_ipv4(
    packet: &mut [u8],
    outbound: bool,
    old: [u8; 4],
    new: [u8; 4],
    old_mac: [u8; 6],
    new_mac: [u8; 6],
) -> bool {
    if packet.len() < 20 || packet[0] >> 4 != 4 {
        return false;
    }
    let header = usize::from(packet[0] & 15) * 4;
    let total = usize::from(ipv4::be16(packet, 2));
    if header < 20 || total < header || total > packet.len() {
        return false;
    }
    let fragment = ipv4::be16(packet, 6);
    let protocol = packet[9];
    if !matches!(protocol, 1 | 6 | 17) {
        return false;
    }
    let offset = if outbound { 12 } else { 16 };
    let addressed = packet[offset..offset + 4] == old;
    let payload = &mut packet[header..total];
    let dhcp = protocol == 17
        && fragment & 0x3fff == 0
        && payload.len() >= 248
        && (if outbound {
            payload[..4] == [0, 68, 0, 67]
        } else {
            payload[..4] == [0, 67, 0, 68]
        });
    if !addressed && !dhcp {
        return false;
    }
    if dhcp {
        if !rewrite_dhcp(&mut payload[8..], old, new, old_mac, new_mac) {
            return false;
        }
        // IPv4 UDP permits an omitted checksum. DHCP payload fields have changed.
        payload[6..8].fill(0);
    } else if fragment & 0x1fff == 0 {
        let checksum = match protocol {
            6 => Some(16),
            17 => Some(6),
            1 => None,
            _ => return false,
        };
        if let Some(index) = checksum {
            if payload.len() < index + 2 {
                return false;
            }
            let prior = ipv4::be16(payload, index);
            if protocol != 17 || prior != 0 {
                let mut sum = u32::from(!prior);
                for position in [0, 2] {
                    sum += u32::from(!u16::from_be_bytes([old[position], old[position + 1]]));
                    sum += u32::from(u16::from_be_bytes([new[position], new[position + 1]]));
                }
                while sum > 65535 {
                    sum = (sum & 65535) + (sum >> 16);
                }
                let updated = !(sum as u16);
                payload[index..index + 2].copy_from_slice(
                    &(if protocol == 17 && updated == 0 {
                        65535
                    } else {
                        updated
                    })
                    .to_be_bytes(),
                );
            }
        }
    }
    if addressed {
        packet[offset..offset + 4].copy_from_slice(&new);
    }
    packet[10..12].fill(0);
    let checksum = ipv4::checksum(&packet[..header]);
    packet[10..12].copy_from_slice(&checksum.to_be_bytes());
    true
}

fn rewrite_dhcp(
    data: &mut [u8],
    old: [u8; 4],
    new: [u8; 4],
    old_mac: [u8; 6],
    new_mac: [u8; 6],
) -> bool {
    if data.len() < 240 || data[28..34] != old_mac || data[236..240] != [99, 130, 83, 99] {
        return false;
    }
    data[28..34].copy_from_slice(&new_mac);
    for offset in [12, 16] {
        if data[offset..offset + 4] == old {
            data[offset..offset + 4].copy_from_slice(&new);
        }
    }
    let mut index = 240;
    while let Some(&kind) = data.get(index) {
        index += 1;
        if kind == 255 {
            break;
        }
        if kind == 0 {
            continue;
        }
        let Some(&len) = data.get(index) else {
            return false;
        };
        index += 1;
        let Some(value) = data.get_mut(index..index + usize::from(len)) else {
            return false;
        };
        if kind == 50 && value == old {
            value.copy_from_slice(&new);
        }
        if kind == 61 && value.len() == 7 && value[0] == 1 && value[1..] == old_mac {
            value[1..].copy_from_slice(&new_mac);
        }
        index += usize::from(len);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddrV4;

    fn tcp_checksum(packet: &[u8]) -> u16 {
        let length = (packet.len() - 20) as u16;
        let mut pseudo = packet[12..20].to_vec();
        pseudo.extend([0, 6]);
        pseudo.extend(length.to_be_bytes());
        pseudo.extend(&packet[20..]);
        ipv4::checksum(&pseudo)
    }

    #[test]
    fn cloned_tcp_identity_and_checksum_are_translated_in_both_directions() {
        let guest = Ipv4Addr::new(10, 42, 0, 2);
        let external = Ipv4Addr::new(10, 42, 0, 3);
        let peer = Ipv4Addr::new(10, 42, 0, 1);
        let alias = CloneAddress::new(guest, external);
        let mut tx = ipv4::ip_frame(lan_mac(peer), lan_mac(guest), guest, peer, 6, &[0; 20]);
        let checksum = tcp_checksum(&tx[14..]);
        tx[50..52].copy_from_slice(&checksum.to_be_bytes());
        assert!(alias.outbound(&mut tx));
        assert_eq!(&tx[6..12], &lan_mac(external));
        assert_eq!(&tx[26..30], &external.octets());
        assert_eq!(ipv4::checksum(&tx[14..34]), 0);
        assert_eq!(tcp_checksum(&tx[14..]), 0);
        let mut rx = ipv4::ip_frame(
            lan_mac(external),
            lan_mac(peer),
            peer,
            external,
            6,
            &[0; 20],
        );
        let checksum = tcp_checksum(&rx[14..]);
        rx[50..52].copy_from_slice(&checksum.to_be_bytes());
        assert!(alias.inbound(&mut rx));
        assert_eq!(&rx[..6], &lan_mac(guest));
        assert_eq!(&rx[30..34], &guest.octets());
        assert_eq!(ipv4::checksum(&rx[14..34]), 0);
        assert_eq!(tcp_checksum(&rx[14..]), 0);
    }

    #[test]
    fn arp_for_original_address_is_not_delivered_to_clone() {
        let guest = Ipv4Addr::new(10, 42, 0, 2);
        let external = Ipv4Addr::new(10, 42, 0, 3);
        let peer = Ipv4Addr::new(10, 42, 0, 1);
        let alias = CloneAddress::new(guest, external);
        let mut query = ipv4::ether([255; 6], lan_mac(peer), 0x0806);
        query.extend([0, 1, 8, 0, 6, 4, 0, 1]);
        query.extend(lan_mac(peer));
        query.extend(peer.octets());
        query.extend([0; 6]);
        query.extend(guest.octets());
        assert!(!alias.inbound(&mut query));
        query[38..42].copy_from_slice(&external.octets());
        assert!(alias.inbound(&mut query));
        assert_eq!(&query[38..42], &guest.octets());
    }

    #[test]
    fn dhcp_renewal_preserves_guest_lease() {
        let guest = Ipv4Addr::new(10, 42, 0, 2);
        let external = Ipv4Addr::new(10, 42, 0, 3);
        let server = Ipv4Addr::new(10, 42, 0, 1);
        let alias = CloneAddress::new(guest, external);
        let mut request = vec![0; 240];
        request[12..16].copy_from_slice(&guest.octets());
        request[28..34].copy_from_slice(&lan_mac(guest));
        request[236..240].copy_from_slice(&[99, 130, 83, 99]);
        request.extend([50, 4]);
        request.extend(guest.octets());
        request.push(255);
        let mut frame = ipv4::udp_frame(
            lan_mac(server),
            lan_mac(guest),
            SocketAddrV4::new(guest, 68),
            SocketAddrV4::new(server, 67),
            &request,
        );
        assert!(alias.outbound(&mut frame));
        assert_eq!(&frame[42 + 12..42 + 16], &external.octets());
        assert_eq!(&frame[42 + 28..42 + 34], &lan_mac(external));
        assert_eq!(&frame[42 + 242..42 + 246], &external.octets());
        let mut reply = request;
        reply[12..16].fill(0);
        reply[16..20].copy_from_slice(&external.octets());
        reply[28..34].copy_from_slice(&lan_mac(external));
        let mut frame = ipv4::udp_frame(
            [255; 6],
            lan_mac(server),
            SocketAddrV4::new(server, 67),
            SocketAddrV4::new(Ipv4Addr::BROADCAST, 68),
            &reply,
        );
        assert!(alias.inbound(&mut frame));
        assert_eq!(&frame[42 + 16..42 + 20], &guest.octets());
        assert_eq!(&frame[42 + 28..42 + 34], &lan_mac(guest));
    }
}
