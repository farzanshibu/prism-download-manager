//! The networks downloads go through (Settings › Connection › Networks): the choice as it is
//! saved, and the computer's networks as the settings show them.
//!
//! What this fork adds to Prism is in files of its own wherever possible, so that Prism's
//! releases merge without conflicts.

use std::net::IpAddr;

use prism_engine::{NetworkInterface, NetworkKind};
use serde::{Deserialize, Serialize};

/// Downloads go through the chosen networks at the same time, each connection through one of
/// them (#204).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct Networks {
    /// Off: the system decides, as for any other app.
    pub enabled: bool,
    pub chosen: Vec<ChosenNetwork>,
}

/// A chosen network, with what is shown while it isn't connected.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ChosenNetwork {
    /// See [`NetworkInterface::id`].
    pub id: String,
    pub name: String,
    pub kind: NetworkKind,
}

impl Networks {
    /// The ids for the engine; none = the system's route.
    pub fn ids(&self) -> Vec<String> {
        if !self.enabled {
            return Vec::new();
        }
        self.chosen.iter().map(|n| n.id.clone()).collect()
    }

    /// For diagnostics: the id can hold a phone's serial number, the name its owner's.
    pub(crate) fn redact(&mut self) {
        for n in &mut self.chosen {
            n.id = "(set)".into();
            n.name = String::new();
        }
    }
}

/// One of the computer's networks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkInfo {
    pub id: String,
    pub name: String,
    pub kind: NetworkKind,
    /// The device name ("en0", "wlan0"), which tells two adapters of the same name apart.
    pub device: String,
    pub address: Option<String>,
    /// The id of a network before this one in the list with the same local network: most likely
    /// the same router, so together they are no faster.
    pub same_as: Option<String>,
}

/// The IPv4 networks an interface is in. A single address (/32) isn't one.
fn subnets(i: &NetworkInterface) -> Vec<(u32, u8)> {
    i.addresses
        .iter()
        .filter_map(|a| match (a.address, a.prefix) {
            (IpAddr::V4(ip), Some(p @ 1..=30)) => Some((ip.to_bits() & (u32::MAX << (32 - p)), p)),
            _ => None,
        })
        .collect()
}

pub(crate) fn describe(list: &[NetworkInterface]) -> Vec<NetworkInfo> {
    list.iter()
        .enumerate()
        .map(|(n, i)| {
            let own = subnets(i);
            let same = list[..n]
                .iter()
                .find(|o| subnets(o).iter().any(|s| own.contains(s)));
            NetworkInfo {
                id: i.id.clone(),
                name: i.display_name.clone(),
                kind: i.kind,
                device: i.name.clone(),
                address: i.addresses.first().map(|a| a.address.to_string()),
                same_as: same.map(|o| o.id.clone()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    #[test]
    fn networks_count_only_while_switched_on() {
        use serde_json::json;

        let mut s = Settings::default();
        assert!(s.connection.networks.ids().is_empty());
        s.apply_patch(
            &json!({"connection": {"networks": {"enabled": true, "chosen": [
                {"id": "en0", "name": "Wi-Fi", "kind": "wifi"},
                {"id": "usb:1", "name": "Phone", "kind": "mobile"},
            ]}}}),
        )
        .unwrap();
        assert_eq!(s.connection.networks.ids(), ["en0", "usb:1"]);
        // The choice is kept for when it is switched on again.
        s.apply_patch(&json!({"connection": {"networks": {"enabled": false}}}))
            .unwrap();
        assert!(s.connection.networks.ids().is_empty());
        assert_eq!(s.connection.networks.chosen.len(), 2);

        s.connection.networks.redact();
        let shown = serde_json::to_string(&s.connection.networks).unwrap();
        assert!(!shown.contains("usb:1") && !shown.contains("Phone"));
    }

    #[test]
    fn networks_on_the_same_router_are_pointed_out() {
        let network = |id: &str, address: &str, prefix: u8| NetworkInterface {
            id: id.into(),
            name: id.into(),
            display_name: id.to_uppercase(),
            kind: NetworkKind::Other,
            index: 1,
            index_v6: 0,
            addresses: vec![prism_engine::NetworkAddress {
                address: address.parse().unwrap(),
                prefix: Some(prefix),
            }],
        };
        let infos = describe(&[
            network("cable", "192.168.1.10", 24),
            network("wifi", "192.168.1.77", 24),
            network("phone", "172.20.10.2", 28),
            network("modem", "10.64.3.9", 32),
            network("vpn", "10.64.3.9", 32),
            network("odd", "192.168.1.5", 0),
        ]);
        let same: Vec<_> = infos.iter().map(|i| i.same_as.as_deref()).collect();
        assert_eq!(same, [None, Some("cable"), None, None, None, None]);
        assert_eq!(infos[1].name, "WIFI");
        assert_eq!(infos[1].address.as_deref(), Some("192.168.1.77"));
    }
}
