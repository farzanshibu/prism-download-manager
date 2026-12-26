//! Pinning a socket to one network interface.
//!
//! Binding the source address is not enough on Windows and Linux: the route to the server is
//! chosen from the destination, and a packet may leave through another adapter with that source
//! address. Each system has its own "send this socket out of this interface" option:
//! `IP_UNICAST_IF` on Windows, `SO_BINDTODEVICE` on Linux, `IP_BOUND_IF` on macOS.

use std::io;

use socket2::{Domain, SockRef, Socket, Type};

use super::NetworkInterface;

/// Pins `socket` (of the family `ipv4` says) to `iface`. An error means the socket would leave
/// through the system's route, so it must not be used for this network.
pub(crate) fn pin(socket: &SockRef<'_>, iface: &NetworkInterface, ipv4: bool) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let _ = ipv4;
        // Without privileges since Linux 5.7; older kernels answer EPERM.
        socket.bind_device(Some(iface.name.as_bytes()))
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        // Index 0 means "no particular interface": the option would be accepted and do nothing.
        let index = if ipv4 { iface.index } else { iface.index_v6 };
        let index = std::num::NonZeroU32::new(index).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("{} has no interface index", iface.name),
            )
        })?;
        pin_to_index(socket, index, ipv4)
    }
}

#[cfg(target_vendor = "apple")]
fn pin_to_index(socket: &SockRef<'_>, index: std::num::NonZeroU32, ipv4: bool) -> io::Result<()> {
    if ipv4 {
        socket.bind_device_by_index_v4(Some(index))
    } else {
        socket.bind_device_by_index_v6(Some(index))
    }
}

#[cfg(windows)]
fn pin_to_index(socket: &SockRef<'_>, index: std::num::NonZeroU32, ipv4: bool) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;

    use windows_sys::Win32::Networking::WinSock::{
        IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKET, setsockopt,
    };

    // IPv4 takes the index in network byte order, IPv6 in host byte order.
    let (level, name, value) = if ipv4 {
        (IPPROTO_IP, IP_UNICAST_IF, index.get().to_be())
    } else {
        (IPPROTO_IPV6, IPV6_UNICAST_IF, index.get())
    };
    // SAFETY: the socket is open for as long as `socket` borrows it, and the option value is a
    // live u32 whose size is passed along.
    let rc = unsafe {
        setsockopt(
            socket.as_raw_socket() as SOCKET,
            level,
            name,
            (&raw const value).cast::<u8>(),
            size_of::<u32>() as i32,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(
    windows,
    target_vendor = "apple",
    target_os = "linux",
    target_os = "android"
)))]
fn pin_to_index(_: &SockRef<'_>, _: std::num::NonZeroU32, _: bool) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Whether this process may pin sockets to `iface`, tried on a socket that is never connected.
pub(crate) fn can_pin(iface: &NetworkInterface) -> io::Result<()> {
    let mut last = io::Error::from(io::ErrorKind::AddrNotAvailable);
    for (ipv4, domain) in [(true, Domain::IPV4), (false, Domain::IPV6)] {
        if iface.address_for(ipv4).is_none() {
            continue;
        }
        let tried = Socket::new(domain, Type::STREAM, None)
            .and_then(|s| pin(&SockRef::from(&s), iface, ipv4));
        match tried {
            Ok(()) => return Ok(()),
            Err(e) => last = e,
        }
    }
    Err(last)
}
