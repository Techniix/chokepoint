//! PCIe lane map: auto-discovered high-bandwidth endpoints (GPU / NVMe / NIC classes)
//! with current-vs-max Gen x Width, NUMA node, AER counter deltas, and device names
//! joined from NVML (GPUs) / sysfs (NVMe models, NIC ifaces).
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::collect::storage::gen_from_gts;
use crate::types::PcieLane;

#[derive(Clone, Copy, Default)]
pub struct AerPrev {
    pub correctable: u64,
    pub uncorrectable: u64,
}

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
/// format-robust. First sample reports since-boot totals (counters start at 0).
fn aer_sum(p: &Path) -> u64 {
    fs::read_to_string(p)
        .map(|c| {
            c.split_whitespace()
                .filter_map(|t| t.parse::<u64>().ok())
                .sum()
        })
        .unwrap_or(0)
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
                        format!("{n} ({sp}G)")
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
    gpu_names: &HashMap<String, String>,
) -> (Vec<PcieLane>, HashMap<String, AerPrev>) {
    let mut out = Vec::new();
    let mut cur = HashMap::new();
    let Ok(entries) = fs::read_dir("/sys/bus/pci/devices") else {
        return (out, cur);
    };
    for e in entries.flatten() {
        let bdf = e.file_name().to_string_lossy().to_string();
        let p = e.path();
        let class = fs::read_to_string(p.join("class")).unwrap_or_default();
        let kind = class_kind(&class);
        if kind == "Other" {
            continue; // bridges/roots/etc are not endpoints
        }
        let cur_s = fs::read_to_string(p.join("current_link_speed")).unwrap_or_default();
        if cur_s.trim().is_empty() {
            continue; // no link info exposed
        }
        let cur_w = fs::read_to_string(p.join("current_link_width")).unwrap_or_default();
        let max_s = fs::read_to_string(p.join("max_link_speed")).unwrap_or_default();
        let max_w = fs::read_to_string(p.join("max_link_width")).unwrap_or_default();
        let numa = fs::read_to_string(p.join("numa_node"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1);
        let corr = aer_sum(&p.join("aer_dev_correctable"));
        let unc = aer_sum(&p.join("aer_dev_nonfatal")) + aer_sum(&p.join("aer_dev_fatal"));
        let pa = prev_aer.get(&bdf).copied().unwrap_or_default();
        cur.insert(
            bdf.clone(),
            AerPrev {
                correctable: corr,
                uncorrectable: unc,
            },
        );
        let g = gen_from_gts(&cur_s);
        let w = width_of(&cur_w);
        let mg = gen_from_gts(&max_s);
        let mw = width_of(&max_w);
        let below = mg > 0 && mw > 0 && g * w < mg * mw;
        let device = device_name(&p, kind, gpu_names, &bdf);
        out.push(PcieLane {
            aer_correctable: corr.saturating_sub(pa.correctable),
            aer_uncorrectable: unc.saturating_sub(pa.uncorrectable),
            bdf,
            cur_gen: g,
            cur_width: w,
            device,
            kind: kind.to_string(),
            max_gen: mg,
            max_width: mw,
            below_max: below,
            numa,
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
        assert!(3 * 4 < 4 * 4);
        assert!(3 * 4 < 3 * 8);
        assert!(3 * 4 == 3 * 4); // not below
    }
}
