//! Network collector: /sys/class/net rates, negotiated speed, drops/errors,
//! phys vs virtual classification. IB/RDMA counters arrive in M2.
//!
//! CPU-cost control (Drew 12-11): per tick only rx/tx bytes are read (the
//! moving parts). kind / speed / up-state / drops / errors are cached per
//! iface and refreshed every NET_STATIC_REFRESH_MS (5 s).
use std::collections::HashMap;
use std::fs;

use crate::types::NetSample;

#[derive(Clone, Copy, Default)]
pub struct NetPrev {
    pub rx: u64,
    pub tx: u64,
}

/// Cached static-ish fields of one interface (refreshed every 5 s).
#[derive(Default, Clone)]
pub struct IfaceStatic {
    pub kind: String,
    pub speed_mbps: u32,
    pub up: bool,
    pub rx_dropped: u64,
    pub tx_dropped: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
    ts_ms: u128,
}

const NET_STATIC_REFRESH_MS: u128 = 5_000;

pub fn kind_of(iface: &str) -> &'static str {
    if iface.starts_with("veth") || iface.starts_with("docker") || iface.starts_with("tap") {
        "virtual"
    } else if iface.starts_with("br-") || iface.starts_with("br") {
        "bridge"
    } else if iface.starts_with("tun") || iface.starts_with("tailscale") || iface.starts_with("wg") {
        "vpn"
    } else if iface.starts_with("en") || iface.starts_with("eth") || iface.starts_with("wl") {
        "phys"
    } else {
        "virtual"
    }
}

pub fn sample(
    prev: &mut HashMap<String, NetPrev>,
    statics: &mut HashMap<String, IfaceStatic>,
    interval_ms: u64,
    now_ms: u128,
) -> (Vec<NetSample>, HashMap<String, NetPrev>) {
    let mut out = Vec::new();
    let mut cur = HashMap::new();
    let secs = (interval_ms as f64) / 1000.0;
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return (out, cur);
    };
    for e in entries.flatten() {
        let iface = e.file_name().to_string_lossy().to_string();
        if iface == "lo" {
            continue;
        }
        let p = e.path();
        let u64f = |rel: &str| {
            fs::read_to_string(p.join(rel))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0)
        };
        // moving parts: byte counters, every tick
        let rx = u64f("statistics/rx_bytes");
        let tx = u64f("statistics/tx_bytes");
        cur.insert(iface.clone(), NetPrev { rx, tx });
        // cached parts: kind / speed / up / drops / errors, every 5 s
        let st = statics.entry(iface.clone()).or_default();
        if st.kind.is_empty() || now_ms.saturating_sub(st.ts_ms) >= NET_STATIC_REFRESH_MS {
            st.ts_ms = now_ms;
            st.kind = kind_of(&iface).to_string();
            st.speed_mbps = u64f("speed") as u32; // 0 = unknown/virtual
            st.up = fs::read_to_string(p.join("carrier"))
                .map(|s| s.trim() == "1")
                .unwrap_or(false)
                || fs::read_to_string(p.join("operstate"))
                    .map(|s| s.trim() == "up")
                    .unwrap_or(false);
            st.rx_dropped = u64f("statistics/rx_dropped");
            st.tx_dropped = u64f("statistics/tx_dropped");
            st.rx_errors = u64f("statistics/rx_errors");
            st.tx_errors = u64f("statistics/tx_errors");
        }
        let (rx_mbs, tx_mbs) = match prev.get(&iface) {
            Some(pv) => (
                (rx.saturating_sub(pv.rx)) as f64 / secs / 1e6,
                (tx.saturating_sub(pv.tx)) as f64 / secs / 1e6,
            ),
            None => (0.0, 0.0),
        };
        out.push(NetSample {
            iface,
            kind: st.kind.clone(),
            rx_mbs,
            tx_mbs,
            speed_mbps: st.speed_mbps,
            up: st.up,
            rx_dropped: st.rx_dropped,
            tx_dropped: st.tx_dropped,
            rx_errors: st.rx_errors,
            tx_errors: st.tx_errors,
        });
    }
    out.sort_by(|a, b| a.iface.cmp(&b.iface));
    (out, cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification() {
        assert_eq!(kind_of("eno1"), "phys");
        assert_eq!(kind_of("wlx289401c56227"), "phys");
        assert_eq!(kind_of("veth13c3e33"), "virtual");
        assert_eq!(kind_of("docker0"), "virtual");
        assert_eq!(kind_of("br-66821e5afe4f"), "bridge");
        assert_eq!(kind_of("tailscale0"), "vpn");
    }
}
