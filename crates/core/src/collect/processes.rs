//! Process attribution: per-proc CPU %, RSS, disk R/W MB/s (/proc/<pid>/io),
//! GPU VRAM join. /proc/<pid>/io for other users' processes is root-only —
//! those degrade to 0 silently (badged once at startup).
//!
//! CPU-cost control (Drew 12-11 — GUI at 2 Hz must not burn a core):
//! /proc/<pid>/stat is read for EVERY pid (that is the top-N ranking input and
//! it is one cheap read), but /proc/<pid>/io — the expensive one, EACCES for
//! most pids — is read only for candidates: GPU-holding processes, the top-96
//! by CPU, and anything io-active last tick. Non-candidates carry their last
//! real io counters forward WITH their original timestamp, so a rate computed
//! after re-entry is an honest average over the whole gap, never a spike.
use std::collections::{HashMap, HashSet};
use std::fs;

use crate::types::{GpuSample, ProcSample};

#[derive(Clone, Copy, Default)]
pub struct ProcPrev {
    pub ticks: u64,
    pub ts_ms: u128, // timestamp of `ticks` — refreshed every tick
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub io_ts_ms: u128, // timestamp of the io counters — only when actually read
    pub io_active: bool, // non-zero io delta last tick
}

/// Candidates for the per-tick /proc/<pid>/io read, beyond GPU holders and
/// last-tick io-active processes: the top-N by CPU.
const IO_CANDIDATE_TOP_N: usize = 96;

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

/// MB/s between two real io reads. 0 when there is no baseline yet, or when the
/// counters were carried forward this tick (equal timestamps).
pub fn io_rate_mbs(prev_bytes: u64, bytes: u64, prev_ts_ms: u128, ts_ms: u128) -> f64 {
    if prev_ts_ms == 0 || ts_ms <= prev_ts_ms {
        return 0.0;
    }
    bytes.saturating_sub(prev_bytes) as f64 / ((ts_ms - prev_ts_ms) as f64 / 1000.0) / 1e6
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
            if !e.1.contains(&g.index) {
                e.1.push(g.index);
            }
        }
    }
    let hz = 100.0; // USER_HZ is always 100 on Linux
    let ps = page_size();

    // ---- pass 1: /proc/<pid>/stat for every pid (ranking input) ----
    struct Row {
        pid: u32,
        comm: String,
        ticks: u64,
        rss_kb: u64,
        cpu_pct: f32,
    }
    let mut rows: Vec<Row> = Vec::new();
    if let Ok(entries) = fs::read_dir("/proc") {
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
            let pv = prev.get(&pid).copied();
            let dt_s = pv
                .map(|p| ((now_ms.saturating_sub(p.ts_ms)) as f64) / 1000.0)
                .unwrap_or(0.0);
            let cpu_pct = match pv {
                Some(p) if dt_s > 0.0 => {
                    ((ticks.saturating_sub(p.ticks)) as f64 / (dt_s * hz) * 100.0) as f32
                }
                _ => 0.0,
            };
            rows.push(Row {
                pid,
                comm,
                ticks,
                rss_kb: rss_pages * ps / 1024,
                cpu_pct,
            });
        }
    }

    // ---- pass 2: /proc/<pid>/io for candidates only ----
    let mut candidates: HashSet<u32> = vram.keys().copied().collect();
    let mut by_cpu: Vec<usize> = (0..rows.len()).collect();
    by_cpu.sort_by(|&a, &b| rows[b].cpu_pct.total_cmp(&rows[a].cpu_pct));
    for &i in by_cpu.iter().take(IO_CANDIDATE_TOP_N) {
        candidates.insert(rows[i].pid);
    }
    for (pid, p) in prev.iter() {
        if p.io_active {
            candidates.insert(*pid);
        }
    }

    let mut cur = HashMap::with_capacity(rows.len());
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let pv = prev.get(&row.pid).copied();
        let (rb, wb, io_ts, io_active) = if candidates.contains(&row.pid) {
            match read_io(row.pid) {
                Some((rb, wb)) => {
                    let active =
                        pv.map(|p| rb > p.read_bytes || wb > p.write_bytes).unwrap_or(false);
                    (rb, wb, now_ms, active)
                }
                // unreadable (EACCES/ENOENT): carry forward and let it fall out
                // of the candidate set — repeated EACCES reads are pure waste.
                None => match pv {
                    Some(p) => (p.read_bytes, p.write_bytes, p.io_ts_ms, false),
                    None => (0, 0, 0, false),
                },
            }
        } else {
            // carry forward: last real counters + their original timestamp
            match pv {
                Some(p) => (p.read_bytes, p.write_bytes, p.io_ts_ms, p.io_active),
                None => (0, 0, 0, false),
            }
        };
        cur.insert(
            row.pid,
            ProcPrev {
                ticks: row.ticks,
                ts_ms: now_ms,
                read_bytes: rb,
                write_bytes: wb,
                io_ts_ms: io_ts,
                io_active,
            },
        );
        // The window runs from the PREVIOUS real io read to this one. Using this
        // tick's own timestamp made it zero-length, so every rate printed 0.
        let (r_mbs, w_mbs) = match pv {
            Some(p) => (
                io_rate_mbs(p.read_bytes, rb, p.io_ts_ms, io_ts),
                io_rate_mbs(p.write_bytes, wb, p.io_ts_ms, io_ts),
            ),
            None => (0.0, 0.0),
        };
        let (v, idxs) = vram.get(&row.pid).cloned().unwrap_or((0, Vec::new()));
        out.push(ProcSample {
            pid: row.pid,
            name: row.comm,
            cpu_pct: row.cpu_pct,
            rss_kb: row.rss_kb,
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

    #[test]
    fn io_rate_window() {
        // 50 MB over 500 ms = 100 MB/s
        assert!((io_rate_mbs(0, 50_000_000, 1_000, 1_500) - 100.0).abs() < 1e-9);
        // averaged over the whole gap when a process skipped some ticks
        assert!((io_rate_mbs(0, 50_000_000, 1_000, 6_000) - 10.0).abs() < 1e-9);
        assert_eq!(io_rate_mbs(0, 50_000_000, 0, 1_500), 0.0); // no baseline
        assert_eq!(io_rate_mbs(5, 5, 1_000, 1_000), 0.0); // carried forward
    }
}
