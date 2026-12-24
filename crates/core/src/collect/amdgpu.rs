//! AMD GPUs through the amdgpu kernel driver's sysfs files. No library needed.
//!
//! What sysfs does not offer stays empty: PCIe byte rates (pcie_bw blocks for a
//! full second per read), throttle reasons and the per-process VRAM join.
use std::fs;
use std::path::{Path, PathBuf};

use crate::types::GpuSample;

const AMD_VENDOR: &str = "0x1002";

pub struct AmdCard {
    dev: PathBuf,
    hwmon: Option<PathBuf>,
    bdf: String,
    name: String,
}

fn text(p: &Path) -> Option<String> {
    fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn num(p: &Path) -> Option<u64> {
    text(p)?.parse().ok()
}

/// Marketing name from the pci.ids database, when the distribution ships one.
fn pci_ids_name(db: &str, device_id: &str) -> Option<String> {
    let want = device_id.trim_start_matches("0x").to_lowercase();
    let mut in_amd = false;
    for line in db.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            in_amd = line.starts_with("1002 ");
        } else if in_amd && !line.starts_with("\t\t") {
            if let Some((id, name)) = line.trim().split_once("  ") {
                if id == want {
                    // "Navi 31 [Radeon RX 7900 XT/7900 XTX]" -> the bracketed part
                    let short = name
                        .split_once('[')
                        .and_then(|(_, r)| r.split_once(']'))
                        .map(|(n, _)| n);
                    return Some(format!("AMD {}", short.unwrap_or(name)));
                }
            }
        }
    }
    None
}

/// Find amdgpu cards below `drm` (normally /sys/class/drm).
pub fn discover(drm: &Path) -> Vec<AmdCard> {
    let Ok(entries) = fs::read_dir(drm) else {
        return Vec::new();
    };
    let mut cards: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            // card0, card1 - not the connectors (card0-DP-1)
            let n = e.file_name().to_string_lossy().to_string();
            n.strip_prefix("card")
                .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|e| e.path().join("device"))
        .filter(|d| text(&d.join("vendor")).as_deref() == Some(AMD_VENDOR))
        .collect();
    if cards.is_empty() {
        return Vec::new();
    }
    cards.sort();
    let db = ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"]
        .iter()
        .find_map(|p| fs::read(p).ok())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    cards
        .into_iter()
        .map(|dev| {
            let id = text(&dev.join("device")).unwrap_or_default();
            let bdf = fs::read_to_string(dev.join("uevent"))
                .ok()
                .and_then(|u| {
                    u.lines()
                        .find_map(|l| l.strip_prefix("PCI_SLOT_NAME=").map(str::to_string))
                })
                .unwrap_or_default();
            let hwmon = fs::read_dir(dev.join("hwmon"))
                .ok()
                .and_then(|d| d.flatten().next())
                .map(|e| e.path());
            let name = text(&dev.join("product_name"))
                .or_else(|| pci_ids_name(&db, &id))
                .unwrap_or_else(|| format!("AMD GPU {id}"));
            AmdCard {
                dev,
                hwmon,
                bdf,
                name,
            }
        })
        .collect()
}

impl AmdCard {
    pub fn sample(&self, index: u32) -> GpuSample {
        let mut s = GpuSample {
            index,
            vendor: "AMD".into(),
            name: self.name.clone(),
            pci_bdf: self.bdf.clone(),
            temp_c: crate::units::TEMP_NA,
            power_w: -1.0,
            ..Default::default()
        };
        // Reading the sensors would wake a runtime-suspended laptop GPU, so a
        // monitor could keep it from ever sleeping.
        if text(&self.dev.join("power/runtime_status")).as_deref() == Some("suspended") {
            s.throttle = "suspended".into();
            return s;
        }
        let dev = |f: &str| num(&self.dev.join(f));
        let hw = |f: &str| self.hwmon.as_ref().and_then(|h| num(&h.join(f)));
        s.sm_util_pct = dev("gpu_busy_percent").unwrap_or(0) as u32;
        s.mem_util_pct = dev("mem_busy_percent").unwrap_or(0) as u32;
        s.vram_used = dev("mem_info_vram_used").unwrap_or(0);
        s.vram_total = dev("mem_info_vram_total").unwrap_or(0);
        if let Some(milli) = hw("temp1_input") {
            s.temp_c = (milli / 1000) as i32;
        }
        // Older chips report an average, newer ones an instantaneous value.
        if let Some(uw) = hw("power1_average").or_else(|| hw("power1_input")) {
            s.power_w = uw as f32 / 1e6;
        }
        s.power_limit_w = hw("power1_cap").unwrap_or(0) as f32 / 1e6;
        s.sm_clock_mhz = (hw("freq1_input").unwrap_or(0) / 1_000_000) as u32;
        s.mem_clock_mhz = (hw("freq2_input").unwrap_or(0) / 1_000_000) as u32;
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_fake_sysfs_tree() {
        let root = std::env::temp_dir().join(format!("cp_amd_{}", std::process::id()));
        let put = |p: &str, v: &str| {
            let f = root.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, v).unwrap();
        };
        put("card0/device/vendor", "0x10de\n"); // NVIDIA: not ours
        put("card1/device/vendor", "0x1002\n");
        put("card1/device/device", "0x744c\n");
        put("card1/device/product_name", "Radeon Test\n");
        put(
            "card1/device/uevent",
            "DRIVER=amdgpu\nPCI_SLOT_NAME=0000:03:00.0\n",
        );
        put("card1/device/gpu_busy_percent", "97\n");
        put("card1/device/mem_info_vram_used", "1073741824\n");
        put("card1/device/mem_info_vram_total", "17179869184\n");
        put("card1/device/hwmon/hwmon4/temp1_input", "61000\n");
        put("card1/device/hwmon/hwmon4/power1_average", "212000000\n");
        put("card1/device/hwmon/hwmon4/power1_cap", "300000000\n");
        put("card1/device/hwmon/hwmon4/freq1_input", "2450000000\n");
        put("card1-DP-1/device/vendor", "0x1002\n"); // connector
        let cards = discover(&root);
        assert_eq!(cards.len(), 1);
        let g = cards[0].sample(2);
        assert_eq!(
            (g.index, g.name.as_str(), g.pci_bdf.as_str()),
            (2, "Radeon Test", "0000:03:00.0")
        );
        assert_eq!(
            (g.sm_util_pct, g.vram_used >> 30, g.vram_total >> 30),
            (97, 1, 16)
        );
        assert_eq!(
            (g.temp_c, g.power_w, g.power_limit_w, g.sm_clock_mhz),
            (61, 212.0, 300.0, 2450)
        );
        put("card1/device/power/runtime_status", "suspended\n");
        assert_eq!(cards[0].sample(0).sm_util_pct, 0);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn names_from_pci_ids() {
        let db = "# c\n1001  Other\n\t744c  Wrong\n1002  AMD\n\t744c  Navi 31 [Radeon RX 7900 XT]\n\t\t1002 0e3b  Sub\n\t164e  Raphael\n";
        assert_eq!(
            pci_ids_name(db, "0x744c").as_deref(),
            Some("AMD Radeon RX 7900 XT")
        );
        assert_eq!(pci_ids_name(db, "0x164e").as_deref(), Some("AMD Raphael"));
        assert_eq!(pci_ids_name(db, "0xffff"), None);
    }
}
