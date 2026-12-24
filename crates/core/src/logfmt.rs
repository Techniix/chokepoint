//! Loggers: JSONL (one snapshot per line) + flat CSV summary, rolling size cap,
//! and one-shot Markdown+JSON hardware snapshots.
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::types::Snapshot;

/// One append-only file with a size cap. On exceed: <file> -> <file>.1
/// (replacing the previous roll), then start fresh.
struct RollingFile {
    w: BufWriter<File>,
    path: PathBuf,
    written: u64,
    max_bytes: u64,
    /// First line of every new file (CSV column names).
    header: Option<String>,
}

fn ensure_parent(p: &Path) {
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).ok();
        }
    }
}

impl RollingFile {
    fn open(path: &str, max_bytes: u64, header: Option<String>) -> std::io::Result<Self> {
        let path = PathBuf::from(path);
        ensure_parent(&path);
        let f = OpenOptions::new().create(true).append(true).open(&path)?;
        // Count what is already there: appending to a big file must still roll.
        let written = f.metadata().map(|m| m.len()).unwrap_or(0);
        let mut r = RollingFile { w: BufWriter::new(f), path, written, max_bytes, header };
        r.write_header()?;
        Ok(r)
    }

    fn write_header(&mut self) -> std::io::Result<()> {
        if self.written == 0 {
            if let Some(h) = &self.header {
                writeln!(self.w, "{h}")?;
                self.written = h.len() as u64 + 1;
            }
        }
        Ok(())
    }

    fn line(&mut self, line: &str) -> std::io::Result<()> {
        writeln!(self.w, "{line}")?;
        // Flush whole lines: Ctrl-C or a crash must not leave half a JSON object.
        self.w.flush()?;
        self.written += line.len() as u64 + 1;
        if self.max_bytes > 0 && self.written > self.max_bytes {
            std::fs::rename(&self.path, roll_path(&self.path))?;
            self.w = BufWriter::new(OpenOptions::new().create(true).append(true).open(&self.path)?);
            self.written = 0;
            self.write_header()?;
        }
        Ok(())
    }
}

pub struct Logger {
    jsonl: Option<RollingFile>,
    csv: Option<RollingFile>,
}

impl Logger {
    /// `max_mb` caps each file separately; 0 = unlimited.
    pub fn open(jsonl: Option<&str>, csv: Option<&str>, max_mb: u64) -> std::io::Result<Logger> {
        let max = max_mb.saturating_mul(1024 * 1024);
        Ok(Logger {
            jsonl: jsonl.map(|p| RollingFile::open(p, max, None)).transpose()?,
            csv: csv.map(|p| RollingFile::open(p, max, Some(csv_header()))).transpose()?,
        })
    }

    pub fn write(&mut self, snap: &Snapshot) -> std::io::Result<()> {
        if let Some(f) = self.jsonl.as_mut() {
            let line = serde_json::to_string(snap)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            f.line(&line)?;
        }
        if let Some(f) = self.csv.as_mut() {
            f.line(&csv_row(snap))?;
        }
        Ok(())
    }
}

fn roll_path(p: &Path) -> PathBuf {
    let mut rolled = p.as_os_str().to_os_string();
    rolled.push(".1");
    PathBuf::from(rolled)
}

fn csv_header() -> String {
    "ts_ms,load1,mem_avail_gb,shmem_gb,psi_mem_full,psi_cpu_full,psi_io_full,gpus,disks,banner".to_string()
}

fn csv_row(s: &Snapshot) -> String {
    let gpus = s
        .gpus
        .iter()
        .map(|g| {
            format!(
                "{}:{}%:{}%:{}MB",
                g.index,
                g.sm_util_pct,
                g.mem_util_pct,
                g.vram_used / 1_000_000
            )
        })
        .collect::<Vec<_>>()
        .join(";");
    let disks = s
        .disks
        .iter()
        .map(|d| format!("{}:{:.0}+{:.0}MB/s", d.dev, d.read_mbs, d.write_mbs))
        .collect::<Vec<_>>()
        .join(";");
    format!(
        "{},{:.2},{:.1},{:.1},{:.2},{:.2},{:.2},\"{gpus}\",\"{disks}\",\"{}\"",
        s.ts_ms,
        s.cpu.load_1,
        s.memory.available as f64 / 1e9,
        s.memory.shmem as f64 / 1e9,
        s.memory.psi_full_avg10,
        s.cpu.psi_full_avg10,
        s.cpu.io_psi_full_avg10,
        s.banner
    )
}

/// One-shot hardware snapshot: <base>.md (human) + <base>.json (machine).
pub fn write_snapshot_md(snap: &Snapshot, base: &str, unit: crate::units::TempUnit) -> std::io::Result<()> {
    let (y, m, d) = epoch_ymd(snap.ts_ms);
    let (hh, mm, ss) = epoch_hms(snap.ts_ms);
    let mut md = String::new();
    md.push_str(&format!(
        "# Chokepoint Hardware Snapshot — {y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} UTC\n\n"
    ));
    md.push_str(&format!(
        "**Host:** {} | **Kernel:** {} | **CPU:** {} ({} threads)\n\n",
        snap.host.hostname, snap.host.kernel, snap.host.cpu_model, snap.host.nproc
    ));
    if !snap.host.nvml_driver_version.is_empty() {
        md.push_str(&format!("**NVML driver:** {}\n\n", snap.host.nvml_driver_version));
    }
    md.push_str(&format!("**Bottleneck banner:** {}\n\n", snap.banner));

    md.push_str("## GPUs\n\n| # | Name | BDF | SM% | Mem% | VRAM | Temp | Pwr/Limit | Throttle | NVLink |\n|---|------|-----|-----|------|------|------|-----------|----------|--------|\n");
    for g in &snap.gpus {
        md.push_str(&format!(
            "| {} | {} | {} | {} | {} | {:.1}/{:.1} GB | {} | {:.0}/{:.0} W | {} | {}/{} |\n",
            g.index,
            g.name,
            g.pci_bdf,
            g.sm_util_pct,
            g.mem_util_pct,
            g.vram_used as f64 / 1e9,
            g.vram_total as f64 / 1e9,
            crate::units::fmt_temp(g.temp_c, unit),
            g.power_w,
            g.power_limit_w,
            if g.throttle.is_empty() { "-" } else { &g.throttle },
            g.nvlink_active,
            g.nvlink_total
        ));
    }

    md.push_str("\n## Storage\n\n| Dev | Mount | R MB/s | W MB/s | IOPS R/W | Await | QDepth | Util | Link | Temp |\n|-----|-------|--------|--------|----------|-------|--------|------|------|------|\n");
    for dsk in &snap.disks {
        md.push_str(&format!(
            "| {} | {} | {:.1} | {:.1} | {:.0}/{:.0} | {:.1} ms | {} | {:.0}% | {} | {} |\n",
            dsk.dev,
            if dsk.mount.is_empty() { "-" } else { &dsk.mount },
            dsk.read_mbs,
            dsk.write_mbs,
            dsk.read_iops,
            dsk.write_iops,
            dsk.await_ms,
            dsk.queue_depth,
            dsk.util_pct,
            if dsk.link.is_empty() { "-" } else { &dsk.link },
            crate::units::fmt_temp(dsk.temp_c, unit)
        ));
    }

    md.push_str("\n## PCIe lanes\n\n| BDF | Kind | Device | NUMA | Current | Max | Below max | AER corr/uncorr |\n|-----|------|--------|------|---------|-----|-----------|-----------------|\n");
    for l in &snap.lanes {
        md.push_str(&format!(
            "| {} | {} | {} | {} | Gen{} x{} | Gen{} x{} | {} | {}/{} |\n",
            l.bdf,
            l.kind,
            l.device,
            crate::units::fmt_numa(l.numa as i64),
            l.cur_gen,
            l.cur_width,
            l.max_gen,
            l.max_width,
            if l.below_max { "YES" } else { "no" },
            l.aer_correctable,
            l.aer_uncorrectable
        ));
    }

    md.push_str(&format!(
        "\n## Memory\n\nTotal {:.1} GB | Available {:.1} GB | Cached {:.1} GB | Shmem {:.1} GB | Dirty {:.0} MB | PSI some/full {:.2}/{:.2}% | NUMA nodes {}\n",
        snap.memory.total as f64 / 1e9,
        snap.memory.available as f64 / 1e9,
        snap.memory.cached as f64 / 1e9,
        snap.memory.shmem as f64 / 1e9,
        snap.memory.dirty_kb as f64 / 1024.0,
        snap.memory.psi_some_avg10,
        snap.memory.psi_full_avg10,
        snap.memory.numa_nodes
    ));
    md.push_str(&format!(
        "\n## CPU\n\nLoad {:.2} {:.2} {:.2} | avg {} MHz | pkg {} | ctxt/s {:.0} | PSI cpu {:.2}/{:.2}% io {:.2}/{:.2}%\n",
        snap.cpu.load_1,
        snap.cpu.load_5,
        snap.cpu.load_15,
        snap.cpu.avg_mhz,
        crate::units::fmt_temp(snap.cpu.pkg_temp_c, unit),
        snap.cpu.ctxt_ps,
        snap.cpu.psi_some_avg10,
        snap.cpu.psi_full_avg10,
        snap.cpu.io_psi_some_avg10,
        snap.cpu.io_psi_full_avg10
    ));

    if !snap.degraded.is_empty() {
        md.push_str("\n## Capability badges\n\n");
        for d in &snap.degraded {
            md.push_str(&format!("- {d}\n"));
        }
    }

    std::fs::write(format!("{base}.md"), md)?;
    std::fs::write(
        format!("{base}.json"),
        serde_json::to_string_pretty(snap)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
    )?;
    Ok(())
}

/// Days-since-epoch -> (year, month, day), Howard Hinnant's civil algorithm.
pub fn epoch_ymd(ts_ms: u128) -> (i64, u32, u32) {
    let z = ts_ms / 1000 / 86400 + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era as i64 * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

pub fn epoch_hms(ts_ms: u128) -> (u32, u32, u32) {
    let s = (ts_ms / 1000) % 86400;
    ((s / 3600) as u32, ((s % 3600) / 60) as u32, (s % 60) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date() {
        // 2026-12-11 10:00:00 UTC = 1797012000? compute: known anchor 2026-01-01 = 1767225600
        let ts = 1767225600_000; // 2026-01-01T00:00:00Z
        assert_eq!(epoch_ymd(ts), (2026, 1, 1));
        let ts2 = 1767312000_000; // +1 day
        assert_eq!(epoch_ymd(ts2), (2026, 1, 2));
        assert_eq!(epoch_hms(ts2), (0, 0, 0));
        assert_eq!(epoch_hms(ts2 + 3_723_000), (1, 2, 3));
    }

    #[test]
    fn both_logs_roll_and_keep_the_header() {
        let dir = std::env::temp_dir().join(format!("cp_roll_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.csv");
        let mut f = RollingFile::open(p.to_str().unwrap(), 20, Some("h1,h2".into())).unwrap();
        for _ in 0..3 {
            f.line("0123456789").unwrap(); // rolls after the 2nd line
        }
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "h1,h2\n0123456789\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.csv.1")).unwrap(),
            "h1,h2\n0123456789\n0123456789\n"
        );
        // reopening counts the existing bytes and does not repeat the header
        let f = RollingFile::open(p.to_str().unwrap(), 20, Some("h1,h2".into())).unwrap();
        assert_eq!(f.written, 17);
        std::fs::remove_dir_all(&dir).ok();
    }
}
