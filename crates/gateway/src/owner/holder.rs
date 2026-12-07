//! Which private owner holds the address a gateway could not bind.
//!
//! A startup bind failure is diagnosed once. When the OS reports the address as
//! in use, the failure also asks this installation's private control sockets
//! whether one of its own Mercury owners is the listener that overlaps the
//! address. The answer is accepted only from an owner that identifies itself on
//! its own home-derived socket (same OS user, same profile) and advertises a
//! listener that takes the requested address in the same address family.
//! Everything else stays a plain occupied-address diagnostic: an unrelated
//! process, an unverifiable or foreign listener, and a bind failure that is not
//! an address conflict keep their own wording.
use super::{profile_id, query};
use std::{
    fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::timeout;

/// An owner answers `resolve-profile` immediately; a hung or foreign endpoint
/// must not delay a startup error beyond this.
const PROBE_TIMEOUT: Duration = Duration::from_millis(700);
/// A damaged profile store must not turn a startup error into a directory walk.
const MAX_CANDIDATES: usize = 32;

/// The private Mercury owner whose listener overlaps a failed bind.
#[derive(Debug)]
pub(crate) struct AddressHolder {
    pub profile: String,
    pub origin: String,
    pub state: String,
    pub accepting_work: bool,
}

impl AddressHolder {
    fn readiness(&self) -> String {
        if self.accepting_work {
            format!("state: {}", self.state)
        } else {
            format!("state: {}, not accepting work", self.state)
        }
    }
}

/// The owner of `home`'s profile store that listens where `bind` was attempted.
///
/// Candidates are the selected home, its registry root and its sibling
/// profiles: a second profile (or a standalone service beside a shared host) is
/// the case an operator needs to tell apart from an unrelated process.
pub(crate) async fn address_holder(home: &Path, bind: SocketAddr) -> Option<AddressHolder> {
    for candidate in candidates(home) {
        let Some(owner) = probe(&candidate).await else {
            continue;
        };
        let Some(listener) = listener_of(&owner.origin) else {
            continue;
        };
        if listener.port() != bind.port() || !addresses_overlap(listener.ip(), bind.ip()) {
            continue;
        }
        return Some(AddressHolder {
            profile: hermes_library::profiles::name_for_home(&candidate).to_owned(),
            origin: owner.origin,
            state: owner.state,
            accepting_work: owner.accepting_work,
        });
    }
    None
}

/// The startup error for a failed bind, preserving the OS error as the cause.
pub(crate) fn bind_error(
    bind: SocketAddr,
    error: std::io::Error,
    holder: Option<&AddressHolder>,
) -> anyhow::Error {
    let message = match holder {
        Some(holder) => format!(
            "Could not bind gateway to {bind}: the address is already held by this installation's Mercury gateway for profile '{}' ({}, listening at {}). Stop or drain that owner, or choose another --port",
            holder.profile,
            holder.readiness(),
            holder.origin,
        ),
        None if error.kind() == std::io::ErrorKind::AddrInUse => format!(
            "Could not bind gateway to {bind}: the address is occupied by another process. Stop that process or choose another --port"
        ),
        None => format!("Could not bind gateway to {bind}"),
    };
    anyhow::Error::new(error).context(message)
}

/// The selected home, its registry root and its sibling profiles, in a stable
/// order so a slow probe cannot change which owner is reported first.
fn candidates(home: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![home.to_path_buf()];
    if let Some(store) = home
        .parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "profiles"))
    {
        if let Some(root) = store.parent() {
            candidates.push(root.to_path_buf());
        }
        candidates.extend(
            fs::read_dir(store)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir()),
        );
    }
    candidates.sort();
    candidates.dedup();
    candidates.truncate(MAX_CANDIDATES);
    candidates
}

/// One private owner's own answer about its profile and listener.
struct Identity {
    origin: String,
    state: String,
    accepting_work: bool,
}

/// This home's own owner identity, or nothing when the socket is absent, does
/// not name this home, or is not a Mercury owner.
async fn probe(home: &Path) -> Option<Identity> {
    let expected = profile_id(home).ok()?;
    let reply = timeout(
        PROBE_TIMEOUT,
        query(
            home,
            "resolve-profile",
            serde_json::json!({ "home": expected }),
        ),
    )
    .await
    .ok()?
    .ok()??;
    let endpoint = &reply["endpoint"];
    if endpoint["implementation"] != "hermes-rust"
        || !super::same_profile(endpoint["profile_id"].as_str()?, &expected)
    {
        return None;
    }
    Some(Identity {
        origin: endpoint["api_origin"].as_str()?.to_owned(),
        state: reply["state"]
            .as_str()
            .filter(|state| matches!(*state, "ready" | "degraded" | "draining"))?
            .to_owned(),
        accepting_work: reply["accepting_work"] == true,
    })
}

/// The listener address an owner advertises as its `api_origin`.
fn listener_of(origin: &str) -> Option<SocketAddr> {
    origin.split_once("://")?.1.parse().ok()
}

/// Whether a listener on `held` takes the address a bind of `wanted` asks for,
/// proven in one address family: the same address, or a wildcard on either
/// side. Across families nothing is proven.
fn addresses_overlap(held: IpAddr, wanted: IpAddr) -> bool {
    match (held, wanted) {
        (IpAddr::V4(held), IpAddr::V4(wanted)) => {
            held.is_unspecified() || wanted.is_unspecified() || held == wanted
        }
        (IpAddr::V6(held), IpAddr::V6(wanted)) => {
            held.is_unspecified() || wanted.is_unspecified() || held == wanted
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Gateway, GatewayConfig, RunningGateway};
    use serde_json::{Value, json};
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    fn provider() -> hermes_engine::Config {
        hermes_engine::Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "bind-diagnostics".into(),
            api_key: String::new(),
            ..Default::default()
        }
    }

    /// A profile store root beside two named profiles.
    fn profile_store(root: &Path) -> (PathBuf, PathBuf) {
        let store = root.join("profiles");
        let first = store.join("first");
        let second = store.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        (first, second)
    }

    /// Start a profile gateway and publish the control socket the CLI would serve.
    async fn owner_on(home: &Path) -> (RunningGateway, CancellationToken, JoinHandle<()>) {
        let gateway = Gateway::start(GatewayConfig::new(home, provider()))
            .await
            .unwrap();
        let listener = super::super::transport::Listener::bind(home).unwrap();
        let stop = CancellationToken::new();
        let shared = gateway.shared.clone();
        let serving = home.to_path_buf();
        let control_stop = stop.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = control_stop.cancelled() => {}
                result = super::super::serve_control(listener, &serving, shared, control_stop.clone()) => {
                    result.unwrap()
                }
            }
        });
        (gateway, stop, task)
    }

    async fn stop_owner(gateway: RunningGateway, stop: CancellationToken, task: JoinHandle<()>) {
        stop.cancel();
        task.await.unwrap();
        gateway.shutdown().await.unwrap();
    }

    /// Answer one `resolve-profile` request with a crafted control result.
    fn answer_once(home: &Path, reply: Value) -> JoinHandle<()> {
        let mut listener = super::super::transport::Listener::bind(home).unwrap();
        tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            let request = super::super::read_line(&mut stream, 64 * 1024).await.unwrap();
            super::super::send_line(
                &mut stream,
                &json!({"protocol":1,"id":request["id"],"ok":true,"result":reply}),
            )
            .await
            .unwrap();
        })
    }

    /// Accept control connections and never answer them.
    fn answer_never(home: &Path) -> JoinHandle<()> {
        let mut listener = super::super::transport::Listener::bind(home).unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                held.push(listener.accept().await.unwrap());
            }
        })
    }

    fn resolved(home: &Path, origin: &str, state: &str) -> Value {
        json!({
            "resolve_protocol": 1, "state": state, "accepting_work": state != "draining",
            "attachable": true, "update_fenced": false,
            "endpoint": {"profile_id": profile_id(home).unwrap(), "implementation": "hermes-rust",
                "api_origin": origin},
        })
    }

    fn address(origin: &str) -> SocketAddr {
        listener_of(origin).unwrap()
    }

    #[tokio::test]
    async fn a_ready_owner_is_named_for_the_address_it_listens_on() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let (gateway, stop, task) = owner_on(&first).await;

        let holder = address_holder(&second, gateway.address())
            .await
            .expect("a sibling owner listens on the attempted address");
        assert_eq!(holder.profile, "first");
        assert_eq!(holder.state, "ready");
        assert!(holder.accepting_work);
        assert_eq!(holder.origin, gateway.http_url());

        stop_owner(gateway, stop, task).await;
    }

    #[tokio::test]
    async fn a_draining_owner_reports_its_state_and_refuses_new_work() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let (gateway, stop, task) = owner_on(&first).await;
        // Hold an admission so the drain waits instead of releasing the lock now.
        let admission = gateway.shared.admitted_operations.token();
        gateway.shared.start_drain(Duration::from_secs(10)).unwrap();

        let holder = address_holder(&second, gateway.address())
            .await
            .expect("the draining owner still listens on the attempted address");
        assert_eq!(holder.profile, "first");
        assert_eq!(holder.state, "draining");
        assert!(!holder.accepting_work, "a draining owner does not accept work");

        drop(admission);
        stop_owner(gateway, stop, task).await;
    }

    #[tokio::test]
    async fn an_unrelated_listener_is_not_an_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let held = listener.local_addr().unwrap();
        let (gateway, stop, task) = owner_on(&first).await;

        assert!(
            address_holder(&first, held).await.is_none(),
            "the owner listens on another port, not the held one"
        );
        assert!(
            address_holder(&second, held).await.is_none(),
            "an unrelated listener must not be attributed to a Mercury profile"
        );

        drop(listener);
        stop_owner(gateway, stop, task).await;
    }

    #[tokio::test]
    async fn a_matching_port_on_another_address_is_not_an_overlap() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let (gateway, stop, task) = owner_on(&first).await;

        let elsewhere = SocketAddr::from(([127, 0, 0, 2], gateway.address().port()));
        assert!(
            address_holder(&second, elsewhere).await.is_none(),
            "the port matches but the address does not, so nothing overlaps"
        );

        stop_owner(gateway, stop, task).await;
    }

    #[tokio::test]
    async fn a_foreign_gateway_does_not_prove_an_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (_, second) = profile_store(directory.path());
        let origin = "http://127.0.0.1:8765";
        let mut reply = resolved(&second, origin, "ready");
        reply["endpoint"]["implementation"] = json!("hermes-python");
        let responder = answer_once(&second, reply);

        assert!(
            address_holder(&second, address(origin)).await.is_none(),
            "a stock gateway is not this installation's Mercury owner"
        );
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn a_control_endpoint_for_another_home_does_not_prove_an_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let origin = "http://127.0.0.1:8766";
        let responder = answer_once(&second, resolved(&first, origin, "ready"));

        assert!(
            address_holder(&second, address(origin)).await.is_none(),
            "an identity that names another home is not proof"
        );
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn an_unknown_readiness_state_does_not_prove_an_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (_, second) = profile_store(directory.path());
        let origin = "http://127.0.0.1:8767";
        let responder = answer_once(&second, resolved(&second, origin, "starting"));

        assert!(
            address_holder(&second, address(origin)).await.is_none(),
            "only a reported readiness state is shown to the operator"
        );
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn a_control_endpoint_that_never_answers_does_not_delay_diagnostics() {
        let directory = tempfile::tempdir().unwrap();
        let (_, second) = profile_store(directory.path());
        let silent = answer_never(&second);
        let asked = tokio::time::timeout(
            PROBE_TIMEOUT * 4,
            address_holder(&second, "127.0.0.1:8768".parse().unwrap()),
        )
        .await;
        assert!(matches!(asked, Ok(None)), "a silent endpoint is no owner");
        silent.abort();
    }

    #[test]
    fn candidates_cover_the_store_and_stay_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let root = directory.path().to_path_buf();
        assert_eq!(
            candidates(&second),
            vec![root.clone(), first.clone(), second.clone()],
            "the home, its registry root and its siblings, in a stable order"
        );
        fs::write(root.join("profiles").join("notes.txt"), "not a profile").unwrap();
        assert!(
            !candidates(&second).contains(&root.join("profiles").join("notes.txt")),
            "a file in the store is not a profile home"
        );
        for index in 0..40 {
            fs::create_dir_all(root.join("profiles").join(format!("profile-{index:02}"))).unwrap();
        }
        assert_eq!(
            candidates(&second).len(),
            MAX_CANDIDATES,
            "a damaged store cannot turn the diagnostic into a directory walk"
        );
    }

    #[test]
    fn overlap_is_proven_in_one_address_family_only() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(addresses_overlap(loopback, loopback));
        assert!(addresses_overlap("0.0.0.0".parse().unwrap(), loopback));
        assert!(addresses_overlap(loopback, "0.0.0.0".parse().unwrap()));
        assert!(!addresses_overlap("127.0.0.2".parse().unwrap(), loopback));
        assert!(
            !addresses_overlap("::1".parse().unwrap(), loopback),
            "across families nothing is proven"
        );
        assert!(addresses_overlap("::1".parse().unwrap(), "::1".parse().unwrap()));
    }

    #[test]
    fn an_owner_origin_is_read_as_a_listener_address() {
        assert_eq!(
            listener_of("http://127.0.0.1:8765"),
            Some("127.0.0.1:8765".parse().unwrap())
        );
        assert_eq!(
            listener_of("https://[::1]:8765"),
            Some("[::1]:8765".parse().unwrap())
        );
        assert_eq!(listener_of("127.0.0.1:8765"), None, "an origin needs a scheme");
        assert_eq!(listener_of("http://localhost"), None);
    }

    #[test]
    fn a_bind_failure_names_the_address_the_owner_and_the_os_error() {
        let holder = AddressHolder {
            profile: "first".into(),
            origin: "http://127.0.0.1:8765".into(),
            state: "ready".into(),
            accepting_work: true,
        };
        let error = bind_error(
            "127.0.0.1:8765".parse().unwrap(),
            std::io::Error::new(std::io::ErrorKind::AddrInUse, "the fixture socket is in use"),
            Some(&holder),
        );
        let text = format!("{error:#}");
        assert!(text.contains("127.0.0.1:8765"), "the attempted address is named");
        assert!(text.contains("profile 'first'"), "the owning profile is named");
        assert!(text.contains("state: ready"), "the readiness state is named");
        assert!(
            text.contains("the fixture socket is in use"),
            "the OS error stays the cause"
        );

        let draining = AddressHolder {
            state: "draining".into(),
            accepting_work: false,
            ..holder
        };
        let text = format!(
            "{:#}",
            bind_error(
                "127.0.0.1:8765".parse().unwrap(),
                std::io::Error::new(std::io::ErrorKind::AddrInUse, "held"),
                Some(&draining)
            )
        );
        assert!(text.contains("state: draining, not accepting work"), "{text}");
    }

    #[test]
    fn an_occupied_address_without_an_owner_stays_a_port_collision() {
        let error = bind_error(
            "127.0.0.1:8765".parse().unwrap(),
            std::io::Error::new(std::io::ErrorKind::AddrInUse, "occupied"),
            None,
        );
        let text = format!("{error:#}");
        assert!(text.contains("127.0.0.1:8765"));
        assert!(text.contains("occupied by another process"));
        assert!(!text.contains("Mercury gateway"), "no owner is claimed");
    }

    #[test]
    fn other_bind_failures_are_not_reported_as_a_collision() {
        let error = bind_error(
            "127.0.0.1:80".parse().unwrap(),
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied"),
            None,
        );
        let text = format!("{error:#}");
        assert!(text.contains("127.0.0.1:80"));
        assert!(!text.contains("occupied"));
        assert!(text.contains("permission denied"));
    }
}
