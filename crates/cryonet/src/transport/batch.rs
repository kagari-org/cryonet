use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
};

use tokio::{io::Interest, net::UdpSocket};

pub(crate) struct RecvSlot {
    pub(crate) buf: Vec<u8>,
    pub(crate) len: usize,
    pub(crate) addr: SocketAddr,
}

impl RecvSlot {
    pub(crate) fn new(size: usize) -> Self {
        Self {
            buf: vec![0u8; size],
            len: 0,
            addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) async fn send_mmsg(
    socket: &UdpSocket,
    messages: &[(SocketAddr, &[u8])],
) -> io::Result<usize> {
    if messages.is_empty() {
        return Ok(0);
    }
    if messages
        .iter()
        .any(|(addr, _)| !matches!(addr, SocketAddr::V4(_)))
    {
        return send_fallback(socket, messages).await;
    }

    loop {
        socket.writable().await?;
        let mut addrs = Vec::with_capacity(messages.len());
        for (addr, _) in messages {
            let SocketAddr::V4(addr) = addr else {
                unreachable!()
            };
            addrs.push(sockaddr(*addr));
        }
        let mut iovecs = messages
            .iter()
            .map(|(_, data)| libc::iovec {
                iov_base: data.as_ptr() as *mut _,
                iov_len: data.len(),
            })
            .collect::<Vec<_>>();
        let mut msgs = addrs
            .iter_mut()
            .zip(iovecs.iter_mut())
            .map(|(addr, iov)| {
                let mut msg: libc::mmsghdr = unsafe { std::mem::zeroed() };
                msg.msg_hdr.msg_name = addr as *mut _ as *mut _;
                msg.msg_hdr.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as _;
                msg.msg_hdr.msg_iov = iov as *mut _;
                msg.msg_hdr.msg_iovlen = 1;
                msg
            })
            .collect::<Vec<_>>();
        let result = socket.try_io(Interest::WRITABLE, || {
            let n = unsafe {
                libc::sendmmsg(
                    socket.as_raw_fd(),
                    msgs.as_mut_ptr(),
                    msgs.len() as libc::c_uint,
                    0,
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        });
        match result {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn send_mmsg(
    socket: &UdpSocket,
    messages: &[(SocketAddr, &[u8])],
) -> io::Result<usize> {
    send_fallback(socket, messages).await
}

async fn send_fallback(socket: &UdpSocket, messages: &[(SocketAddr, &[u8])]) -> io::Result<usize> {
    let mut sent = 0;
    for (addr, data) in messages {
        socket.send_to(data, *addr).await?;
        sent += 1;
    }
    Ok(sent)
}

#[cfg(target_os = "linux")]
pub(crate) async fn recv_mmsg(socket: &UdpSocket, slots: &mut [RecvSlot]) -> io::Result<usize> {
    if slots.is_empty() {
        return Ok(0);
    }
    loop {
        socket.readable().await?;
        let mut addrs = vec![unsafe { std::mem::zeroed::<libc::sockaddr_storage>() }; slots.len()];
        let mut iovecs = slots
            .iter_mut()
            .map(|slot| libc::iovec {
                iov_base: slot.buf.as_mut_ptr() as *mut _,
                iov_len: slot.buf.len(),
            })
            .collect::<Vec<_>>();
        let mut msgs = addrs
            .iter_mut()
            .zip(iovecs.iter_mut())
            .map(|(addr, iov)| {
                let mut msg: libc::mmsghdr = unsafe { std::mem::zeroed() };
                msg.msg_hdr.msg_name = addr as *mut _ as *mut _;
                msg.msg_hdr.msg_namelen = std::mem::size_of::<libc::sockaddr_storage>() as _;
                msg.msg_hdr.msg_iov = iov as *mut _;
                msg.msg_hdr.msg_iovlen = 1;
                msg
            })
            .collect::<Vec<_>>();
        let result = socket.try_io(Interest::READABLE, || {
            let n = unsafe {
                libc::recvmmsg(
                    socket.as_raw_fd(),
                    msgs.as_mut_ptr(),
                    msgs.len() as libc::c_uint,
                    libc::MSG_DONTWAIT as _,
                    std::ptr::null_mut(),
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        });
        match result {
            Ok(0) => continue,
            Ok(n) => {
                for i in 0..n {
                    let msg = &msgs[i];
                    slots[i].len = msg.msg_len as usize;
                    slots[i].addr = sockaddr_to_std(&addrs[i]);
                }
                return Ok(n);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) async fn recv_mmsg(socket: &UdpSocket, slots: &mut [RecvSlot]) -> io::Result<usize> {
    let Some(slot) = slots.first_mut() else {
        return Ok(0);
    };
    let (len, addr) = socket.recv_from(&mut slot.buf).await?;
    slot.len = len;
    slot.addr = addr;
    Ok(1)
}

#[cfg(target_os = "linux")]
fn sockaddr(addr: SocketAddrV4) -> libc::sockaddr_in {
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sa.sin_family = libc::AF_INET as _;
    sa.sin_port = addr.port().to_be();
    sa.sin_addr.s_addr = u32::from_ne_bytes(addr.ip().octets());
    sa
}

#[cfg(target_os = "linux")]
fn sockaddr_to_std(storage: &libc::sockaddr_storage) -> SocketAddr {
    unsafe {
        match storage.ss_family as i32 {
            libc::AF_INET => {
                let sa = &*(storage as *const libc::sockaddr_storage as *const libc::sockaddr_in);
                let ip = Ipv4Addr::from(sa.sin_addr.s_addr.to_ne_bytes());
                SocketAddr::V4(SocketAddrV4::new(ip, u16::from_be(sa.sin_port)))
            }
            libc::AF_INET6 => {
                let sa = &*(storage as *const libc::sockaddr_storage as *const libc::sockaddr_in6);
                let ip = Ipv6Addr::from(sa.sin6_addr.s6_addr);
                SocketAddr::V6(SocketAddrV6::new(
                    ip,
                    u16::from_be(sa.sin6_port),
                    sa.sin6_flowinfo,
                    sa.sin6_scope_id,
                ))
            }
            _ => SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
        }
    }
}

#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
