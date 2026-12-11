/// hwmon temperature scan: NVMe controller temps + CPU package temp (k10temp/coretemp).
/// All readable without root on this kernel.
///
/// NOTE (measured 12-11): some hwmon sensors are SLOW to read on this kernel —
/// NVMe temp1_input measured 0.7-1.1 ms per read. The collector caches the
/// whole scan for 2 s (temperature display granularity); temps change on the
/// scale of seconds, not milliseconds.
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Clone)]
pub struct HwmonScan {
    /// "nvme0" -> deg C
    pub nvme: HashMap<String, i32>,
    /// CPU package temp (k10temp temp1_input = Tctl/Tdie), None if absent.
    pub cpu_pkg: Option<i32>,
}

pub fn scan() -> HwmonScan {
    let mut out = HwmonScan {
        nvme: HashMap::new(),
        cpu_pkg: None,
    };
    let Ok(entries) = fs::read_dir("/sys/class/hwmon") else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = fs::read_to_string(p.join("name"))
            .unwrap_or_default()
            .trim()
            .to_string();
        // temp1_input is millidegrees C; prefer it, fall back to first temp*_input.
        let mut c: Option<i32> = None;
        if let Ok(s) = fs::read_to_string(p.join("temp1_input")) {
            if let Ok(milli) = s.trim().parse::<i64>() {
                c = Some((milli / 1000) as i32);
            }
        }
        if c.is_none() {
            if let Ok(sub) = fs::read_dir(&p) {
                for t in sub.flatten() {
                    let fn_ = t.file_name().to_string_lossy().to_string();
                    if fn_.starts_with("temp") && fn_.ends_with("_input") {
                        if let Ok(s) = fs::read_to_string(t.path()) {
                            if let Ok(milli) = s.trim().parse::<i64>() {
                                c = Some((milli / 1000) as i32);
                                break;
                            }
                        }
                    }
                }
            }
        }
        let Some(c) = c else { continue };
        match name.as_str() {
            "nvme" => {
                if let Some(id) = hwmon_nvme_id(&p) {
                    out.nvme.entry(id).or_insert(c);
                }
            }
            "k10temp" | "coretemp" | "k8temp" => {
                out.cpu_pkg.get_or_insert(c);
            }
            _ => {}
        }
    }
    out
}

/// Resolve which nvme controller a hwmon dir belongs to: "nvme0", "nvme1", ...
fn hwmon_nvme_id(hwmon_dir: &Path) -> Option<String> {
    let target = fs::read_link(hwmon_dir.join("device")).ok()?;
    let s = target.to_string_lossy().to_string();
    if let Some(id) = extract_nvme_id(&s) {
        return Some(id);
    }
    // Target may be the raw PCI function; its nvme/ subdir holds the controller.
    let nvme_dir = Path::new(&s).join("nvme");
    if let Ok(sub) = fs::read_dir(&nvme_dir) {
        for e in sub.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with("nvme") {
                return Some(n);
            }
        }
    }
    None
}

fn extract_nvme_id(s: &str) -> Option<String> {
    for part in s.split('/') {
        let b = part.as_bytes();
        if b.starts_with(b"nvme") && b.len() > 4 {
            if b[4..].iter().all(|c| c.is_ascii_digit()) {
                return Some(part.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_nvme_from_paths() {
        assert_eq!(extract_nvme_id("/sys/devices/pci0000:00/nvme/nvme0"), Some("nvme0".into()));
        assert_eq!(extract_nvme_id("/sys/class/nvme/nvme1"), Some("nvme1".into()));
        assert_eq!(extract_nvme_id("/sys/bus/pci/devices/0000:41:00.0"), None);
    }
}
