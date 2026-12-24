//! Memory collector: /proc/meminfo, /proc/vmstat churn, PSI, NUMA node count.
use std::fs;

use crate::types::MemorySample;

pub fn psi_avg10(path: &str) -> (f64, f64) {
    // returns (some avg10, full avg10)
    let c = fs::read_to_string(path).unwrap_or_default();
    let mut some = 0.0;
    let mut full = 0.0;
    for line in c.lines() {
        let mut it = line.split_whitespace();
        let kind = it.next().unwrap_or("");
        for tok in it {
            if let Some(v) = tok.strip_prefix("avg10=") {
                if let Ok(f) = v.parse::<f64>() {
                    match kind {
                        "some" => some = f,
                        "full" => full = f,
                        _ => {}
                    }
                }
            }
        }
    }
    (some, full)
}

fn meminfo_kb(key: &str) -> u64 {
    let c = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    for line in c.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            if let Some(v) = rest.split_whitespace().next() {
                return v.parse::<u64>().unwrap_or(0) * 1024;
            }
        }
    }
    0
}

pub fn numa_nodes() -> u32 {
    let Ok(entries) = fs::read_dir("/sys/devices/system/node") else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.starts_with("node") && n[4..].chars().all(|c| c.is_ascii_digit()) && !n[4..].is_empty()
        })
        .count() as u32
}

/// The /proc/vmstat fields we track.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VmCounters {
    /// Cumulative KiB. Despite the "pg" prefix these are NOT pages: the kernel
    /// halves its 512-byte sector count before printing (vmstat_start()).
    pub pgpgin_kb: u64,
    pub pgpgout_kb: u64,
    /// Gauge, in pages.
    pub nr_dirty: u64,
}

pub fn parse_vmstat(content: &str) -> VmCounters {
    let mut c = VmCounters::default();
    for line in content.lines() {
        let mut it = line.split_whitespace();
        if let (Some(k), Some(Ok(n))) = (it.next(), it.next().map(|v| v.parse::<u64>())) {
            match k {
                "pgpgin" => c.pgpgin_kb = n,
                "pgpgout" => c.pgpgout_kb = n,
                "nr_dirty" => c.nr_dirty = n,
                _ => {}
            }
        }
    }
    c
}

/// Block-I/O churn in KiB/s between two samples.
pub fn churn_kbs(prev: Option<&VmCounters>, cur: &VmCounters, interval_ms: u64) -> (f64, f64) {
    let secs = interval_ms.max(1) as f64 / 1000.0;
    match prev {
        Some(p) => (
            cur.pgpgin_kb.saturating_sub(p.pgpgin_kb) as f64 / secs,
            cur.pgpgout_kb.saturating_sub(p.pgpgout_kb) as f64 / secs,
        ),
        None => (0.0, 0.0),
    }
}

pub fn sample_mem(interval_ms: u64, prev: Option<&VmCounters>) -> (MemorySample, VmCounters) {
    let cur = parse_vmstat(&fs::read_to_string("/proc/vmstat").unwrap_or_default());
    let (pin, pout) = churn_kbs(prev, &cur, interval_ms);
    let (some, full) = psi_avg10("/proc/pressure/memory");
    let s = MemorySample {
        total: meminfo_kb("MemTotal:"),
        available: meminfo_kb("MemAvailable:"),
        buffers: meminfo_kb("Buffers:"),
        cached: meminfo_kb("Cached:"),
        shmem: meminfo_kb("Shmem:"),
        swap_total: meminfo_kb("SwapTotal:"),
        swap_free: meminfo_kb("SwapFree:"),
        dirty_kb: cur.nr_dirty * crate::collect::processes::page_size() / 1024,
        pgpgin_kbs: pin,
        pgpgout_kbs: pout,
        psi_some_avg10: some,
        psi_full_avg10: full,
        numa_nodes: numa_nodes(),
    };
    (s, cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psi_line_parse() {
        // exercised live on this box; pure-parse check via synthetic content
        let synthetic = "some avg10=1.23 avg60=0.50 avg300=0.10 total=999\nfull avg10=0.45 avg60=0.20 avg300=0.05 total=111\n";
        let path = std::env::temp_dir().join("cp_psi_test");
        std::fs::write(&path, synthetic).unwrap();
        let (some, full) = psi_avg10(path.to_str().unwrap());
        assert!((some - 1.23).abs() < 1e-9);
        assert!((full - 0.45).abs() < 1e-9);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn vmstat_units() {
        let a = parse_vmstat("nr_dirty 7176\npgpgin 1000\npgpgout 5000\npgfault 9\n");
        assert_eq!(a, VmCounters { pgpgin_kb: 1000, pgpgout_kb: 5000, nr_dirty: 7176 });
        // pgpgin/pgpgout are already KiB: +1000 over 500 ms is 2000 KiB/s, not 8000.
        let b = parse_vmstat("pgpgin 2000\npgpgout 5000\n");
        assert_eq!(churn_kbs(Some(&a), &b, 500), (2000.0, 0.0));
        assert_eq!(churn_kbs(None, &b, 500), (0.0, 0.0));
    }

    #[test]
    fn dirty_matches_meminfo_scale() {
        // Dirty can never exceed RAM; the old pages*1024 maths reported 256x.
        let (m, _) = sample_mem(500, None);
        assert!(m.dirty_kb * 1024 <= m.total);
    }
}
