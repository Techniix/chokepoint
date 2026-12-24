//! Chokepoint visual theme — midnight-slate palette (Drew style lock, 12-11).
//!
//! Single source of truth for BOTH frontends: ratatui wraps these triples in
//! `Color::Rgb(r, g, b)`; egui wraps them in `Color32::from_rgb(r, g, b)`.
//! Frontends must never hardcode colors of their own.
//!
//! Rules (style lock): no emojis anywhere; no neon gradients/glows; semantic
//! accents ONLY where data requires it; apps never paint the canvas background
//! (terminal transparency is the emulator's job).

/// RGB triple.
pub type Rgb = (u8, u8, u8);

// --- surfaces ---
pub const CANVAS: Rgb = (0x0F, 0x11, 0x1A); // #0F111A base canvas
pub const PANEL: Rgb = (0x16, 0x19, 0x25); // #161925 panel / card surface
pub const RECESSED: Rgb = (0x0B, 0x0D, 0x14); // #0B0D14 inputs / plots / bar tracks
pub const HAIRLINE: Rgb = (0x26, 0x2B, 0x3D); // #262B3D 1px borders & dividers
/// ratatui block borders per style lock (slightly brighter than hairlines by design).
pub const BORDER_MUTED: Rgb = (58, 66, 92); // #3A425C

// --- text ---
pub const TEXT: Rgb = (0xE2, 0xE6, 0xF0); // #E2E6F0 primary text
pub const TEXT_MUTED: Rgb = (0x7A, 0x82, 0x9A); // #7A829A labels / metadata / timestamps

// --- semantic accents (data-driven only) ---
pub const ACCENT_PRIMARY: Rgb = (0x5B, 0x8D, 0xEF); // #5B8DEF steel blue — primary active trace
pub const ACCENT_SECONDARY: Rgb = (0x4F, 0xB3, 0xA5); // #4FB3A5 slate teal — secondary trace
pub const WARN: Rgb = (0xD9, 0x9B, 0x38); // #D99B38 amber — approaching ceiling
pub const CRITICAL: Rgb = (0xD9, 0x5B, 0x5B); // #D95B5B crimson — saturated / error / throttle

// --- plot grid (egui) ---
pub const PLOT_GRID: Rgb = (0x1D, 0x22, 0x33); // #1D2233 subtle gridlines on RECESSED

/// Map bottleneck state -> semantic color. Pure function; frontends must not
/// invent their own thresholds.
///
/// Threshold table (proposed, style-lock aligned):
/// - `saturated` (>=95% of ceiling, throttle reasons, PSI-full stalls) -> CRITICAL
/// - warning-level (>=80% of ceiling, approaching limits)             -> WARN
/// - everything else / idle                                           -> TEXT_MUTED
///   (never bright green — not in the palette)
pub fn state_color(score: f64, saturated: bool) -> Rgb {
    if saturated {
        CRITICAL
    } else if score >= 0.8 {
        WARN
    } else {
        TEXT_MUTED
    }
}

/// Utilization meter color: accent, amber from 80%, crimson from 95%.
pub fn util_color(pct: f64) -> Rgb {
    if pct >= 95.0 {
        CRITICAL
    } else if pct >= 80.0 {
        WARN
    } else {
        ACCENT_PRIMARY
    }
}

/// Color of one diagnosis. An active limiter is at least amber: muted text is
/// reserved for "Idle / Unconstrained".
pub fn hit_color(h: &crate::types::BottleneckHit) -> Rgb {
    if h.score >= 0.95 || h.kind == "gpu-throttle" {
        CRITICAL
    } else {
        WARN
    }
}

/// Color of the whole banner. Shared so the TUI and GUI can never disagree.
pub fn banner_color(hits: &[crate::types::BottleneckHit]) -> Rgb {
    if hits.iter().any(|h| hit_color(h) == CRITICAL) {
        CRITICAL
    } else if hits.is_empty() {
        TEXT_MUTED
    } else {
        WARN
    }
}

/// Crimson throttle semantics — Drew's Fix #3 (12-11): crimson is for REAL
/// throttle reasons only. gpu-idle / app-clocks / sync-boost are
/// informational (muted), never crimson — the GUI header used to treat ANY
/// non-empty throttle string as saturated, painting an idle box crimson forever.
/// sw-power-cap is excluded as well: GPUs run into it by design under full load.
/// The bottleneck engine reports it separately as "at power limit".
pub fn is_real_throttle(th: &str) -> bool {
    !th.is_empty()
        && (th.contains("thermal") || th.contains("power-brake") || th.contains("hw-slowdown"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_matches_style_lock_hexes() {
        assert_eq!(CANVAS, (15, 17, 26)); // #0F111A
        assert_eq!(PANEL, (22, 25, 37)); // #161925
        assert_eq!(RECESSED, (11, 13, 20)); // #0B0D14
        assert_eq!(HAIRLINE, (38, 43, 61)); // #262B3D
        assert_eq!(BORDER_MUTED, (58, 66, 92));
        assert_eq!(TEXT, (226, 230, 240)); // #E2E6F0
        assert_eq!(TEXT_MUTED, (122, 130, 154)); // #7A829A
        assert_eq!(ACCENT_PRIMARY, (91, 141, 239)); // #5B8DEF
        assert_eq!(ACCENT_SECONDARY, (79, 179, 165)); // #4FB3A5
        assert_eq!(WARN, (217, 155, 56)); // #D99B38
        assert_eq!(CRITICAL, (217, 91, 91)); // #D95B5B
        assert_eq!(PLOT_GRID, (29, 34, 51)); // #1D2233
    }

    #[test]
    fn state_mapping() {
        assert_eq!(state_color(0.0, false), TEXT_MUTED);
        assert_eq!(state_color(0.5, false), TEXT_MUTED);
        assert_eq!(state_color(0.85, false), WARN);
        assert_eq!(state_color(0.3, true), CRITICAL);
        assert_eq!(state_color(0.99, true), CRITICAL);
    }

    #[test]
    fn real_throttle_split() {
        assert!(!is_real_throttle(""));
        assert!(!is_real_throttle("gpu-idle"));
        assert!(!is_real_throttle("app-clocks"));
        assert!(!is_real_throttle("sync-boost"));
        assert!(is_real_throttle("hw-thermal"));
        assert!(is_real_throttle("sw-thermal"));
        assert!(is_real_throttle("hw-slowdown"));
        assert!(is_real_throttle("hw-power-brake"));
        assert!(!is_real_throttle("sw-power-cap"));
        assert!(is_real_throttle("sw-power-cap,hw-thermal"));
    }
}
