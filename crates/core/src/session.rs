//! Whole-run statistics: how much of the time each limit was active, and peaks.
//! The banner answers "what is slow right now"; this answers "what was slow".
use crate::bottleneck::{advice, kind_label};
use crate::types::Snapshot;
use crate::units::{fmt_bytes, fmt_mbs, fmt_temp, TempUnit};

#[derive(Clone, Debug)]
pub struct Limit {
    pub kind: &'static str,
    pub resource: String,
    pub ms: u64,
    /// Wording of the worst occurrence.
    pub worst: String,
    pub worst_score: f64,
    pub culprit: String,
}

#[derive(Clone, Debug, Default)]
pub struct GpuPeak {
    pub index: u32,
    pub util: u32,
    pub vram: u64,
    pub temp_c: i32,
    pub power_w: f32,
}

#[derive(Clone, Debug, Default)]
pub struct Session {
    pub samples: u64,
    pub total_ms: u64,
    pub free_ms: u64,
    last_ts: u128,
    limits: Vec<Limit>,
    cpu_sum: f64,
    pub cpu_peak: f64,
    pub ram_peak: u64,
    pub disk_peak: f64,
    pub net_peak: f64,
    pub gpus: Vec<GpuPeak>,
}

impl Session {
    pub fn push(&mut self, s: &Snapshot) {
        // Each sample stands for the time since the previous one. Capped, so a
        // suspended laptop does not add a night of "saturated".
        let nominal = s.interval_ms.max(1);
        let dt = if self.last_ts == 0 {
            nominal
        } else {
            (s.ts_ms.saturating_sub(self.last_ts) as u64).min(nominal * 4)
        };
        self.last_ts = s.ts_ms;
        self.samples += 1;
        self.total_ms += dt;
        if s.bottlenecks.is_empty() {
            self.free_ms += dt;
        }
        for h in &s.bottlenecks {
            let i = match self
                .limits
                .iter()
                .position(|l| l.kind == h.kind && l.resource == h.resource)
            {
                Some(i) => i,
                None => {
                    self.limits.push(Limit {
                        kind: h.kind,
                        resource: h.resource.clone(),
                        ms: 0,
                        worst: String::new(),
                        worst_score: f64::MIN,
                        culprit: String::new(),
                    });
                    self.limits.len() - 1
                }
            };
            let l = &mut self.limits[i];
            l.ms += dt;
            if h.score > l.worst_score {
                l.worst_score = h.score;
                l.worst = h.text.clone();
            }
            if !h.culprit.is_empty() {
                l.culprit = h.culprit.clone();
            }
        }
        let cpu = s.cpu.total_pct();
        self.cpu_sum += cpu;
        self.cpu_peak = self.cpu_peak.max(cpu);
        self.ram_peak = self
            .ram_peak
            .max(s.memory.total.saturating_sub(s.memory.available));
        let (r, w) = s.disk_totals();
        self.disk_peak = self.disk_peak.max(r + w);
        let (rx, tx) = s.net_totals();
        self.net_peak = self.net_peak.max(rx.max(tx));
        for g in &s.gpus {
            let i = match self.gpus.iter().position(|p| p.index == g.index) {
                Some(i) => i,
                None => {
                    self.gpus.push(GpuPeak {
                        index: g.index,
                        temp_c: g.temp_c,
                        ..Default::default()
                    });
                    self.gpus.len() - 1
                }
            };
            let p = &mut self.gpus[i];
            p.util = p.util.max(g.sm_util_pct);
            p.vram = p.vram.max(g.vram_used);
            p.temp_c = p.temp_c.max(g.temp_c);
            p.power_w = p.power_w.max(g.power_w);
        }
    }

    pub fn cpu_avg(&self) -> f64 {
        self.cpu_sum / self.samples.max(1) as f64
    }

    /// Longest-lasting limit first.
    pub fn ranked(&self) -> Vec<&Limit> {
        let mut v: Vec<&Limit> = self.limits.iter().collect();
        v.sort_by(|a, b| b.ms.cmp(&a.ms).then(b.worst_score.total_cmp(&a.worst_score)));
        v
    }

    pub fn share(&self, ms: u64) -> f64 {
        ms as f64 / self.total_ms.max(1) as f64 * 100.0
    }

    /// One-sentence conclusion.
    pub fn verdict(&self) -> String {
        match self.ranked().first() {
            None => "Nothing in this machine held the work back.".to_string(),
            Some(l) => {
                let pct = self.share(l.ms);
                let what = title(l);
                if pct < 10.0 {
                    format!("Mostly unconstrained; {what} was the limit {pct:.0}% of the time.")
                } else {
                    format!("Main limit: {what}, {pct:.0}% of the time.")
                }
            }
        }
    }

    pub fn render(&self, unit: TempUnit) -> String {
        let mut o = format!(
            "Chokepoint session: {:.1} s, {} samples\n{}\n",
            self.total_ms as f64 / 1000.0,
            self.samples,
            self.verdict()
        );
        let ranked = self.ranked();
        if let Some(l) = ranked.first() {
            o.push_str(&format!("{}\n", advice(l.kind)));
        }
        o.push('\n');
        for l in &ranked {
            o.push_str(&format!(
                "  {:>3.0}%  {:<28} worst: {}\n",
                self.share(l.ms),
                title(l),
                l.worst
            ));
            if !l.culprit.is_empty() {
                o.push_str(&format!("        {:<28} top process: {}\n", "", l.culprit));
            }
        }
        o.push_str(&format!("  {:>3.0}%  unconstrained\n", self.share(self.free_ms)));
        if ranked.len() > 1 {
            o.push_str("  (limits can overlap, so the shares may add up to more than 100%)\n");
        }
        o.push_str(&format!(
            "\nPeaks: CPU {:.0}% (avg {:.0}%)  RAM {}  disk {}  net {}\n",
            self.cpu_peak,
            self.cpu_avg(),
            fmt_bytes(self.ram_peak),
            fmt_mbs(self.disk_peak),
            fmt_mbs(self.net_peak)
        ));
        for g in &self.gpus {
            o.push_str(&format!(
                "       GPU{} {}%  {}  {}{}\n",
                g.index,
                g.util,
                fmt_bytes(g.vram),
                fmt_temp(g.temp_c, unit),
                if g.power_w > 0.0 {
                    format!("  {:.0} W", g.power_w)
                } else {
                    String::new()
                }
            ));
        }
        o
    }
}

/// "GPU0 GPU compute" reads badly, so drop the word the resource already says.
pub fn title(l: &Limit) -> String {
    let label = kind_label(l.kind);
    if l.resource.is_empty() {
        return label.to_string();
    }
    if l.resource.starts_with("GPU") {
        return format!("{} {}", l.resource, label.trim_start_matches("GPU "));
    }
    format!("{label} ({})", l.resource)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bottleneck::evaluate;
    use crate::types::*;

    fn snap(ts: u128, cpu: f32) -> Snapshot {
        let mut s = Snapshot {
            ts_ms: ts,
            interval_ms: 500,
            ..Default::default()
        };
        s.cpu.per_core_pct = vec![cpu; 4];
        s.bottlenecks = evaluate(&s).0;
        s
    }

    #[test]
    fn time_shares_and_verdict() {
        let mut ses = Session::default();
        for i in 0..10u128 {
            ses.push(&snap(1_000 + i * 500, if i < 7 { 100.0 } else { 0.0 }));
        }
        assert_eq!(ses.total_ms, 5_000);
        assert_eq!(ses.share(ses.ranked()[0].ms).round(), 70.0);
        assert_eq!(ses.share(ses.free_ms).round(), 30.0);
        assert_eq!(ses.verdict(), "Main limit: CPU, 70% of the time.");
        assert!(ses.render(TempUnit::Celsius).contains("avg 70%"));
    }

    #[test]
    fn suspend_gap_is_capped() {
        let mut ses = Session::default();
        ses.push(&snap(1_000, 100.0));
        ses.push(&snap(1_000 + 8 * 3_600_000, 100.0));
        assert_eq!(ses.total_ms, 500 + 2_000);
    }

    #[test]
    fn idle_session() {
        let mut ses = Session::default();
        ses.push(&snap(1_000, 1.0));
        assert_eq!(ses.verdict(), "Nothing in this machine held the work back.");
    }
}
