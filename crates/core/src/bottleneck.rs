//! Live bottleneck engine: compare observed transfers against device ceilings.
//!
//! RULES (Drew, 12-11 — keep verbatim):
//! - PCIe is FULL-DUPLEX: GPU links are evaluated PER DIRECTION as max(rx, tx)
//!   against the link ceiling, so a balanced bidirectional transfer does not
//!   false-flag at 50% per direction.
//! - NVMe NAND controllers SHARE internal bandwidth: there, read+write are
//!   SUMMED against ~85% of the link ceiling (practical sustained fraction).
use crate::types::{BottleneckHit, Snapshot};

/// Effective unidirectional ceiling MB/s per PCIe gen x lanes
/// (128b/130b encoding: Gen3 ≈ 984.6 MB/s/lane, doubling per gen).
pub fn pcie_ceiling_mbs(gen: u32, width: u32) -> f64 {
    let per_lane = match gen {
        1 => 250.0,
        2 => 500.0,
        3 => 984.6,
        4 => 1969.0,
        5 => 3938.0,
        6 => 7563.0,
        _ => return 0.0,
    };
    per_lane * width as f64
}

/// "Gen3 x4" -> (3, 4)
pub fn parse_link(link: &str) -> (u32, u32) {
    let gen = link
        .strip_prefix("Gen")
        .and_then(|r| {
            r.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .ok()
        })
        .unwrap_or(0);
    let width = link
        .split('x')
        .nth(1)
        .map(|r| {
            r.trim()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
        })
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (gen, width)
}

/// Counter-wrap guard (Drew 12-11, live P100 run): a single PCIe sample above
/// this fraction of the link's PHYSICAL ceiling is impossible — it is a
/// wrapped/garbage counter read (209.45 GB/s = 1330% of a Gen3 x16 link was
/// observed via the legacy 20 ms-window nvmlDeviceGetPcieThroughput). Such
/// samples are dropped (zeroed) so they can never hijack the bottleneck
/// banner. The cumulative NVML field counters (collect/nvml.rs) are the
/// primary defense; this clamp is the source-agnostic backstop.
pub const PCIE_CLAMP_FACTOR: f64 = 1.15;

/// Returns (rx, tx, dropped). `dropped` is true when either rate exceeded the
/// clamp ceiling and was zeroed.
pub fn clamp_pcie_rates(rx: f64, tx: f64, ceiling_mbs: f64) -> (f64, f64, bool) {
    if ceiling_mbs > 0.0
        && (rx > ceiling_mbs * PCIE_CLAMP_FACTOR || tx > ceiling_mbs * PCIE_CLAMP_FACTOR)
    {
        (0.0, 0.0, true)
    } else {
        (rx, tx, false)
    }
}

pub fn evaluate(snap: &Snapshot) -> (Vec<BottleneckHit>, String) {
    let mut hits: Vec<BottleneckHit> = Vec::new();

    // --- GPU PCIe: per-direction max(rx,tx) vs ceiling (Drew's full-duplex rule) ---
    for g in &snap.gpus {
        let (gen, width) = parse_link(&g.pcie_link);
        let ceiling = pcie_ceiling_mbs(gen, width);
        if ceiling > 0.0 {
            let (dir, rate) = if g.pcie_rx_mbs >= g.pcie_tx_mbs {
                ("RX", g.pcie_rx_mbs)
            } else {
                ("TX", g.pcie_tx_mbs)
            };
            let pct = rate / ceiling * 100.0;
            if pct >= 80.0 {
                hits.push(BottleneckHit {
                    score: (pct / 100.0).min(1.5),
                    text: format!(
                        "PCIe {} {} saturated on GPU{} ({:.0}% link)",
                        g.pcie_link, dir, g.index, pct
                    ),
                });
            }
        }
        let t = &g.throttle;
        // sw-power-cap is how a healthy GPU behaves under full load (it boosts
        // until it meets its power limit), so it is reported as a limit, not as
        // a throttle fault. Below 50% load it is not what is holding work back.
        if t.contains("power-cap") && g.sm_util_pct >= 50 {
            hits.push(BottleneckHit {
                score: 0.65,
                text: format!("GPU{} at power limit ({:.0}/{:.0} W)", g.index, g.power_w, g.power_limit_w),
            });
        }
        if crate::theme::is_real_throttle(t) {
            hits.push(BottleneckHit {
                score: 0.9,
                text: format!("GPU{} throttled ({t})", g.index),
            });
        }
        if g.sm_util_pct >= 95 && g.mem_util_pct < 85 {
            // A GPU at 99% used to read "Idle" unless its memory was busy too.
            hits.push(BottleneckHit {
                score: 0.6,
                text: format!("GPU{} compute bound (SM {}%)", g.index, g.sm_util_pct),
            });
        }
        if g.sm_util_pct >= 92 && g.mem_util_pct >= 85 {
            hits.push(BottleneckHit {
                score: 0.7,
                text: format!(
                    "GPU{} compute+HBM bound (SM {}%, mem {}%)",
                    g.index, g.sm_util_pct, g.mem_util_pct
                ),
            });
        }
    }

    // --- Storage: SUM read+write vs ~85% of link ceiling (shared NAND internals) ---
    for d in &snap.disks {
        let (gen, width) = parse_link(&d.link);
        let ceiling = pcie_ceiling_mbs(gen, width);
        if ceiling > 0.0 {
            let total = d.read_mbs + d.write_mbs;
            let pct = total / (ceiling * 0.85) * 100.0;
            if pct >= 100.0 {
                hits.push(BottleneckHit {
                    score: (pct / 100.0).min(1.5),
                    text: format!("{} read/write bound ({:.0}% of practical link)", d.dev, pct),
                });
            }
        }
        if d.await_ms >= 25.0 && d.util_pct >= 90.0 {
            hits.push(BottleneckHit {
                score: 0.8,
                text: format!(
                    "{} queue/latency bound (await {:.0} ms, util {:.0}%)",
                    d.dev, d.await_ms, d.util_pct
                ),
            });
        }
    }

    // --- Memory / CPU / IO PSI stalls ---
    let m = &snap.memory;
    if m.psi_full_avg10 >= 5.0 {
        hits.push(BottleneckHit {
            score: (m.psi_full_avg10 / 20.0).min(1.5),
            text: format!("Host RAM stall (PSI full {:.1}%)", m.psi_full_avg10),
        });
    } else if m.psi_some_avg10 >= 25.0 {
        hits.push(BottleneckHit {
            score: (m.psi_some_avg10 / 50.0).min(1.0),
            text: format!("Host RAM pressure (PSI some {:.1}%)", m.psi_some_avg10),
        });
    }
    let c = &snap.cpu;
    // System-wide PSI "full" is undefined for CPU and the kernel always reports 0
    // (Documentation/accounting/psi.rst), so it cannot be used here. Judge by
    // utilization, with PSI "some" (tasks waiting for a core) as corroboration.
    let util = c.total_pct();
    if util >= 95.0 || (util >= 80.0 && c.psi_some_avg10 >= 25.0) {
        hits.push(BottleneckHit {
            score: 0.85,
            text: format!(
                "CPU saturated ({:.0}% of {} threads, PSI some {:.0}%)",
                util,
                c.per_core_pct.len(),
                c.psi_some_avg10
            ),
        });
    }
    if c.io_psi_full_avg10 >= 10.0 {
        hits.push(BottleneckHit {
            score: 0.85,
            text: format!("I/O stall (PSI io full {:.1}%)", c.io_psi_full_avg10),
        });
    }

    // --- Active PCIe AER (Drew 12-11): crimson strictly for ACTIVE errors —
    // uncorrectable delta > 0. Below-max links are informational (lane table),
    // never banner-worthy by themselves (bifurcation / ASPM downclocking). ---
    for l in &snap.lanes {
        if l.aer_uncorrectable > 0 {
            hits.push(BottleneckHit {
                score: 1.0,
                text: format!(
                    "PCIe AER uncorrectable on {} ({})",
                    l.bdf, l.device
                ),
            });
        }
    }

    // --- NIC link saturation (per direction, full-duplex rule applies) ---
    for n in &snap.nets {
        if n.speed_mbps > 0 && n.up {
            let ceiling_mbs = n.speed_mbps as f64 / 8.0; // Mbit/s -> MB/s
            let pct = n.rx_mbs.max(n.tx_mbs) / ceiling_mbs * 100.0;
            if pct >= 90.0 {
                hits.push(BottleneckHit {
                    score: (pct / 100.0).min(1.5),
                    text: format!("NIC {} link saturated ({:.0}%)", n.iface, pct),
                });
            }
        }
    }

    // DDR rule: DISABLED in M1 — no amd_df/uncore PMU on this kernel and
    // perf_event_paranoid=4 gates it anyway. M2 wires the STREAM-measured
    // ceiling, then compares aggregate churn against measured peak.

    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    hits.truncate(2);
    let banner = if hits.is_empty() {
        "Idle / Unconstrained".to_string()
    } else {
        hits.iter()
            .map(|h| h.text.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    };
    (hits, banner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;

    #[test]
    fn ceilings() {
        assert!((pcie_ceiling_mbs(3, 16) - 15753.6).abs() < 1.0);
        assert!((pcie_ceiling_mbs(3, 4) - 3938.4).abs() < 1.0);
        assert!((pcie_ceiling_mbs(4, 16) - 31504.0).abs() < 1.0);
        assert_eq!(pcie_ceiling_mbs(0, 16), 0.0);
    }

    #[test]
    fn link_parsing() {
        assert_eq!(parse_link("Gen3 x4"), (3, 4));
        assert_eq!(parse_link("Gen4 x16"), (4, 16));
        assert_eq!(parse_link("n/a"), (0, 0));
    }

    fn empty_snap() -> Snapshot {
        Snapshot {
            interval_ms: 500,
            ..Default::default()
        }
    }

    #[test]
    fn idle_banner() {
        let s = empty_snap();
        let (hits, banner) = evaluate(&s);
        assert!(hits.is_empty());
        assert_eq!(banner, "Idle / Unconstrained");
    }

    #[test]
    fn gpu_pcie_per_direction_not_summed() {
        // Drew's rule: 50% RX + 50% TX on Gen3 x16 must NOT flag (sum would be 100%).
        let mut s = empty_snap();
        s.gpus.push(GpuSample {
            index: 2,
            pcie_link: "Gen3 x16".into(),
            pcie_rx_mbs: 7800.0, // ~50% of 15753
            pcie_tx_mbs: 7800.0,
            ..Default::default()
        });
        let (hits, _) = evaluate(&s);
        assert!(hits.is_empty(), "balanced bidirectional must not false-flag");

        // 85% one direction MUST flag.
        let mut s2 = empty_snap();
        s2.gpus.push(GpuSample {
            index: 2,
            pcie_link: "Gen3 x16".into(),
            pcie_rx_mbs: 13400.0,
            pcie_tx_mbs: 100.0,
            ..Default::default()
        });
        let (hits2, banner2) = evaluate(&s2);
        assert_eq!(hits2.len(), 1);
        assert!(banner2.contains("RX saturated on GPU2"));
    }

    #[test]
    fn nvme_summed_vs_practical_ceiling() {
        // Gen3 x4: ceiling 3938 MB/s, practical 85% = 3348. Sum 3000 -> no flag.
        let mut s = empty_snap();
        s.disks.push(DiskSample {
            dev: "nvme0n1".into(),
            link: "Gen3 x4".into(),
            read_mbs: 1500.0,
            write_mbs: 1500.0,
            ..Default::default()
        });
        let (hits, _) = evaluate(&s);
        assert!(hits.is_empty());
        // Sum 3400 -> flags.
        let mut s2 = empty_snap();
        s2.disks.push(DiskSample {
            dev: "nvme0n1".into(),
            link: "Gen3 x4".into(),
            read_mbs: 2000.0,
            write_mbs: 1400.0,
            ..Default::default()
        });
        let (hits2, banner2) = evaluate(&s2);
        assert_eq!(hits2.len(), 1);
        assert!(banner2.contains("nvme0n1 read/write bound"));
    }

    #[test]
    fn aer_uncorrectable_is_critical() {
        let mut s = empty_snap();
        s.lanes.push(PcieLane {
            bdf: "0000:41:00.0".into(),
            kind: "GPU".into(),
            device: "V100".into(),
            aer_uncorrectable: 2,
            ..Default::default()
        });
        let (hits, banner) = evaluate(&s);
        assert_eq!(hits.len(), 1);
        assert!(banner.contains("AER uncorrectable"));
        // below-max alone is NOT a hit (informational per Drew 12-11)
        let mut s2 = empty_snap();
        s2.lanes.push(PcieLane {
            bdf: "0000:42:00.0".into(),
            kind: "GPU".into(),
            below_max: true,
            ..Default::default()
        });
        let (hits2, _) = evaluate(&s2);
        assert!(hits2.is_empty());
    }

    #[test]
    fn psi_and_throttle() {
        let mut s = empty_snap();
        s.memory.psi_full_avg10 = 12.0;
        s.gpus.push(GpuSample {
            index: 1,
            throttle: "hw-thermal".into(),
            ..Default::default()
        });
        let (hits, banner) = evaluate(&s);
        assert_eq!(hits.len(), 2); // top-2 cap
        assert!(banner.contains("GPU1 throttled"));
        assert!(banner.contains("Host RAM stall"));
    }

    #[test]
    fn pcie_wrap_clamp() {
        // Gen3 x16 = 15753.6 MB/s; clamp at 115% = 18116.6
        let ceil = pcie_ceiling_mbs(3, 16);
        // The live P100 spike: 209.45 GB/s -> dropped, zeroed.
        let (rx, tx, dropped) = clamp_pcie_rates(209_450.0, 12.0, ceil);
        assert!(dropped);
        assert_eq!((rx, tx), (0.0, 0.0));
        // Just under the clamp passes through untouched.
        let (rx, _, dropped) = clamp_pcie_rates(18_000.0, 5.0, ceil);
        assert!(!dropped);
        assert_eq!(rx, 18_000.0);
        // Unknown ceiling (0) never drops — nothing to clamp against.
        let (rx, _, dropped) = clamp_pcie_rates(1e9, 0.0, 0.0);
        assert!(!dropped);
        assert_eq!(rx, 1e9);
        // Dropped sample must not flag the banner (the whole point).
        let mut s = empty_snap();
        s.gpus.push(GpuSample {
            index: 6,
            pcie_link: "Gen3 x16".into(),
            pcie_link_max: "Gen3 x16".into(),
            ..Default::default()
        });
        let (rx, tx, _) = clamp_pcie_rates(209_450.0, 0.0, ceil);
        s.gpus[0].pcie_rx_mbs = rx;
        s.gpus[0].pcie_tx_mbs = tx;
        let (hits, banner) = evaluate(&s);
        assert!(hits.is_empty(), "wrapped sample must not reach the banner");
        assert_eq!(banner, "Idle / Unconstrained");
    }

    fn nic(speed_mbps: u32, rx_mbs: f64) -> Snapshot {
        let mut s = empty_snap();
        s.nets.push(NetSample { iface: "eth0".into(), up: true, speed_mbps, rx_mbs, ..Default::default() });
        s
    }

    #[test]
    fn nic_line_rate_flags() {
        // 1 Gbit/s = 125 MB/s. The ceiling used to be 1000x too high.
        assert!(evaluate(&nic(1000, 118.0)).1.contains("eth0 link saturated"));
        assert!(evaluate(&nic(10_000, 1200.0)).1.contains("eth0 link saturated"));
        assert!(evaluate(&nic(1000, 60.0)).0.is_empty());
        assert!(evaluate(&nic(0, 500.0)).0.is_empty()); // speed unknown (Wi-Fi)
    }

    #[test]
    fn cpu_saturation_without_psi_full() {
        let mut s = empty_snap();
        s.cpu.per_core_pct = vec![100.0; 8];
        s.cpu.psi_some_avg10 = 88.0;
        assert!(evaluate(&s).1.contains("CPU saturated"));
        // busy but nobody is waiting
        s.cpu.per_core_pct = vec![85.0; 8];
        s.cpu.psi_some_avg10 = 2.0;
        assert!(evaluate(&s).0.is_empty());
        // one pegged core out of eight is not a saturated CPU
        s.cpu.per_core_pct = vec![0.0; 8];
        s.cpu.per_core_pct[0] = 100.0;
        assert!(evaluate(&s).0.is_empty());
    }

    #[test]
    fn power_limit_is_not_a_throttle_fault() {
        let gpu = |throttle: &str, util| {
            let mut s = empty_snap();
            s.gpus.push(GpuSample {
                throttle: throttle.into(),
                sm_util_pct: util,
                power_w: 249.0,
                power_limit_w: 250.0,
                ..Default::default()
            });
            evaluate(&s).1
        };
        let b = gpu("sw-power-cap", 90);
        assert!(b.contains("at power limit (249/250 W)") && !b.contains("throttled"), "{b}");
        assert_eq!(gpu("sw-power-cap", 5), "Idle / Unconstrained");
        assert!(gpu("sw-power-cap,hw-thermal", 90).contains("GPU0 throttled"));
        assert!(gpu("", 99).contains("GPU0 compute bound"));
    }
}
