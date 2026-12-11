//! CPU collector: /proc/stat deltas (per-core %), avg MHz, loadavg, ctxt/s,
//! PSI cpu+io, k10temp package temp.
use std::fs;

use crate::collect::memory::psi_avg10;
use crate::types::CpuSample;

const N: usize = 8; // user nice system idle iowait irq softirq steal
const IDLE: usize = 3;
const IOWAIT: usize = 4;

#[derive(Clone, Debug, Default)]
pub struct CpuCounters {
    pub per_core: Vec<[u64; N]>,
    pub ctxt: u64,
    /// avg-MHz cache: /proc/cpuinfo is 76 KB on a 48-thread EPYC and parsing
    /// it every tick measured 1.4 ms — cache 2 s (clock display granularity).
    pub mhz: f32,
    pub mhz_ts_ms: u128,
}

const MHZ_CACHE_MS: u128 = 2_000;

pub fn parse_stat(content: &str) -> CpuCounters {
    let mut c = CpuCounters::default();
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("cpu") {
            if rest.starts_with(' ') {
                continue; // aggregate "cpu " line — we track per-core
            }
            let mut it = rest.split_whitespace();
            it.next(); // skip the "cpuN" core number token
            let f: Vec<u64> = it.filter_map(|x| x.parse().ok()).take(N).collect();
            if f.len() == N {
                c.per_core.push(f.try_into().unwrap());
            }
        } else if let Some(rest) = line.strip_prefix("ctxt") {
            if let Some(v) = rest.trim().split_whitespace().next() {
                c.ctxt = v.parse().unwrap_or(0);
            }
        }
    }
    c
}

fn core_pct(p: [u64; N], c: [u64; N]) -> f32 {
    let mut total = 0u64;
    let mut idle = 0u64;
    for i in 0..N {
        let d = c[i].saturating_sub(p[i]);
        total += d;
        if i == IDLE || i == IOWAIT {
            idle += d;
        }
    }
    if total == 0 {
        0.0
    } else {
        (1.0 - idle as f64 / total as f64) as f32 * 100.0
    }
}

fn loadavg() -> (f64, f64, f64) {
    fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|c| {
            let f: Vec<&str> = c.split_whitespace().take(3).collect();
            if f.len() == 3 {
                Some((
                    f[0].parse().unwrap_or(0.0),
                    f[1].parse().unwrap_or(0.0),
                    f[2].parse().unwrap_or(0.0),
                ))
            } else {
                None
            }
        })
        .unwrap_or((0.0, 0.0, 0.0))
}

pub fn avg_mhz() -> f32 {
    let c = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let (mut sum, mut n) = (0.0f64, 0u32);
    for line in c.lines() {
        if let Some(rest) = line.strip_prefix("cpu MHz") {
            if let Some(v) = rest.split(':').nth(1).and_then(|v| v.trim().parse::<f64>().ok()) {
                sum += v;
                n += 1;
            }
        }
    }
    if n > 0 {
        (sum / n as f64) as f32
    } else {
        0.0
    }
}

pub fn sample(
    prev: &Option<CpuCounters>,
    interval_ms: u64,
    pkg_temp: Option<i32>,
    now_ms: u128,
) -> (CpuSample, CpuCounters) {
    let content = fs::read_to_string("/proc/stat").unwrap_or_default();
    let mut cur = parse_stat(&content);
    let mut per_core_pct = Vec::new();
    if let Some(p) = prev.as_ref() {
        for (i, c) in cur.per_core.iter().enumerate() {
            per_core_pct.push(match p.per_core.get(i) {
                Some(pc) => core_pct(*pc, *c),
                None => 0.0,
            });
        }
    }
    let (l1, l5, l15) = loadavg();
    let secs = (interval_ms as f64) / 1000.0;
    let ctxt_ps = prev
        .as_ref()
        .map(|p| (cur.ctxt.saturating_sub(p.ctxt)) as f64 / secs.max(0.001))
        .unwrap_or(0.0);
    let (cpu_some, cpu_full) = psi_avg10("/proc/pressure/cpu");
    let (io_some, io_full) = psi_avg10("/proc/pressure/io");
    // avg MHz: 2 s TTL (see CpuCounters).
    let (mhz, mhz_ts) = match prev.as_ref() {
        Some(p) if p.mhz_ts_ms > 0 && now_ms.saturating_sub(p.mhz_ts_ms) < MHZ_CACHE_MS => {
            (p.mhz, p.mhz_ts_ms)
        }
        _ => (avg_mhz(), now_ms),
    };
    cur.mhz = mhz;
    cur.mhz_ts_ms = mhz_ts;
    let s = CpuSample {
        per_core_pct,
        avg_mhz: mhz,
        pkg_temp_c: pkg_temp.unwrap_or(crate::units::TEMP_NA),
        load_1: l1,
        load_5: l5,
        load_15: l15,
        ctxt_ps,
        psi_some_avg10: cpu_some,
        psi_full_avg10: cpu_full,
        io_psi_some_avg10: io_some,
        io_psi_full_avg10: io_full,
    };
    (s, cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_aggregate_and_cores() {
        let s = "cpu  100 0 50 800 10 0 5 0 0 0\ncpu0 50 0 25 400 5 0 2 0 0 0\nctxt 12345\nbtime 100\n";
        let c = parse_stat(s);
        assert_eq!(c.per_core.len(), 1);
        assert_eq!(c.per_core[0][0], 50);
        assert_eq!(c.ctxt, 12345);
    }

    #[test]
    fn core_pct_math() {
        let p = [100, 0, 50, 800, 10, 0, 5, 0];
        // deltas: user+50 sys+20 idle+60 iowait+10 softirq+10 steal+50 => total 200, idle 70 => 65% busy
        let c = [150, 0, 70, 860, 20, 0, 15, 50];
        assert!((core_pct(p, c) - 65.0).abs() < 0.01);
        assert_eq!(core_pct(p, p), 0.0);
    }
}
