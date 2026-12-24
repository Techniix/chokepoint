//! NVML via runtime dlopen — never hard-linked. On machines without the NVIDIA
//! driver (or with --no-nvml) this degrades cleanly to empty GPU panels.
//!
//! NOTE: NVLink *throughput* counters are empirically N/A on this driver/GPU
//! (nvidia-smi nvlink -gt d reports N/A), so we surface link state/count only —
//! no invented counters.

use libloading::Library;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_uint, c_ulonglong, c_void};

use crate::types::{GpuProc, GpuSample};

pub type Dev = *mut c_void;

const NVML_SUCCESS: c_uint = 0;
const NVML_ERROR_INSUFFICIENT_SIZE: c_uint = 7;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlProcInfoV3 {
    pid: c_uint,
    _pad: c_uint,
    used_gpu_memory: u64,
    gpu_instance_id: c_uint,
    compute_instance_id: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlProcInfoV1 {
    pid: c_uint,
    used_gpu_memory: u64,
}

/// nvmlPciInfo_t (v3): 68 bytes. NVML writes the whole struct, so this must
/// never be passed as a shorter scratch buffer. The v2 layout is 52 bytes with
/// the same bus id at offset 0, so it is safe to receive into this one.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlPciInfo {
    bus_id_legacy: [u8; 16],
    domain: c_uint,
    bus: c_uint,
    device: c_uint,
    pci_device_id: c_uint,
    pci_subsystem_id: c_uint,
    bus_id: [u8; 32],
}

/// Cumulative PCIe byte counters via nvmlDeviceGetFieldValues (driver >= 555;
/// see nvml.h "Changes between v550 and v555"). The legacy
/// nvmlDeviceGetPcieThroughput samples a byte counter over a 20 ms window and
/// its narrow-counter path wraps on busy links — observed live 12-11: a Tesla
/// P100 reported 209.45 GB/s (1330% of a Gen3 x16 link) for one tick. These
/// field counters are 64-bit cumulative, so a per-tick delta cannot wrap the
/// same way; a negative delta means the counter reset and the tick is dropped.
/// NVIDIA's own docs still say "Value can be wrapped", which is why the
/// collector additionally clamps any sample above ~115% of the physical link
/// ceiling (collect/mod.rs) — belt and suspenders.
const FI_DEV_PCIE_COUNT_TX_BYTES: u32 = 197;
const FI_DEV_PCIE_COUNT_RX_BYTES: u32 = 198;

/// nvmlValue_t union (must mirror the C layout exactly).
#[repr(C)]
#[derive(Clone, Copy)]
union NvmlValue {
    d: f64,
    si: i32,
    ui: u32,
    ul: u64,
    ull: u64,
    sll: i64,
}

impl Default for NvmlValue {
    fn default() -> Self {
        Self { ull: 0 }
    }
}

/// nvmlFieldValue_t (must mirror the C layout exactly).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvmlFieldValue {
    field_id: u32,
    scope_id: u32,
    timestamp: i64,
    latency_usec: i64,
    value_type: u32,
    nvml_return: u32,
    value: NvmlValue,
}

const NVML_VALUE_TYPE_UNSIGNED_LONG_LONG: u32 = 3;
const NVML_VALUE_TYPE_UNSIGNED_LONG: u32 = 2;
const NVML_VALUE_TYPE_UNSIGNED_INT: u32 = 1;

/// Read the u64 out of a field value according to its declared type.
fn field_u64(v: &NvmlFieldValue) -> u64 {
    unsafe {
        match v.value_type {
            NVML_VALUE_TYPE_UNSIGNED_LONG_LONG => v.value.ull,
            NVML_VALUE_TYPE_UNSIGNED_LONG => v.value.ul,
            NVML_VALUE_TYPE_UNSIGNED_INT => v.value.ui as u64,
            _ => 0,
        }
    }
}

/// Per-device state for the cumulative PCIe byte counters.
#[derive(Default)]
struct PcieCum {
    /// Field-value probe done (once per device lifetime).
    probed: bool,
    /// Driver exposes fields 197/198 for this device.
    supported: bool,
    /// scopeId that worked (0 = aggregate; some drivers want UINT_MAX).
    scope: u32,
    rx: u64,
    tx: u64,
    ts_ms: u128,
    /// Held values from the legacy 20 ms-window API — slow-cycle only
    /// (see pcie_rates); 0 ts = never called.
    legacy_rx: f64,
    legacy_tx: f64,
    legacy_ts: u128,
}

/// Legacy nvmlDeviceGetPcieThroughput is measured at ~20.4 ms BLOCKING per
/// call (its 20 ms sampling window) on this driver and is the source of the
/// 209.7 GB/s wrap spike (reproduced live 12-11). It is therefore only used
/// for devices whose field counters are entirely unsupported, on this slow
/// cycle — never per tick.
const LEGACY_PCIE_REFRESH_MS: u128 = 8_000;

/// Slow-moving per-device NVML fields — TTL-cached. Measured costs 12-11
/// (C microbench, driver 580): throttle 690µs, power 462µs, clocks 443µs/pair,
/// procs count-query 0.5-1ms, NVLink probe ~4 calls, BDF probe 1 call — these
/// dominated the collector's CPU. BDF/NVLink refresh at 60 s; throttle 2 s
/// (banner reaction latency ≤2 s; throttle events last minutes); power/clocks
/// 1 s (display granularity); procs 2 s (sidecar residency changes on the
/// scale of minutes). util/mem/temp stay live every tick.
const SLOW_REFRESH_MS: u128 = 60_000;
const THROTTLE_REFRESH_MS: u128 = 2_000;
const POWER_REFRESH_MS: u128 = 1_000;
const CLOCK_REFRESH_MS: u128 = 1_000;
const PROCS_REFRESH_MS: u128 = 2_000;

#[derive(Default)]
struct SlowCache {
    bdf: String,
    nvlink_active: u32,
    nvlink_total: u32,
    ts_ms: u128, // bdf/nvlink refresh ts
    throttle: String,
    throttle_ts: u128,
    power_w: f32,
    power_limit_w: f32,
    power_ts: u128,
    sm_clock_mhz: u32,
    mem_clock_mhz: u32,
    clock_ts: u128,
    procs: Vec<GpuProc>,
    procs_ts: u128,
}

/// Pure delta -> MB/s. None when the window is degenerate or the counter went
/// backwards (reset/wrap): the caller drops that tick instead of inventing a
/// rate. `dt_s` <= 0 or `cur < prev` both yield None.
pub fn counter_delta_mbs(prev: u64, cur: u64, dt_s: f64) -> Option<f64> {
    if dt_s <= 0.0 {
        return None;
    }
    cur.checked_sub(prev).map(|d| d as f64 / dt_s / 1e6)
}

type FnInit = unsafe extern "C" fn() -> c_uint;
type FnShutdown = unsafe extern "C" fn() -> c_uint;
type FnDriverVersion = unsafe extern "C" fn(*mut c_char, c_uint) -> c_uint;
type FnGetCount = unsafe extern "C" fn(*mut c_uint) -> c_uint;
type FnHandleByIdx = unsafe extern "C" fn(c_uint, *mut Dev) -> c_uint;
type FnGetName = unsafe extern "C" fn(Dev, *mut c_char, c_uint) -> c_uint;
type FnUtil = unsafe extern "C" fn(Dev, *mut NvmlUtilization) -> c_uint;
type FnMem = unsafe extern "C" fn(Dev, *mut NvmlMemory) -> c_uint;
type FnTemp = unsafe extern "C" fn(Dev, c_uint, *mut c_uint) -> c_uint;
type FnPower = unsafe extern "C" fn(Dev, *mut c_uint) -> c_uint;
type FnPowerLimit = unsafe extern "C" fn(Dev, *mut c_uint) -> c_uint;
type FnClock = unsafe extern "C" fn(Dev, c_uint, *mut c_uint) -> c_uint;
type FnThrottle = unsafe extern "C" fn(Dev, *mut c_ulonglong) -> c_uint;
type FnPcieTput = unsafe extern "C" fn(Dev, c_uint, *mut c_uint) -> c_uint;
type FnFieldValues = unsafe extern "C" fn(Dev, c_int, *mut NvmlFieldValue) -> c_uint;
type FnNvlinkState = unsafe extern "C" fn(Dev, c_uint, *mut c_uint) -> c_uint;
type FnPciInfo = unsafe extern "C" fn(Dev, *mut NvmlPciInfo) -> c_uint;
type FnProcsV3 = unsafe extern "C" fn(Dev, *mut c_uint, *mut NvmlProcInfoV3) -> c_uint;
type FnProcsV1 = unsafe extern "C" fn(Dev, *mut c_uint, *mut NvmlProcInfoV1) -> c_uint;

pub struct Nvml {
    _lib: Library,
    init: FnInit,
    shutdown: FnShutdown,
    driver_version: Option<FnDriverVersion>,
    get_count: FnGetCount,
    handle_by_index: FnHandleByIdx,
    get_name: FnGetName,
    util: FnUtil,
    mem: FnMem,
    temp: FnTemp,
    power: FnPower,
    power_limit: Option<FnPowerLimit>,
    clock: FnClock,
    throttle: FnThrottle,
    pcie_tput: FnPcieTput,
    field_values: Option<FnFieldValues>,
    pcie_cum: std::sync::Mutex<HashMap<u32, PcieCum>>,
    slow: std::sync::Mutex<HashMap<u32, SlowCache>>,
    nvlink_state: FnNvlinkState,
    pci_info: Option<FnPciInfo>,
    procs_v3: Option<FnProcsV3>,
    procs_v1: Option<FnProcsV1>,
    gfx_procs_v3: Option<FnProcsV3>,
    gfx_procs_v1: Option<FnProcsV1>,
}

unsafe fn get_f<F: Copy>(lib: &Library, name: &str) -> Option<F> {
    let c = CString::new(name).ok()?;
    unsafe { lib.get::<F>(c.as_bytes_with_nul()).ok() }.map(|s| *s)
}

impl Nvml {
    pub fn open() -> Result<Nvml, String> {
        let lib = unsafe { Library::new("libnvidia-ml.so.1") }
            .or_else(|_| unsafe { Library::new("libnvidia-ml.so") })
            .map_err(|e| format!("libnvidia-ml.so.1 not loadable: {e}"))?;
        macro_rules! req {
            ($t:ty, $name:expr) => {
                get_f::<$t>(&lib, $name)
                    .ok_or_else(|| format!("NVML missing symbol: {}", $name))?
            };
        }
        let n = unsafe {
            Nvml {
                init: req!(FnInit, "nvmlInit_v2"),
                shutdown: req!(FnShutdown, "nvmlShutdown"),
                driver_version: get_f(&lib, "nvmlSystemGetDriverVersion"),
                get_count: req!(FnGetCount, "nvmlDeviceGetCount_v2"),
                handle_by_index: req!(FnHandleByIdx, "nvmlDeviceGetHandleByIndex_v2"),
                get_name: req!(FnGetName, "nvmlDeviceGetName"),
                util: req!(FnUtil, "nvmlDeviceGetUtilizationRates"),
                mem: req!(FnMem, "nvmlDeviceGetMemoryInfo"),
                temp: req!(FnTemp, "nvmlDeviceGetTemperature"),
                power: req!(FnPower, "nvmlDeviceGetPowerUsage"),
                power_limit: get_f(&lib, "nvmlDeviceGetEnforcedPowerLimit"),
                clock: req!(FnClock, "nvmlDeviceGetClockInfo"),
                throttle: req!(FnThrottle, "nvmlDeviceGetCurrentClocksThrottleReasons"),
                pcie_tput: req!(FnPcieTput, "nvmlDeviceGetPcieThroughput"),
                field_values: get_f(&lib, "nvmlDeviceGetFieldValues"),
                pcie_cum: std::sync::Mutex::new(HashMap::new()),
                slow: std::sync::Mutex::new(HashMap::new()),
                nvlink_state: req!(FnNvlinkState, "nvmlDeviceGetNvLinkState"),
                pci_info: get_f::<FnPciInfo>(&lib, "nvmlDeviceGetPciInfo_v3")
                    .or_else(|| get_f::<FnPciInfo>(&lib, "nvmlDeviceGetPciInfo_v2")),
                procs_v3: get_f(&lib, "nvmlDeviceGetComputeRunningProcesses_v3"),
                // The v1 entry points carry no suffix; "_v1" is not exported.
                procs_v1: get_f(&lib, "nvmlDeviceGetComputeRunningProcesses"),
                gfx_procs_v3: get_f(&lib, "nvmlDeviceGetGraphicsRunningProcesses_v3"),
                gfx_procs_v1: get_f(&lib, "nvmlDeviceGetGraphicsRunningProcesses"),
                _lib: lib,
            }
        };
        let rc = unsafe { (n.init)() };
        if rc != NVML_SUCCESS {
            return Err(format!("nvmlInit failed rc={rc}"));
        }
        Ok(n)
    }

    pub fn driver_version(&self) -> String {
        if let Some(f) = self.driver_version {
            let mut buf = [0u8; 96];
            let rc = unsafe { f(buf.as_mut_ptr() as *mut c_char, 96) };
            if rc == NVML_SUCCESS {
                return unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) }
                    .to_string_lossy()
                    .into_owned();
            }
        }
        String::new()
    }

    pub fn device_count(&self) -> u32 {
        let mut n: c_uint = 0;
        if unsafe { (self.get_count)(&mut n) } == NVML_SUCCESS {
            n
        } else {
            0
        }
    }

    /// PCIe rates (MB/s) for one device.
    ///
    /// Preference order (Drew 12-11 live P100 incident):
    /// 1. Deltas of the cumulative 64-bit byte counters (NVML fields 197/198,
    ///    driver >= 555) — ~300µs, non-blocking, cannot wrap per-sample. A
    ///    backwards delta (counter reset, or a Pascal-class noise-dominated
    ///    counter — observed on the P100) yields an honest 0 for that tick and
    ///    resyncs the baseline; it never invents a rate.
    /// 2. The legacy nvmlDeviceGetPcieThroughput is used ONLY for devices
    ///    whose field counters are entirely unsupported, and only on the
    ///    LEGACY_PCIE_REFRESH_MS slow cycle: measured ~20.4 ms BLOCKING per
    ///    call (20 ms sampling window) and it is the 209.7 GB/s wrap source.
    fn pcie_rates(&self, dev: Dev, idx: u32, now_ms: u128) -> Option<(f64, f64)> {
        let f = match self.field_values {
            Some(f) => f,
            None => {
                let mut st = self.pcie_cum.lock().ok()?;
                let ent = st.entry(idx).or_default();
                return Self::pcie_legacy_slow(ent, self.pcie_tput, dev, now_ms);
            }
        };
        let mut st = self.pcie_cum.lock().ok()?;
        let ent = st.entry(idx).or_default();

        let read = |scope: u32| -> Option<(u64, u64)> {
            let mut vals = [
                NvmlFieldValue {
                    field_id: FI_DEV_PCIE_COUNT_RX_BYTES,
                    scope_id: scope,
                    ..Default::default()
                },
                NvmlFieldValue {
                    field_id: FI_DEV_PCIE_COUNT_TX_BYTES,
                    scope_id: scope,
                    ..Default::default()
                },
            ];
            let rc = unsafe { f(dev, 2, vals.as_mut_ptr()) };
            if rc != NVML_SUCCESS
                || vals[0].nvml_return != NVML_SUCCESS
                || vals[1].nvml_return != NVML_SUCCESS
            {
                return None;
            }
            Some((field_u64(&vals[0]), field_u64(&vals[1])))
        };

        if !ent.probed {
            ent.probed = true;
            // scopeId 0 = device aggregate; a few driver builds want UINT_MAX.
            let found = read(0).map(|v| (v, 0)).or_else(|| read(u32::MAX).map(|v| (v, u32::MAX)));
            match found {
                Some(((rx, tx), scope)) => {
                    ent.supported = true;
                    ent.scope = scope;
                    ent.rx = rx;
                    ent.tx = tx;
                    ent.ts_ms = now_ms;
                }
                None => {
                    ent.supported = false;
                    return Self::pcie_legacy_slow(ent, self.pcie_tput, dev, now_ms);
                }
            }
            return None; // baseline tick: no rate yet
        }
        if !ent.supported {
            return Self::pcie_legacy_slow(ent, self.pcie_tput, dev, now_ms);
        }
        let (crx, ctx) = read(ent.scope)?;
        let dt_ms = now_ms.saturating_sub(ent.ts_ms);
        let mut out = None;
        if dt_ms >= 50 {
            // dt is sane here, so a None delta can only mean the counter moved
            // backwards: reset on a healthy device, or noise dominating a
            // garbage counter (Pascal class). Either way: honest 0 this tick.
            let (rx_d, tx_d) = (
                counter_delta_mbs(ent.rx, crx, dt_ms as f64 / 1000.0),
                counter_delta_mbs(ent.tx, ctx, dt_ms as f64 / 1000.0),
            );
            out = match (rx_d, tx_d) {
                (Some(rx), Some(tx)) => Some((rx, tx)),
                _ => Some((0.0, 0.0)),
            };
        }
        ent.rx = crx;
        ent.tx = ctx;
        ent.ts_ms = now_ms;
        out
    }

    /// Legacy 20 ms-window API on the slow cycle. Each call blocks ~20 ms
    /// (measured 12-11), so refresh at most every LEGACY_PCIE_REFRESH_MS and
    /// hold the value between refreshes. Returns None only when it has never
    /// succeeded.
    fn pcie_legacy_slow(
        ent: &mut PcieCum,
        tput: FnPcieTput,
        dev: Dev,
        now_ms: u128,
    ) -> Option<(f64, f64)> {
        if ent.legacy_ts == 0 || now_ms.saturating_sub(ent.legacy_ts) >= LEGACY_PCIE_REFRESH_MS {
            let mut v: c_uint = 0;
            let rx = if unsafe { tput(dev, 1, &mut v) } == NVML_SUCCESS {
                Some(v as f64 / 1000.0)
            } else {
                None
            };
            let tx = if unsafe { tput(dev, 0, &mut v) } == NVML_SUCCESS {
                Some(v as f64 / 1000.0)
            } else {
                None
            };
            if let (Some(rx), Some(tx)) = (rx, tx) {
                ent.legacy_rx = rx;
                ent.legacy_tx = tx;
                ent.legacy_ts = now_ms;
            }
        }
        if ent.legacy_ts == 0 {
            None
        } else {
            Some((ent.legacy_rx, ent.legacy_tx))
        }
    }

    /// One-line capability report for the badges list: which PCIe throughput
    /// source is live — Some(true) = cumulative 64-bit field counters,
    /// Some(false) = legacy 20 ms window only. None until the first probe
    /// completes (or when NVML is absent).
    pub fn pcie_cumulative_source(&self) -> Option<bool> {
        let st = self.pcie_cum.lock().ok()?;
        if st.is_empty() {
            return None;
        }
        if st.values().any(|e| e.supported) {
            return Some(true);
        }
        if st.values().all(|e| e.probed) {
            return Some(false);
        }
        None // still probing
    }

    pub fn sample_all(&self) -> Vec<GpuSample> {
        let count = self.device_count();
        (0..count).filter_map(|i| self.sample_one(i)).collect()
    }

    fn sample_one(&self, idx: u32) -> Option<GpuSample> {
        let mut dev: Dev = std::ptr::null_mut();
        if unsafe { (self.handle_by_index)(idx, &mut dev) } != NVML_SUCCESS || dev.is_null() {
            return None;
        }
        let mut s = GpuSample {
            index: idx,
            vendor: "NVIDIA".into(),
            ..Default::default()
        };
        let mut name_buf = [0u8; 128];
        if unsafe { (self.get_name)(dev, name_buf.as_mut_ptr() as *mut c_char, 128) }
            == NVML_SUCCESS
        {
            s.name = unsafe { CStr::from_ptr(name_buf.as_ptr() as *const c_char) }
                .to_string_lossy()
                .into_owned();
        }
        let mut u = NvmlUtilization::default();
        if unsafe { (self.util)(dev, &mut u) } == NVML_SUCCESS {
            s.sm_util_pct = u.gpu;
            s.mem_util_pct = u.memory;
        }
        let mut m = NvmlMemory::default();
        if unsafe { (self.mem)(dev, &mut m) } == NVML_SUCCESS {
            s.vram_total = m.total;
            s.vram_used = m.used;
        }
        let mut t: c_uint = 0;
        s.temp_c = if unsafe { (self.temp)(dev, 0, &mut t) } == NVML_SUCCESS {
            t as i32
        } else {
            crate::units::TEMP_NA
        };
        // PCIe throughput: cumulative field counters primary; legacy 20 ms-window
        // API only as an 8 s slow-cycle fallback for unsupported devices (it is
        // the 209.7 GB/s wrap source AND blocks ~20 ms per call — measured
        // 12-11). The collector's 115% clamp is the source-agnostic backstop.
        let now = crate::collect::now_ms();
        if let Some((rx, tx)) = self.pcie_rates(dev, idx, now) {
            s.pcie_rx_mbs = rx;
            s.pcie_tx_mbs = tx;
        }
        // ---- TTL-cached slow fields (one lock per GPU per tick) ----
        {
            let mut slow = self.slow.lock().unwrap_or_else(|e| e.into_inner());
            let ent = slow.entry(idx).or_default();
            // PCI BDF: probed once (never changes).
            if ent.bdf.is_empty() {
                if let Some(f) = self.pci_info {
                    let mut info = NvmlPciInfo::default();
                    if unsafe { f(dev, &mut info) } == NVML_SUCCESS {
                        ent.bdf = CStr::from_bytes_until_nul(&info.bus_id_legacy)
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default();
                    }
                }
            }
            s.pci_bdf = ent.bdf.clone();
            // NVLink link state: 60 s TTL. Probe links 0..16, stop at first
            // error (V100 = 6 links; P100 = 0).
            if now.saturating_sub(ent.ts_ms) >= SLOW_REFRESH_MS {
                let mut active = 0u32;
                let mut total = 0u32;
                for link in 0..16u32 {
                    let mut st: c_uint = 0;
                    if unsafe { (self.nvlink_state)(dev, link, &mut st) } != NVML_SUCCESS {
                        break;
                    }
                    total += 1;
                    if st == 1 {
                        active += 1;
                    }
                }
                ent.nvlink_active = active;
                ent.nvlink_total = total;
                ent.ts_ms = now;
            }
            s.nvlink_active = ent.nvlink_active;
            s.nvlink_total = ent.nvlink_total;
            // Throttle reasons: 2 s TTL (banner latency <= 2 s; throttle
            // events last minutes). Measured 690µs/call.
            if now.saturating_sub(ent.throttle_ts) >= THROTTLE_REFRESH_MS {
                let mut bits: c_ulonglong = 0;
                if unsafe { (self.throttle)(dev, &mut bits) } == NVML_SUCCESS {
                    ent.throttle = decode_throttle(bits as u64);
                }
                ent.throttle_ts = now;
            }
            s.throttle = ent.throttle.clone();
            // Power + enforced limit: 1 s TTL (display granularity). 462µs/call.
            if now.saturating_sub(ent.power_ts) >= POWER_REFRESH_MS {
                let mut pw: c_uint = 0;
                ent.power_w = if unsafe { (self.power)(dev, &mut pw) } == NVML_SUCCESS {
                    pw as f32 / 1000.0
                } else {
                    -1.0
                };
                if let Some(f) = self.power_limit {
                    let mut pl: c_uint = 0;
                    if unsafe { f(dev, &mut pl) } == NVML_SUCCESS {
                        ent.power_limit_w = pl as f32 / 1000.0;
                    }
                }
                ent.power_ts = now;
            }
            s.power_w = ent.power_w;
            s.power_limit_w = ent.power_limit_w;
            // SM/mem clocks: 1 s TTL. 443µs/pair.
            if now.saturating_sub(ent.clock_ts) >= CLOCK_REFRESH_MS {
                let mut c: c_uint = 0;
                if unsafe { (self.clock)(dev, 1, &mut c) } == NVML_SUCCESS {
                    ent.sm_clock_mhz = c;
                }
                if unsafe { (self.clock)(dev, 2, &mut c) } == NVML_SUCCESS {
                    ent.mem_clock_mhz = c;
                }
                ent.clock_ts = now;
            }
            s.sm_clock_mhz = ent.sm_clock_mhz;
            s.mem_clock_mhz = ent.mem_clock_mhz;
            // GPU processes: 2 s TTL (sidecar residency changes on the scale
            // of minutes). Count-query first — cheap when empty.
            if now.saturating_sub(ent.procs_ts) >= PROCS_REFRESH_MS {
                ent.procs = self.gpu_procs(dev);
                ent.procs_ts = now;
            }
            s.procs = ent.procs.clone();
        }
        Some(s)
    }

    /// Compute + graphics processes on one GPU. Both lists matter: CUDA jobs
    /// only appear in the first, games and desktop apps only in the second, and
    /// mixed CUDA/GL processes in both (deduplicated by pid).
    fn gpu_procs(&self, dev: Dev) -> Vec<GpuProc> {
        let mut out: Vec<GpuProc> = Vec::new();
        let lists = [
            (self.procs_v3, self.procs_v1),
            (self.gfx_procs_v3, self.gfx_procs_v1),
        ];
        for (v3, v1) in lists {
            let rows: Vec<(u32, u64)> = v3
                .and_then(|f| unsafe { list_procs(f, dev) })
                .map(|v| v.iter().map(|p| (p.pid, p.used_gpu_memory)).collect())
                .or_else(|| {
                    v1.and_then(|f| unsafe { list_procs(f, dev) })
                        .map(|v| v.iter().map(|p| (p.pid, p.used_gpu_memory)).collect())
                })
                .unwrap_or_default();
            for (pid, vram) in rows {
                // NVML_VALUE_NOT_AVAILABLE is all-ones; never sum it.
                let vram_bytes = if vram == u64::MAX { 0 } else { vram };
                match out.iter_mut().find(|p| p.pid == pid) {
                    Some(p) => p.vram_bytes = p.vram_bytes.max(vram_bytes),
                    None => out.push(GpuProc { pid, vram_bytes }),
                }
            }
        }
        out
    }
}

/// NVML's two-call list protocol. The size query (count 0, NULL buffer) returns
/// SUCCESS only when the list is EMPTY; INSUFFICIENT_SIZE is the normal answer
/// when there is something to list, with the needed count filled in. The buffer
/// is oversized because processes can start between the two calls.
///
/// None = the query is not supported, so the caller may try an older symbol.
unsafe fn list_procs<T: Clone + Default>(
    f: unsafe extern "C" fn(Dev, *mut c_uint, *mut T) -> c_uint,
    dev: Dev,
) -> Option<Vec<T>> {
    let mut count: c_uint = 0;
    match unsafe { f(dev, &mut count, std::ptr::null_mut()) } {
        NVML_SUCCESS if count == 0 => return Some(Vec::new()),
        NVML_SUCCESS | NVML_ERROR_INSUFFICIENT_SIZE => {}
        _ => return None,
    }
    for _ in 0..3 {
        let cap = count.saturating_mul(2).saturating_add(8);
        let mut v = vec![T::default(); cap as usize];
        let mut n = cap;
        match unsafe { f(dev, &mut n, v.as_mut_ptr()) } {
            NVML_SUCCESS => {
                v.truncate(n.min(cap) as usize);
                return Some(v);
            }
            NVML_ERROR_INSUFFICIENT_SIZE => count = n.max(cap),
            _ => return None,
        }
    }
    None
}

impl Drop for Nvml {
    fn drop(&mut self) {
        unsafe { (self.shutdown)() };
    }
}

/// Decode the NVML throttle-reason bitmask. gpu-idle/app-clocks/sync-boost are
/// informational; the bottleneck engine only flags thermal/power/hw-slowdown.
pub fn decode_throttle(bits: u64) -> String {
    let mut v: Vec<&'static str> = Vec::new();
    if bits & (1 << 0) != 0 {
        v.push("gpu-idle");
    }
    if bits & (1 << 1) != 0 {
        v.push("app-clocks");
    }
    if bits & (1 << 2) != 0 {
        v.push("sw-power-cap");
    }
    if bits & (1 << 3) != 0 {
        v.push("hw-slowdown");
    }
    if bits & (1 << 4) != 0 {
        v.push("sync-boost");
    }
    if bits & (1 << 5) != 0 {
        v.push("sw-thermal");
    }
    if bits & (1 << 6) != 0 {
        v.push("hw-thermal");
    }
    if bits & (1 << 7) != 0 {
        v.push("power-brake");
    }
    v.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_decode() {
        assert_eq!(decode_throttle(0x1), "gpu-idle");
        assert_eq!(decode_throttle(0x0), "");
        assert_eq!(decode_throttle(0x44), "sw-power-cap,hw-thermal");
        assert_eq!(decode_throttle(0x20), "sw-thermal");
    }

    #[test]
    fn counter_delta_basic() {
        // 500 MB in 0.5 s = 1000 MB/s
        let r = counter_delta_mbs(1_000_000_000, 1_500_000_000, 0.5).unwrap();
        assert!((r - 1000.0).abs() < 1e-6);
        // idle: zero delta -> 0 MB/s
        assert_eq!(counter_delta_mbs(42, 42, 0.5).unwrap(), 0.0);
    }

    #[test]
    fn counter_delta_wrap_and_reset_drop_tick() {
        // counter went backwards (hardware wrap or driver reset): None, never
        // a fabricated rate — this is the 209 GB/s spike class.
        assert!(counter_delta_mbs(9_000_000_000, 100, 0.5).is_none());
        // degenerate window
        assert!(counter_delta_mbs(0, 100, 0.0).is_none());
        assert!(counter_delta_mbs(0, 100, -1.0).is_none());
        // u64::MAX wrap-around arithmetic must not overflow-panic
        assert!(counter_delta_mbs(u64::MAX, 0, 0.5).is_none());
    }

    #[test]
    fn field_value_struct_layout() {
        // Mirror of the C nvmlFieldValue_t: 40 bytes, value at offset 32.
        assert_eq!(std::mem::size_of::<NvmlFieldValue>(), 40);
        assert_eq!(
            std::mem::offset_of!(NvmlFieldValue, value),
            32,
            "nvmlValue_t must sit after fieldId/scopeId/timestamp/latency/valueType/nvmlReturn"
        );
    }

    #[test]
    fn pci_info_struct_layout() {
        // A 64-byte buffer used to be passed here: 4 bytes short.
        assert_eq!(std::mem::size_of::<NvmlPciInfo>(), 68);
        assert_eq!(std::mem::offset_of!(NvmlPciInfo, bus_id), 36);
        assert_eq!(std::mem::size_of::<NvmlProcInfoV3>(), 24);
        assert_eq!(std::mem::size_of::<NvmlProcInfoV1>(), 16);
    }

    /// Behaves like the real driver with three processes running.
    unsafe extern "C" fn mock_three(_: Dev, n: *mut c_uint, p: *mut NvmlProcInfoV3) -> c_uint {
        let cap = unsafe { *n };
        unsafe { *n = 3 };
        if cap < 3 || p.is_null() {
            return NVML_ERROR_INSUFFICIENT_SIZE;
        }
        for i in 0..3usize {
            unsafe {
                (*p.add(i)).pid = 100 + i as u32;
                (*p.add(i)).used_gpu_memory = 1 << 30;
            }
        }
        NVML_SUCCESS
    }
    unsafe extern "C" fn mock_none(_: Dev, n: *mut c_uint, _: *mut NvmlProcInfoV3) -> c_uint {
        unsafe { *n = 0 };
        NVML_SUCCESS
    }
    unsafe extern "C" fn mock_unsupported(_: Dev, _: *mut c_uint, _: *mut NvmlProcInfoV3) -> c_uint {
        3
    }

    #[test]
    fn process_list_protocol() {
        let dev = std::ptr::null_mut();
        let v = unsafe { list_procs(mock_three, dev) }.unwrap();
        assert_eq!(v.iter().map(|p| p.pid).collect::<Vec<_>>(), vec![100, 101, 102]);
        assert_eq!(unsafe { list_procs(mock_none, dev) }.unwrap().len(), 0);
        assert!(unsafe { list_procs(mock_unsupported, dev) }.is_none());
    }
}
