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

/// vmstat page-churn delta -> KB/s (pgpgin/pgpgout count pages; x86 page = 4 KB).
pub fn vmstat_churn(prev: Option<&std::collections::HashMap<String, u64>>, interval_ms: u64) -> (f64, f64, u64) {
    let c = fs::read_to_string("/proc/vmstat").unwrap_or_default();
    let mut cur = std::collections::HashMap::new();
    let mut dirty = 0u64;
    for line in c.lines() {
        let mut it = line.split_whitespace();
        if let (Some(k), Some(v)) = (it.next(), it.next()) {
            if let Ok(n) = v.parse::<u64>() {
                if k == "nr_dirty" {
                    dirty = n;
                }
                if k == "pgpgin" || k == "pgpgout" {
                    cur.insert(k.to_string(), n);
                }
            }
        }
    }
    let secs = (interval_ms as f64) / 1000.0;
    let mut pin = 0.0;
    let mut pout = 0.0;
    if let Some(p) = prev {
        if let (Some(a), Some(b)) = (p.get("pgpgin"), cur.get("pgpgin")) {
            pin = b.saturating_sub(*a) as f64 * 4.0 / secs;
        }
        if let (Some(a), Some(b)) = (p.get("pgpgout"), cur.get("pgpgout")) {
            pout = b.saturating_sub(*a) as f64 * 4.0 / secs;
        }
    }
    (pin, pout, dirty * 1024)
}

pub fn sample_mem(interval_ms: u64, churn_prev: Option<&std::collections::HashMap<String, u64>>) -> (MemorySample, std::collections::HashMap<String, u64>) {
    let (pin, pout, dirty) = vmstat_churn(churn_prev, interval_ms);
    let (some, full) = psi_avg10("/proc/pressure/memory");
    let s = MemorySample {
        total: meminfo_kb("MemTotal:"),
        available: meminfo_kb("MemAvailable:"),
        buffers: meminfo_kb("Buffers:"),
        cached: meminfo_kb("Cached:"),
        shmem: meminfo_kb("Shmem:"),
        swap_total: meminfo_kb("SwapTotal:"),
        swap_free: meminfo_kb("SwapFree:"),
        dirty_kb: dirty,
        pgpgin_kbs: pin,
        pgpgout_kbs: pout,
        psi_some_avg10: some,
        psi_full_avg10: full,
        numa_nodes: numa_nodes(),
    };
    // rebuild the churn prev map from vmstat (only the two keys we track)
    let c = fs::read_to_string("/proc/vmstat").unwrap_or_default();
    let mut cur = std::collections::HashMap::new();
    for line in c.lines() {
        if line.starts_with("pgpgin ") || line.starts_with("pgpgout ") {
            let mut it = line.split_whitespace();
            if let (Some(k), Some(v)) = (it.next(), it.next()) {
                if let Ok(n) = v.parse::<u64>() {
                    cur.insert(k.to_string(), n);
                }
            }
        }
    }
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
}
