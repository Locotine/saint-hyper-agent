//! Watches this computer's memory and lets idle agents sleep (TypeScript
//! `economy/Layers/Economy.ts`). An agent is live while its turn runs, or while its process
//! waits for the next one; a sleeping agent resumes with its next message.
use crate::{
    local_servers::{self, CpuReading},
    rpc::server_and_provider::{economy_reading, economy_settings},
    AppState,
};
use saint_providers::process_tree::Members;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::broadcast::error::RecvError;

/// One sample a minute for eight hours.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(60);
const KEPT_SAMPLES: usize = 8 * 60;
/// Readings closer together say little about how busy a process is.
const MIN_CPU_WINDOW: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Cpu {
    at: Option<Instant>,
    seconds: HashMap<u32, f64>,
    percent: HashMap<u32, f64>,
}

#[derive(Default)]
pub(crate) struct Monitor {
    samples: Mutex<VecDeque<Value>>,
    cpu: Mutex<Cpu>,
    /// The thread each provider process was started for, and the process itself.
    owners: Mutex<HashMap<u32, (String, Members)>>,
}

fn open<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Monitor {
    /// Called right after a thread's own provider process started.
    pub fn own(&self, pid: Option<u32>, thread: &str) {
        if let Some(pid) = pid {
            let process = Members::of(pid);
            open(&self.owners).insert(pid, (thread.to_owned(), process));
        }
    }

    /// Stops every agent with the commands it runs. They would outlive this server otherwise:
    /// an agent starts its commands in sessions of their own.
    pub fn stop_agents(&self) {
        for (_, process) in open(&self.owners).values() {
            process.kill();
        }
    }

    /// The threads of the processes that still run.
    pub fn owners(&self, running: &[u32]) -> HashMap<u32, String> {
        let mut owners = open(&self.owners);
        owners.retain(|pid, _| running.contains(pid));
        let named = owners
            .iter()
            .map(|(pid, (thread, _))| (*pid, thread.clone()));
        named.collect()
    }

    pub fn samples(&self) -> Vec<Value> {
        open(&self.samples).iter().cloned().collect()
    }

    fn keep(&self, sample: Value) {
        let mut samples = open(&self.samples);
        samples.push_back(sample);
        while samples.len() > KEPT_SAMPLES {
            samples.pop_front();
        }
    }

    /// CPU use of each process in percent of one core, since the reading before.
    pub async fn cpu_percent(&self, pids: &[u32]) -> HashMap<u32, f64> {
        let reading = local_servers::cpu(pids).await;
        let mut cpu = open(&self.cpu);
        let seconds = match reading {
            CpuReading::Percent(percent) => return percent,
            CpuReading::Seconds(seconds) => seconds,
        };
        let since = cpu.at.map(|at| at.elapsed());
        if since.is_some_and(|since| since < MIN_CPU_WINDOW) {
            return cpu.percent.clone();
        }
        let since = since.map_or(0.0, |since| since.as_secs_f64());
        let used = seconds.iter().map(|(pid, now)| {
            let before = cpu.seconds.get(pid);
            // A process seen for the first time, or one that took over an old id.
            let used = before.map_or(0.0, |before| (now - before).max(0.0));
            let percent = if since > 0.0 {
                used / since * 100.0
            } else {
                0.0
            };
            (*pid, (percent * 10.0).round() / 10.0)
        });
        let percent: HashMap<u32, f64> = used.collect();
        *cpu = Cpu {
            at: Some(Instant::now()),
            seconds,
            percent: percent.clone(),
        };
        percent
    }
}

/// How long an agent may wait before it sleeps; shorter as memory runs out.
fn idle_limit(settings: &Value, level: &str) -> Duration {
    let minutes = settings["idleMinutes"].as_f64().unwrap_or(10.0);
    let limit = Duration::try_from_secs_f64(minutes * 60.0).unwrap_or(Duration::MAX);
    match level {
        "critical" => limit.min(Duration::from_secs(60)),
        "warn" => limit / 2,
        _ => limit,
    }
}

/// Stops the thread's idle process and writes down that the agent sleeps. False when it has
/// none, or a turn took it meanwhile.
pub(crate) fn hibernate(state: &AppState, thread: &str, reason: &str, idle_for: Duration) -> bool {
    // Its background tasks are at work.
    if state.turn_runtime.background_thread_ids().contains(thread) {
        return false;
    }
    if !state.claude_processes.stop_idle_since(thread, idle_for) {
        return false;
    }
    if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
        let now = crate::rpc::orchestration::now_iso();
        if let Err(error) = db.record_hibernation(thread, "claudeAgent", reason, &now) {
            tracing::warn!(%error, "Could not record a sleeping agent");
        }
    }
    true
}

fn sweep(state: &AppState, level: &str) {
    let limit = idle_limit(&economy_settings(state), level);
    let waiting = match state.db.as_ref().and_then(|db| db.lock().ok()) {
        Some(db) => db.threads_with_pending_flow_messages(),
        None => return,
    };
    // A message is about to wake these.
    let waiting: HashSet<String> = match waiting {
        Ok(waiting) => waiting,
        Err(error) => {
            tracing::warn!(%error, "Could not read pending flow messages");
            return;
        }
    };
    let reason = format!("idle over {} min ({level})", limit.as_secs_f64() / 60.0);
    for (thread, _) in state.claude_processes.idle() {
        if !waiting.contains(&thread) {
            hibernate(state, &thread, &reason, limit);
        }
    }
}

async fn sample(state: &AppState) {
    match economy_reading(state).await {
        Ok(reading) => {
            let level = reading.sample["level"].as_str().unwrap_or("ok").to_owned();
            state.economy.keep(reading.sample);
            sweep(state, &level);
        }
        Err(error) => tracing::warn!(error = %error.message, "economy sample failed"),
    }
}

fn wake(state: &AppState, event: &Value) {
    if !matches!(
        event["type"].as_str(),
        Some("thread.message-sent" | "thread.turn-start-requested")
    ) {
        return;
    }
    let Some(thread) = event["payload"]["threadId"].as_str() else {
        return;
    };
    if let Some(db) = state.db.as_ref().and_then(|db| db.lock().ok()) {
        if let Err(error) = db.remove_hibernation(thread) {
            tracing::warn!(%error, "Could not wake an agent");
        }
    }
}

/// Samples and sweeps every minute until the event bus closes.
pub fn spawn(state: AppState) {
    let state = Arc::new(state);
    let sampler = state.clone();
    let sampler = tokio::spawn(async move {
        let mut every = tokio::time::interval(SAMPLE_INTERVAL);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            sample(&sampler).await;
        }
    });
    tokio::spawn(async move {
        let mut events = state.events.orchestration.subscribe();
        loop {
            match events.recv().await {
                Ok(event) => wake(&state, &event),
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return sampler.abort(),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn agents_sleep_sooner_when_memory_runs_out() {
        let limit = |minutes: f64, level| idle_limit(&json!({ "idleMinutes": minutes }), level);
        assert_eq!(limit(10.0, "ok"), Duration::from_secs(600));
        assert_eq!(limit(10.0, "warn"), Duration::from_secs(300));
        assert_eq!(limit(10.0, "critical"), Duration::from_secs(60));
        assert_eq!(limit(0.5, "critical"), Duration::from_secs(30));
    }

    #[test]
    fn eight_hours_of_samples_are_kept() {
        let monitor = Monitor::default();
        for at in 0..500 {
            monitor.keep(json!(at));
        }
        let samples = monitor.samples();
        assert_eq!((samples.len(), &samples[0]), (480, &json!(20)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_busy_process_uses_its_core() {
        let mut busy = std::process::Command::new("sh")
            .args(["-c", "while :; do :; done"])
            .spawn()
            .unwrap();
        let monitor = Monitor::default();
        let pids = [busy.id()];
        monitor.cpu_percent(&pids).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let used = monitor.cpu_percent(&pids).await[&pids[0]];
        busy.kill().unwrap();
        busy.wait().unwrap();
        assert!(used > 5.0 && used < 150.0, "{used}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_agent_sleeps_and_its_next_message_wakes_it() {
        use crate::rpc::orchestration::claude_live::tests::{fixture, THREAD};
        let f = fixture();
        let asleep = || {
            let db = f.state.db.as_ref().unwrap().lock().unwrap();
            db.hibernated_agents().unwrap().len()
        };
        f.run("one", json!({})).await;
        f.wait("idle", |f| f.state.claude_processes.is_idle(THREAD))
            .await;
        // Not idle for long enough yet.
        sweep(&f.state, "ok");
        assert_eq!(asleep(), 0);
        assert!(hibernate(&f.state, THREAD, "by hand", Duration::ZERO));
        assert!(!hibernate(&f.state, THREAD, "by hand", Duration::ZERO));
        assert_eq!(asleep(), 1);
        wake(
            &f.state,
            &json!({"type":"thread.message-sent","payload":{"threadId":THREAD}}),
        );
        assert_eq!(asleep(), 0);
        // The conversation goes on in a new process.
        f.run("two", json!({})).await;
        let launches = f.log("launch");
        assert_eq!(launches.len(), 2);
        assert!(launches[1].1["args"].to_string().contains("--resume"));
    }
}
