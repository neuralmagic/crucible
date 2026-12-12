use serde_json::Value;

use crate::kueue::{items, seconds, word};

#[derive(Clone, Debug, Default)]
pub struct Inventory {
    pub states: Vec<Value>,
    pub issue: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LinkState {
    Up,
    Down,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum InterfaceKind {
    Ethernet,
    InfiniBand,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub kind: InterfaceKind,
    pub state: LinkState,
    pub speed_mbps: Option<u64>,
    pub pci: Option<String>,
    pub lldp: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub at: i64,
    pub interfaces: Vec<Interface>,
}

impl Inventory {
    pub fn for_node(&self, name: &str) -> Result<Option<Report>, String> {
        if let Some(issue) = &self.issue {
            return Err(issue.clone());
        }
        Ok(self
            .states
            .iter()
            .find(|state| state["metadata"]["name"] == name)
            .map(|state| Report {
                at: seconds(word(state, &["status", "lastSuccessfulUpdateTime"])),
                interfaces: items(state, &["status", "currentState", "interfaces"])
                    .filter(|interface| {
                        matches!(interface["type"].as_str(), Some("ethernet" | "infiniband"))
                            && !(interface["state"] == "ignore"
                                && interface["ethernet"].is_null()
                                && interface["pci-address"].is_null())
                    })
                    .filter_map(|interface| {
                        Some(Interface {
                            name: word(interface, &["name"])?,
                            kind: match interface["type"].as_str()? {
                                "ethernet" => InterfaceKind::Ethernet,
                                "infiniband" => InterfaceKind::InfiniBand,
                                _ => return None,
                            },
                            state: match interface["state"].as_str() {
                                Some("up") => LinkState::Up,
                                Some("down") => LinkState::Down,
                                _ => LinkState::Unknown,
                            },
                            speed_mbps: interface["ethernet"]["speed"]
                                .as_u64()
                                .filter(|speed| *speed > 0),
                            pci: word(interface, &["pci-address"]),
                            lldp: interface["lldp"]["enabled"].as_bool(),
                        })
                    })
                    .collect(),
            }))
    }
}

#[cfg(test)]
mod tests {
    use crate::kueue::network::{InterfaceKind, Inventory, LinkState};

    #[test]
    fn host_network_reports_keep_their_timestamp_and_never_invent_missing_link_data() {
        let inventory = Inventory {
            states: vec![serde_json::json!({
                "apiVersion": "nmstate.io/v1beta1", "kind": "NodeNetworkState",
                "metadata": {"name": "gpu-a"},
                "status": {"lastSuccessfulUpdateTime": "2026-11-28T01:55:55Z", "currentState": {
                    "interfaces": [
                        {"name": "ens31f0np0", "type": "ethernet", "state": "up", "ethernet": {"speed": 400000}, "lldp": {"enabled": false}, "pci-address": "0000:ba:00.0"},
                        {"name": "ibo6", "type": "infiniband", "state": "down"},
                        {"name": "eth-unknown", "type": "ethernet", "ethernet": {"speed": 0}},
                        {"name": "veth0", "type": "veth", "state": "up"},
                        {"name": "0100bb46b643465", "type": "ethernet", "state": "ignore"}
                    ]
                }}
            })],
            issue: None,
        };
        let report = inventory.for_node("gpu-a").unwrap().unwrap();
        assert_eq!(
            report.at,
            "2026-11-28T01:55:55Z"
                .parse::<jiff::Timestamp>()
                .unwrap()
                .as_second()
        );
        assert_eq!(report.interfaces.len(), 3);
        assert_eq!(report.interfaces[0].speed_mbps, Some(400000));
        assert_eq!(report.interfaces[0].state, LinkState::Up);
        assert_eq!(report.interfaces[0].kind, InterfaceKind::Ethernet);
        assert_eq!(report.interfaces[0].lldp, Some(false));
        assert_eq!(report.interfaces[0].pci.as_deref(), Some("0000:ba:00.0"));
        assert_eq!(report.interfaces[1].state, LinkState::Down);
        assert_eq!(report.interfaces[1].kind, InterfaceKind::InfiniBand);
        assert_eq!(report.interfaces[1].speed_mbps, None);
        assert_eq!(report.interfaces[1].lldp, None);
        assert_eq!(report.interfaces[2].state, LinkState::Unknown);
        assert_eq!(report.interfaces[2].speed_mbps, None);
        assert_eq!(inventory.for_node("missing").unwrap(), None);
        let denied = Inventory {
            issue: Some("Access denied to NMState".to_string()),
            ..Inventory::default()
        };
        assert!(denied.for_node("gpu-a").is_err());
    }
}
