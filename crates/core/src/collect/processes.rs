//! Process attribution: per-proc CPU %, RSS, disk R/W MB/s (/proc/<pid>/io),
//! GPU VRAM join. /proc/<pid>/io for other users' processes is root-only —
//! those degrade to 0 silently (badged once at startup).
use std::collections::HashMap;
use std::fs;

use crate::types::{GpuSample, ProcSample};

#[derive(Clone, Copy, Default)]
pub struct ProcPrev {
    pub ticks: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub ts_ms: u128,
}

pub fn page_size() -> u64 {
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as u64 }
}

/// Parse comm + utime+stime ticks + RSS pages from /proc/<pid>/stat.
/// comm may contain spaces/parens — locate it between the FIRST '(' and LAST ')'.
pub fn parse_stat(raw: &str) -> Option<(String, u64, u64)> {
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    let comm = raw[open + 1..close].to_string();
    let f: Vec<&str> = raw[close + 1..].split_whitespace().collect();
    // f[0] = field 3 (state); utime = field 14 -> f[11]; stime = f[12]; rss = field 24 -> f[21]
    if f.len() < 22 {
        return None;
    }
    let utime: u64 = f[11].parse().unwrap_or(0);
    let stime: u64 = f[12].parse().unwrap_or(0);
    let rss_pages: u64 = f[21].parse().unwrap_or(0);
    Some((comm, utime + stime, rss_pages))
}

fn read_io(pid: u32) -> Option<(u64, u64)> {
    let c = fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
    let mut r = None;
    let mut w = None;
    for line in c.lines() {
        if let Some(rest) = line.strip_prefix("read_bytes:") {
            r = rest.trim().parse().ok();
        } else if let Some(rest) = line.strip_prefix("write_bytes:") {
            w = rest.trim().parse().ok();
        }
    }
    Some((r?, w?))
}

pub fn sample(
    prev: &mut HashMap<u32, ProcPrev>,
    now_ms: u128,
    gpus: &[GpuSample],
) -> (Vec<ProcSample>, HashMap<u32, ProcPrev>) {
    // pid -> (total vram, gpu indices) from NVML process queries
    let mut vram: HashMap<u32, (u64, Vec<u32>)> = HashMap::new();
    for g in gpus {
        for pr in &g.procs {
            let e = vram.entry(pr.pid).or_insert((0, Vec::new()));
            e.0 += pr.vram_bytes;
            e.1.push(g.index);
        }
    }
    let hz = 100.0; // USER_HZ is always 100 on Linux
    let ps = page_size();
    let mut cur = HashMap::new();
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return (out, cur);
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<u32>() else { continue };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((comm, ticks, rss_pages)) = parse_stat(&stat) else {
            continue;
        };
        let (rb, wb) = read_io(pid).unwrap_or((0, 0));
        cur.insert(
            pid,
            ProcPrev {
                ticks,
                read_bytes: rb,
                write_bytes: wb,
                ts_ms: now_ms,
            },
        );
        let p = prev.get(&pid).copied();
        let dt_s = p
            .map(|pv| ((now_ms.saturating_sub(pv.ts_ms)) as f64) / 1000.0)
            .unwrap_or(0.0);
        let cpu_pct = match p {
            Some(pv) if dt_s > 0.0 => {
                ((ticks.saturating_sub(pv.ticks)) as f64 / (dt_s * hz) * 100.0) as f32
            }
            _ => 0.0,
        };
        let (r_mbs, w_mbs) = match p {
            Some(pv) if dt_s > 0.0 => (
                (rb.saturating_sub(pv.read_bytes)) as f64 / dt_s / 1e6,
                (wb.saturating_sub(pv.write_bytes)) as f64 / dt_s / 1e6,
            ),
            _ => (0.0, 0.0),
        };
        let (v, idxs) = vram.get(&pid).cloned().unwrap_or((0, Vec::new()));
        out.push(ProcSample {
            pid,
            name: comm,
            cpu_pct,
            rss_kb: rss_pages * ps / 1024,
            read_mbs: r_mbs,
            write_mbs: w_mbs,
            gpu_vram_bytes: v,
            gpu_indices: idxs
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(","),
        });
    }
    // Keep top-64 offenders by CPU + IO activity, PLUS every GPU-holding
    // process (idle sidecars like whisper/bge/kokoro would otherwise truncate
    // out of the top-N and lose their VRAM attribution).
    let score = |p: &ProcSample| p.cpu_pct + (p.read_mbs + p.write_mbs) as f32;
    let (gpu_holders, mut others): (Vec<ProcSample>, Vec<ProcSample>) =
        out.into_iter().partition(|p| p.gpu_vram_bytes > 0);
    others.sort_by(|a, b| score(b).total_cmp(&score(a)));
    others.truncate(64);
    let mut final_list = gpu_holders;
    final_list.extend(others);
    final_list.sort_by(|a, b| score(b).total_cmp(&score(a)));
    (final_list, cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_field_extraction() {
        // fields after comm: state ppid pgrp session tty tpgid flags minflt cminflt
        // majflt cmajflt utime stime cutime cstime priority nice threads itreal
        // starttime vsize rss
        let fields = [
            "S", "1", "9", "9", "0", "-1", "0", "0", "0", "0", "0", "55", "33", "0", "0", "20",
            "0", "5", "0", "1000", "65536", "789",
        ];
        let raw = format!("9 (worker thread) {}", fields.join(" "));
        let (comm, ticks, rss) = parse_stat(&raw).unwrap();
        assert_eq!(comm, "worker thread");
        assert_eq!(ticks, 55 + 33); // utime f[11] + stime f[12]
        assert_eq!(rss, 789); // rss pages f[21]
    }
}
