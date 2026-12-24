//! Chokepoint core: collectors, ring buffer, bottleneck engine, loggers.
//! No X11/GL/NVML hard links — NVML is dlopen'd inside collect::nvml and
//! degrades cleanly when the driver is absent.
pub mod bottleneck;
pub mod collect;
pub mod config;
pub mod logfmt;
pub mod meters;
pub mod ring;
pub mod session;
pub mod theme;
pub mod types;
pub mod units;

pub use collect::{spawn, Collector, SharedState};
pub use config::Config;
