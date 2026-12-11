//! NVML via runtime dlopen — never hard-linked. On machines without the NVIDIA
//! driver (or with --no-nvml) this degrades cleanly to empty GPU panels.
//!
//! NOTE: NVLink *throughput* counters are empirically N/A on this driver/GPU
//! (nvidia-smi nvlink -gt d reports N/A), so we surface link state/count only —
//! no invented counters.

use libloading::Library;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_uint, c_ulonglong, c_void};

use crate::types::{GpuProc, GpuSample};

pub type Dev = *mut c_void;

const NVML_SUCCESS: c_uint = 0;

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
type FnNvlinkState = unsafe extern "C" fn(Dev, c_uint, *mut c_uint) -> c_uint;
type FnPciInfo = unsafe extern "C" fn(Dev, *mut c_void) -> c_uint;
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
    nvlink_state: FnNvlinkState,
    pci_info: Option<FnPciInfo>,
    procs_v3: Option<FnProcsV3>,
    procs_v1: Option<FnProcsV1>,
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
                nvlink_state: req!(FnNvlinkState, "nvmlDeviceGetNvLinkState"),
                pci_info: get_f::<FnPciInfo>(&lib, "nvmlDeviceGetPciInfo_v3")
                    .or_else(|| get_f::<FnPciInfo>(&lib, "nvmlDeviceGetPciInfo_v2")),
                procs_v3: get_f(&lib, "nvmlDeviceGetComputeRunningProcesses_v3"),
                procs_v1: get_f(&lib, "nvmlDeviceGetComputeRunningProcesses_v1"),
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
        let mut pw: c_uint = 0;
        s.power_w = if unsafe { (self.power)(dev, &mut pw) } == NVML_SUCCESS {
            pw as f32 / 1000.0
        } else {
            -1.0
        };
        if let Some(f) = self.power_limit {
            let mut pl: c_uint = 0;
            if unsafe { f(dev, &mut pl) } == NVML_SUCCESS {
                s.power_limit_w = pl as f32 / 1000.0;
            }
        }
        // clocks: NVML_CLOCK_SM = 1, NVML_CLOCK_MEM = 2
        let mut c: c_uint = 0;
        if unsafe { (self.clock)(dev, 1, &mut c) } == NVML_SUCCESS {
            s.sm_clock_mhz = c;
        }
        if unsafe { (self.clock)(dev, 2, &mut c) } == NVML_SUCCESS {
            s.mem_clock_mhz = c;
        }
        let mut bits: c_ulonglong = 0;
        if unsafe { (self.throttle)(dev, &mut bits) } == NVML_SUCCESS {
            s.throttle = decode_throttle(bits as u64);
        }
        // PCIe throughput: NVML returns KB/s (u32 width rules out B/s at Gen4+ rates)
        let mut v: c_uint = 0;
        if unsafe { (self.pcie_tput)(dev, 1, &mut v) } == NVML_SUCCESS {
            s.pcie_rx_mbs = v as f64 / 1000.0;
        }
        if unsafe { (self.pcie_tput)(dev, 0, &mut v) } == NVML_SUCCESS {
            s.pcie_tx_mbs = v as f64 / 1000.0;
        }
        // NVLink state: probe links 0..16, stop at first error (V100 = 6 links)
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
        s.nvlink_active = active;
        s.nvlink_total = total;
        // PCI BDF (busIdLegacy is the first field of nvmlPciInfo_v3_t)
        if let Some(f) = self.pci_info {
            let mut buf = [0u8; 64];
            if unsafe { f(dev, buf.as_mut_ptr() as *mut c_void) } == NVML_SUCCESS {
                s.pci_bdf = unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) }
                    .to_string_lossy()
                    .into_owned();
            }
        }
        s.procs = self.gpu_procs(dev);
        Some(s)
    }

    fn gpu_procs(&self, dev: Dev) -> Vec<GpuProc> {
        if let Some(f) = self.procs_v3 {
            let mut count: c_uint = 0;
            let rc = unsafe { f(dev, &mut count, std::ptr::null_mut()) };
            if rc == NVML_SUCCESS && count == 0 {
                return Vec::new();
            }
            if count > 0 {
                let mut v = vec![NvmlProcInfoV3::default(); count as usize];
                let mut c2 = count;
                if unsafe { f(dev, &mut c2, v.as_mut_ptr()) } == NVML_SUCCESS {
                    return v
                        .iter()
                        .take(c2 as usize)
                        .map(|p| GpuProc {
                            pid: p.pid,
                            vram_bytes: p.used_gpu_memory,
                        })
                        .collect();
                }
            }
        }
        if let Some(f) = self.procs_v1 {
            let mut count: c_uint = 0;
            let rc = unsafe { f(dev, &mut count, std::ptr::null_mut()) };
            if rc == NVML_SUCCESS && count == 0 {
                return Vec::new();
            }
            if count > 0 {
                let mut v = vec![NvmlProcInfoV1::default(); count as usize];
                let mut c2 = count;
                if unsafe { f(dev, &mut c2, v.as_mut_ptr()) } == NVML_SUCCESS {
                    return v
                        .iter()
                        .take(c2 as usize)
                        .map(|p| GpuProc {
                            pid: p.pid,
                            vram_bytes: p.used_gpu_memory,
                        })
                        .collect();
                }
            }
        }
        Vec::new()
    }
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
}
