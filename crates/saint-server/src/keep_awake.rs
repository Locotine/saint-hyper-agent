//! One power assertion per server. Dropping the last sender stops the worker.
use crate::{rpc::server_and_provider::load_settings, AppState};
use serde_json::{json, Value};
use std::{
    path::Path,
    process::Stdio,
    sync::{Arc, OnceLock},
};
use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Demand {
    mode: &'static str,
    busy: bool,
}

impl Demand {
    fn desired(self) -> bool {
        self.mode == "always" || (self.mode == "agent" && self.busy)
    }
}

fn mode(settings: &Value) -> &'static str {
    match settings["keepAwakeMode"].as_str() {
        Some("always") => "always",
        Some("agent") => "agent",
        _ => "off",
    }
}

#[derive(Clone, Default)]
pub(crate) struct Runtime(Arc<OnceLock<Worker>>);

struct Worker {
    demand: watch::Sender<Demand>,
    status: watch::Receiver<Value>,
}

impl AppState {
    pub fn start_keep_awake(&self) {
        self.keep_awake.0.get_or_init(|| {
            let binary = Path::new("/usr/bin/caffeinate");
            let available = cfg!(target_os = "macos") && binary.is_file();
            let initial = Demand {
                mode: mode(&load_settings(self)),
                busy: false,
            };
            let (demand, rx) = watch::channel(initial);
            let (tx, status) = watch::channel(snapshot(initial, available, false, None));
            tokio::spawn(supervise(rx, tx, available.then_some(binary)));
            Worker { demand, status }
        });
    }

    pub(crate) fn keep_awake_status(&self) -> watch::Receiver<Value> {
        self.start_keep_awake();
        self.keep_awake.0.get().unwrap().status.clone()
    }
}

impl Runtime {
    pub(crate) fn settings_changed(&self, settings: &Value) {
        if let Some(worker) = self.0.get() {
            worker.demand.send_if_modified(|d| {
                let next = mode(settings);
                if d.mode == next {
                    return false;
                }
                d.mode = next;
                true
            });
        }
    }
    pub(crate) fn set_busy(&self, busy: bool) {
        if let Some(worker) = self.0.get() {
            worker.demand.send_if_modified(|d| {
                let before = d.desired();
                d.busy = busy;
                before != d.desired()
            });
        }
    }
}

fn snapshot(d: Demand, available: bool, active: bool, error: Option<String>) -> Value {
    json!({"keepAwake":{"mode":d.mode,"available":available,"active":active,"error":error}})
}

async fn supervise(
    mut rx: watch::Receiver<Demand>,
    tx: watch::Sender<Value>,
    binary: Option<&Path>,
) {
    let mut failures = 0;
    let mut previous = None;
    'supervisor: loop {
        let d = *rx.borrow_and_update();
        if previous != Some(d.mode) {
            failures = 0;
            previous = Some(d.mode);
        }
        let publish = |d, active, error| {
            let next = snapshot(d, binary.is_some(), active, error);
            tx.send_if_modified(|v| {
                if *v == next {
                    false
                } else {
                    *v = next;
                    true
                }
            });
        };
        let Some(bin) = binary.filter(|_| d.desired()) else {
            publish(d, false, None);
            if rx.changed().await.is_err() {
                return;
            }
            continue;
        };
        if failures > 5 {
            publish(
                d,
                false,
                Some("caffeinate repeatedly exited. Change the mode to retry.".into()),
            );
            if rx.changed().await.is_err() {
                return;
            }
            continue;
        }
        let mut cmd = crate::provider_runtime::build_spawn_command(bin);
        cmd.args(["-dims", "-w", &std::process::id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        match saint_providers::process_tree::spawn(&mut cmd) {
            Ok((mut child, _tree)) => {
                publish(d, true, None);
                loop {
                    tokio::select! {
                        result = child.wait() => {
                            let current = *rx.borrow();
                            publish(current, false, Some(format!("caffeinate exited unexpectedly: {result:?}")));
                            break;
                        }
                        change = rx.changed() => {
                            let next = *rx.borrow_and_update();
                            if change.is_err() || !next.desired() {
                                if let Err(error) = child.kill().await {
                                    tracing::warn!(%error, "Could not stop caffeinate");
                                }
                                if change.is_err() { return; }
                                continue 'supervisor;
                            }
                            if previous != Some(next.mode) {
                                previous = Some(next.mode);
                                failures = 0;
                            }
                            publish(next, true, None);
                        }
                    }
                }
            }
            Err(error) => publish(d, false, Some(error.to_string())),
        }
        failures += 1;
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {},
            result = rx.changed() => if result.is_err() { return; },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mode_controls_demand() {
        for (mode, idle, active) in [
            ("off", false, false),
            ("agent", false, true),
            ("always", true, true),
        ] {
            assert_eq!(Demand { mode, busy: false }.desired(), idle);
            assert_eq!(Demand { mode, busy: true }.desired(), active);
        }
    }
    #[tokio::test]
    async fn switching_to_agent_observes_turns_started_while_off() {
        let state = AppState::with_db(None, None);
        state.start_keep_awake();
        let worker = state.keep_awake.0.get().unwrap();
        let mut changes = worker.demand.subscribe();
        state
            .keep_awake
            .settings_changed(&json!({"keepAwakeMode":"off"}));
        changes.borrow_and_update();
        state.keep_awake.set_busy(true);
        assert!(!changes.has_changed().unwrap());
        state
            .keep_awake
            .settings_changed(&json!({"keepAwakeMode":"agent"}));
        assert!(changes.borrow_and_update().desired());
        state.keep_awake.set_busy(false);
        assert!(changes.has_changed().unwrap());
        assert!(!changes.borrow().desired());
    }

    #[tokio::test]
    async fn spawn_failure_never_reports_active() {
        let d = Demand {
            mode: "always",
            busy: false,
        };
        let (requests, rx) = watch::channel(d);
        let (tx, mut status) = watch::channel(Value::Null);
        let task = tokio::spawn(supervise(
            rx,
            tx,
            Some(Path::new("/missing-saint-test/caffeinate")),
        ));
        status.changed().await.unwrap();
        assert_eq!(status.borrow()["keepAwake"]["active"], false);
        assert!(status.borrow()["keepAwake"]["error"].is_string());
        drop(requests);
        task.await.unwrap();
    }
}
