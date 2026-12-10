use std::{
    collections::HashSet,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use anyhow::Result;

pub(crate) fn local_ips(include_loopback: bool) -> Result<Vec<IpAddr>> {
    let mut addrs = Vec::new();
    let mut seen = HashSet::new();
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_addr.is_null() {
                let sa = &*ifa.ifa_addr;
                let flags = ifa.ifa_flags;
                if flags & (libc::IFF_UP as u32) != 0 {
                    match sa.sa_family as i32 {
                        libc::AF_INET => {
                            let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                            let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                            let usable = include_loopback || !ip.is_loopback();
                            if usable
                                && !ip.is_unspecified()
                                && !ip.is_broadcast()
                                && !ip.is_multicast()
                                && !ip.is_link_local()
                                && seen.insert(IpAddr::V4(ip))
                            {
                                addrs.push(IpAddr::V4(ip));
                            }
                        }
                        libc::AF_INET6 => {
                            let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                            let usable = include_loopback || !ip.is_loopback();
                            if usable
                                && !ip.is_unspecified()
                                && !ip.is_multicast()
                                && !ip.is_unicast_link_local()
                                && ip.to_ipv4_mapped().is_none()
                                && seen.insert(IpAddr::V6(ip))
                            {
                                addrs.push(IpAddr::V6(ip));
                            }
                        }
                        _ => {}
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    Ok(addrs)
}
