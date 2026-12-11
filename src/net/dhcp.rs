use super::ipv4::ip;
use std::net::Ipv4Addr;

pub(super) struct Dhcp {
    pub(super) server: Ipv4Addr,
    pub(super) address: Ipv4Addr,
    pub(super) mask: Ipv4Addr,
    pub(super) router: Option<Ipv4Addr>,
    pub(super) dns: Option<Ipv4Addr>,
    pub(super) mtu: Option<u16>,
}

pub(super) struct Reply {
    pub(super) data: Vec<u8>,
    pub(super) unicast: Option<Ipv4Addr>,
}

impl Dhcp {
    pub(super) fn reply(&self, data: &[u8], mac: [u8; 6], routes: &[u8]) -> Option<Reply> {
        if data.len() < 240
            || data[0] != 1
            || data[1] != 1
            || data[2] != 6
            || data[28..34] != mac
            || data[236..240] != [99, 130, 83, 99]
        {
            return None;
        }
        let mut pos = 240;
        let mut kind = 0;
        let mut requested = None;
        let mut server = None;
        while let Some(&code) = data.get(pos) {
            pos += 1;
            if code == 255 {
                break;
            }
            if code == 0 {
                continue;
            }
            let len = usize::from(*data.get(pos)?);
            pos += 1;
            let content = data.get(pos..pos + len)?;
            pos += len;
            match (code, len) {
                (53, 1) => kind = content[0],
                (50, 4) => requested = Some(ip(content)),
                (54, 4) => server = Some(ip(content)),
                _ => {}
            }
        }
        if server.is_some_and(|id| id != self.server) {
            return None;
        }
        let client = ip(&data[12..16]);
        let client = (!client.is_unspecified()).then_some(client);
        let invalid = requested.or(client).is_some_and(|ip| ip != self.address);
        let kind_out = match kind {
            1 => 2,            // OFFER
            3 if invalid => 6, // NAK
            3 | 8 => 5,        // ACK
            _ => return None,
        };
        let mut response = vec![0; 240];
        response[0] = 2;
        response[1] = 1;
        response[2] = 6;
        response[4..8].copy_from_slice(&data[4..8]);
        response[10..12].copy_from_slice(&data[10..12]);
        if kind_out != 6 && kind != 8 {
            response[16..20].copy_from_slice(&self.address.octets());
        }
        response[20..24].copy_from_slice(&self.server.octets());
        response[28..34].copy_from_slice(&mac);
        response[236..240].copy_from_slice(&[99, 130, 83, 99]);
        response.extend([53, 1, kind_out, 54, 4]);
        response.extend(self.server.octets());

        if kind_out != 6 {
            response.extend([1, 4]);
            response.extend(self.mask.octets());
            if let Some(router) = self.router {
                response.extend([3, 4]);
                response.extend(router.octets());
            }
            if let Some(dns) = self.dns {
                response.extend([6, 4]);
                response.extend(dns.octets());
            }
            if let Some(mtu) = self.mtu {
                response.extend([26, 2]);
                response.extend(mtu.to_be_bytes());
            }
            if !routes.is_empty() {
                response.extend([121, u8::try_from(routes.len()).ok()?]);
                response.extend(routes);
            }
            if kind != 8 {
                response.extend([51, 4, 0, 0, 0x0e, 0x10]);
            }
        }
        response.push(255);
        let broadcast = data[10] & 0x80 != 0;
        Some(Reply {
            data: response,
            unicast: client.filter(|_| kind_out == 5 && !broadcast),
        })
    }
}
