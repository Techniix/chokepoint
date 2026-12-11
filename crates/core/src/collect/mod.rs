//! Collector orchestration: cross-sample state, capability badges, host info,
//! shared state + collector thread spawn.
pub mod cpu;
pub mod hwmon;
pub mod memory;
pub mod net;
pub mod nvml;
pub mod pci;
pub mod processes;
pub mod storage;

use std::collections::HashMap;
use std::ffi::CStr;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::bottleneck;
use crate::config::{Config, RING_CAP};
use crate::logfmt::Logger;
use crate::ring::Ring;
use crate::types::*;

pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[derive(Default)]
struct Prev {
    disk: HashMap<String, storage::DiskPrev>,
    cpu: Option<cpu::CpuCounters>,
    net: HashMap<String, net::NetPrev>,
    proc: HashMap<u32, processes::ProcPrev>,
    aer: HashMap<String, pci::AerPrev>,
    churn: HashMap<String, u64>,
}

pub struct Collector {
    cfg: Config,
    nvml: Option<nvml::Nvml>,
    prev: Prev,
    host: Option<HostInfo>,
    degraded: Vec<String>,
}

impl Collector {
    pub fn new(cfg: &Config) -> Collector {
        let mut degraded = Vec::new();
        let nvml = if cfg.no_nvml {
            degraded.push("NVML: disabled (--no-nvml simulation)".to_string());
            None
        } else {
            match nvml::Nvml::open() {
                Ok(n) => Some(n),
                Err(e) => {
                    degraded.push(format!("NVML unavailable: {e} — GPU panels empty"));
                    None
                }
            }
        };
        // DDR bandwidth via uncore PMU: probe for amd_df / uncore_imc presence.
        let has_pmu = std::path::Path::new("/sys/bus/event_source/devices/amd_df").exists()
            || std::path::Path::new("/sys/bus/event_source/devices/uncore_imc_0").exists();
        if !has_pmu {
            degraded.push(
                "DDR bandwidth via uncore PMU: unavailable (no amd_df/uncore_imc PMU exposed; \
                 perf_event_paranoid may also gate it) — STREAM-measured ceiling arrives in M2"
                    .to_string(),
            );
        }
        degraded.push("proc io for other users: root-only (own-user shown)".to_string());
        Collector {
            cfg: cfg.clone(),
            nvml,
            prev: Prev::default(),
            host: None,
            degraded,
        }
    }

    fn host_info(&mut self) -> HostInfo {
        if self.host.is_none() {
            let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
            let kernel = if unsafe { libc::uname(&mut uts) } == 0 {
                let rel =
                    unsafe { CStr::from_ptr(uts.release.as_ptr()) }.to_string_lossy().into_owned();
                let mach =
                    unsafe { CStr::from_ptr(uts.machine.as_ptr()) }.to_string_lossy().into_owned();
                format!("{rel} {mach}")
            } else {
                String::new()
            };
            let cpu_model = fs::read_to_string("/proc/cpuinfo")
                .ok()
                .and_then(|c| {
                    c.lines()
                        .find(|l| l.starts_with("model name"))
                        .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()))
                })
                .unwrap_or_default();
            let nproc =
                std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(0);
            let drv = self.nvml.as_ref().map(|n| n.driver_version()).unwrap_or_default();
            self.host = Some(HostInfo {
                hostname,
                kernel,
                cpu_model,
                nproc,
                uptime_s: 0,
                nvml_driver_version: drv,
            });
        }
        let mut h = self.host.clone().unwrap_or_default();
        h.uptime_s = fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|c| {
                c.split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
            })
            .map(|f| f as u64)
            .unwrap_or(0);
        h
    }

    pub fn degraded(&self) -> &[String] {
        &self.degraded
    }

    pub fn sample_once(&mut self) -> Snapshot {
        let t0 = now_ms();
        let interval = self.cfg.interval_ms;
        let hw = hwmon::scan();

        let mut gpus = Vec::new();
        if let Some(n) = &self.nvml {
            gpus = n.sample_all();
        }
        // NVLink-throughput badge: links exist but counters are N/A on this driver
        if !gpus.is_empty() && gpus.iter().any(|g| g.nvlink_total > 0) {
            if !self.degraded.iter().any(|d| d.starts_with("NVLink throughput")) {
                self.degraded
                    .push("NVLink throughput counters: N/A on this driver/GPU (link state shown)".to_string());
            }
        }

        let gpu_names: HashMap<String, String> = gpus
            .iter()
            .filter(|g| !g.pci_bdf.is_empty())
            .map(|g| (g.pci_bdf.to_lowercase(), g.name.clone()))
            .collect();

        let (disks, new_disk) = storage::sample(&mut self.prev.disk, interval, &hw);
        self.prev.disk = new_disk;
        let (memory, churn) = memory::sample_mem(interval, Some(&self.prev.churn));
        self.prev.churn = churn;
        let (cpu_s, new_cpu) = cpu::sample(&self.prev.cpu, interval, hw.cpu_pkg);
        self.prev.cpu = Some(new_cpu);
        let (nets, new_net) = net::sample(&mut self.prev.net, interval);
        self.prev.net = new_net;
        let (lanes, new_aer) = pci::sample(&mut self.prev.aer, &gpu_names);
        self.prev.aer = new_aer;
        // Join lane link state into GPU samples (bottleneck engine needs it).
        // BDFs are case-insensitive: sysfs is lowercase, NVML busIdLegacy is upper.
        let lane_links: HashMap<String, (String, String)> = lanes
            .iter()
            .map(|l| {
                (
                    l.bdf.to_lowercase(),
                    (
                        format!("Gen{} x{}", l.cur_gen, l.cur_width),
                        format!("Gen{} x{}", l.max_gen, l.max_width),
                    ),
                )
            })
            .collect();
        for g in gpus.iter_mut() {
            if let Some((cur, mx)) = lane_links.get(&g.pci_bdf.to_lowercase()) {
                g.pcie_link = cur.clone();
                g.pcie_link_max = mx.clone();
            }
        }
        let (procs, new_proc) = processes::sample(&mut self.prev.proc, t0, &gpus);
        self.prev.proc = new_proc;

        let mut snap = Snapshot {
            ts_ms: t0,
            interval_ms: interval,
            host: self.host_info(),
            gpus,
            disks,
            memory,
            cpu: cpu_s,
            nets,
            lanes,
            procs,
            bottlenecks: Vec::new(),
            banner: String::new(),
            degraded: self.degraded.clone(),
        };
        let (hits, banner) = bottleneck::evaluate(&snap);
        snap.bottlenecks = hits;
        snap.banner = banner;
        snap
    }
}

/// State shared between the collector thread and UI threads.
pub struct SharedState {
    pub ring: Ring<Snapshot>,
    pub latest: Mutex<Option<Snapshot>>,
    pub logger: Mutex<Option<Logger>>,
    pub stop: AtomicBool,
    pub cfg: Mutex<Config>,
}

impl SharedState {
    pub fn new(cfg: &Config) -> Arc<SharedState> {
        Arc::new(SharedState {
            ring: Ring::new(RING_CAP),
            latest: Mutex::new(None),
            logger: Mutex::new(None),
            stop: AtomicBool::new(false),
            cfg: Mutex::new(cfg.clone()),
        })
    }

    pub fn set_interval(&self, ms: u64) {
        if let Ok(mut c) = self.cfg.lock() {
            c.interval_ms =
                ms.clamp(crate::config::MIN_INTERVAL_MS, crate::config::MAX_INTERVAL_MS);
        }
    }

    pub fn start_logging(&self, jsonl: Option<&str>, csv: Option<&str>) -> std::io::Result<()> {
        let max_mb = self.cfg.lock().map(|c| c.max_log_mb).unwrap_or(0);
        let mut l = self
            .logger
            .lock()
            .map_err(|_| std::io::Error::other("logger lock poisoned"))?;
        *l = Some(Logger::open(jsonl, csv, max_mb)?);
        Ok(())
    }

    pub fn stop_logging(&self) {
        if let Ok(mut l) = self.logger.lock() {
            *l = None;
        }
    }

    pub fn logging(&self) -> bool {
        self.logger.lock().map(|l| l.is_some()).unwrap_or(false)
    }
}

/// Spawn the collector thread. Honors cfg.duration_s (headless smoke tests) and
/// shared.stop (graceful UI shutdown).
pub fn spawn(shared: Arc<SharedState>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let cfg = shared.cfg.lock().map(|c| c.clone()).unwrap_or_default();
        let mut col = Collector::new(&cfg);
        let start = Instant::now();
        loop {
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            let t = Instant::now();
            let snap = col.sample_once();
            shared.ring.push(snap.clone());
            if let Ok(mut l) = shared.latest.lock() {
                *l = Some(snap.clone());
            }
            if let Ok(mut lg) = shared.logger.lock() {
                if let Some(l) = lg.as_mut() {
                    let _ = l.write(&snap);
                }
            }
            if let Some(dur) = cfg.duration_s {
                if start.elapsed().as_secs() >= dur {
                    break;
                }
            }
            let elapsed = t.elapsed();
            let target = Duration::from_millis(cfg.interval_ms);
            if elapsed < target {
                std::thread::sleep(target - elapsed);
            }
        }
    })
}
