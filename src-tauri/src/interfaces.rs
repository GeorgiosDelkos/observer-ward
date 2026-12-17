//! Which of a machine's network interfaces carry its traffic to the outside.
//!
//! Interfaces stack: a packet to a VLAN on a bond is counted on the VLAN, on
//! the bond and on a member NIC, and a container's packet also on its veth and
//! bridge. Summing every interface therefore counts traffic several times, so
//! only the lowest layer is summed.

/// One interface's cumulative byte counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interface<'a> {
    pub(crate) name: &'a str,
    pub(crate) rx_bytes: u64,
    pub(crate) tx_bytes: u64,
}

impl Interface<'_> {
    /// VLAN sub-interfaces (`eth0.100`) are not NICs: the parent counts them.
    /// Nor is `eni...`, which the AWS CNI names the host end of a pod's veth.
    fn is_nic(&self) -> bool {
        !self.name.contains('.')
            && !self.name.starts_with("eni")
            && ["eth", "en", "wl", "ww"]
                .iter()
                .any(|prefix| self.name.starts_with(prefix))
    }

    fn is_bond(&self) -> bool {
        self.name
            .strip_prefix("bond")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }
}

/// Received and sent bytes over the machine's uplinks: its NICs, or its bonds
/// when the NICs have names this does not know. `None` when it has neither.
///
/// On Azure, `eth0` already counts the traffic of the accelerated-networking
/// function beside it (`enP...`), which is left out then.
pub(crate) fn uplink_bytes(interfaces: &[Interface<'_>]) -> Option<(u64, u64)> {
    let has_eth = interfaces.iter().any(|i| i.name.starts_with("eth"));
    let is_uplink = |i: &&Interface<'_>| i.is_nic() && !(has_eth && i.name.starts_with("enP"));
    sum(interfaces.iter().filter(is_uplink))
        .or_else(|| sum(interfaces.iter().filter(|i| i.is_bond())))
}

/// Both counters summed, `None` without any interface.
pub(crate) fn sum<'a>(
    interfaces: impl IntoIterator<Item = &'a Interface<'a>>,
) -> Option<(u64, u64)> {
    interfaces
        .into_iter()
        .map(|i| (i.rx_bytes, i.tx_bytes))
        .reduce(|a, b| (a.0.saturating_add(b.0), a.1.saturating_add(b.1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uplink(names: &[(&str, u64)]) -> Option<u64> {
        let interfaces: Vec<Interface<'_>> = names
            .iter()
            .map(|&(name, bytes)| Interface {
                name,
                rx_bytes: bytes,
                tx_bytes: 0,
            })
            .collect();
        uplink_bytes(&interfaces).map(|(rx, _)| rx)
    }

    #[test]
    fn stacked_interfaces_are_counted_once() {
        let bonded = [
            ("enp97s0f0", 10),
            ("enp97s0f1", 20),
            ("bond0", 30),
            ("bond0.100", 30),
            ("enp97s0f0.7", 5),
            ("br-lan", 30),
            ("docker0", 4),
            ("veth12", 4),
            ("cali1", 4),
        ];
        assert_eq!(uplink(&bonded), Some(30));
        assert_eq!(uplink(&[("eth0", 1), ("eth1", 2)]), Some(3), "two NICs add");
    }

    #[test]
    fn a_bond_stands_in_for_nics_with_unknown_names() {
        let renamed = [("lan0", 5), ("bond0", 5), ("bond0.100", 5), ("bonding", 9)];
        assert_eq!(uplink(&renamed), Some(5));
        assert_eq!(uplink(&[("venet0", 1)]), None);
    }

    #[test]
    fn pod_interfaces_of_the_aws_cni_are_not_uplinks() {
        let eks = [
            ("eth0", 100),
            ("eni3a52ce78095", 60),
            ("eni9f00aa11bb2", 40),
        ];
        assert_eq!(uplink(&eks), Some(100));
        let nitro = [("ens5", 100), ("ens6", 20), ("eni3a52ce78095", 60)];
        assert_eq!(uplink(&nitro), Some(120));
    }

    #[test]
    fn azure_accelerated_networking_is_not_counted_twice() {
        assert_eq!(uplink(&[("eth0", 8), ("enP4s1", 7)]), Some(8));
        assert_eq!(uplink(&[("enP2p1s0", 7)]), Some(7), "a NIC of its own");
    }
}
