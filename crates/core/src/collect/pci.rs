//! PCIe lane map: auto-discovered high-bandwidth endpoints (GPU / NVMe / NIC classes)
//! with current-vs-max Gen x Width, NUMA node, AER counter deltas, and device names
//! joined from NVML (GPUs) / sysfs (NVMe models, NIC ifaces).
//!
//! CPU-cost control (Drew 12-11): the endpoint list and its static fields
//! (class/kind, NUMA, max link, device name) are cached and rescanned every
//! PCI_RESCAN_MS — hotplug is rare. Per tick only the moving parts are read:
//! current link speed/width + the three AER counter files per endpoint.
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::collect::storage::gen_from_gts;
use crate::types::PcieLane;

#[derive(Clone, Copy, Default)]
pub struct AerPrev {
    pub correctable: u64,
    pub uncorrectable: u64,
}

/// Cached static fields of one PCI endpoint (rescanned every PCI_RESCAN_MS).
#[derive(Default, Clone)]
pub struct LaneStatic {
    pub kind: String,
    pub device: String,
    pub numa: i32,
    pub max_gen: u32,
    pub max_width: u32,
}

const PCI_RESCAN_MS: u128 = 30_000;

/// sysfs class file is "0x030200"-style: base<<16 | subclass<<8 | progif.
pub fn class_kind(class_hex: &str) -> &'static str {
    let v = u32::from_str_radix(class_hex.trim().trim_start_matches("0x"), 16).unwrap_or(0);
    let base = (v >> 16) & 0xff;
    let subclass = (v >> 8) & 0xff;
    match base {
        0x02 => "NIC",
        0x03 => "GPU",
        0x01 if subclass == 0x08 => "NVMe",
        _ => "Other",
    }
}

/// AER sysfs files list "CounterName value" lines; summing numeric tokens is
/// format-robust.
fn aer_sum(p: &Path) -> u64 {
    fs::read_to_string(p)
        .map(|c| {
            c.split_whitespace()
                .filter_map(|t| t.parse::<u64>().ok())
                .sum()
        })
        .unwrap_or(0)
}

/// Compare bandwidth, not gen*width: Gen3 x8 is half of Gen4 x8 although 3*8 is
/// 75% of 4*8, and Gen2 x8 is slower than Gen4 x4 although 2*8 == 4*4.
pub fn is_below_max(gen: u32, width: u32, max_gen: u32, max_width: u32) -> bool {
    use crate::bottleneck::pcie_ceiling_mbs;
    max_gen > 0
        && max_width > 0
        && pcie_ceiling_mbs(gen, width) < pcie_ceiling_mbs(max_gen, max_width) * 0.99
}

fn width_of(s: &str) -> u32 {
    s.trim().trim_start_matches('x').parse().unwrap_or(0)
}

fn device_name(p: &Path, kind: &str, gpu_names: &HashMap<String, String>, bdf: &str) -> String {
    match kind {
        // gpu_names keys are lowercased at construction; sysfs bdf is lowercase.
        "GPU" => gpu_names.get(&bdf.to_lowercase()).cloned().unwrap_or_else(|| "GPU".into()),
        "NVMe" => {
            if let Ok(sub) = fs::read_dir(p.join("nvme")) {
                for e in sub.flatten() {
                    let n = e.file_name().to_string_lossy().to_string();
                    if let Ok(m) = fs::read_to_string(format!("/sys/class/nvme/{n}/model")) {
                        let m = m.trim().to_string();
                        if !m.is_empty() {
                            return m;
                        }
                    }
                    return n;
                }
            }
            "NVMe".into()
        }
        "NIC" => {
            if let Ok(sub) = fs::read_dir(p.join("net")) {
                if let Some(e) = sub.flatten().next() {
                    let n = e.file_name().to_string_lossy().to_string();
                    let sp: u32 = fs::read_to_string(format!("/sys/class/net/{n}/speed"))
                        .ok()
                        .and_then(|s| s.trim().parse().ok())
                        .unwrap_or(0);
                    return if sp >= 10_000 {
                        format!("{n} ({}G)", sp / 1000)
                    } else {
                        n
                    };
                }
            }
            "NIC".into()
        }
        _ => kind.into(),
    }
}

pub fn sample(
    prev_aer: &mut HashMap<String, AerPrev>,
    statics: &mut HashMap<String, LaneStatic>,
    scan_ms: &mut u128,
    gpu_names: &HashMap<String, String>,
    now_ms: u128,
) -> (Vec<PcieLane>, HashMap<String, AerPrev>) {
    let mut out = Vec::new();
    let mut cur = HashMap::new();

    // --- rescan the endpoint list + static fields when stale ---
    if statics.is_empty() || now_ms.saturating_sub(*scan_ms) >= PCI_RESCAN_MS {
        *scan_ms = now_ms;
        let mut fresh: HashMap<String, LaneStatic> = HashMap::new();
        if let Ok(entries) = fs::read_dir("/sys/bus/pci/devices") {
            for e in entries.flatten() {
                let bdf = e.file_name().to_string_lossy().to_string();
                let p = e.path();
                let class = fs::read_to_string(p.join("class")).unwrap_or_default();
                let kind = class_kind(&class);
                if kind == "Other" {
                    continue; // bridges/roots/etc are not endpoints
                }
                let cur_s =
                    fs::read_to_string(p.join("current_link_speed")).unwrap_or_default();
                if cur_s.trim().is_empty() {
                    continue; // no link info exposed
                }
                let max_s = fs::read_to_string(p.join("max_link_speed")).unwrap_or_default();
                let max_w = fs::read_to_string(p.join("max_link_width")).unwrap_or_default();
                let numa = fs::read_to_string(p.join("numa_node"))
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .unwrap_or(-1);
                let device = device_name(&p, kind, gpu_names, &bdf);
                fresh.insert(
                    bdf,
                    LaneStatic {
                        kind: kind.to_string(),
                        device,
                        numa,
                        max_gen: gen_from_gts(&max_s),
                        max_width: width_of(&max_w),
                    },
                );
            }
        }
        *statics = fresh;
    }

    // --- per tick: moving parts only (current link + AER deltas) ---
    let base = PathBuf::from("/sys/bus/pci/devices");
    for (bdf, st) in statics.iter() {
        let p = base.join(bdf);
        let cur_s = fs::read_to_string(p.join("current_link_speed")).unwrap_or_default();
        if cur_s.trim().is_empty() {
            continue; // device gone or link info vanished; rescan will drop it
        }
        let cur_w = fs::read_to_string(p.join("current_link_width")).unwrap_or_default();
        let corr = aer_sum(&p.join("aer_dev_correctable"));
        let unc = aer_sum(&p.join("aer_dev_nonfatal")) + aer_sum(&p.join("aer_dev_fatal"));
        // First sight of a device is the baseline: errors logged earlier in this
        // boot are history, not an ACTIVE fault.
        let pa = prev_aer.get(bdf).copied().unwrap_or(AerPrev {
            correctable: corr,
            uncorrectable: unc,
        });
        cur.insert(
            bdf.clone(),
            AerPrev {
                correctable: corr,
                uncorrectable: unc,
            },
        );
        let g = gen_from_gts(&cur_s);
        let w = width_of(&cur_w);
        let below = is_below_max(g, w, st.max_gen, st.max_width);
        out.push(PcieLane {
            aer_correctable: corr.saturating_sub(pa.correctable),
            aer_uncorrectable: unc.saturating_sub(pa.uncorrectable),
            bdf: bdf.clone(),
            cur_gen: g,
            cur_width: w,
            device: st.device.clone(),
            kind: st.kind.clone(),
            max_gen: st.max_gen,
            max_width: st.max_width,
            below_max: below,
            numa: st.numa,
        });
    }
    out.sort_by(|a, b| a.bdf.cmp(&b.bdf));
    (out, cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_classification() {
        assert_eq!(class_kind("0x030200"), "GPU"); // 3D controller
        assert_eq!(class_kind("0x030000"), "GPU"); // VGA
        assert_eq!(class_kind("0x010802"), "NVMe");
        assert_eq!(class_kind("0x010601"), "Other"); // SATA is not the NVMe subclass
        assert_eq!(class_kind("0x020000"), "NIC");
        assert_eq!(class_kind("0x060401"), "Other"); // PCIe bridge
    }

    #[test]
    fn below_max_logic() {
        // Gen4-capable device negotiated at Gen3 x4 -> below max
        assert!(is_below_max(3, 4, 4, 4));
        assert!(is_below_max(3, 4, 3, 8));
        assert!(!is_below_max(3, 4, 3, 4));
        assert!(is_below_max(2, 8, 4, 4)); // same gen*width, half the bandwidth
        assert!(!is_below_max(0, 0, 0, 0)); // unknown
    }
}
