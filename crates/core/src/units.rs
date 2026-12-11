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

/// Decimal GB/MB formatting (telemetry convention, not GiB).
pub fn fmt_bytes(b: u64) -> String {
    let b = b as f64;
    if b >= 1e12 {
        format!("{:.2} TB", b / 1e12)
    } else if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} KB", b / 1e3)
    } else {
        format!("{b} B")
    }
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
        assert_eq!(fmt_bytes(1_500_000_000), "1.5 GB");
        assert_eq!(fmt_mbs(2900.0), "2.90 GB/s");
        assert_eq!(fmt_mbs(350.0), "350 MB/s");
        assert_eq!(fmt_pct(100.4), "100%");
    }
}
