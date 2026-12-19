//! Tokio scheduling-delay monitor behind `server.getRuntimeStatus`.
//!
//! Port of the TS `eventLoopMonitor`: a task wakes every second and measures how late it
//! woke (timer drift). Worker busy time separates real stalls from ambiguous gaps such as
//! host suspend: a late wake-up while the workers were idle is counted as a discarded idle
//! gap and kept out of the delay percentiles.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const SAMPLE_MS: f64 = 1000.0;
const SUMMARY_MS: f64 = 30_000.0;
const STALL_MS: f64 = 2000.0;
const RESOLUTION_MS: f64 = 20.0;

#[derive(Debug, Default, Clone, Copy)]
struct CompletedWindow {
    sample_window_ms: f64,
    sample_count: u64,
    delay_p50_ms: f64,
    delay_p99_ms: f64,
    delay_max_ms: f64,
}

/// Pure sampling state; time values are milliseconds on a monotonic clock.
#[derive(Debug, Default)]
pub(crate) struct MonitorState {
    window_start_ms: f64,
    window_delays: Vec<f64>,
    window_max_ms: f64,
    completed: CompletedWindow,
    utilization: f64,
    stall_window_count: u64,
    max_stall_ms: f64,
    discarded_idle_gap_count: u64,
    discarded_idle_gap_ms: f64,
    last_stall: Option<(f64, f64)>,
    started: bool,
}

fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((pct / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

impl MonitorState {
    /// Records one wake-up. `elapsed_ms` is the time since the previous wake-up and
    /// `busy_ms` the average worker busy time over that interval.
    pub(crate) fn sample(&mut self, now_ms: f64, elapsed_ms: f64, busy_ms: f64) {
        if !self.started {
            self.started = true;
            self.window_start_ms = now_ms;
            return;
        }
        let drift_ms = (elapsed_ms - SAMPLE_MS).max(0.0);
        self.utilization = if elapsed_ms > 0.0 {
            (busy_ms / elapsed_ms).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let tolerance_ms = RESOLUTION_MS.max(drift_ms * 0.002);
        if drift_ms > RESOLUTION_MS && busy_ms + tolerance_ms < drift_ms {
            // Idle workers cannot explain the gap (suspend or descheduling). Keep it out of
            // the percentiles and start a fresh window, as TS does.
            if drift_ms >= STALL_MS {
                self.discarded_idle_gap_count += 1;
                self.discarded_idle_gap_ms += drift_ms.round();
            }
            self.window_delays.clear();
            self.window_max_ms = 0.0;
            self.window_start_ms = now_ms;
            return;
        }
        let delay_ms = if drift_ms > RESOLUTION_MS {
            drift_ms
        } else {
            0.0
        };
        self.window_delays.push(delay_ms);
        self.window_max_ms = self.window_max_ms.max(delay_ms);
        if delay_ms >= STALL_MS {
            self.stall_window_count += 1;
            self.max_stall_ms = self.max_stall_ms.max(delay_ms);
            self.last_stall = Some((now_ms, delay_ms));
        }
        let mut sorted = self.window_delays.clone();
        sorted.sort_by(f64::total_cmp);
        self.completed = CompletedWindow {
            sample_window_ms: (now_ms - self.window_start_ms).round(),
            sample_count: sorted.len() as u64,
            delay_p50_ms: percentile(&sorted, 50.0),
            delay_p99_ms: percentile(&sorted, 99.0),
            delay_max_ms: self.window_max_ms,
        };
        if now_ms - self.window_start_ms >= SUMMARY_MS {
            self.window_delays.clear();
            self.window_max_ms = 0.0;
            self.window_start_ms = now_ms;
        }
    }

    pub(crate) fn snapshot(&self, now_ms: f64) -> Value {
        json!({
            "available": true,
            "sampleWindowMs": self.completed.sample_window_ms,
            "sampleCount": self.completed.sample_count,
            "delayP50Ms": self.completed.delay_p50_ms,
            "delayP99Ms": self.completed.delay_p99_ms,
            "delayMaxMs": self.completed.delay_max_ms,
            "utilization": self.utilization,
            "stallWindowCount": self.stall_window_count,
            "maxStallMs": self.max_stall_ms,
            "discardedIdleGapCount": self.discarded_idle_gap_count,
            "discardedIdleGapMs": self.discarded_idle_gap_ms,
            "lastStall": self.last_stall.map(|(at, duration)| json!({
                "durationMs": duration,
                "ageMs": (now_ms - at).max(0.0).round(),
            })),
        })
    }
}

struct Monitor {
    epoch: Instant,
    state: Mutex<MonitorState>,
}

static MONITOR: OnceLock<Monitor> = OnceLock::new();

fn total_busy(metrics: &tokio::runtime::RuntimeMetrics) -> (Duration, usize) {
    let workers = metrics.num_workers();
    let busy = (0..workers)
        .map(|w| metrics.worker_total_busy_duration(w))
        .sum();
    (busy, workers.max(1))
}

/// Starts the sampler once per process. Must be called from inside the Tokio runtime.
pub fn ensure_started() {
    if MONITOR.get().is_some() {
        return;
    }
    let monitor = Monitor {
        epoch: Instant::now(),
        state: Mutex::new(MonitorState::default()),
    };
    if MONITOR.set(monitor).is_err() {
        return;
    }
    let handle = tokio::runtime::Handle::current();
    handle.spawn(async {
        let Some(monitor) = MONITOR.get() else { return };
        let metrics = tokio::runtime::Handle::current().metrics();
        let mut last = Instant::now();
        let (mut last_busy, _) = total_busy(&metrics);
        loop {
            tokio::time::sleep(Duration::from_millis(SAMPLE_MS as u64)).await;
            let now = Instant::now();
            let (busy, workers) = total_busy(&metrics);
            let busy_ms = busy.saturating_sub(last_busy).as_secs_f64() * 1000.0 / workers as f64;
            let elapsed_ms = now.duration_since(last).as_secs_f64() * 1000.0;
            let now_ms = now.duration_since(monitor.epoch).as_secs_f64() * 1000.0;
            if let Ok(mut state) = monitor.state.lock() {
                state.sample(now_ms, elapsed_ms, busy_ms);
            }
            last = now;
            last_busy = busy;
        }
    });
}

/// Current `ServerRuntimeStatus` payload.
pub fn snapshot() -> Value {
    ensure_started();
    let Some(monitor) = MONITOR.get() else {
        return unavailable();
    };
    let now_ms = monitor.epoch.elapsed().as_secs_f64() * 1000.0;
    monitor
        .state
        .lock()
        .map(|state| state.snapshot(now_ms))
        .unwrap_or_else(|_| unavailable())
}

fn unavailable() -> Value {
    json!({
        "available": false,
        "sampleWindowMs": 0,
        "sampleCount": 0,
        "delayP50Ms": 0,
        "delayP99Ms": 0,
        "delayMaxMs": 0,
        "utilization": 0,
        "stallWindowCount": 0,
        "maxStallMs": 0,
        "discardedIdleGapCount": 0,
        "discardedIdleGapMs": 0,
        "lastStall": Value::Null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_late_wakeup_is_a_stall_and_idle_gap_is_discarded() {
        let mut state = MonitorState::default();
        state.sample(0.0, 0.0, 0.0);
        state.sample(1000.0, 1000.0, 50.0);
        state.sample(2000.0, 1005.0, 10.0);
        let snap = state.snapshot(2000.0);
        assert_eq!(snap["sampleCount"], 2);
        assert_eq!(snap["stallWindowCount"], 0);
        assert_eq!(snap["delayMaxMs"], 0.0);

        // Workers busy through a 3 s late wake-up: an active stall.
        state.sample(6000.0, 4000.0, 3900.0);
        let snap = state.snapshot(7000.0);
        assert_eq!(snap["stallWindowCount"], 1);
        assert_eq!(snap["maxStallMs"], 3000.0);
        assert_eq!(snap["lastStall"]["durationMs"], 3000.0);
        assert_eq!(snap["lastStall"]["ageMs"], 1000.0);

        // Idle workers through a 10 s gap: discarded, not a stall.
        state.sample(17_000.0, 11_000.0, 5.0);
        let snap = state.snapshot(17_000.0);
        assert_eq!(snap["stallWindowCount"], 1);
        assert_eq!(snap["discardedIdleGapCount"], 1);
        assert_eq!(snap["discardedIdleGapMs"], 10_000.0);
        assert!(snap["utilization"].as_f64().unwrap() <= 1.0);
    }
}
