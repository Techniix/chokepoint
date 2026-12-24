//! The at-a-glance meters shared by the TUI and the GUI overview.
use crate::types::Snapshot;
use crate::units::{fmt_bytes, fmt_mbs, fmt_temp, TempUnit};

#[derive(Clone, Debug, PartialEq)]
pub struct Meter {
    pub label: String,
    /// 0-100, or None when there is no meaningful ceiling (Wi-Fi link speed).
    pub pct: Option<f64>,
    pub detail: String,
}

pub fn meters(s: &Snapshot, unit: TempUnit) -> Vec<Meter> {
    let mut out = Vec::new();
    let mut add = |label: String, pct: Option<f64>, detail: String| {
        out.push(Meter {
            label,
            pct: pct.map(|p| p.clamp(0.0, 100.0)),
            detail,
        })
    };
    let busiest = s.cpu.per_core_pct.iter().copied().fold(0.0f32, f32::max);
    let mut cpu = format!("busiest core {busiest:.0}%");
    if s.cpu.pkg_temp_c > crate::units::TEMP_NA {
        cpu.push_str(&format!("  {}", fmt_temp(s.cpu.pkg_temp_c, unit)));
    }
    add("CPU".into(), Some(s.cpu.total_pct()), cpu);

    let m = &s.memory;
    let used = m.total.saturating_sub(m.available);
    add(
        "RAM".into(),
        Some(used as f64 / m.total.max(1) as f64 * 100.0),
        format!("{} of {}", fmt_bytes(used), fmt_bytes(m.total)),
    );
    for g in &s.gpus {
        let mut d = fmt_temp(g.temp_c, unit);
        if g.power_w >= 0.0 {
            d.push_str(&format!("  {:.0} W", g.power_w));
        }
        add(format!("GPU{}", g.index), Some(g.sm_util_pct as f64), d);
        if g.vram_total > 0 {
            add(
                format!("VRAM{}", g.index),
                Some(g.vram_used as f64 / g.vram_total as f64 * 100.0),
                format!("{} of {}", fmt_bytes(g.vram_used), fmt_bytes(g.vram_total)),
            );
        }
    }
    if let Some(d) = s.disks.iter().rev().filter(|d| !d.stacked).max_by(|a, b| {
        (a.util_pct, a.read_mbs + a.write_mbs)
            .partial_cmp(&(b.util_pct, b.read_mbs + b.write_mbs))
            .unwrap()
    }) {
        add(
            "Disk".into(),
            Some(d.util_pct),
            format!("{}  {}", d.dev, fmt_mbs(d.read_mbs + d.write_mbs)),
        );
    }
    if let Some(n) = s
        .nets
        .iter()
        .filter(|n| n.kind == "phys" && n.up)
        .max_by(|a, b| (a.rx_mbs + a.tx_mbs).total_cmp(&(b.rx_mbs + b.tx_mbs)))
    {
        let peak = n.rx_mbs.max(n.tx_mbs);
        let pct = (n.speed_mbps > 0).then(|| peak / (n.speed_mbps as f64 / 8.0) * 100.0);
        add("Net".into(), pct, format!("{}  {}", n.iface, fmt_mbs(peak)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;

    #[test]
    fn meters_cover_the_machine() {
        let mut s = Snapshot::default();
        s.cpu.per_core_pct = vec![100.0, 0.0];
        s.cpu.pkg_temp_c = crate::units::TEMP_NA;
        s.memory.total = 100;
        s.memory.available = 25;
        s.disks.push(DiskSample {
            dev: "dm-0".into(),
            util_pct: 99.0,
            stacked: true,
            ..Default::default()
        });
        s.disks.push(DiskSample {
            dev: "sda".into(),
            util_pct: 40.0,
            ..Default::default()
        });
        s.nets.push(NetSample {
            iface: "wlan0".into(),
            kind: "phys".into(),
            up: true,
            rx_mbs: 9.0,
            ..Default::default()
        });
        let m = meters(&s, TempUnit::Celsius);
        assert_eq!(
            m.iter().map(|m| m.label.as_str()).collect::<Vec<_>>(),
            vec!["CPU", "RAM", "Disk", "Net"]
        );
        assert_eq!(
            (m[0].pct, m[1].pct, m[2].pct, m[3].pct),
            (Some(50.0), Some(75.0), Some(40.0), None)
        );
        assert!(m[2].detail.starts_with("sda"));
    }
}
