//! Parsers for `/proc/stat`, `/proc/meminfo`, `df`, and `/proc/net/dev`.

use super::error::MetricsParseError;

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
    /// Boot-average CPU percentage for the initial poll before a delta exists.
    #[expect(
        clippy::cast_precision_loss,
        reason = "CPU jiffy counters fit comfortably in f64 for a percentage"
    )]
    pub(super) fn boot_percent(self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        let busy = self.total.saturating_sub(self.idle);
        (busy as f64 / self.total as f64 * 100.0).clamp(0.0, 100.0)
    }

    /// Interval CPU percentage since `prev`. Returns `None` when counters went
    /// backwards (e.g. host reboot) so the caller can fall back to
    /// [`Self::boot_percent`].
    #[expect(
        clippy::cast_precision_loss,
        reason = "CPU jiffy deltas fit comfortably in f64 for a percentage"
    )]
    pub(super) fn percent_since(self, prev: CpuSample) -> Option<f64> {
        let total_delta = self.total.checked_sub(prev.total)?;
        if total_delta == 0 {
            return Some(0.0);
        }
        let idle_delta = self.idle.saturating_sub(prev.idle).min(total_delta);
        let busy_delta = total_delta - idle_delta;
        Some((busy_delta as f64 / total_delta as f64 * 100.0).clamp(0.0, 100.0))
    }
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
/// Prefers `MemAvailable` (Linux 3.14+), falling back to
/// `MemFree + Buffers + Cached` on older kernels. Locale-independent.
pub(super) fn parse_meminfo(meminfo: &str) -> Result<f64, MetricsParseError> {
    let mut mem_total: Option<u64> = None;
    let mut mem_available: Option<u64> = None;
    let mut mem_free: Option<u64> = None;
    let mut buffers: u64 = 0;
    let mut cached: u64 = 0;

    for line in meminfo.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let field = match key {
            "MemTotal" => "MemTotal",
            "MemAvailable" => "MemAvailable",
            "MemFree" => "MemFree",
            "Buffers" => "Buffers",
            "Cached" => "Cached",
            _ => continue,
        };
        let Some(raw) = rest.split_whitespace().next() else {
            continue;
        };
        let value = raw
            .parse::<u64>()
            .map_err(|source| MetricsParseError::MemValue { field, source })?;
        match field {
            "MemTotal" => mem_total = Some(value),
            "MemAvailable" => mem_available = Some(value),
            "MemFree" => mem_free = Some(value),
            "Buffers" => buffers = value,
            "Cached" => cached = value,
            _ => {}
        }
    }

    let total = mem_total.ok_or(MetricsParseError::NoMemTotal)?;
    if total == 0 {
        return Err(MetricsParseError::MemTotalZero);
    }
    let available = match mem_available {
        Some(avail) => avail,
        None => mem_free
            .ok_or(MetricsParseError::NoMemAvailable)?
            .saturating_add(buffers)
            .saturating_add(cached),
    };
    let used = total.saturating_sub(available);
    #[expect(
        clippy::cast_precision_loss,
        reason = "kB memory counts fit comfortably in f64 for a percentage"
    )]
    let pct = used as f64 / total as f64 * 100.0;
    clamp_percent(pct, "memory usage")
}

/// Extract disk usage percentage from `df -P -B1 /` output.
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

/// Extract total (rx, tx) byte counts from `/proc/net/dev`.
///
/// Sums `rx_bytes` (col 1) and `tx_bytes` (col 9) across
/// all non-loopback interfaces.
pub(super) fn parse_network(proc_net_dev: &str) -> Result<(u64, u64), MetricsParseError> {
    let mut total_rx: u64 = 0;
    let mut total_tx: u64 = 0;
    let mut found_interface = false;

    for line in proc_net_dev.lines() {
        let trimmed = line.trim();
        let Some((iface, rest)) = trimmed.split_once(':') else {
            continue;
        };

        let iface = iface.trim();
        if iface == "lo" {
            continue;
        }

        // /proc/net/dev columns after `<iface>:`: rx_bytes is col 0, tx_bytes
        // is col 8, and a well-formed line has at least 10 numeric fields.
        let mut cols = rest.split_whitespace();
        let (Some(rx_col), Some(tx_col), Some(_)) = (cols.next(), cols.nth(7), cols.next()) else {
            continue;
        };

        let rx: u64 = rx_col
            .parse()
            .map_err(|source| MetricsParseError::NetValue {
                what: "rx",
                iface: iface.to_string(),
                source,
            })?;
        let tx: u64 = tx_col
            .parse()
            .map_err(|source| MetricsParseError::NetValue {
                what: "tx",
                iface: iface.to_string(),
                source,
            })?;

        total_rx = total_rx.saturating_add(rx);
        total_tx = total_tx.saturating_add(tx);
        found_interface = true;
    }

    if !found_interface {
        return Err(MetricsParseError::NoInterfaces);
    }

    Ok((total_rx, total_tx))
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
        // total ignores guest (10) and guest_nice (20): 100+0+50+800+50 = 1000; idle = 800+50 = 850.
        assert_eq!(s1.total, 1000);
        assert_eq!(s1.idle, 850);
        assert_f64_near(s1.boot_percent(), 15.0, 0.01);

        let s2 = parse_cpu_stat("cpu  140 10 80 860 60 5 5 0 15 25\n").expect("s2");
        // total = 1160 (+160), idle = 920 (+70), busy = +90 -> 90/160 = 56.25%
        assert_eq!(s2.total, 1160);
        assert_eq!(s2.idle, 920);
        assert_f64_near(s2.percent_since(s1).expect("delta"), 56.25, 0.01);
    }

    #[test]
    fn cpu_sample_handles_zero_delta_and_reboot() {
        let s1 = CpuSample {
            total: 1000,
            idle: 800,
        };
        assert_f64_near(s1.percent_since(s1).expect("same"), 0.0, 1e-9);

        let after_reboot = CpuSample {
            total: 200,
            idle: 150,
        };
        assert_eq!(after_reboot.percent_since(s1), None);
        assert_f64_near(after_reboot.boot_percent(), 25.0, 0.01);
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
    }

    // --- /proc/meminfo parsing ---

    #[test]
    fn parse_meminfo_prefers_mem_available() {
        let input = "\
MemTotal:       16384000 kB
MemFree:         2048000 kB
MemAvailable:    8192000 kB
Buffers:          512000 kB
Cached:          4096000 kB";

        let mem = parse_meminfo(input).expect("parse_meminfo");
        assert_f64_near(mem, 50.0, 0.01);
    }

    #[test]
    fn parse_meminfo_falls_back_to_free_buffers_cached() {
        let input = "\
MemTotal:       10000000 kB
MemFree:         2000000 kB
Buffers:         1000000 kB
Cached:          3000000 kB";

        // available = 6,000,000 -> used = 4,000,000 -> 40%
        let mem = parse_meminfo(input).expect("fallback");
        assert_f64_near(mem, 40.0, 0.01);
    }

    #[test]
    fn parse_meminfo_clamps_when_available_exceeds_total_and_rejects_missing() {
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
