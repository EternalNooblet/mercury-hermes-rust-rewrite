use crate::readiness::{Snapshot, State};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Health {
    Disabled,
    Connected,
    Connecting,
    Disconnected,
    Backoff,
    Gap,
    AccountInUse,
    Configuration,
    Credentials,
}

impl Health {
    fn wire(self) -> Platform {
        use Health::*;
        let (state, error_code) = match self {
            Disabled => ("disabled", None),
            Connected => ("connected", None),
            Connecting => ("connecting", None),
            Disconnected => ("disconnected", None),
            Backoff => ("retrying", None),
            Gap => ("retrying", Some("intake_gap")),
            AccountInUse => ("fatal", Some("account_in_use")),
            Configuration => ("fatal", Some("configuration")),
            Credentials => ("fatal", Some("credentials")),
        };
        Platform { state, error_code }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Platform {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<&'static str>,
}
pub(crate) type Platforms = BTreeMap<&'static str, Platform>;

pub(crate) fn platforms(messaging: Option<&Value>, telegram: Option<&Value>) -> Platforms {
    let mut states = BTreeMap::new();
    // Connection names, account identities and provider error messages are private.
    // Reduce multiple connections for a stock platform to its most serious observation.
    let mut add = |platform, health: Health| {
        let previous = states.entry(platform).or_insert(health);
        *previous = (*previous).max(health);
    };
    if let Some(connections) = messaging.and_then(|m| m["connections"].as_array()) {
        for c in connections {
            let platform = match c["platform"].as_str() {
                Some("telegram") => "telegram",
                Some("discord") => "discord",
                Some("slack") => "slack",
                Some("whatsapp") => "whatsapp",
                Some("whatsapp_cloud") => "whatsapp_cloud",
                _ => continue,
            };
            let health = if c["enabled"] == false {
                Health::Disabled
            } else {
                match c["health"].as_str() {
                    Some("credentials") => Health::Credentials,
                    Some("configuration") => Health::Configuration,
                    Some("account_in_use") => Health::AccountInUse,
                    _ if c["gap"] == true => Health::Gap,
                    Some("ready") => Health::Connected,
                    Some("connecting") => Health::Connecting,
                    Some("backoff") => Health::Backoff,
                    _ => Health::Disconnected,
                }
            };
            add(platform, health);
        }
    }
    if let Some(t) = telegram.filter(|t| t["enabled"] == true) {
        add(
            "telegram",
            if t["connected"] == true {
                Health::Connected
            } else {
                Health::Disconnected
            },
        );
    }
    states.into_iter().map(|(k, v)| (k, v.wire())).collect()
}

pub(super) fn beat(snapshot: Snapshot, boot: &str, seq: u64) -> Vec<u8> {
    let state = match snapshot.state {
        State::Ready => "running",
        State::Degraded => "degraded",
        State::Draining => "draining",
    };
    serde_json::to_vec(&json!({
        "v":1, "kind":"beat", "boot_id":boot, "seq":seq,
        "status":{"gateway_running":true, "gateway_state":state, "gateway_exit_reason":null,
                  "gateway_platforms":snapshot.platforms}
    }))
    .expect("report consists of JSON values")
}
