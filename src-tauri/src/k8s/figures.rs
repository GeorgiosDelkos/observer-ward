//! Node disk, network and PVC figures for one poll, whichever source they
//! come from: kubelet stats (which need `nodes/proxy`) or a Prometheus
//! server in the cluster. Both fill a [`HostFigures`], so the node and pod
//! reports do not depend on the source.

use std::collections::HashMap;

use crate::metrics::{Capacity, NetRate, NetSample};

/// What one poll knows about disks, networks and PVCs. Empty when neither
/// source is available.
#[derive(Debug, Default)]
pub(super) struct HostFigures {
    /// Root filesystem per node, keyed by node name.
    pub(super) node_disks: HashMap<String, Capacity>,
    /// Throughput of all nodes together. `None` until a source has a rate:
    /// kubelet counters need two polls.
    pub(super) cluster_net: Option<NetRate>,
    /// Keyed by namespace; a namespace without figures is absent.
    pub(super) namespaces: HashMap<String, NamespaceFigures>,
}

impl HostFigures {
    /// The root filesystems of every node together.
    pub(super) fn cluster_disk(&self) -> Capacity {
        self.node_disks
            .values()
            .fold(Capacity::default(), |total, disk| Capacity {
                used_bytes: total.used_bytes.saturating_add(disk.used_bytes),
                capacity_bytes: total.capacity_bytes.saturating_add(disk.capacity_bytes),
            })
    }
}

/// One namespace's pod figures.
#[derive(Debug, Default)]
pub(super) struct NamespaceFigures {
    /// Throughput per pod name.
    pub(super) pod_net: HashMap<String, NetRate>,
    /// Usage per claim name. A claim no running pod mounts has none.
    pub(super) pvc: HashMap<String, Capacity>,
}

/// Throughput of every entry together, or `None` when there is none.
pub(super) fn total_rate(rates: &HashMap<String, NetRate>) -> Option<NetRate> {
    rates.values().copied().reduce(|total, rate| NetRate {
        rx_bytes_per_sec: total.rx_bytes_per_sec.saturating_add(rate.rx_bytes_per_sec),
        tx_bytes_per_sec: total.tx_bytes_per_sec.saturating_add(rate.tx_bytes_per_sec),
    })
}

/// The last cumulative counters of each node or pod, with the rate they gave.
#[derive(Debug, Default)]
pub(super) struct NetCounters(HashMap<String, (NetSample, Option<NetRate>)>);

impl NetCounters {
    /// Replace the counters with `now` and return the throughput per key
    /// since the previous ones. A key that was not there has no rate yet; one
    /// whose counters went backwards (a restart) reads 0 for that poll, as
    /// `NetSample::rate_since` gives. The kubelet measures every 10-15 s, so
    /// two polls can read the same sample: the rate it gave still holds.
    pub(super) fn advance(&mut self, now: HashMap<String, NetSample>) -> HashMap<String, NetRate> {
        let prev = std::mem::take(&mut self.0);
        self.0 = now
            .into_iter()
            .map(|(key, sample)| {
                let rate = prev.get(&key).and_then(|(prev, rate)| {
                    if prev.at == sample.at {
                        *rate
                    } else {
                        sample.rate_since(prev)
                    }
                });
                (key, (sample, rate))
            })
            .collect();
        self.0
            .iter()
            .filter_map(|(key, (_, rate))| Some((key.clone(), (*rate)?)))
            .collect()
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    /// Whether a key has no rate yet, for want of a second sample.
    pub(super) fn lacks_a_rate(&self) -> bool {
        self.0.values().any(|(_, rate)| rate.is_none())
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn samples(rows: &[(&str, u64, u64)], at: u64) -> HashMap<String, NetSample> {
        let sample = |&(key, rx_bytes, tx_bytes): &(&str, u64, u64)| {
            let at = Duration::from_secs(at);
            let sample = NetSample {
                rx_bytes,
                tx_bytes,
                at,
            };
            (key.to_string(), sample)
        };
        rows.iter().map(sample).collect()
    }

    #[test]
    fn rates_need_a_previous_sample_per_key() {
        let mut counters = NetCounters::default();
        assert!(counters.advance(samples(&[("web", 0, 0)], 5)).is_empty());

        let rates = counters.advance(samples(&[("web", 2_000, 1_000), ("new", 5_000, 5_000)], 6));

        let web = rates.get("web").expect("two samples");
        assert_eq!((web.rx_bytes_per_sec, web.tx_bytes_per_sec), (2_000, 1_000));
        assert!(!rates.contains_key("new"), "one sample has no rate");
    }

    #[test]
    fn a_sample_read_twice_keeps_its_rate() {
        let mut counters = NetCounters::default();
        counters.advance(samples(&[("web", 0, 0)], 0));
        let first = counters.advance(samples(&[("web", 1_000, 0)], 10));
        let again = counters.advance(samples(&[("web", 1_000, 0)], 10));
        let next = counters.advance(samples(&[("web", 4_000, 0)], 20));

        assert_eq!(first["web"].rx_bytes_per_sec, 100);
        assert_eq!(again, first, "nothing was measured in between");
        assert_eq!(next["web"].rx_bytes_per_sec, 300, "over 10 s, not 20");
    }

    #[test]
    fn cluster_disk_sums_nodes() {
        let figures = HostFigures {
            node_disks: HashMap::from([
                (
                    "a".to_string(),
                    Capacity {
                        used_bytes: 1,
                        capacity_bytes: 10,
                    },
                ),
                (
                    "b".to_string(),
                    Capacity {
                        used_bytes: 2,
                        capacity_bytes: 20,
                    },
                ),
            ]),
            ..HostFigures::default()
        };

        assert_eq!(
            figures.cluster_disk(),
            Capacity {
                used_bytes: 3,
                capacity_bytes: 30,
            }
        );
    }
}
