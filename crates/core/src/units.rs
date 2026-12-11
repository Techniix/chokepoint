//! Unit conversion + formatting helpers. Temperatures default to °F (Drew's spec);
//! one-click toggle flips every displayed temp.
use serde::{Deserialize, Serialize};

pub const TEMP_NA: i32 = -999;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum TempUnit {
    #[default]
    Fahrenheit,
    Celsius,
}

impl TempUnit {
    pub fn convert_c_to_display(&self, c: i32) -> i32 {
        match self {
            TempUnit::Fahrenheit => (c * 9 / 5) + 32,
            TempUnit::Celsius => c,
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            TempUnit::Fahrenheit => "\u{b0}F",
            TempUnit::Celsius => "\u{b0}C",
        }
    }
    pub fn toggle(&self) -> Self {
        match self {
            TempUnit::Fahrenheit => TempUnit::Celsius,
            TempUnit::Celsius => TempUnit::Fahrenheit,
        }
    }
}

/// Format a °C reading; TEMP_NA (or below) renders as "n/a".
pub fn fmt_temp(c: i32, u: TempUnit) -> String {
    if c <= TEMP_NA {
        return "n/a".to_string();
    }
    format!("{}{}", u.convert_c_to_display(c), u.label())
}

/// Binary GiB/MiB formatting — Drew's Fix #3 (12-11): RAM/VRAM at 1024^3
/// with correct GiB labels (was decimal GB/MB "telemetry convention" before).
/// Single helper shared by TUI + GUI + snapshot md — kept consistent by design.
pub fn fmt_bytes(b: u64) -> String {
    let b = b as f64;
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.0} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{b} B")
    }
}

/// NUMA cell — Drew's Fix #3 (12-11): -1 (unknown per pci.rs) renders "-",
/// never "-1". GUI lane table + snapshot md both go through here.
pub fn fmt_numa(n: i64) -> String {
    if n < 0 { "-".to_string() } else { n.to_string() }
}

/// MB/s in, smart GB/s above 1000.
pub fn fmt_mbs(v: f64) -> String {
    if v >= 1000.0 {
        format!("{:.2} GB/s", v / 1000.0)
    } else if v >= 10.0 {
        format!("{:.0} MB/s", v)
    } else {
        format!("{:.1} MB/s", v)
    }
}

pub fn fmt_pct(v: f64) -> String {
    if v >= 100.0 {
        "100%".to_string()
    } else {
        format!("{:.0}%", v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fahrenheit_conversion() {
        let f = TempUnit::Fahrenheit;
        assert_eq!(f.convert_c_to_display(0), 32);
        assert_eq!(f.convert_c_to_display(100), 212);
        assert_eq!(f.convert_c_to_display(-40), -40);
        assert_eq!(f.convert_c_to_display(46), 114); // V100-ish
    }

    #[test]
    fn na_temp_renders() {
        assert_eq!(fmt_temp(TEMP_NA, TempUnit::Fahrenheit), "n/a");
        assert_eq!(fmt_temp(46, TempUnit::Fahrenheit), "114\u{b0}F");
        assert_eq!(fmt_temp(46, TempUnit::Celsius), "46\u{b0}C");
    }

    #[test]
    fn byte_and_rate_formatting() {
        // Fix #3 (12-11): binary GiB base for RAM/VRAM (was decimal GB).
        assert_eq!(fmt_bytes(1_073_741_824), "1.0 GiB");
        assert_eq!(fmt_bytes(1_500_000_000), "1.4 GiB");
        assert_eq!(fmt_bytes(34_359_738_368), "32.0 GiB");
        assert_eq!(fmt_bytes(524_288_000), "500 MiB");
        assert_eq!(fmt_bytes(999), "999 B");
        assert_eq!(fmt_mbs(2900.0), "2.90 GB/s");
        assert_eq!(fmt_mbs(350.0), "350 MB/s");
        assert_eq!(fmt_pct(100.4), "100%");
    }

    #[test]
    fn numa_unknown_dash() {
        assert_eq!(fmt_numa(-1), "-");
        assert_eq!(fmt_numa(0), "0");
        assert_eq!(fmt_numa(3), "3");
    }
}
