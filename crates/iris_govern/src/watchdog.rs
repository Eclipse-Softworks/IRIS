//! Watchdog fault tracking and runtime latency/health telemetry.

use std::collections::VecDeque;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// Configuration controlling automatic rollback on live traps or elevated error rates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchdogConfig {
    /// Enable automatic watchdog rollback on live faults.
    pub enabled: bool,
    /// Roll back immediately after this many consecutive live traps on a promoted generation.
    pub max_consecutive_traps: usize,
    /// Maximum allowed fraction `[0.0, 1.0]` of failed calls inside the sliding window.
    pub max_error_rate: f64,
    /// Sliding call-window length used to evaluate [`Self::max_error_rate`].
    pub window_size: usize,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_consecutive_traps: 1,
            max_error_rate: 1.0,
            window_size: 32,
        }
    }
}

/// Point-in-time operational snapshot returned by [`crate::GovernedEngine::metrics`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineMetrics {
    /// Generation currently serving live traffic (`1` = baseline).
    pub active_generation: u64,
    /// Total gateway calls attempted (including faults and constitutional blocks).
    pub calls_total: u64,
    /// Total calls that returned an error.
    pub call_errors_total: u64,
    /// Total runtime traps / panics intercepted cleanly.
    pub traps_total: u64,
    /// Total live outputs blocked by the pinned safety constitution.
    pub constitution_blocks_total: u64,
    /// Total candidates promoted across all 7 gates.
    pub promotions_total: u64,
    /// Total candidates rejected by compiler or verification gates.
    pub rejections_total: u64,
    /// Total manual or automatic rollbacks executed.
    pub rollbacks_total: u64,
    /// Subset of rollbacks initiated automatically by the watchdog.
    pub auto_rollbacks_total: u64,
    /// Median (50th percentile) call duration in microseconds over recent samples.
    pub p50_latency_us: u64,
    /// Tail (99th percentile) call duration in microseconds over recent samples.
    pub p99_latency_us: u64,
}

impl EngineMetrics {
    /// Render metrics in Prometheus text exposition format (`text/plain; version=0.0.4`).
    #[must_use]
    pub fn to_prometheus(&self) -> String {
        let mut out = String::with_capacity(512);
        let _ = writeln!(
            out,
            "# HELP iris_govern_active_generation Active live policy generation\n\
             # TYPE iris_govern_active_generation gauge\n\
             iris_govern_active_generation {}\n\
             # HELP iris_govern_calls_total Total gateway calls\n\
             # TYPE iris_govern_calls_total counter\n\
             iris_govern_calls_total {}\n\
             # HELP iris_govern_call_errors_total Total failed gateway calls\n\
             # TYPE iris_govern_call_errors_total counter\n\
             iris_govern_call_errors_total {}\n\
             # HELP iris_govern_traps_total Intercepted runtime traps\n\
             # TYPE iris_govern_traps_total counter\n\
             iris_govern_traps_total {}\n\
             # HELP iris_govern_constitution_blocks_total Live constitution blocks\n\
             # TYPE iris_govern_constitution_blocks_total counter\n\
             iris_govern_constitution_blocks_total {}\n\
             # HELP iris_govern_promotions_total Promoted policy generations\n\
             # TYPE iris_govern_promotions_total counter\n\
             iris_govern_promotions_total {}\n\
             # HELP iris_govern_rejections_total Rejected policy candidates\n\
             # TYPE iris_govern_rejections_total counter\n\
             iris_govern_rejections_total {}\n\
             # HELP iris_govern_rollbacks_total Total rollbacks\n\
             # TYPE iris_govern_rollbacks_total counter\n\
             iris_govern_rollbacks_total {}\n\
             # HELP iris_govern_auto_rollbacks_total Watchdog automatic rollbacks\n\
             # TYPE iris_govern_auto_rollbacks_total counter\n\
             iris_govern_auto_rollbacks_total {}\n\
             # HELP iris_govern_p50_latency_us Recent median call latency in microseconds\n\
             # TYPE iris_govern_p50_latency_us gauge\n\
             iris_govern_p50_latency_us {}\n\
             # HELP iris_govern_p99_latency_us Recent p99 call latency in microseconds\n\
             # TYPE iris_govern_p99_latency_us gauge\n\
             iris_govern_p99_latency_us {}",
            self.active_generation,
            self.calls_total,
            self.call_errors_total,
            self.traps_total,
            self.constitution_blocks_total,
            self.promotions_total,
            self.rejections_total,
            self.rollbacks_total,
            self.auto_rollbacks_total,
            self.p50_latency_us,
            self.p99_latency_us
        );
        out
    }
}

const LATENCY_CAP: usize = 512;

#[derive(Debug)]
pub(crate) struct WatchdogState {
    generation: u64,
    consecutive_traps: usize,
    outcomes: VecDeque<bool>,
    latencies_us: VecDeque<u64>,
}

impl WatchdogState {
    pub(crate) fn new(generation: u64) -> Self {
        Self {
            generation,
            consecutive_traps: 0,
            outcomes: VecDeque::with_capacity(64),
            latencies_us: VecDeque::with_capacity(LATENCY_CAP),
        }
    }

    pub(crate) fn reset_for_generation(&mut self, generation: u64) {
        self.generation = generation;
        self.consecutive_traps = 0;
        self.outcomes.clear();
    }

    pub(crate) fn record_success(&mut self, generation: u64, latency_us: u64) {
        if self.generation != generation {
            self.reset_for_generation(generation);
        }
        self.consecutive_traps = 0;
        self.push_latency(latency_us);
        self.push_outcome(true, 32);
    }

    pub(crate) fn record_fault(
        &mut self,
        cfg: &WatchdogConfig,
        generation: u64,
        latency_us: u64,
        is_trap: bool,
    ) -> Option<String> {
        if self.generation != generation {
            self.reset_for_generation(generation);
        }
        self.push_latency(latency_us);
        let cap = cfg.window_size.max(1);
        self.push_outcome(false, cap);
        if is_trap {
            self.consecutive_traps += 1;
        }
        if !cfg.enabled || generation <= 1 {
            return None;
        }
        if is_trap
            && cfg.max_consecutive_traps > 0
            && self.consecutive_traps >= cfg.max_consecutive_traps
        {
            return Some(format!(
                "consecutive live traps ({}) reached threshold {}",
                self.consecutive_traps, cfg.max_consecutive_traps
            ));
        }
        if cfg.max_error_rate < 1.0 && self.outcomes.len() >= cap {
            let errs = self.outcomes.iter().filter(|ok| !**ok).count();
            let rate = errs as f64 / self.outcomes.len() as f64;
            if rate > cfg.max_error_rate {
                return Some(format!(
                    "sliding error rate {:.2} exceeded {:.2}",
                    rate, cfg.max_error_rate
                ));
            }
        }
        None
    }

    pub(crate) fn percentiles(&self) -> (u64, u64) {
        if self.latencies_us.is_empty() {
            return (0, 0);
        }
        let mut sorted: Vec<u64> = self.latencies_us.iter().copied().collect();
        sorted.sort_unstable();
        let n = sorted.len();
        let p50 = sorted[(n - 1) / 2];
        let p99_idx = ((n - 1) * 99) / 100;
        let p99 = sorted[p99_idx];
        (p50, p99)
    }

    fn push_outcome(&mut self, ok: bool, cap: usize) {
        while self.outcomes.len() >= cap {
            self.outcomes.pop_front();
        }
        self.outcomes.push_back(ok);
    }

    fn push_latency(&mut self, latency_us: u64) {
        if self.latencies_us.len() >= LATENCY_CAP {
            self.latencies_us.pop_front();
        }
        self.latencies_us.push_back(latency_us);
    }
}
