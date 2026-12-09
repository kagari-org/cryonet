use anyhow::Result;
use tun_rs::AsyncDevice;

const IPV4_PROTO: u16 = 0x0800;
const IPV6_PROTO: u16 = 0x86dd;
const IPV4_HDR_LEN: usize = 20;
const IPV6_HDR_LEN: usize = 40;
const ICMP_HDR_LEN: usize = 8;
const IPV6_MIN_MTU: usize = 1280;

pub(crate) async fn send_too_big(
    device: &AsyncDevice,
    packet: &[u8],
    l3_mtu: u16,
    pi: bool,
) -> Result<bool> {
    if l3_mtu == 0 {
        return Ok(false);
    }
    let (proto, l3) = if pi {
        if packet.len() < 4 {
            return Ok(false);
        }
        (u16::from_be_bytes([packet[2], packet[3]]), &packet[4..])
    } else {
        let proto = match packet.first().map(|byte| byte >> 4) {
            Some(4) => IPV4_PROTO,
            Some(6) => IPV6_PROTO,
            _ => return Ok(false),
        };
        (proto, packet)
    };

    let Some(icmp) = (match proto {
        IPV4_PROTO => build_ipv4(l3, l3_mtu),
        IPV6_PROTO => build_ipv6(l3, l3_mtu),
        _ => None,
    }) else {
        return Ok(false);
    };

    let mut out = Vec::with_capacity(icmp.len() + if pi { 4 } else { 0 });
    if pi {
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&proto.to_be_bytes());
    }
    out.extend_from_slice(&icmp);
    device.send(&out).await?;
    Ok(true)
}

fn build_ipv4(packet: &[u8], mtu: u16) -> Option<Vec<u8>> {
    if packet.len() < IPV4_HDR_LEN || packet[0] >> 4 != 4 {
        return None;
    }
    let ihl = usize::from(packet[0] & 0x0f) * 4;
    if ihl < IPV4_HDR_LEN || packet.len() < ihl {
        return None;
    }
    let total_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    let orig_len = total_len.min(packet.len());
    let quote_len = (ihl + 8).min(orig_len);
    let new_len = IPV4_HDR_LEN + ICMP_HDR_LEN + quote_len;

    let mut out = vec![0u8; new_len];
    out[0] = 0x45;
    out[2..4].copy_from_slice(&(new_len as u16).to_be_bytes());
    out[8] = 64;
    out[9] = 1;
    out[12..16].copy_from_slice(&packet[16..20]);
    out[16..20].copy_from_slice(&packet[12..16]);
    let ipv4_checksum = checksum(&out[..IPV4_HDR_LEN]);
    out[10..12].copy_from_slice(&ipv4_checksum.to_be_bytes());

    let icmp = IPV4_HDR_LEN;
    out[icmp] = 3;
    out[icmp + 1] = 4;
    out[icmp + 6..icmp + 8].copy_from_slice(&mtu.to_be_bytes());
    out[icmp + ICMP_HDR_LEN..].copy_from_slice(&packet[..quote_len]);
    let icmp_checksum = checksum(&out[icmp..]);
    out[icmp + 2..icmp + 4].copy_from_slice(&icmp_checksum.to_be_bytes());
    Some(out)
}

fn build_ipv6(packet: &[u8], mtu: u16) -> Option<Vec<u8>> {
    if packet.len() < IPV6_HDR_LEN || packet[0] >> 4 != 6 {
        return None;
    }
    let quote_len = packet.len().min(IPV6_MIN_MTU - IPV6_HDR_LEN - ICMP_HDR_LEN);
    let new_len = IPV6_HDR_LEN + ICMP_HDR_LEN + quote_len;
    let payload_len = ICMP_HDR_LEN + quote_len;

    let mut out = vec![0u8; new_len];
    out[0] = 0x60;
    out[4..6].copy_from_slice(&(payload_len as u16).to_be_bytes());
    out[6] = 58;
    out[7] = 64;
    out[8..24].copy_from_slice(&packet[24..40]);
    out[24..40].copy_from_slice(&packet[8..24]);

    let icmp = IPV6_HDR_LEN;
    out[icmp] = 2;
    out[icmp + 1] = 0;
    out[icmp + 4..icmp + 8].copy_from_slice(&u32::from(mtu).to_be_bytes());
    out[icmp + ICMP_HDR_LEN..].copy_from_slice(&packet[..quote_len]);

    let mut pseudo = Vec::with_capacity(40 + payload_len);
    pseudo.extend_from_slice(&out[8..24]);
    pseudo.extend_from_slice(&out[24..40]);
    pseudo.extend_from_slice(&(payload_len as u32).to_be_bytes());
    pseudo.extend_from_slice(&[0, 0, 0, 58]);
    pseudo.extend_from_slice(&out[icmp..]);
    out[icmp + 2..icmp + 4].copy_from_slice(&checksum(&pseudo).to_be_bytes());
    Some(out)
}

fn checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let (chunks, remainder) = data.as_chunks::<2>();
    for chunk in chunks {
        sum += u32::from(u16::from_be_bytes(*chunk));
    }
    if let [last] = remainder {
        sum += u32::from(*last) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ipv4_packet(df: bool) -> Vec<u8> {
        let mut packet = vec![0u8; 40];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&40u16.to_be_bytes());
        packet[8] = 64;
        packet[9] = 17;
        packet[12..16].copy_from_slice(&[192, 0, 2, 1]);
        packet[16..20].copy_from_slice(&[198, 51, 100, 2]);
        if df {
            packet[6] = 0x40;
        }
        packet
    }

    fn ipv6_packet() -> Vec<u8> {
        let mut packet = vec![0u8; 80];
        packet[0] = 0x60;
        packet[4..6].copy_from_slice(&40u16.to_be_bytes());
        packet[6] = 59;
        packet[7] = 64;
        packet[8..24].copy_from_slice(&[0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        packet[24..40].copy_from_slice(&[0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        packet
    }

    #[test]
    fn ipv4_too_big_has_mtu_and_swapped_addresses() {
        let packet = ipv4_packet(true);
        let out = build_ipv4(&packet, 1352).unwrap();
        assert_eq!(out[0], 0x45);
        assert_eq!(out[20], 3);
        assert_eq!(out[21], 4);
        assert_eq!(u16::from_be_bytes([out[26], out[27]]), 1352);
        assert_eq!(&out[12..16], &packet[16..20]);
        assert_eq!(&out[16..20], &packet[12..16]);
        assert_eq!(checksum(&out[..20]), 0);
        assert_eq!(checksum(&out[20..]), 0);
    }

    #[test]
    fn ipv6_too_big_has_mtu_and_swapped_addresses() {
        let packet = ipv6_packet();
        let out = build_ipv6(&packet, 1232).unwrap();
        assert_eq!(out[0], 0x60);
        assert_eq!(out[40], 2);
        assert_eq!(
            u32::from_be_bytes([out[44], out[45], out[46], out[47]]),
            1232
        );
        assert_eq!(&out[8..24], &packet[24..40]);
        assert_eq!(&out[24..40], &packet[8..24]);
    }

    #[test]
    fn short_packets_are_ignored() {
        assert!(build_ipv4(&[0x45], 1280).is_none());
        assert!(build_ipv6(&[0x60], 1280).is_none());
    }
}
