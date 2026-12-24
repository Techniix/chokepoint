//! Storage collector: /proc/diskstats deltas -> MB/s, IOPS, await, queue depth, util%;
//! NVMe current-vs-max PCIe link; hwmon temps; mounts; models; mdstat presence.
use std::collections::HashMap;
use std::fs;

use crate::collect::hwmon::HwmonScan;
use crate::types::DiskSample;

#[derive(Clone, Copy, Default, Debug)]
pub struct DiskPrev {
    pub reads: u64,
    pub writes: u64,
    pub rsect: u64,
    pub wsect: u64,
    pub rtime: u64,
    pub wtime: u64,
    pub io_ticks: u64,
    pub inflight: u64, // gauge, refreshed each sample
}

/// Whole disks only (no partitions, no loop/ram).
pub fn is_tracked_disk(name: &str) -> bool {
    if name.starts_with("loop") || name.starts_with("ram") || name.starts_with("zram") {
        return false;
    }
    if name.starts_with("mmcblk") {
        // mmcblk0 whole; mmcblk0p1 partition; mmcblk0boot0 hardware boot area
        return name[6..].bytes().all(|b| b.is_ascii_digit());
    }
    if name.starts_with("nvme") {
        // nvme0n1 whole; nvme0n1p1 partition
        return !has_p_digit_suffix(name);
    }
    if name.starts_with("md") || name.starts_with("dm-") {
        return true;
    }
    if name.starts_with("sd") || name.starts_with("vd") || name.starts_with("xvd") {
        let rest = &name[if name.starts_with("xvd") { 3 } else { 2 }..];
        // sda whole, sda1 partition: rest must be all letters
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphabetic());
    }
    false
}

fn has_p_digit_suffix(name: &str) -> bool {
    let b = name.as_bytes();
    if b.len() < 2 {
        return false;
    }
    // last chars: p followed by >=1 digits
    let mut i = b.len();
    while i > 0 && b[i - 1].is_ascii_digit() {
        i -= 1;
    }
    i > 0 && b[i - 1] == b'p' && i < b.len()
}

pub fn parse_diskstats(content: &str) -> HashMap<String, DiskPrev> {
    let mut m = HashMap::new();
    for line in content.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 14 {
            continue;
        }
        let name = f[2];
        if !is_tracked_disk(name) {
            continue;
        }
        let g = |i: usize| f[i].parse::<u64>().unwrap_or(0);
        m.insert(
            name.to_string(),
            DiskPrev {
                reads: g(3),
                writes: g(7),
                rsect: g(5),
                wsect: g(9),
                rtime: g(6),
                wtime: g(10),
                io_ticks: g(12),
                inflight: g(11),
            },
        );
    }
    m
}

/// PCIe gen number from a sysfs link-speed string ("8.0 GT/s PCIe" -> 3).
pub fn gen_from_gts(s: &str) -> u32 {
    let head = s.split_whitespace().next().unwrap_or("");
    let v: f64 = head.parse().unwrap_or(0.0);
    match v {
        x if x >= 60.0 => 6,
        x if x >= 30.0 => 5,
        x if x >= 14.0 => 4,
        x if x >= 7.0 => 3,
        x if x >= 4.5 => 2,
        x if x >= 2.0 => 1,
        _ => 0,
    }
}

pub fn link_str(speed: &str, width: &str) -> String {
    let g = gen_from_gts(speed);
    let w: u32 = width
        .trim()
        .trim_start_matches('x')
        .parse()
        .unwrap_or(0);
    if g == 0 || w == 0 {
        "n/a".to_string()
    } else {
        format!("Gen{g} x{w}")
    }
}

/// "nvme0" -> (current link, max link), from /sys/class/nvme/*/device.
pub fn nvme_links() -> HashMap<String, (String, String)> {
    let mut m = HashMap::new();
    let Ok(entries) = fs::read_dir("/sys/class/nvme") else {
        return m;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let dev = e.path().join("device");
        let read = |f: &str| fs::read_to_string(dev.join(f)).unwrap_or_default();
        let cur_s = read("current_link_speed");
        let cur_w = read("current_link_width");
        if cur_s.trim().is_empty() {
            continue;
        }
        m.insert(
            name,
            (
                link_str(&cur_s, &cur_w),
                link_str(&read("max_link_speed"), &read("max_link_width")),
            ),
        );
    }
    m
}

/// /proc/mounts: device basename -> mountpoint (handles /dev/mapper/* too).
pub fn mount_map() -> HashMap<String, String> {
    let mut m = HashMap::new();
    if let Ok(c) = fs::read_to_string("/proc/mounts") {
        for line in c.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 2 {
                continue;
            }
            let Some(dev) = f[0]
                .strip_prefix("/dev/mapper/")
                .or_else(|| f[0].strip_prefix("/dev/"))
            else {
                continue;
            };
            // Bind mounts and btrfs subvolumes list one device many times; the
            // shortest path is the one worth showing ("/" over "/var/lib/...").
            let e = m.entry(dev.to_string()).or_insert_with(|| f[1].to_string());
            if f[1].len() < e.len() {
                *e = f[1].to_string();
            }
        }
    }
    m
}

/// Partition of `disk`? "sda1" of "sda", "nvme0n1p2" of "nvme0n1".
fn is_partition_of(part: &str, disk: &str) -> bool {
    let Some(rest) = part.strip_prefix(disk) else { return false };
    let digits = if disk.ends_with(|c: char| c.is_ascii_digit()) {
        match rest.strip_prefix('p') {
            Some(r) => r,
            None => return false,
        }
    } else {
        rest
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Disks are normally mounted through a partition, never as the bare device.
fn partition_mount(disk: &str, mounts: &HashMap<String, String>) -> Option<String> {
    mounts
        .iter()
        .filter(|(dev, _)| is_partition_of(dev, disk))
        .map(|(_, mp)| mp)
        .min_by_key(|mp| (mp.len(), (*mp).clone()))
        .cloned()
}

fn dm_name(dev: &str) -> Option<String> {
    fs::read_to_string(format!("/sys/block/{dev}/dm/name"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn model_of(dev: &str) -> String {
    for f in ["model", "vendor"] {
        if let Ok(s) = fs::read_to_string(format!("/sys/block/{dev}/device/{f}")) {
            let s = s.trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    String::new()
}

fn rotational(dev: &str) -> bool {
    fs::read_to_string(format!("/sys/block/{dev}/queue/rotational"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

fn controller_of(disk: &str) -> Option<String> {
    // nvme0n1 -> nvme0 ; nvme10n1 -> nvme10
    if let Some(rest) = disk.strip_prefix("nvme") {
        if let Some(pos) = rest.find('n') {
            return Some(format!("nvme{}", &rest[..pos]));
        }
    }
    None
}

/// Compute DiskSamples from a diskstats delta. Returns samples + the new prev map.
pub fn sample(
    prev: &mut HashMap<String, DiskPrev>,
    interval_ms: u64,
    hw: &HwmonScan,
) -> (Vec<DiskSample>, HashMap<String, DiskPrev>) {
    let content = fs::read_to_string("/proc/diskstats").unwrap_or_default();
    let cur = parse_diskstats(&content);
    let mounts = mount_map();
    let links = nvme_links();
    let secs = (interval_ms as f64) / 1000.0;
    let mut out = Vec::new();

    for (dev, c) in &cur {
        // No baseline yet: compare against itself (all zero) instead of against
        // 0, which reported the whole uptime's I/O as one tick's rate.
        let p = prev.get(dev).copied().unwrap_or(*c);
        let d_reads = c.reads.saturating_sub(p.reads);
        let d_writes = c.writes.saturating_sub(p.writes);
        let d_rsect = c.rsect.saturating_sub(p.rsect);
        let d_wsect = c.wsect.saturating_sub(p.wsect);
        let d_rtime = c.rtime.saturating_sub(p.rtime);
        let d_wtime = c.wtime.saturating_sub(p.wtime);
        let d_ticks = c.io_ticks.saturating_sub(p.io_ticks);

        let ctrl = controller_of(dev);
        let (link, link_max) = ctrl
            .as_ref()
            .and_then(|c| links.get(c))
            .cloned()
            .unwrap_or_default();
        let temp = ctrl
            .as_ref()
            .and_then(|c| hw.nvme.get(c))
            .copied()
            .unwrap_or(crate::units::TEMP_NA);

        let display = if dev.starts_with("dm-") {
            dm_name(dev).unwrap_or_else(|| dev.clone())
        } else {
            dev.clone()
        };
        let mount = mounts
            .get(&display)
            .cloned()
            .or_else(|| mounts.get(dev).cloned())
            .or_else(|| partition_mount(dev, &mounts))
            .unwrap_or_default();

        out.push(DiskSample {
            dev: display.clone(),
            model: model_of(dev),
            mount,
            read_mbs: (d_rsect as f64) * 512.0 / secs / 1e6,
            write_mbs: (d_wsect as f64) * 512.0 / secs / 1e6,
            read_iops: d_reads as f64 / secs,
            write_iops: d_writes as f64 / secs,
            await_ms: {
                let n = d_reads + d_writes;
                if n > 0 {
                    (d_rtime + d_wtime) as f64 / n as f64
                } else {
                    0.0
                }
            },
            queue_depth: c.inflight,
            util_pct: ((d_ticks as f64) / (interval_ms as f64) * 100.0).min(100.0),
            link,
            link_max,
            temp_c: temp,
            rotational: rotational(dev),
            stacked: dev.starts_with("dm-") || dev.starts_with("md"),
        });
    }
    out.sort_by(|a, b| a.dev.cmp(&b.dev));
    (out, cur)
}

/// mdstat presence (RAID visibility for the storage panel).
pub fn md_summary() -> Option<String> {
    let c = fs::read_to_string("/proc/mdstat").ok()?;
    let active: Vec<&str> = c
        .lines()
        .filter(|l| l.contains("raid") && !l.starts_with("Personalities"))
        .collect();
    if active.is_empty() {
        None
    } else {
        Some(active.join(" | "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_whole_disks_only() {
        assert!(is_tracked_disk("nvme0n1"));
        assert!(!is_tracked_disk("nvme0n1p1"));
        assert!(is_tracked_disk("sda"));
        assert!(!is_tracked_disk("sda1"));
        assert!(is_tracked_disk("vda"));
        assert!(is_tracked_disk("dm-0"));
        assert!(is_tracked_disk("md0"));
        assert!(!is_tracked_disk("loop0"));
        assert!(is_tracked_disk("mmcblk0"));
        assert!(!is_tracked_disk("mmcblk0p1"));
        assert!(!is_tracked_disk("mmcblk0boot0"));
    }

    #[test]
    fn mounts_found_through_partitions() {
        assert!(is_partition_of("sda1", "sda"));
        assert!(!is_partition_of("sdaa1", "sda"));
        assert!(is_partition_of("nvme0n1p2", "nvme0n1"));
        assert!(!is_partition_of("nvme0n12", "nvme0n1"));
        let m: HashMap<String, String> = [("nvme0n1p1", "/boot/efi"), ("nvme0n1p2", "/"), ("sda1", "/data")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        assert_eq!(partition_mount("nvme0n1", &m).as_deref(), Some("/"));
        assert_eq!(partition_mount("sda", &m).as_deref(), Some("/data"));
        assert_eq!(partition_mount("sdb", &m), None);
    }

    #[test]
    fn gen_parsing() {
        assert_eq!(gen_from_gts("8.0 GT/s PCIe"), 3);
        assert_eq!(gen_from_gts("16.0 GT/s PCIe"), 4);
        assert_eq!(gen_from_gts("2.5 GT/s"), 1);
        assert_eq!(gen_from_gts("32.0 GT/s PCIe"), 5);
        assert_eq!(gen_from_gts("n/a"), 0);
        assert_eq!(link_str("8.0 GT/s PCIe", "4"), "Gen3 x4");
        assert_eq!(link_str("", ""), "n/a");
    }

    #[test]
    fn diskstats_parse() {
        let line = " 259       0 nvme0n1 100 0 8000 50 200 0 16000 90 0 600 100 0 0 0 0 0 0";
        let m = parse_diskstats(line);
        let d = m.get("nvme0n1").unwrap();
        assert_eq!(d.reads, 100);
        assert_eq!(d.rsect, 8000);
        assert_eq!(d.writes, 200);
        assert_eq!(d.inflight, 0);
    }

    #[test]
    fn controller_extraction() {
        assert_eq!(controller_of("nvme0n1").as_deref(), Some("nvme0"));
        assert_eq!(controller_of("nvme1n1").as_deref(), Some("nvme1"));
        assert_eq!(controller_of("sda"), None);
    }
}
