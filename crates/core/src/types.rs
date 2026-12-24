//! Snapshot types — one `Snapshot` per collector tick. All rates are per-second
//! deltas computed against the previous sample. Everything serializes to JSONL.
use serde::Serialize;

#[derive(Serialize, Clone, Debug, Default)]
pub struct Snapshot {
    pub ts_ms: u128,
    pub interval_ms: u64,
    pub host: HostInfo,
    pub gpus: Vec<GpuSample>,
    pub disks: Vec<DiskSample>,
    pub memory: MemorySample,
    pub cpu: CpuSample,
    pub nets: Vec<NetSample>,
    pub lanes: Vec<PcieLane>,
    pub procs: Vec<ProcSample>,
    pub bottlenecks: Vec<BottleneckHit>,
    /// Plain-English top limiters, " | "-joined, or "Idle / Unconstrained".
    pub banner: String,
    /// Capability badges for anything gated/degraded (sudo, PMU, missing libs).
    pub degraded: Vec<String>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct HostInfo {
    pub hostname: String,
    pub kernel: String,
    pub cpu_model: String,
    pub nproc: u32,
    pub uptime_s: u64,
    pub nvml_driver_version: String,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct GpuSample {
    pub index: u32,
    pub name: String,
    pub pci_bdf: String,
    pub sm_util_pct: u32,
    /// Memory-controller (HBM/GDDR) utilization % per NVML.
    pub mem_util_pct: u32,
    pub vram_used: u64,
    pub vram_total: u64,
    pub temp_c: i32, // -999 = n/a
    pub power_w: f32, // -1 = n/a
    pub power_limit_w: f32,
    pub sm_clock_mhz: u32,
    pub mem_clock_mhz: u32,
    /// Human-readable throttle reasons, "" = none (or idle).
    pub throttle: String,
    pub pcie_rx_mbs: f64,
    pub pcie_tx_mbs: f64,
    /// "Gen3 x16" style, current negotiated link from sysfs.
    pub pcie_link: String,
    pub pcie_link_max: String,
    pub nvlink_active: u32,
    pub nvlink_total: u32,
    pub procs: Vec<GpuProc>,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct GpuProc {
    pub pid: u32,
    pub vram_bytes: u64,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct DiskSample {
    pub dev: String,
    pub model: String,
    pub mount: String,
    pub read_mbs: f64,
    pub write_mbs: f64,
    pub read_iops: f64,
    pub write_iops: f64,
    pub await_ms: f64,
    /// in_flight gauge at sample time.
    pub queue_depth: u64,
    pub util_pct: f64,
    pub link: String,
    pub link_max: String,
    pub temp_c: i32,
    pub rotational: bool,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct MemorySample {
    pub total: u64,
    pub available: u64,
    pub buffers: u64,
    pub cached: u64,
    /// Shmem — memfd/tmpfs (engine CPU-resident weights live here).
    pub shmem: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    pub dirty_kb: u64,
    pub pgpgin_kbs: f64,
    pub pgpgout_kbs: f64,
    pub psi_some_avg10: f64,
    pub psi_full_avg10: f64,
    pub numa_nodes: u32,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct CpuSample {
    pub per_core_pct: Vec<f32>,
    pub avg_mhz: f32,
    pub pkg_temp_c: i32,
    pub load_1: f64,
    pub load_5: f64,
    pub load_15: f64,
    pub ctxt_ps: f64,
    pub psi_some_avg10: f64,
    /// Always 0 system-wide (undefined for CPU); kept for log compatibility.
    pub psi_full_avg10: f64,
    pub io_psi_some_avg10: f64,
    pub io_psi_full_avg10: f64,
}

impl CpuSample {
    /// Whole-CPU utilization, 0-100.
    pub fn total_pct(&self) -> f64 {
        if self.per_core_pct.is_empty() {
            return 0.0;
        }
        self.per_core_pct.iter().map(|p| *p as f64).sum::<f64>() / self.per_core_pct.len() as f64
    }
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct NetSample {
    pub iface: String,
    /// "phys" | "virtual" | "bridge" | "vpn"
    pub kind: String,
    pub rx_mbs: f64,
    pub tx_mbs: f64,
    pub speed_mbps: u32, // 0 = n/a
    pub up: bool,
    pub rx_dropped: u64,
    pub tx_dropped: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct PcieLane {
    pub bdf: String,
    /// GPU | NVMe | NIC | Other
    pub kind: String,
    pub device: String,
    pub numa: i32,
    pub cur_gen: u32,
    pub cur_width: u32,
    pub max_gen: u32,
    pub max_width: u32,
    /// True when current lanes < max lanes (downgraded slot, idle downtrain, or cable).
    pub below_max: bool,
    pub aer_correctable: u64,
    pub aer_uncorrectable: u64,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct ProcSample {
    pub pid: u32,
    pub name: String,
    /// Per-process CPU % (can exceed 100 on multicore, top-style).
    pub cpu_pct: f32,
    pub rss_kb: u64,
    pub read_mbs: f64,
    pub write_mbs: f64,
    pub gpu_vram_bytes: u64,
    pub gpu_indices: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct BottleneckHit {
    pub score: f64,
    pub text: String,
}
