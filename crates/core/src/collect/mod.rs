//! Collector orchestration: cross-sample state, capability badges, host info,
//! shared state + collector thread spawn.
pub mod amdgpu;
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
use crate::session::Session;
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
    net_static: HashMap<String, net::IfaceStatic>,
    proc: HashMap<u32, processes::ProcPrev>,
    aer: HashMap<String, pci::AerPrev>,
    lane_static: HashMap<String, pci::LaneStatic>,
    lane_scan_ms: u128,
    vm: Option<memory::VmCounters>,
    threads: processes::ThreadWatch,
    sampled_at: Option<Instant>,
}

pub struct Collector {
    cfg: Config,
    nvml: Option<nvml::Nvml>,
    amd: Vec<amdgpu::AmdCard>,
    prev: Prev,
    host: Option<HostInfo>,
    degraded: Vec<String>,
    /// hwmon scan cache (some sensors measure 0.7-1.1 ms per read — 12-11).
    hwmon_cache: Option<(u128, hwmon::HwmonScan)>,
}

/// hwmon scan TTL — temperature display granularity, not ms granularity.
const HWMON_CACHE_MS: u128 = 2_000;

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
                    degraded.push(format!("NVML unavailable: {e} — no NVIDIA GPU data"));
                    None
                }
            }
        };
        let amd = amdgpu::discover(std::path::Path::new("/sys/class/drm"));
        if !amd.is_empty() {
            degraded.push(
                "AMD GPUs: PCIe throughput, throttle reasons and per-process VRAM are not available from sysfs"
                    .to_string(),
            );
        }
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
            amd,
            prev: Prev::default(),
            host: None,
            degraded,
            hwmon_cache: None,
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

    pub fn set_interval(&mut self, ms: u64) {
        self.cfg.interval_ms = ms;
        self.cfg.clamp_interval();
    }

    pub fn degraded(&self) -> &[String] {
        &self.degraded
    }

    pub fn sample_once(&mut self) -> Snapshot {
        let t0 = now_ms();
        let interval = self.cfg.interval_ms;
        // Rates divide by the time that really passed, not the nominal interval:
        // a slow tick or an interval change would otherwise skew every rate.
        let now = Instant::now();
        let dt = self
            .prev
            .sampled_at
            .replace(now)
            .map(|p| (now.duration_since(p).as_millis() as u64).max(1))
            .unwrap_or(interval);
        let hw = match &self.hwmon_cache {
            Some((ts, h)) if t0.saturating_sub(*ts) < HWMON_CACHE_MS => h.clone(),
            _ => {
                let h = hwmon::scan();
                self.hwmon_cache = Some((t0, h.clone()));
                h
            }
        };

        let mut gpus = Vec::new();
        if let Some(n) = &self.nvml {
            gpus = n.sample_all();
        }
        let base = gpus.len() as u32;
        gpus.extend(self.amd.iter().enumerate().map(|(i, c)| c.sample(base + i as u32)));
        // NVLink-throughput badge: links exist but counters are N/A on this driver
        if !gpus.is_empty() && gpus.iter().any(|g| g.nvlink_total > 0) {
            if !self.degraded.iter().any(|d| d.starts_with("NVLink throughput")) {
                self.degraded
                    .push("NVLink throughput counters: N/A on this driver/GPU (link state shown)".to_string());
            }
        }
        // PCIe throughput source badge (once the first field-value probe lands):
        // cumulative 64-bit counters are the wrap-proof path (Drew 12-11).
        if let Some(n) = &self.nvml {
            match n.pcie_cumulative_source() {
                Some(true) => {
                    if !self.degraded.iter().any(|d| d.starts_with("PCIe byte counters")) {
                        self.degraded.push(
                            "PCIe byte counters: cumulative 64-bit (NVML fields 197/198) — 115% clamp armed; noise-dominated counters read 0; devices without the fields use an 8 s legacy window"
                                .to_string(),
                        );
                    }
                }
                Some(false) => {
                    if !self.degraded.iter().any(|d| d.starts_with("PCIe byte counters")) {
                        self.degraded.push(
                            "PCIe byte counters: legacy 20 ms window only (no cumulative fields on this driver) — 8 s slow-cycle sampling, 115% clamp armed"
                                .to_string(),
                        );
                    }
                }
                None => {}
            }
        }

        let gpu_names: HashMap<String, String> = gpus
            .iter()
            .filter(|g| !g.pci_bdf.is_empty())
            .map(|g| (g.pci_bdf.to_lowercase(), g.name.clone()))
            .collect();

        let (disks, new_disk) = storage::sample(&mut self.prev.disk, dt, &hw);
        self.prev.disk = new_disk;
        let (memory, churn) = memory::sample_mem(dt, self.prev.vm.as_ref());
        self.prev.vm = Some(churn);
        let (cpu_s, new_cpu) = cpu::sample(&self.prev.cpu, dt, hw.cpu_pkg, t0);
        self.prev.cpu = Some(new_cpu);
        let (nets, new_net) = net::sample(&mut self.prev.net, &mut self.prev.net_static, dt, t0);
        self.prev.net = new_net;
        let (lanes, new_aer) =
            pci::sample(&mut self.prev.aer, &mut self.prev.lane_static, &mut self.prev.lane_scan_ms, &gpu_names, t0);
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
        // Counter-wrap guard (Drew 12-11, live P100 run): drop impossible
        // samples (>115% of the physical link ceiling) so wrapped counters can
        // never hijack the bottleneck banner. Physical ceiling = max
        // negotiated gen/width; current link as fallback.
        let mut wrap_dropped: Vec<u32> = Vec::new();
        for g in gpus.iter_mut() {
            let ceil_src = if g.pcie_link_max.is_empty() {
                &g.pcie_link
            } else {
                &g.pcie_link_max
            };
            let (gen, width) = bottleneck::parse_link(ceil_src);
            let ceiling = bottleneck::pcie_ceiling_mbs(gen, width);
            let (rx, tx, dropped) = bottleneck::clamp_pcie_rates(g.pcie_rx_mbs, g.pcie_tx_mbs, ceiling);
            g.pcie_rx_mbs = rx;
            g.pcie_tx_mbs = tx;
            if dropped {
                wrap_dropped.push(g.index);
            }
        }
        let (mut procs, new_proc) = processes::sample(&mut self.prev.proc, t0, &gpus);
        self.prev.proc = new_proc;
        self.prev.threads.observe(&mut procs, t0);

        // Wrap-guard badge is per-tick only (a capability badge would persist
        // forever in self.degraded; this one disappears when the anomaly stops).
        let mut degraded = self.degraded.clone();
        if !wrap_dropped.is_empty() {
            let ids: Vec<String> = wrap_dropped.iter().map(|i| format!("GPU{i}")).collect();
            degraded.push(format!(
                "PCIe wrap guard: dropped impossible sample (>115% link ceiling) on {}",
                ids.join(", ")
            ));
        }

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
            degraded,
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
    /// Limits and peaks since start (or since the last reset).
    pub session: Mutex<Session>,
    /// Why logging stopped by itself (disk full, ...). Cleared on restart.
    pub log_error: Mutex<Option<String>>,
    pub stop: AtomicBool,
    pub cfg: Mutex<Config>,
    /// Called from the collector thread after every snapshot push. The GUI sets
    /// this to `ctx.request_repaint()` so repaints are event-driven (only when
    /// new data lands) instead of a continuous per-frame repaint loop — the
    /// M1 GUI burned ~24-28% CPU that way (Drew 12-11 live run).
    pub on_data: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl SharedState {
    pub fn new(cfg: &Config) -> Arc<SharedState> {
        Arc::new(SharedState {
            ring: Ring::new(RING_CAP),
            latest: Mutex::new(None),
            logger: Mutex::new(None),
            session: Mutex::new(Session::default()),
            log_error: Mutex::new(None),
            stop: AtomicBool::new(false),
            cfg: Mutex::new(cfg.clone()),
            on_data: Mutex::new(None),
        })
    }

    pub fn set_on_data(&self, f: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut g) = self.on_data.lock() {
            *g = Some(f);
        }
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
        if let Ok(mut e) = self.log_error.lock() {
            *e = None;
        }
        Ok(())
    }

    pub fn interval_ms(&self) -> u64 {
        self.cfg.lock().map(|c| c.interval_ms).unwrap_or(crate::config::DEFAULT_INTERVAL_MS)
    }

    /// Sleep that ends early on `stop`, so quitting is instant even at 2 s.
    fn wait(&self, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while !self.stop.load(Ordering::Relaxed) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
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
        // Baseline sample, never published: everything that is a delta would
        // read zero in it.
        let _ = col.sample_once();
        shared.wait(cfg.interval_ms.min(250));
        let start = Instant::now();
        loop {
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            let interval_ms = shared.interval_ms();
            col.set_interval(interval_ms);
            let t = Instant::now();
            let snap = col.sample_once();
            shared.ring.push(snap.slim());
            if let Ok(mut s) = shared.session.lock() {
                s.push(&snap);
            }
            if let Ok(mut l) = shared.latest.lock() {
                *l = Some(snap.clone());
            }
            if let Ok(mut lg) = shared.logger.lock() {
                if let Some(Err(e)) = lg.as_mut().map(|l| l.write(&snap)) {
                    *lg = None;
                    if let Ok(mut le) = shared.log_error.lock() {
                        *le = Some(format!("logging stopped: {e}"));
                    }
                }
            }
            // Event-driven UI repaint hook (GUI sets this to request_repaint).
            if let Ok(cb) = shared.on_data.lock() {
                if let Some(f) = cb.as_ref() {
                    f();
                }
            }
            if let Some(dur) = cfg.duration_s {
                if start.elapsed().as_secs() >= dur {
                    break;
                }
            }
            shared.wait(interval_ms.saturating_sub(t.elapsed().as_millis() as u64));
        }
    })
}
