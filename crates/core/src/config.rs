//! Runtime configuration (CLI flags / GUI settings map onto this).
use crate::units::TempUnit;

pub const DEFAULT_INTERVAL_MS: u64 = 500;
pub const MIN_INTERVAL_MS: u64 = 100;
pub const MAX_INTERVAL_MS: u64 = 2000;
/// Snapshots kept in the ring (1 h at 500 ms default).
pub const RING_CAP: usize = 7200;

#[derive(Clone, Debug)]
pub struct Config {
    pub interval_ms: u64,
    pub temp_unit: TempUnit,
    /// Force NVML off (degradation simulation / non-NVIDIA targets).
    pub no_nvml: bool,
    pub log_jsonl: Option<String>,
    pub log_csv: Option<String>,
    /// Rolling cap in MB; 0 = unlimited. On exceed: rename to <file>.1 and restart.
    pub max_log_mb: u64,
    /// Headless auto-stop after N seconds.
    pub duration_s: Option<u64>,
    /// One-shot Markdown+JSON hardware snapshot path, then exit.
    pub snapshot: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            interval_ms: DEFAULT_INTERVAL_MS,
            temp_unit: TempUnit::Fahrenheit,
            no_nvml: false,
            log_jsonl: None,
            log_csv: None,
            max_log_mb: 256,
            duration_s: None,
            snapshot: None,
        }
    }
}

impl Config {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn clamp_interval(&mut self) {
        self.interval_ms = self.interval_ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS);
    }
}
