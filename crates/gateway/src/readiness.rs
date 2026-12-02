//! Local, bounded observations used by both discovery and health reporting.
use crate::Shared;
use serde::Serialize;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::time::timeout;

const INTERVAL: Duration = Duration::from_secs(15);
const DEADLINE: Duration = Duration::from_secs(2);
const STALE: Duration = Duration::from_secs(45);
const MIN_FREE_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    Ready,
    Degraded,
    Draining,
}
impl State {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Degraded => "degraded",
            Self::Draining => "draining",
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub(super) struct Reason {
    pub component: String,
    pub code: String,
    pub message: String,
}
impl Reason {
    fn new(component: impl Into<String>, code: &str, message: &str) -> Self {
        Self {
            component: component.into(),
            code: code.into(),
            message: message.into(),
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub(super) struct Snapshot {
    pub state: State,
    pub reasons: Vec<Reason>,
}
#[derive(Default)]
struct Observation {
    sampled: Option<Instant>,
    reasons: Vec<Reason>,
}
#[derive(Default)]
pub(super) struct Readiness {
    observation: Mutex<Observation>,
    recovery: Mutex<Vec<Reason>>,
    local_running: Arc<AtomicBool>,
}
impl Readiness {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn record_degradation(&self, component: &str, code: &str, message: &str) {
        let mut reasons = crate::lock(&self.recovery);
        if !reasons
            .iter()
            .any(|reason| reason.component == component && reason.code == code)
        {
            reasons.push(Reason::new(component, code, message));
        }
    }

    /// The worker owns only a weak reference between samples and stops on shutdown.
    pub(super) fn start(shared: &Arc<Shared>) {
        let weak = Arc::downgrade(shared);
        let shutdown = shared.shutdown.clone();
        shared.gateway_tasks.spawn(async move {
            loop {
                let Some(shared) = weak.upgrade() else { break };
                let sample = async {
                    let mut reasons = Vec::new();
                    if shared.provider.validate().is_err() {
                        reasons.push(Reason::new("configuration", "invalid_provider", "Review the provider configuration."));
                    }
                    let library = shared.library.clone();
                    let scheduler = shared.scheduler.clone();
                    let disk_path = library.root().to_owned();
                    let running = shared.readiness.local_running.clone();
                    let local = if running.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                        Some(tokio::task::spawn_blocking(move || {
                            struct Clear(Arc<AtomicBool>);
                            impl Drop for Clear { fn drop(&mut self) { self.0.store(false, Ordering::Release); } }
                            let _clear = Clear(running);
                            let stores_ok = library.projects().is_ok() && scheduler.jobs().is_ok();
                            (stores_ok, fs2::available_space(disk_path))
                        }))
                    } else { None };
                    let observed = match local { Some(task) => timeout(DEADLINE, task).await.ok().and_then(Result::ok), None => None };
                    match observed {
                        Some((store_ok, disk)) => {
                            if !store_ok { reasons.push(Reason::new("storage", "unavailable", "Check profile storage access and integrity.")); }
                            match disk {
                                Ok(bytes) if bytes < MIN_FREE_BYTES => reasons.push(Reason::new("disk", "low_space", "Free disk space on the profile volume.")),
                                Ok(_) => {},
                                Err(_) => reasons.push(Reason::new("disk", "unavailable", "Check free space on the profile volume.")),
                            }
                        },
                        _ => {
                            reasons.push(Reason::new("storage", "observation_unavailable", "Profile storage could not be checked in time."));
                            reasons.push(Reason::new("disk", "observation_unavailable", "Free disk space could not be checked in time."));
                        }
                    }
                    match timeout(DEADLINE, shared.messaging.status(&shared.profile_id)).await {
                        Ok(Ok(status)) => adapter_reasons(&status, &mut reasons),
                        _ => reasons.push(Reason::new("messaging", "observation_unavailable", "Messaging connections could not be checked in time.")),
                    }
                    match timeout(DEADLINE, shared.telegram.status()).await {
                        Ok(Ok(status)) if status["enabled"] == true && status["connected"] != true => {
                            reasons.push(Reason::new("telegram", "disconnected", "Check the enabled Telegram connection."));
                        }
                        Ok(Ok(_)) => {},
                        _ => reasons.push(Reason::new("telegram", "observation_unavailable", "Telegram status could not be checked in time.")),
                    }
                    let mut observation = shared.readiness.observation.lock().unwrap_or_else(|p| p.into_inner());
                    *observation = Observation { sampled: Some(Instant::now()), reasons };
                };
                tokio::select! { _ = shutdown.cancelled() => break, _ = sample => {} }
                drop(shared);
                tokio::select! { _ = shutdown.cancelled() => break, _ = tokio::time::sleep(INTERVAL) => {} }
            }
        });
    }

    pub(super) fn snapshot(&self, draining: bool) -> Snapshot {
        let observation = self.observation.lock().unwrap_or_else(|p| p.into_inner());
        let mut reasons = observation.reasons.clone();
        reasons.extend(crate::lock(&self.recovery).iter().cloned());
        match observation.sampled {
            None => reasons.push(Reason::new(
                "readiness",
                "pending",
                "Local readiness checks are pending.",
            )),
            Some(at) if at.elapsed() > STALE => reasons.push(Reason::new(
                "readiness",
                "stale",
                "Local readiness checks have not completed recently.",
            )),
            _ => {}
        }
        let state = if draining {
            State::Draining
        } else if reasons.is_empty() {
            State::Ready
        } else {
            State::Degraded
        };
        if draining {
            reasons.push(Reason::new(
                "owner",
                "draining",
                "Wait for profile release before starting a replacement.",
            ));
        }
        Snapshot { state, reasons }
    }
}

fn adapter_reasons(status: &serde_json::Value, reasons: &mut Vec<Reason>) {
    let Some(connections) = status.get("connections").and_then(|v| v.as_array()) else {
        reasons.push(Reason::new(
            "messaging",
            "invalid_observation",
            "Messaging connection status is unavailable.",
        ));
        return;
    };
    for connection in connections {
        if connection["enabled"] == false {
            continue;
        }
        let component = format!(
            "messaging:{}",
            connection["name"].as_str().unwrap_or("unknown")
        );
        let (code, message) = match connection["health"].as_str() {
            Some("ready") => ("", ""),
            Some("connecting") => (
                "connecting",
                "Wait for the messaging connection to become ready.",
            ),
            Some("backoff") => ("backoff", "Check the messaging connection and retry."),
            Some("account_in_use") => (
                "account_in_use",
                "Release the messaging account from its other owner.",
            ),
            Some("credentials") => (
                "credentials",
                "Review the messaging connection credentials.",
            ),
            Some("configuration") => (
                "configuration",
                "Review the messaging connection configuration.",
            ),
            Some("stopped") => (
                "stopped",
                "Restart or reconfigure the enabled messaging connection.",
            ),
            _ => ("unknown", "Check the messaging connection status."),
        };
        if !code.is_empty() {
            reasons.push(Reason::new(&component, code, message));
        }
        if connection["gap"] == true {
            reasons.push(Reason::new(
                &component,
                "gap",
                "Review the messaging intake gap.",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn disabled_connections_do_not_degrade_but_enabled_failures_and_gaps_do() {
        let mut reasons = Vec::new();
        adapter_reasons(
            &json!({"connections":[
                {"name":"off","enabled":false,"health":"stopped"},
                {"name":"live","enabled":true,"health":"credentials","gap":true}
            ]}),
            &mut reasons,
        );
        assert_eq!(reasons.len(), 2);
        assert_eq!(reasons[0].code, "credentials");
        assert_eq!(reasons[1].code, "gap");
    }

    #[test]
    fn unknown_sample_is_not_ready_and_draining_takes_precedence() {
        let readiness = Readiness::new();
        assert_eq!(readiness.snapshot(false).state, State::Degraded);
        assert_eq!(readiness.snapshot(true).state, State::Draining);
    }
}
