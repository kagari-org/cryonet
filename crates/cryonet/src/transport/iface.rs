use std::{collections::HashSet, io, net::Ipv4Addr};

use anyhow::Result;

pub(crate) fn local_ipv4(include_loopback: bool) -> Result<Vec<Ipv4Addr>> {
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
                if sa.sa_family as i32 == libc::AF_INET {
                    let flags = ifa.ifa_flags;
                    if flags & (libc::IFF_UP as u32) != 0 {
                        let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                        let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                        let usable = include_loopback || !ip.is_loopback();
                        if usable
                            && !ip.is_unspecified()
                            && !ip.is_broadcast()
                            && !ip.is_multicast()
                            && !ip.is_link_local()
                            && seen.insert(ip)
                        {
                            addrs.push(ip);
                        }
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    Ok(addrs)
}
