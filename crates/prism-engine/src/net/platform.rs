//! Finding the computer's network interfaces.

#[cfg(windows)]
mod imp {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::{io, ptr};

    use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_UNICAST_ADDRESS_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
    };

    use crate::net::{
        NetworkAddress, NetworkInterface, NetworkKind, classify_name, usable_address,
    };

    // Interface types, from `ipifcons.h`.
    const IF_TYPE_PPP: u32 = 23;
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const IF_TYPE_IEEE80211: u32 = 71;
    const IF_TYPE_TUNNEL: u32 = 131;
    const IF_TYPE_WWANPP: u32 = 243;
    const IF_TYPE_WWANPP2: u32 = 244;

    /// A NUL-terminated UTF-16 string.
    ///
    /// # Safety
    /// `ptr` is null or points to such a string.
    unsafe fn wide(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        // SAFETY: every unit up to the terminating NUL is readable.
        while unsafe { *ptr.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: as above, `len` units were just read.
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) })
    }

    /// A NUL-terminated ASCII string.
    ///
    /// # Safety
    /// `ptr` is null or points to such a string.
    unsafe fn ascii(ptr: *const u8) -> String {
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: the caller promises the terminating NUL.
        unsafe { std::ffi::CStr::from_ptr(ptr.cast()) }
            .to_string_lossy()
            .into_owned()
    }

    /// The usable addresses in an adapter's list.
    ///
    /// # Safety
    /// `first` is null or the head of a list `GetAdaptersAddresses` filled in.
    unsafe fn addresses(first: *const IP_ADAPTER_UNICAST_ADDRESS_LH) -> Vec<NetworkAddress> {
        let mut out = Vec::new();
        let mut cur = first;
        while !cur.is_null() {
            // SAFETY: `cur` is an entry of the list.
            let u = unsafe { &*cur };
            cur = u.Next;
            let sa = u.Address.lpSockaddr;
            if sa.is_null() {
                continue;
            }
            // SAFETY: `sa` points to a socket address of the family it names, which decides
            // what it is read as; both address unions are plain bytes.
            let address = unsafe {
                match (*sa).sa_family {
                    AF_INET => {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        // `S_addr` holds the address in network byte order.
                        IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr)))
                    }
                    AF_INET6 => {
                        let sin6 = &*(sa as *const SOCKADDR_IN6);
                        IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.u.Byte))
                    }
                    _ => continue,
                }
            };
            if usable_address(address) {
                out.push(NetworkAddress {
                    address,
                    prefix: Some(u.OnLinkPrefixLength),
                });
            }
        }
        out
    }

    pub(crate) fn list() -> io::Result<Vec<NetworkInterface>> {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 16 * 1024;
        // `u64`s keep the buffer 8-byte aligned, as the adapter structures require.
        let mut buf: Vec<u64> = Vec::new();
        // The list can grow between two calls; it doesn't do so forever.
        for attempt in 0.. {
            buf.resize((size as usize).div_ceil(8), 0);
            // SAFETY: `buf` is writable for `size` bytes and aligned for the structures.
            let rc = unsafe {
                GetAdaptersAddresses(
                    u32::from(AF_UNSPEC),
                    flags,
                    ptr::null(),
                    buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                    &mut size,
                )
            };
            match rc {
                0 => break,
                ERROR_BUFFER_OVERFLOW if attempt < 5 => {}
                // No adapter has an address.
                windows_sys::Win32::Foundation::ERROR_NO_DATA => return Ok(Vec::new()),
                rc => return Err(io::Error::from_raw_os_error(rc as i32)),
            }
        }

        let mut out = Vec::new();
        let mut cur = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while !cur.is_null() {
            // SAFETY: `cur` is an entry of the list just filled in, which `buf` keeps alive.
            let a = unsafe { &*cur };
            cur = a.Next;
            if a.OperStatus != IfOperStatusUp || a.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }
            // SAFETY: the pointers in the entry are null or point into `buf` too.
            let (addresses, name, id, description) = unsafe {
                (
                    addresses(a.FirstUnicastAddress),
                    wide(a.FriendlyName),
                    ascii(a.AdapterName),
                    wide(a.Description),
                )
            };
            if addresses.is_empty() || name.is_empty() || id.is_empty() {
                continue;
            }
            let kind = match a.IfType {
                IF_TYPE_IEEE80211 => NetworkKind::Wifi,
                IF_TYPE_WWANPP | IF_TYPE_WWANPP2 => NetworkKind::Mobile,
                IF_TYPE_TUNNEL | IF_TYPE_PPP => NetworkKind::Vpn,
                _ => match classify_name(&description) {
                    NetworkKind::Other => classify_name(&name),
                    kind => kind,
                },
            };
            out.push(NetworkInterface {
                id,
                name: name.clone(),
                display_name: name,
                kind,
                // SAFETY: both variants of the union are plain integers.
                index: unsafe { a.Anonymous1.Anonymous.IfIndex },
                index_v6: a.Ipv6IfIndex,
                addresses,
            });
        }
        Ok(out)
    }
}

#[cfg(unix)]
mod imp {
    use std::ffi::CStr;
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use crate::net::{NetworkAddress, NetworkInterface, usable_address};

    /// Reads a socket address (or a netmask in the same form).
    ///
    /// # Safety
    /// `sa` is null or points to a socket address of the family it names.
    unsafe fn ip(sa: *const libc::sockaddr, family: i32) -> Option<IpAddr> {
        if sa.is_null() {
            return None;
        }
        // SAFETY: the caller promises that the address is of `family`.
        unsafe {
            match family {
                libc::AF_INET => {
                    let sin = &*sa.cast::<libc::sockaddr_in>();
                    // `s_addr` is stored in network byte order.
                    Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)).into())
                }
                libc::AF_INET6 => {
                    let sin6 = &*sa.cast::<libc::sockaddr_in6>();
                    Some(Ipv6Addr::from(sin6.sin6_addr.s6_addr).into())
                }
                _ => None,
            }
        }
    }

    pub(crate) fn list() -> io::Result<Vec<NetworkInterface>> {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: on success `head` is a list that stays valid until `freeifaddrs`.
        if unsafe { libc::getifaddrs(&mut head) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut out: Vec<NetworkInterface> = Vec::new();
        let mut cur = head;
        while !cur.is_null() {
            // SAFETY: `cur` is an entry of the list.
            let ifa = unsafe { &*cur };
            cur = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
                continue;
            }
            let flag = |f: libc::c_int| ifa.ifa_flags & (f as libc::c_uint) != 0;
            if !flag(libc::IFF_UP) || !flag(libc::IFF_RUNNING) || flag(libc::IFF_LOOPBACK) {
                continue;
            }
            // SAFETY: the address and the netmask are of the family the address names.
            let (address, mask) = unsafe {
                let family = i32::from((*ifa.ifa_addr).sa_family);
                (ip(ifa.ifa_addr, family), ip(ifa.ifa_netmask, family))
            };
            let Some(address) = address.filter(|a| usable_address(*a)) else {
                continue;
            };
            let prefix = mask.map(|m| match m {
                IpAddr::V4(m) => m.to_bits().count_ones() as u8,
                IpAddr::V6(m) => m.to_bits().count_ones() as u8,
            });
            let address = NetworkAddress { address, prefix };
            // SAFETY: `ifa_name` is a NUL-terminated string.
            let name = unsafe { CStr::from_ptr(ifa.ifa_name) };
            let device = name.to_string_lossy();
            if let Some(iface) = out.iter_mut().find(|i| i.name == device) {
                iface.addresses.push(address);
                continue;
            }
            // SAFETY: as above.
            let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
            out.push(NetworkInterface {
                id: device.to_string(),
                name: device.to_string(),
                display_name: device.to_string(),
                kind: Default::default(),
                index,
                index_v6: index,
                addresses: vec![address],
            });
        }
        // SAFETY: the list came from `getifaddrs` and nothing refers to it any more.
        unsafe { libc::freeifaddrs(head) };
        super::describe::describe(&mut out);
        Ok(out)
    }
}

/// macOS: "Wi-Fi" and "iPhone USB" for `en0` and `en8`, from the system's network settings.
#[cfg(target_os = "macos")]
mod describe {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use system_configuration::network_configuration::{SCNetworkInterfaceType, get_interfaces};

    use crate::net::{NetworkInterface, NetworkKind, classify_name};

    type Names = HashMap<String, (String, bool)>;

    /// The names by device, asked for again only when the devices change: running downloads look
    /// at the interfaces every few seconds.
    static NAMES: Mutex<Option<(Vec<String>, Names)>> = Mutex::new(None);

    /// Every device's name in the settings, and whether it is a Wi-Fi one.
    fn names() -> Names {
        get_interfaces()
            .iter()
            .filter_map(|i| {
                let wifi = matches!(i.interface_type(), Some(SCNetworkInterfaceType::IEEE80211));
                Some((
                    i.bsd_name()?.to_string(),
                    (i.display_name()?.to_string(), wifi),
                ))
            })
            .collect()
    }

    pub(super) fn describe(list: &mut [NetworkInterface]) {
        let devices: Vec<String> = list.iter().map(|i| i.name.clone()).collect();
        let mut cached = NAMES.lock().expect("interface names lock");
        if cached.as_ref().is_none_or(|(d, _)| *d != devices) {
            *cached = Some((devices, names()));
        }
        let Some((_, names)) = cached.as_ref() else {
            return;
        };
        for i in list {
            i.kind = classify_name(&i.name);
            if let Some((name, wifi)) = names.get(&i.name) {
                i.display_name.clone_from(name);
                // The settings' name is in the user's language; the type isn't.
                i.kind = match classify_name(name) {
                    _ if *wifi => NetworkKind::Wifi,
                    NetworkKind::Other => i.kind,
                    kind => kind,
                };
            }
        }
    }
}

/// Linux: what sysfs knows about a device.
#[cfg(all(unix, not(target_os = "macos")))]
mod describe {
    use std::fs;
    use std::path::Path;

    use crate::net::{NetworkInterface, NetworkKind, classify_name};

    /// Adapters that programs make for containers and virtual machines. They have no internet
    /// of their own.
    fn internal(device: &str) -> bool {
        [
            "docker", "br-", "veth", "virbr", "vboxnet", "vmnet", "cni", "flannel", "cali",
            "podman",
        ]
        .iter()
        .any(|p| device.starts_with(p))
    }

    fn kind(sys: &Path, device: &str) -> NetworkKind {
        let uevent = fs::read_to_string(sys.join("uevent")).unwrap_or_default();
        if sys.join("wireless").exists()
            || sys.join("phy80211").exists()
            || uevent.contains("DEVTYPE=wlan")
        {
            return NetworkKind::Wifi;
        }
        // The drivers a phone shared over USB comes with; USB network cards have others.
        let driver = fs::read_link(sys.join("device/driver")).unwrap_or_default();
        let phone = driver
            .file_name()
            .and_then(|d| d.to_str())
            .is_some_and(|d| matches!(d, "rndis_host" | "ipheth" | "cdc_ether"));
        if phone || uevent.contains("DEVTYPE=wwan") {
            return NetworkKind::Mobile;
        }
        classify_name(device)
    }

    /// A phone gets a random MAC address each time it is plugged in, and with it a new `enx…`
    /// name. The serial number of its USB device stays: the network function is
    /// `…/usb1/1-2/1-2:1.0`, and its parent is the phone.
    fn usb_serial(sys: &Path) -> Option<String> {
        let usb = fs::canonicalize(sys.join("device/..")).ok()?;
        if !usb.to_string_lossy().contains("/usb") {
            return None;
        }
        let serial = fs::read_to_string(usb.join("serial")).ok()?;
        Some(serial.trim().to_string()).filter(|s| !s.is_empty())
    }

    /// The name of a USB device ("Pixel 9"), which says more than `enx3a5b0c1d2e4f`.
    fn usb_product(sys: &Path) -> Option<String> {
        let product = fs::read_to_string(sys.join("device/../product")).ok()?;
        Some(product.trim().to_string()).filter(|s| !s.is_empty())
    }

    pub(super) fn describe(list: &mut Vec<NetworkInterface>) {
        list.retain(|i| !internal(&i.name));
        let serials: Vec<Option<String>> = list
            .iter()
            .map(|i| usb_serial(&Path::new("/sys/class/net").join(&i.name)))
            .collect();
        for (i, serial) in list.iter_mut().zip(&serials) {
            let sys = Path::new("/sys/class/net").join(&i.name);
            i.kind = kind(&sys, &i.name);
            // Cheap devices share one serial number; then it names neither of them.
            if let Some(serial) = serial
                && serials.iter().flatten().filter(|s| *s == serial).count() == 1
            {
                i.id = format!("usb:{serial}");
            }
            if let Some(product) = usb_product(&sys) {
                i.display_name = format!("{product} ({})", i.name);
            }
        }
    }
}

pub(crate) use imp::list;
