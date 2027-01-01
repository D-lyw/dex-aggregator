//! Read-only timing instrumentation for route calculation.
//!
//! This module only records counters and elapsed nanoseconds. It never changes
//! routing decisions, thresholds, candidate ordering, or simulation results.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Tracing target used for structured per-request timing events.
pub const TIMING_LOG_TARGET: &str = "dex_aggregator::timing";

/// Atomic accumulator used while one route request is being calculated.
///
/// Safe to update from rayon worker threads (evaluate/split use `par_iter`).
#[derive(Debug, Default)]
pub struct RouteTimingStats {
    // ---- simulation counters ----
    pub simulate_calls: AtomicU64,
    pub simulate_hops: AtomicU64,

    // ---- discovery counters ----
    pub discover_calls: AtomicU64,
    pub discover_3hop_calls: AtomicU64,
    pub discover_cache_hits: AtomicU64,
    pub discover_cache_misses: AtomicU64,
    pub topology_cache_hits: AtomicU64,
    pub topology_cache_misses: AtomicU64,

    // ---- evaluation counters ----
    pub evaluate_calls: AtomicU64,
    pub evaluate_candidates: AtomicU64,
    pub eval_probe_sims: AtomicU64,
    pub eval_full_sims: AtomicU64,
    pub three_hop_fallbacks: AtomicU64,

    // ---- split optimizer counters ----
    pub split_calls: AtomicU64,
    pub split_rounds: AtomicU64,
    pub split_candidates_total: AtomicU64,
    pub split_marginal_evals: AtomicU64,
    pub split_eval_sims: AtomicU64,
    pub split_apply_calls: AtomicU64,
    pub split_apply_sims: AtomicU64,

    // ---- search counters ----
    pub binary_rounds: AtomicU64,
    pub binary_points: AtomicU64,
    pub ternary_rounds: AtomicU64,
    pub ternary_points: AtomicU64,
    pub ternary_final_full_points: AtomicU64,

    // ---- compute mode counters ----
    pub full_mode_calls: AtomicU64,
    pub feasibility_only_calls: AtomicU64,
    pub fast_feasibility_calls: AtomicU64,

    // ---- elapsed nanoseconds (inclusive per phase, may overlap) ----
    pub total_nanos: AtomicU64,
    pub snapshot_nanos: AtomicU64,
    pub initial_full_nanos: AtomicU64,
    pub discover_nanos: AtomicU64,
    pub evaluate_nanos: AtomicU64,
    pub split_nanos: AtomicU64,
    pub binary_nanos: AtomicU64,
    pub ternary_nanos: AtomicU64,
}

impl RouteTimingStats {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn inc(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn add(counter: &AtomicU64, value: u64) {
        counter.fetch_add(value, Ordering::Relaxed);
    }

    #[inline]
    pub fn add_elapsed(counter: &AtomicU64, started: Instant) {
        counter.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_total(&self, started: Instant) {
        self.total_nanos
            .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> RouteTimingSnapshot {
        RouteTimingSnapshot {
            total_nanos: self.total_nanos.load(Ordering::Relaxed),
            snapshot_nanos: self.snapshot_nanos.load(Ordering::Relaxed),
            initial_full_nanos: self.initial_full_nanos.load(Ordering::Relaxed),
            binary_nanos: self.binary_nanos.load(Ordering::Relaxed),
            ternary_nanos: self.ternary_nanos.load(Ordering::Relaxed),
            discover_nanos: self.discover_nanos.load(Ordering::Relaxed),
            evaluate_nanos: self.evaluate_nanos.load(Ordering::Relaxed),
            split_nanos: self.split_nanos.load(Ordering::Relaxed),
            simulate_calls: self.simulate_calls.load(Ordering::Relaxed),
            simulate_hops: self.simulate_hops.load(Ordering::Relaxed),
            discover_calls: self.discover_calls.load(Ordering::Relaxed),
            discover_3hop_calls: self.discover_3hop_calls.load(Ordering::Relaxed),
            discover_cache_hits: self.discover_cache_hits.load(Ordering::Relaxed),
            discover_cache_misses: self.discover_cache_misses.load(Ordering::Relaxed),
            topology_cache_hits: self.topology_cache_hits.load(Ordering::Relaxed),
            topology_cache_misses: self.topology_cache_misses.load(Ordering::Relaxed),
            evaluate_calls: self.evaluate_calls.load(Ordering::Relaxed),
            evaluate_candidates: self.evaluate_candidates.load(Ordering::Relaxed),
            eval_probe_sims: self.eval_probe_sims.load(Ordering::Relaxed),
            eval_full_sims: self.eval_full_sims.load(Ordering::Relaxed),
            three_hop_fallbacks: self.three_hop_fallbacks.load(Ordering::Relaxed),
            split_calls: self.split_calls.load(Ordering::Relaxed),
            split_rounds: self.split_rounds.load(Ordering::Relaxed),
            split_candidates_total: self.split_candidates_total.load(Ordering::Relaxed),
            split_marginal_evals: self.split_marginal_evals.load(Ordering::Relaxed),
            split_eval_sims: self.split_eval_sims.load(Ordering::Relaxed),
            split_apply_calls: self.split_apply_calls.load(Ordering::Relaxed),
            split_apply_sims: self.split_apply_sims.load(Ordering::Relaxed),
            binary_rounds: self.binary_rounds.load(Ordering::Relaxed),
            binary_points: self.binary_points.load(Ordering::Relaxed),
            ternary_rounds: self.ternary_rounds.load(Ordering::Relaxed),
            ternary_points: self.ternary_points.load(Ordering::Relaxed),
            ternary_final_full_points: self.ternary_final_full_points.load(Ordering::Relaxed),
            full_mode_calls: self.full_mode_calls.load(Ordering::Relaxed),
            feasibility_only_calls: self.feasibility_only_calls.load(Ordering::Relaxed),
            fast_feasibility_calls: self.fast_feasibility_calls.load(Ordering::Relaxed),
        }
    }
}

/// Immutable, serializable timing snapshot for one route calculation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RouteTimingSnapshot {
    // nanosecond timings
    pub total_nanos: u64,
    pub snapshot_nanos: u64,
    pub initial_full_nanos: u64,
    pub binary_nanos: u64,
    pub ternary_nanos: u64,
    pub discover_nanos: u64,
    pub evaluate_nanos: u64,
    pub split_nanos: u64,

    // simulation counters
    pub simulate_calls: u64,
    pub simulate_hops: u64,

    // discovery counters
    pub discover_calls: u64,
    pub discover_3hop_calls: u64,
    pub discover_cache_hits: u64,
    pub discover_cache_misses: u64,
    pub topology_cache_hits: u64,
    pub topology_cache_misses: u64,

    // evaluation counters
    pub evaluate_calls: u64,
    pub evaluate_candidates: u64,
    pub eval_probe_sims: u64,
    pub eval_full_sims: u64,
    pub three_hop_fallbacks: u64,

    // split optimizer counters
    pub split_calls: u64,
    pub split_rounds: u64,
    pub split_candidates_total: u64,
    pub split_marginal_evals: u64,
    pub split_eval_sims: u64,
    pub split_apply_calls: u64,
    pub split_apply_sims: u64,

    // search counters
    pub binary_rounds: u64,
    pub binary_points: u64,
    pub ternary_rounds: u64,
    pub ternary_points: u64,
    pub ternary_final_full_points: u64,

    // compute mode counters
    pub full_mode_calls: u64,
    pub feasibility_only_calls: u64,
    pub fast_feasibility_calls: u64,
}

fn ns_to_ms(nanos: u64) -> f64 {
    nanos as f64 / 1_000_000.0
}

impl RouteTimingSnapshot {
    pub fn total_ms(&self) -> f64 {
        ns_to_ms(self.total_nanos)
    }

    /// Emit one structured timing event on [`TIMING_LOG_TARGET`].
    ///
    /// `timing` is a JSON-serialized snapshot so instrumentation/benchmark
    /// binaries can capture exact per-request numbers via a tracing layer
    /// without exposing a separate `*_with_timing` API.
    pub fn emit_log(&self, kind: &str, ok: bool, batch: bool) {
        match serde_json::to_string(self) {
            Ok(timing_json) => {
                tracing::info!(
                    target: TIMING_LOG_TARGET,
                    kind = kind,
                    ok = ok,
                    batch = batch,
                    timing = timing_json.as_str(),
                    "route_timing"
                );
            }
            Err(err) => {
                tracing::warn!(
                    target: TIMING_LOG_TARGET,
                    kind = kind,
                    ok = ok,
                    batch = batch,
                    error = %err,
                    "route_timing serialization failed"
                );
            }
        }
    }

    /// Single-line `key=value` representation for structured logs.
    pub fn to_log_fields(&self) -> String {
        format!(
            "total_ms={:.3} snapshot_ms={:.3} initial_full_ms={:.3} binary_ms={:.3} ternary_ms={:.3} \
             discover_ms={:.3} evaluate_ms={:.3} split_ms={:.3} \
             sims={} hops={} discover={} discover_3hop={} discover_cache_hits={} discover_cache_misses={} \
             topo_hits={} topo_misses={} \
             eval_calls={} eval_candidates={} eval_probe_sims={} eval_full_sims={} three_hop={} \
             split_calls={} split_rounds={} split_candidates={} split_marginal_evals={} split_eval_sims={} \
             split_apply_calls={} split_apply_sims={} binary_rounds={} binary_points={} \
             ternary_rounds={} ternary_points={} ternary_final_full={} \
             modes_full={} modes_feasibility={} modes_fast={}",
            ns_to_ms(self.total_nanos),
            ns_to_ms(self.snapshot_nanos),
            ns_to_ms(self.initial_full_nanos),
            ns_to_ms(self.binary_nanos),
            ns_to_ms(self.ternary_nanos),
            ns_to_ms(self.discover_nanos),
            ns_to_ms(self.evaluate_nanos),
            ns_to_ms(self.split_nanos),
            self.simulate_calls,
            self.simulate_hops,
            self.discover_calls,
            self.discover_3hop_calls,
            self.discover_cache_hits,
            self.discover_cache_misses,
            self.topology_cache_hits,
            self.topology_cache_misses,
            self.evaluate_calls,
            self.evaluate_candidates,
            self.eval_probe_sims,
            self.eval_full_sims,
            self.three_hop_fallbacks,
            self.split_calls,
            self.split_rounds,
            self.split_candidates_total,
            self.split_marginal_evals,
            self.split_eval_sims,
            self.split_apply_calls,
            self.split_apply_sims,
            self.binary_rounds,
            self.binary_points,
            self.ternary_rounds,
            self.ternary_points,
            self.ternary_final_full_points,
            self.full_mode_calls,
            self.feasibility_only_calls,
            self.fast_feasibility_calls,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emit_log_emits_json_snapshot_on_timing_target() {
        use std::sync::{Arc, Mutex};
        use tracing::field::{Field, Visit};
        use tracing::{Event, Subscriber};
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Option<(String, String)>>>);

        struct TimingVisitor {
            timing: Option<String>,
        }

        impl Visit for TimingVisitor {
            fn record_str(&mut self, field: &Field, value: &str) {
                if field.name() == "timing" {
                    self.timing = Some(value.to_string());
                }
            }

            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "timing" && self.timing.is_none() {
                    self.timing = Some(format!("{value:?}"));
                }
            }
        }

        impl<S: Subscriber> Layer<S> for Capture {
            fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
                if event.metadata().target() != TIMING_LOG_TARGET {
                    return;
                }
                let mut visitor = TimingVisitor { timing: None };
                event.record(&mut visitor);
                if let Some(timing) = visitor.timing {
                    *self.0.lock().unwrap() = Some((event.metadata().target().to_string(), timing));
                }
            }
        }

        let capture = Capture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        let snapshot = RouteTimingSnapshot {
            total_nanos: 42,
            simulate_calls: 3,
            ..Default::default()
        };

        tracing::subscriber::with_default(subscriber, || {
            snapshot.emit_log("liquidation", true, false)
        });

        let (target, timing_json) = capture
            .0
            .lock()
            .unwrap()
            .clone()
            .expect("timing event should be captured");
        assert_eq!(target, TIMING_LOG_TARGET);
        let parsed: RouteTimingSnapshot = serde_json::from_str(&timing_json).unwrap();
        assert_eq!(parsed.total_nanos, 42);
        assert_eq!(parsed.simulate_calls, 3);
    }

    #[test]
    fn snapshot_serialization_roundtrip() {
        let snapshot = RouteTimingSnapshot {
            total_nanos: 123,
            simulate_calls: 7,
            binary_rounds: 3,
            ..Default::default()
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let parsed: RouteTimingSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.total_nanos, 123);
        assert_eq!(parsed.simulate_calls, 7);
        assert_eq!(parsed.binary_rounds, 3);
    }
}
