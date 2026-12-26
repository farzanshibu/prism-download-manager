//! Several internet connections at once.
//!
//! A download normally leaves through whatever route the operating system picks. When the user
//! chooses networks, the engine sends its connections out through those instead, spread over
//! them ([`pool`]). reqwest can't create its sockets itself on every system, so each worker's
//! client talks to a SOCKS5 server of its own on the loopback address ([`bridge`]), which dials
//! the server with a socket pinned to the worker's network ([`bind`]).
//!
//! A network that can't be reached, or that a server doesn't serve (a link signed for another
//! address, a hotspot's login page), is left out for a while and its workers move to the others;
//! see [`pool`]. Work stealing keeps the faster networks busy.

mod bind;
mod bridge;
mod platform;
mod pool;

use std::net::{IpAddr, SocketAddr};

use serde::{Deserialize, Serialize};

pub(crate) use bridge::DialError;
pub(crate) use pool::{Assign, Bench, Lease, ListInterfaces, NetworkPool};

/// What kind of connection an interface is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkKind {
    /// Wi-Fi.
    Wifi,
    /// Wired Ethernet.
    Ethernet,
    /// A phone shared over USB, or a built-in modem.
    Mobile,
    /// A VPN tunnel.
    Vpn,
    /// A bridge or an adapter of a virtual machine.
    Virtual,
    /// Anything else the OS reports.
    #[default]
    Other,
}

/// One address of an interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkAddress {
    /// The address.
    pub address: IpAddr,
    /// Prefix length, when the OS reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<u8>,
}

/// An active network interface that downloads can be sent through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInterface {
    /// Stays the same when the interface is renamed or plugged in again, as far as the system
    /// allows: the adapter's GUID on Windows, the serial number of a USB device on Linux, else
    /// the device name.
    pub id: String,
    /// Name the OS uses for the interface, as the socket binding expects it.
    pub name: String,
    /// Human-readable name ("Wi-Fi", "Ethernet 2", "iPhone USB").
    pub display_name: String,
    /// What kind of connection it is.
    pub kind: NetworkKind,
    /// Interface index for IPv4 sockets; 0 = none.
    pub index: u32,
    /// Interface index for IPv6 sockets; 0 = none.
    pub index_v6: u32,
    /// Every usable address on the interface.
    pub addresses: Vec<NetworkAddress>,
}

impl NetworkInterface {
    /// The first address of the given family, if any.
    pub(crate) fn address_for(&self, ipv4: bool) -> Option<IpAddr> {
        self.addresses
            .iter()
            .map(|a| a.address)
            .find(|ip| ip.is_ipv4() == ipv4)
    }
}

/// How a chosen network is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkState {
    /// In use, or ready to be.
    #[default]
    Ready,
    /// Left out for now: it has no internet, or the server doesn't answer through it.
    NotResponding,
    /// Not plugged in or switched off.
    NotConnected,
}

/// Per-network progress, reported with the download's snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkView {
    /// The interface's id.
    pub id: String,
    /// Its display name.
    pub name: String,
    /// What kind of connection it is.
    pub kind: NetworkKind,
    /// How it is doing.
    pub state: NetworkState,
    /// Bytes it has delivered in this run.
    pub downloaded: u64,
    /// Smoothed speed in bytes/s.
    pub speed: u64,
    /// Workers on it.
    pub connections: u32,
}

/// Lists the active, non-loopback interfaces that have a usable address, the ones that usually
/// have internet of their own first.
pub fn list_interfaces() -> std::io::Result<Vec<NetworkInterface>> {
    let mut list = platform::list()?;
    list.sort_by_cached_key(|i| {
        let rank = match i.kind {
            NetworkKind::Ethernet | NetworkKind::Wifi | NetworkKind::Mobile => 0,
            NetworkKind::Other => 1,
            NetworkKind::Vpn => 2,
            NetworkKind::Virtual => 3,
        };
        (rank, i.display_name.to_lowercase(), i.id.clone())
    });
    list.dedup_by(|a, b| a.id == b.id);
    Ok(list)
}

/// Whether an address is worth showing: not loopback, link-local or unspecified.
fn usable_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
        IpAddr::V6(v6) => !v6.is_loopback() && !v6.is_unicast_link_local() && !v6.is_unspecified(),
    }
}

/// Whether an address is on this computer, its local network or a private one such as a VPN's.
/// The system's own route leads there; an internet connection of the user's choice may not (a
/// NAS isn't on the phone's network).
fn is_local(addr: &SocketAddr) -> bool {
    match addr.ip().to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                // 100.64.0.0/10: computers in a Tailscale network.
                || (a == 100 && b & 0xC0 == 64)
                // 198.18.0.0/15: stand-ins for names, handed out by proxy apps (Clash, Surge).
                || (a == 198 && b & 0xFE == 18)
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// What an interface is, judging by its device name or the system's description of it.
fn classify_name(name: &str) -> NetworkKind {
    let n = name.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    // A device name: letters, then a number ("utun3", "wg0").
    let device = |prefixes: &[&str]| {
        prefixes.iter().any(|p| {
            n.strip_prefix(p)
                .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit()))
        })
    };
    if has(&["wi-fi", "wifi", "wireless", "802.11", "wlan", "airport"]) || n.starts_with("wlp") {
        NetworkKind::Wifi
    } else if has(&[
        "iphone",
        "ipad",
        "android",
        "ndis",
        "tether",
        "apple mobile device",
        "mobile broadband",
        "wwan",
    ]) || device(&["usb", "rmnet"])
    {
        NetworkKind::Mobile
    } else if has(&[
        "vpn",
        "wireguard",
        "wintun",
        "tap-windows",
        "tailscale",
        "zerotier",
    ]) || device(&["utun", "tun", "tap", "wg", "ppp", "ipsec"])
    {
        NetworkKind::Vpn
    } else if has(&[
        "virtual",
        "hyper-v",
        "vethernet",
        "vmware",
        "vmnet",
        "bridge",
    ]) || n.starts_with("virbr")
        || device(&["br", "vmenet"])
    {
        NetworkKind::Virtual
    } else if has(&["ethernet", "gigabit", "gbe", " lan"])
        || n.starts_with("en")
        || device(&["eth"])
    {
        NetworkKind::Ethernet
    } else {
        NetworkKind::Other
    }
}

#[cfg(test)]
mod download_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_classify() {
        for (name, kind) in [
            ("wlp2s0", NetworkKind::Wifi),
            ("wlan0", NetworkKind::Wifi),
            ("Wi-Fi", NetworkKind::Wifi),
            ("Intel(R) Wi-Fi 6 AX201 160MHz", NetworkKind::Wifi),
            ("iPhone USB", NetworkKind::Mobile),
            ("usb0", NetworkKind::Mobile),
            (
                "Remote NDIS based Internet Sharing Device",
                NetworkKind::Mobile,
            ),
            ("Apple Mobile Device Ethernet", NetworkKind::Mobile),
            ("eth0", NetworkKind::Ethernet),
            ("en0", NetworkKind::Ethernet),
            ("enp3s0", NetworkKind::Ethernet),
            ("USB 10/100/1000 LAN", NetworkKind::Ethernet),
            ("Intel(R) Ethernet Connection I219-V", NetworkKind::Ethernet),
            ("utun3", NetworkKind::Vpn),
            ("wg0", NetworkKind::Vpn),
            ("WireGuard Tunnel", NetworkKind::Vpn),
            ("bridge100", NetworkKind::Virtual),
            ("Thunderbolt Bridge", NetworkKind::Virtual),
            ("br0", NetworkKind::Virtual),
            ("Hyper-V Virtual Ethernet Adapter", NetworkKind::Virtual),
            ("lo9", NetworkKind::Other),
        ] {
            assert_eq!(classify_name(name), kind, "{name}");
        }
    }

    #[test]
    fn only_routable_addresses_are_usable() {
        assert!(usable_address("192.168.1.10".parse().unwrap()));
        assert!(!usable_address("127.0.0.1".parse().unwrap()));
        assert!(!usable_address("169.254.10.1".parse().unwrap()));
        assert!(!usable_address("::1".parse().unwrap()));
        assert!(!usable_address("fe80::1".parse().unwrap()));
        assert!(usable_address("2a00:1450::1".parse().unwrap()));
    }

    #[test]
    fn local_servers_are_told_from_the_internet() {
        for local in [
            "127.0.0.1:80",
            "192.168.1.5:80",
            "10.0.0.2:80",
            "100.101.102.103:80",
            "198.19.0.7:80",
            "[::1]:80",
            "[fd00::1]:80",
            "[::ffff:192.168.1.5]:80",
        ] {
            assert!(is_local(&local.parse().unwrap()), "{local}");
        }
        for internet in [
            "203.0.113.5:80",
            "100.128.0.1:80",
            "198.20.0.1:80",
            "[2a00:1450::1]:443",
        ] {
            assert!(!is_local(&internet.parse().unwrap()), "{internet}");
        }
    }

    /// Whatever this computer has, listing works, ids are unique and every entry can be shown
    /// and bound to.
    #[test]
    fn this_computers_networks_are_listed() {
        let list = list_interfaces().unwrap();
        for i in &list {
            assert!(!i.id.is_empty() && !i.name.is_empty() && !i.display_name.is_empty());
            assert!(!i.addresses.is_empty(), "{i:?}");
            assert!(i.index != 0 || i.index_v6 != 0, "{i:?}");
        }
        let ids: std::collections::HashSet<_> = list.iter().map(|i| &i.id).collect();
        assert_eq!(ids.len(), list.len());
    }
}
