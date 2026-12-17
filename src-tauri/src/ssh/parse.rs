//! Parsers for `/proc/stat`, `/proc/meminfo`, `df`, and `/proc/net/dev`.

use super::error::MetricsParseError;
use crate::interfaces::{self, Interface, uplink_bytes};
use crate::metrics::percent;

/// Cumulative CPU jiffy counters from the aggregate `cpu` line of `/proc/stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CpuSample {
    /// Total jiffies across `user`, `nice`, `system`, `idle`, `iowait`,
    /// `irq`, `softirq`, and `steal`. (`guest` and `guest_nice` are already
    /// folded into `user`/`nice` by the Linux kernel.)
    pub(super) total: u64,
    /// Idle jiffies (`idle + iowait`).
    pub(super) idle: u64,
}

impl CpuSample {
    /// Average CPU percentage since boot, for when there is no earlier sample
    /// to compare with.
    pub(super) fn boot_percent(self) -> f64 {
        busy_percent(self.total, self.idle)
    }

    /// CPU percentage since `prev`. `None` when no time passed or a counter
    /// went backwards (a reboot, or a kernel `iowait` glitch) so the caller
    /// can fall back instead of reporting a bogus idle or 100% spike.
    pub(super) fn percent_since(self, prev: CpuSample) -> Option<f64> {
        let total = self.total.checked_sub(prev.total)?;
        let idle = self.idle.checked_sub(prev.idle)?;
        (total > 0 && idle <= total).then(|| busy_percent(total, idle))
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "CPU jiffies fit comfortably in f64 for a percentage"
)]
fn busy_percent(total: u64, idle: u64) -> f64 {
    percent(total.saturating_sub(idle) as f64, total as f64)
}

/// Keep a parsed percentage in 0..=100. `f64::from_str` accepts `NaN`
/// and `inf`, which would otherwise flow into the bars and the levels.
fn clamp_percent(value: f64, what: &'static str) -> Result<f64, MetricsParseError> {
    if value.is_finite() {
        Ok(value.clamp(0.0, 100.0))
    } else {
        Err(MetricsParseError::NotFinite { what })
    }
}

/// Parse the aggregate `cpu` line of `/proc/stat`.
///
/// Format: `cpu  user nice system idle [iowait [irq [softirq [steal ...]]]]`
pub(super) fn parse_cpu_stat(proc_stat: &str) -> Result<CpuSample, MetricsParseError> {
    const FIELD_NAMES: [&str; 8] = [
        "user", "nice", "system", "idle", "iowait", "irq", "softirq", "steal",
    ];

    for line in proc_stat.lines() {
        let mut cols = line.split_whitespace();
        if cols.next() != Some("cpu") {
            continue;
        }

        let mut values = [0_u64; 8];
        let mut count = 0;
        for (slot, &what) in values.iter_mut().zip(&FIELD_NAMES) {
            let Some(col) = cols.next() else {
                break;
            };
            *slot = col
                .parse::<u64>()
                .map_err(|source| MetricsParseError::CpuValue { what, source })?;
            count += 1;
        }
        if count < 4 {
            return Err(MetricsParseError::CpuColumns);
        }

        let total = values.iter().copied().fold(0_u64, u64::saturating_add);
        if total == 0 {
            return Err(MetricsParseError::CpuTotalZero);
        }
        let idle = values[3].saturating_add(values[4]);
        return Ok(CpuSample { total, idle });
    }

    Err(MetricsParseError::NoCpuLine)
}

/// Parse memory utilization percentage from `/proc/meminfo`.
///
/// Prefers `MemAvailable` (Linux 3.14+); older fields (`MemFree + Buffers +
/// Cached + SReclaimable - Shmem`) are only read without it, so a malformed
/// unused field never fails a modern host.
pub(super) fn parse_meminfo(meminfo: &str) -> Result<f64, MetricsParseError> {
    let field = |field: &'static str| -> Result<Option<u64>, MetricsParseError> {
        meminfo
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.trim() == field)
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .map(str::parse)
            .transpose()
            .map_err(|source| MetricsParseError::MemValue { field, source })
    };

    let total = field("MemTotal")?.ok_or(MetricsParseError::NoMemTotal)?;
    if total == 0 {
        return Err(MetricsParseError::MemTotalZero);
    }
    let available = if let Some(available) = field("MemAvailable")? {
        available
    } else {
        let mut free = field("MemFree")?.ok_or(MetricsParseError::NoMemAvailable)?;
        for cache in ["Buffers", "Cached", "SReclaimable"] {
            free = free.saturating_add(field(cache)?.unwrap_or(0));
        }
        free.saturating_sub(field("Shmem")?.unwrap_or(0))
    };

    let used = total.saturating_sub(available);
    #[expect(
        clippy::cast_precision_loss,
        reason = "kB memory counts fit comfortably in f64 for a percentage"
    )]
    let pct = used as f64 / total as f64 * 100.0;
    clamp_percent(pct, "memory usage")
}

/// Extract disk usage percentage from `df -P /` output.
///
/// Parses the second line and extracts the `Use%` column.
pub(super) fn parse_disk(df_output: &str) -> Result<f64, MetricsParseError> {
    let Some(data_line) = df_output.lines().filter(|l| !l.trim().is_empty()).nth(1) else {
        return Err(MetricsParseError::DiskLines);
    };
    for part in data_line.split_whitespace() {
        if let Some(pct) = part.strip_suffix('%') {
            let pct: f64 = pct.parse().map_err(MetricsParseError::DiskPercent)?;
            return clamp_percent(pct, "disk usage");
        }
    }

    Err(MetricsParseError::DiskNoPercent)
}

/// Received and sent bytes over the host's uplinks from `/proc/net/dev`, or
/// over all its non-loopback interfaces when none is a known kind of uplink
/// (a container with a `venet0`).
pub(super) fn parse_network(proc_net_dev: &str) -> Result<(u64, u64), MetricsParseError> {
    let mut interfaces = Vec::new();
    for line in proc_net_dev.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name == "lo" {
            continue;
        }

        // After `<iface>:`, rx_bytes is column 0 and tx_bytes column 8, and a
        // well-formed line has at least 10 numeric fields.
        let mut cols = rest.split_whitespace();
        let (Some(rx), Some(tx), Some(_)) = (cols.next(), cols.nth(7), cols.next()) else {
            continue;
        };
        let bytes = |what, col: &str| {
            col.parse::<u64>()
                .map_err(|source| MetricsParseError::NetValue {
                    what,
                    iface: name.to_string(),
                    source,
                })
        };
        interfaces.push(Interface {
            name,
            rx_bytes: bytes("rx", rx)?,
            tx_bytes: bytes("tx", tx)?,
        });
    }

    uplink_bytes(&interfaces)
        .or_else(|| interfaces::sum(&interfaces))
        .ok_or(MetricsParseError::NoInterfaces)
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use super::*;

    fn assert_f64_near(left: f64, right: f64, epsilon: f64) {
        assert!(
            (left - right).abs() < epsilon,
            "expected ~{right}, got {left}"
        );
    }

    #[test]
    fn non_finite_disk_is_rejected() {
        assert!(parse_disk("Filesystem Use%\n/dev/sda1 inf%").is_err());
        assert!(parse_disk("Filesystem Use%\n/dev/sda1 NaN%").is_err());
    }

    // --- /proc/stat CPU parsing ---

    #[test]
    fn parse_cpu_stat_typical_and_delta() {
        let s1 = parse_cpu_stat("cpu  100 0 50 800 50 0 0 0 10 20\ncpu0 50 0 25 400 25 0 0 0\n")
            .expect("s1");
        assert_eq!(s1.total, 1000);
        assert_eq!(s1.idle, 850);
        assert_f64_near(s1.boot_percent(), 15.0, 0.01);

        let s2 = parse_cpu_stat("cpu  140 10 80 860 60 5 5 0 15 25\n").expect("s2");
        assert_eq!(s2.total, 1160);
        assert_eq!(s2.idle, 920);
        assert_f64_near(s2.percent_since(s1).expect("delta"), 56.25, 0.01);
    }

    #[test]
    fn cpu_sample_handles_zero_delta_reboot_and_iowait_jitter() {
        let s1 = CpuSample {
            total: 1000,
            idle: 800,
        };
        assert_eq!(s1.percent_since(s1), None, "no time passed");

        let after_reboot = CpuSample {
            total: 200,
            idle: 150,
        };
        assert_eq!(after_reboot.percent_since(s1), None);
        assert_f64_near(after_reboot.boot_percent(), 25.0, 0.01);

        // Linux NO_HZ_IDLE iowait jitter: idle dips below prev.idle while total grows.
        let jitter_low = CpuSample {
            total: 1005,
            idle: 798,
        };
        assert_eq!(
            jitter_low.percent_since(s1),
            None,
            "idle regression must not report a fake 100% spike"
        );

        // Idle grows faster than total (impossible unless counters drifted).
        let jitter_high = CpuSample {
            total: 1005,
            idle: 810,
        };
        assert_eq!(jitter_high.percent_since(s1), None);
    }

    #[test]
    fn parse_cpu_stat_minimal_four_columns_and_errors() {
        let minimal = parse_cpu_stat("cpu 30 0 20 50").expect("minimal");
        assert_f64_near(minimal.boot_percent(), 50.0, 0.01);

        assert!(matches!(
            parse_cpu_stat("cpu0 1 2 3 4\n"),
            Err(MetricsParseError::NoCpuLine)
        ));
        assert!(matches!(
            parse_cpu_stat("cpu 1 2 3\n"),
            Err(MetricsParseError::CpuColumns)
        ));
        assert!(matches!(
            parse_cpu_stat("cpu 0 0 0 0\n"),
            Err(MetricsParseError::CpuTotalZero)
        ));
        assert!(matches!(
            parse_cpu_stat("cpu 10 bad 20 30\n"),
            Err(MetricsParseError::CpuValue { what: "nice", .. })
        ));
    }

    // --- /proc/meminfo parsing ---

    #[test]
    fn parse_meminfo_prefers_mem_available_and_ignores_unused_fallback_garbage() {
        let input = "\
MemTotal:       16384000 kB
MemFree:         not-a-number kB
MemAvailable:    8192000 kB
Buffers:          512000 kB
Cached:          4096000 kB";

        let mem = parse_meminfo(input).expect("parse_meminfo");
        assert_f64_near(mem, 50.0, 0.01);
    }

    #[test]
    fn parse_meminfo_falls_back_with_sreclaimable_and_shmem() {
        let input = "\
MemTotal:       10000000 kB
MemFree:         2000000 kB
Buffers:         1000000 kB
Cached:          3000000 kB
SReclaimable:     500000 kB
Shmem:            500000 kB";

        // available = 2M + 1M + 3M + 0.5M - 0.5M = 6M -> used = 4M -> 40%
        let mem = parse_meminfo(input).expect("fallback");
        assert_f64_near(mem, 40.0, 0.01);
    }

    #[test]
    fn parse_meminfo_clamps_and_rejects_missing_or_malformed() {
        let over = "MemTotal: 1000 kB\nMemAvailable: 2000 kB\n";
        assert_f64_near(parse_meminfo(over).expect("clamped"), 0.0, 1e-9);

        assert!(matches!(
            parse_meminfo("MemFree: 100 kB\n"),
            Err(MetricsParseError::NoMemTotal)
        ));
        assert!(matches!(
            parse_meminfo("MemTotal: 0 kB\nMemAvailable: 0 kB\n"),
            Err(MetricsParseError::MemTotalZero)
        ));
        assert!(matches!(
            parse_meminfo("MemTotal: 1000 kB\n"),
            Err(MetricsParseError::NoMemAvailable)
        ));
        assert!(matches!(
            parse_meminfo("MemTotal: nope kB\nMemAvailable: 500 kB\n"),
            Err(MetricsParseError::MemValue {
                field: "MemTotal",
                ..
            })
        ));
    }

    // --- Disk parsing ---

    #[test]
    fn parse_disk_typical_output() {
        let input = "\
Filesystem     1B-blocks       Used  Available Use% Mounted on
/dev/sda1    107374182400 64424509440 42949672960  60% /";

        let disk = parse_disk(input).expect("parse_disk");
        assert_f64_near(disk, 60.0, 0.01);
    }

    #[test]
    fn parse_disk_too_few_lines_and_no_percentage() {
        assert!(matches!(
            parse_disk("Filesystem     1B-blocks"),
            Err(MetricsParseError::DiskLines)
        ));
        assert!(matches!(
            parse_disk("Filesystem 1B-blocks\n/dev/sda1 100"),
            Err(MetricsParseError::DiskNoPercent)
        ));
    }

    // --- Network parsing ---

    #[test]
    fn parse_network_multiple_interfaces_and_loopback() {
        let input = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:  500000    5000    0    0    0     0          0         0   500000    5000    0    0    0     0       0          0
  eth0: 1000000   10000    0    0    0     0          0         0   200000    5000    0    0    0     0       0          0
 wlan0: 3000000   20000    0    0    0     0          0         0   800000   10000    0    0    0     0       0          0";

        let (rx, tx) = parse_network(input).expect("parse_network");
        assert_eq!(rx, 4_000_000);
        assert_eq!(tx, 1_000_000);

        let only_lo = "Inter-|\n face |\n lo: 1 2 3 4 5 6 7 8 9 10\n";
        assert!(matches!(
            parse_network(only_lo),
            Err(MetricsParseError::NoInterfaces)
        ));
    }

    #[test]
    fn parse_network_no_interfaces_at_all() {
        let input = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed";

        assert!(matches!(
            parse_network(input),
            Err(MetricsParseError::NoInterfaces)
        ));
    }

    #[test]
    fn parse_network_docker_and_veth() {
        let input = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0
  eth0: 5000000   40000    0    0    0     0          0         0  2000000   20000    0    0    0     0       0          0
docker0: 100000    1000    0    0    0     0          0         0    50000     500    0    0    0     0       0          0
veth123: 100000    1000    0    0    0     0          0         0    50000     500    0    0    0     0       0          0";

        let (rx, tx) = parse_network(input).expect("parse_network");
        assert_eq!(rx, 5_000_000, "containers' traffic is already on eth0");
        assert_eq!(tx, 2_000_000);
    }

    #[test]
    fn parse_network_large_counters() {
        let input = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0
  eth0: 18446744073709551000 99999 0 0 0 0 0 0 18446744073709551000 99999 0 0 0 0 0 0";

        let (rx, tx) = parse_network(input).expect("parse_network");
        assert_eq!(rx, 18_446_744_073_709_551_000);
        assert_eq!(tx, 18_446_744_073_709_551_000);
    }

    use proptest::prelude::*;

    proptest! {
        // A compromised server can return anything between the
        // separators; the parsers must never panic on arbitrary input.
        #[test]
        fn parsers_never_panic(s in "[\\s\\S]{0,256}") {
            let _ = parse_cpu_stat(&s);
            let _ = parse_meminfo(&s);
            let _ = parse_disk(&s);
            let _ = parse_network(&s);
        }
    }
}
