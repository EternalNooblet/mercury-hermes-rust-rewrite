//! A window subscribes to the selected gateway even when another client owns the active turn.
use super::{Message, connections};
use hermes_engine::{CancellationToken, Config, Entry, History, Status, ToolCall, Turn};
use hermes_gateway::client::{ClientError, ClientMessage, ClientOptions, ConnectionState, GatewayClient};
use iced::{Task, futures::SinkExt};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}},
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Audience {
    General,
    Project { project_id: String },
    Bot { registration_id: String, profile_name: String },
    Group { group_id: String },
    Retired,
}
impl Audience {
    pub fn for_roster(roster: &hermes_library::RosterAudience) -> Self {
        match roster {
            hermes_library::RosterAudience::Bot { registration_id, profile_name } => Self::Bot { registration_id: registration_id.clone(), profile_name: profile_name.clone() },
            hermes_library::RosterAudience::Group { group_id } => Self::Group { group_id: group_id.clone() },
        }
    }
}
pub(super) fn audience(value: &Value) -> Option<Audience> { serde_json::from_value(value.get("audience")?.clone()).ok() }
pub(super) fn in_project_scope(value: &Value, scope: Option<&str>) -> bool {
    if !value["roster_audience"].is_null() { return false; }
    match audience(value) {
        Some(Audience::General) => scope.is_none() && value["project_id"].is_null(),
        Some(Audience::Project { project_id }) => scope == Some(project_id.as_str()) && value["project_id"].as_str() == Some(project_id.as_str()),
        _ => false,
    }
}
pub(super) fn snapshot_in_scope(value:&Value, scope:Option<&str>, roster:Option<&hermes_library::RosterAudience>, advertised:bool)->bool {
    let expected=roster.map(Audience::for_roster).unwrap_or_else(||scope.map(|id|Audience::Project{project_id:id.into()}).unwrap_or(Audience::General));
    match audience(value) {
        Some(actual)=>actual==expected,
        None=>!advertised && roster.is_none(),
    }
}

const POLICY_INVALID: &str = "Gateway permission changed";
fn resume_error(error: ClientError) -> String {
    if matches!(error.reason(), Some("permission_denied" | "policy_changed")) { POLICY_INVALID.into() } else { error.to_string() }
}
/// `<method>: <message>` plus the gateway's own refusal detail. The stock dispatcher answers
/// `invalid_params` and puts the offending keys in `data.fields`/`data.field`/`data.detail`, so the
/// banner alone never says which key it refused.
/// An activation the backend cannot serve is not a resume failure: the plain resume still can be
/// tried, so a stale runtime id or a backend without `session.activate` both fall through.
fn activation_is_recoverable(error: &ClientError) -> bool {
    unknown_method(error) || matches!(error.reason(), Some("not_found"))
}

/// `unknown method`: the backend does not serve the call at all (`-32601`, or its own message),
/// which is how a method from the other stock dialect reads.
fn unknown_method(error: &ClientError) -> bool {
    match error {
        ClientError::Rpc { code, message, .. } => *code == Some(-32601) || message.contains("unknown method"),
        _ => false,
    }
}
fn describe_error(method: &str, error: &ClientError) -> String {
    let mut text = format!("{method}: {error}");
    if let ClientError::Rpc { data, .. } = error {
        for key in ["fields", "field", "detail"] {
            if let Some(value) = data.get(key).filter(|value| !value.is_null()) {
                let shown = match value { Value::String(text) => text.clone(), other => other.to_string() };
                text.push_str(&format!(" [{key}: {}]", shown.chars().take(120).collect::<String>()));
            }
        }
    }
    text
}
/// Whether a refusal is a stock gateway's parameter contract turning down a key it does not
/// declare: the canonical dispatcher answers `invalid_params` and the Pydantic fallback names
/// the extra input. A Mercury gateway's refusal carries its own reason text instead.
fn stock_refusal(error: &ClientError) -> bool {
    match error {
        ClientError::Rpc { message, .. } => {
            let message = message.trim();
            message == "invalid_params" || message.contains("invalid params for")
                || message.contains("Extra inputs are not permitted")
        }
        _ => false,
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Route {
    Local,
    Remote {
        origin: String,
        /// The authenticated dashboard URL for a stock gateway.
        stock_base: Option<String>,
        /// The profile a host-scoped stock socket addresses, carried as the `profile` parameter.
        /// The dashboard authorizes the whole host, while a `/p/<name>` mount is a cookie-only
        /// page a bearer client cannot open (it answers 302 to /auth/login).
        profile: Option<String>,
        token: String,
        binding: String,
        tls_ca: Option<PathBuf>,
        tls_pin: Option<Vec<u8>>,
    },
}

fn tls_ca(value: &str) -> Option<PathBuf> {
    (!value.trim().is_empty()).then(|| PathBuf::from(value.trim()))
}

#[derive(Clone, serde::Deserialize)]
pub(super) struct StockProfile {
    pub name: String,
    pub model: Option<String>,
}

/// A profile name is any single decoder-safe segment. The name travels as an RPC parameter, not a
/// URL path, so the only names refused are ones that are empty, longer than the gateway accepts, or
/// could address another directory (a separator, `.`/`..`, a control character). No cap on how
/// many profiles a host serves, and no assumed naming scheme.
fn valid_stock_profile(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !matches!(name, "." | "..")
        && name.trim() == name
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

impl Route {
    pub fn remote(root: &Path, origin: &str, ca: &str) -> Result<Self, String> {
        let origin = origin.trim().trim_end_matches('/').to_owned();
        if origin.is_empty() { return Err("Select a gateway URL before opening a chat.".into()); }
        let token = connections::saved_token(root, &origin)?;
        let (binding, stock) = if token.is_empty() {
            super::gateway_oauth::view_identity(root, &origin)?
        } else {
            (token_binding(&token), false)
        };
        let tls_ca = tls_ca(ca);
        let tls_pin = tls_ca.is_none().then(|| crate::tls_trust::pin(root, &origin)).flatten();
        let stock_base = stock.then(|| origin.clone());
        Ok(Self::Remote { origin, stock_base, profile: None, token, binding, tls_ca, tls_pin })
    }
    pub fn auth_origin(&self) -> Option<&str> {
        match self {
            Self::Remote { origin, stock_base, .. } => Some(stock_base.as_deref().unwrap_or(origin)),
            Self::Local => None,
        }
    }
    pub fn is_stock(&self) -> bool {
        matches!(self, Self::Remote { stock_base: Some(_), .. })
    }
    /// The profile this route addresses on a host-scoped stock socket, when it names one.
    pub fn profile(&self) -> Option<&str> {
        match self {
            Self::Remote { profile, .. } => profile.as_deref(),
            Self::Local => None,
        }
    }
    /// The profile a host-scoped stock socket addresses, when the route names one.
    pub fn stock_profile(&self) -> Option<&str> {
        match self { Self::Remote { profile, .. } => profile.as_deref(), Self::Local => None }
    }
    fn for_stock_profile(mut self, profile: &str) -> Result<Self, String> {
        if let Self::Remote { stock_base: Some(_), profile: slot, .. } = &mut self {
            if !valid_stock_profile(profile) {
                return Err("Invalid gateway profile name.".into());
            }
            // One root socket addresses every profile the host serves; only the parameter says
            // which, so the connection, its sign-in and its TLS pin stay the root's.
            *slot = (profile != "default").then(|| profile.to_owned());
        }
        Ok(self)
    }
    pub fn selected(root: &Path, state: &connections::State) -> Result<Self, String> {
        match state.config.mode {
            connections::Mode::Local => Ok(Self::Local),
            connections::Mode::Ssh => {
                let tunnel = state.tunnel.as_ref()
                    .ok_or("Connect the selected SSH tunnel before opening a chat.")?;
                let pin = tls_ca(&state.config.tls_ca).is_none()
                    .then(|| crate::tls_trust::pin(root, &tunnel.url)).flatten();
                Ok(Self::Remote {
                    origin: tunnel.url.clone(),
                    stock_base: None,
                    profile: None,
                    token: tunnel.token.clone(),
                    binding: token_binding(&tunnel.token),
                    tls_ca: tls_ca(&state.config.tls_ca),
                    tls_pin: pin,
                })
            }
            connections::Mode::Remote | connections::Mode::Cloud => {
                Self::remote(root, &state.config.url, &state.config.tls_ca)?
                    .for_stock_profile(state.stock_profile())
            }
        }
    }
}

fn token_binding(token: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref())
}

impl Route {
    pub fn view_key(&self) -> Option<String> {
        match self {
        Self::Remote { origin, binding, profile: Some(profile), .. } =>
            Some(format!("{}:{}:{}:{}", origin.len(), origin, binding, profile)),
        // A route without a named profile keeps the key it has always had: `gateway-views`
        // directories and their saved `last-general-session` must survive the update.
        Self::Remote { origin, binding, profile: None, .. } =>
            Some(format!("{}:{}:{}", origin.len(), origin, binding)),
        Self::Local => None,
    }
    }
}

pub(super) struct Connection {
    pub route: Route,
    root: PathBuf,
    provider: Mutex<Config>,
    client: GatewayClient,
    connecting: tokio::sync::Mutex<()>,
    configuration: tokio::sync::Mutex<()>,
    owner_instance: Mutex<Option<String>>,
    stock_sessions: Mutex<HashMap<String, StockSession>>,
    /// Set once a remote gateway refuses the Mercury shape, which proves it is stock: every
    /// later call on this connection is prepared in the stock dialect.
    stock: AtomicBool,
    /// Set when the stock gateway refuses the canonical (`hermes-gateway-v1`) shape too, which
    /// proves it speaks the older polling contract (`idempotency_key`, no `scope`/`query`).
    legacy: AtomicBool,
    selection: AtomicU64,
    stop: CancellationToken,
}

struct StockSession {
    runtime: String,
    attached: bool,
}

impl Connection {
    pub fn new(root: PathBuf, route: Route, provider: Config) -> Arc<Self> {
        let (tls_ca, tls_pin) = match &route {
            Route::Local => (None, None),
            Route::Remote { tls_ca, tls_pin, .. } => (tls_ca.clone(), tls_pin.clone()),
        };
        Arc::new(Self {
            root,
            route,
            provider: Mutex::new(provider),
            client: GatewayClient::new(ClientOptions { tls_ca, tls_pin, ..Default::default() }),
            connecting: Default::default(),
            configuration: Default::default(),
            owner_instance: Mutex::new(None),
            stock_sessions: Mutex::new(HashMap::new()),
            stock: AtomicBool::new(false),
            legacy: AtomicBool::new(false),
            selection: AtomicU64::new(0),
            stop: CancellationToken::new(),
        })
    }
    pub fn close(&self) { self.stop.cancel(); self.client.close(); }
    pub fn is_open(&self) -> bool { self.client.connection_state() == ConnectionState::Open }
    /// Whether this connection speaks the stock gateway's dialect: the route recognized one,
    /// or a refused Mercury-shaped call made the gateway prove it.
    pub fn is_stock(&self) -> bool { self.route.is_stock() || self.stock.load(Ordering::SeqCst) }
    pub fn watch_policy(self: Arc<Self>) -> Task<Message> {
        let mut events = self.client.subscribe();
        let stop = self.stop.clone();
        let route = self.route.clone();
        let stream = iced::stream::channel::<Option<bool>>(4, async move |mut out| loop {
            let message = tokio::select! { _ = stop.cancelled() => return, result = events.recv() => result };
            match message {
                Ok(ClientMessage::Event(frame)) => {
                    let event = frame.get("params").unwrap_or(&frame);
                    let withdrawn = event["type"] == "teams.membership.withdrawn";
                    if (withdrawn || event["type"] == "teams.policy.changed") && out.send(Some(withdrawn)).await.is_err() { return; }
                }
                Ok(ClientMessage::State(ConnectionState::Closed | ConnectionState::Error)) => { if out.send(None).await.is_err() {return;} }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        });
        Task::run(stream, move |event| match event {Some(withdrawn)=>Message::GatewayPolicy(route.clone(), withdrawn),None=>Message::GatewayOffline(route.clone())})
    }
    pub fn matches(&self, root: &Path, route: &Route) -> bool {
        self.root == root && self.route == *route
    }
    #[cfg(test)]
    pub fn has_startup_provider(&self, provider: &Config) -> bool {
        let captured = self.provider.lock().unwrap();
        captured.base_url == provider.base_url && captured.api_key == provider.api_key
            && captured.kind == provider.kind && captured.cliproxyapi == provider.cliproxyapi
            && captured.model == provider.model
    }
    pub fn select_settings(&self) -> u64 {
        self.selection.fetch_add(1, Ordering::SeqCst) + 1
    }
    fn selection_is_current(&self, selection: u64) -> Result<(), String> {
        if self.selection.load(Ordering::SeqCst) == selection { Ok(()) }
        else { Err("The selected settings changed before they were applied".into()) }
    }
    pub async fn connect(&self) -> Result<(), String> {
        let _guard = self.connecting.lock().await;
        if self.client.connection_state() == ConnectionState::Open {
            return Ok(());
        }
        match &self.route {
            Route::Local => {
                let provider = self.provider.lock().unwrap().clone();
                let owner = hermes_gateway::owner::ensure_local(&self.root, &provider)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                owner
                    .connect(&self.client)
                    .await
                    .map_err(|e| format!("Could not attach to the local gateway: {e}"))?;
                *self.owner_instance.lock().unwrap() = Some(owner.instance_id().to_owned());
                Ok(())
            }
            Route::Remote { origin, stock_base, token, tls_ca, tls_pin, .. } => {
                let auth_origin = stock_base.as_deref().unwrap_or(origin);
                if stock_base.is_some() {
                    for session in self.stock_sessions.lock().unwrap().values_mut() {
                        session.attached = false;
                    }
                }
                if origin.starts_with("https://") && tls_ca.is_none() {
                    let certificate = hermes_gateway::client::probe_tls(origin)
                        .await
                        .map_err(|e| e.to_string())?;
                    if tls_pin.as_deref() != Some(certificate.der.as_slice()) {
                        crate::tls_trust::save_pending(
                            &self.root,
                            auth_origin,
                            &certificate.fingerprint,
                            &certificate.der,
                        )?;
                        return Err(format!("TLS_CERT_REQUIRED:{auth_origin}"));
                    }
                }
                let bearer = if token.is_empty() {
                    super::gateway_oauth::access_token(&self.root, auth_origin).await?
                } else {
                    token.clone()
                };
                match self.client.connect_remote(origin, &bearer).await {
                    Err(error) if token.is_empty() && error.reason() == Some("unauthorized") => {
                        let fresh = super::gateway_oauth::refresh_rejected(&self.root, auth_origin, &bearer).await?;
                        self.client.connect_remote(origin, &fresh).await.map_err(|e| e.to_string())
                    }
                    result => result.map_err(|e| e.to_string()),
                }
            }
        }
    }
    pub async fn stock_profiles(&self) -> Result<Vec<StockProfile>, String> {
        let Route::Remote { stock_base: Some(base), tls_ca, tls_pin, .. } = &self.route else {
            return Ok(Vec::new());
        };
        self.connect().await?;
        let bearer = super::gateway_oauth::access_token(&self.root, base).await?;
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none());
        builder = match (tls_ca.as_deref(), tls_pin.as_deref()) {
            (None, None) => builder,
            (ca, pin) => builder.use_preconfigured_tls(
                hermes_gateway::client::tls_client_config(ca, pin).map_err(|error| error.to_string())?,
            ),
        };
        #[derive(serde::Deserialize)]
        struct Profiles { profiles: Vec<StockProfile> }
        let mut profiles = builder.build().map_err(|error| error.to_string())?
            .get(format!("{base}/api/profiles"))
            .bearer_auth(bearer)
            .send().await.map_err(|error| error.to_string())?
            .error_for_status().map_err(|error| error.to_string())?
            .json::<Profiles>().await.map_err(|error| error.to_string())?
            .profiles;
        profiles.retain(|profile| valid_stock_profile(&profile.name));
        Ok(profiles)
    }
    pub async fn request(&self, method: &str, mut params: Value) -> Result<Value, String> {
        self.connect().await?;
        let polling = self.legacy.load(Ordering::SeqCst);
        // The caller's own page size, before the canonical clamp narrows it: a replay on the
        // polling dialect must not hand the sidebar a 200-row page it never asked for.
        let asked_limit = params.get("limit").and_then(Value::as_i64);
        if self.is_stock() {
            self.prepare_stock_request_for(method, &mut params, polling).await?;
        }
        let result = if self.is_stock() && params.get("idempotency_key").is_some() {
            let result = self.client.request(method, params.clone()).await;
            match result {
                Err(error @ ClientError::Rpc { code: Some(-32602), .. }) if error.to_string().contains("idempotency_key") => {
                    params.as_object_mut().unwrap().remove("idempotency_key");
                    self.client.request(method, params).await
                }
                result => result,
            }
        } else {
            match self.client.request(method, params.clone()).await {
                Err(error) if stock_refusal(&error) =>
                    self.replay_stock_shape(method, &params, polling, asked_limit).await.unwrap_or(Err(error)),
                reply => reply,
            }
        }.map_err(|e| describe_error(method, &e))?;
        if self.is_stock() && method == "session.create" {
            let stored = result["stored_session_id"].as_str()
                .filter(|id| !id.is_empty()).ok_or("The gateway returned no stored session ID")?;
            self.remember_stock_session(stored, &result)?;
        }
        Ok(result)
    }
    /// A remote gateway that refuses a parameter contract is speaking the other stock dialect:
    /// the Mercury shape proves it is stock, and the canonical shape being refused proves it is the
    /// older polling one. Rebuild the payload for that dialect, replay the call once, and keep the
    /// winner for the rest of the connection. `None` when there is no other shape to try.
    async fn replay_stock_shape(
        &self, method: &str, sent: &Value, polling: bool, asked_limit: Option<i64>,
    ) -> Option<Result<Value, ClientError>> {
        if !matches!(&self.route, Route::Remote { .. }) || polling { return None; }
        // Build the other dialect's payload without touching the connection: a probe that is not
        // even different, or that the backend refuses too, must leave the canonical shape in place.
        // An unclassified remote probes the canonical shape (that is what the refusal proved it
        // speaks); only a route already listing canonically probes the older polling contract.
        let target_polling = self.is_stock();
        let mut replay = sent.clone();
        self.prepare_stock_request_for(method, &mut replay, target_polling).await.ok()?;
        if target_polling && method == "session.list"
            && let Some(limit) = asked_limit
            && let Some(input) = replay.as_object_mut() {
            input.insert("limit".into(), json!(limit.clamp(1, 1_000)));
        }
        if replay == *sent { return None; }
        let reply = self.client.request(method, replay).await;
        if reply.is_ok() {
            self.stock.store(true, Ordering::SeqCst);
            if target_polling { self.legacy.store(true, Ordering::SeqCst); }
        }
        Some(reply)
    }
    fn stock_runtime(&self, stored: &str, attached: bool) -> Option<String> {
        self.stock_sessions.lock().unwrap().get(stored)
            .filter(|session| match attached {
                true => session.attached,
                false => true,
            })
            .map(|session| session.runtime.clone())
    }
    fn remember_stock_session(&self, stored: &str, snapshot: &Value) -> Result<(), String> {
        let runtime = snapshot["session_id"].as_str()
            .filter(|id| !id.is_empty()).ok_or("The gateway returned no live session ID")?;
        self.stock_sessions.lock().unwrap().insert(stored.to_owned(), StockSession {
            runtime: runtime.to_owned(), attached: true,
        });
        Ok(())
    }
    async fn prepare_stock_request(&self, method: &str, params: &mut Value) -> Result<(), String> {
        self.prepare_stock_request_for(method, params, self.legacy.load(Ordering::SeqCst)).await
    }
    async fn prepare_stock_request_for(&self, method: &str, params: &mut Value, legacy: bool) -> Result<(), String> {
        match method {
            "session.list" => {
                // The canonical list contract is closed and its handler is strict: no `archive`,
                // `limit` in 1..=200, and a `query` of 1..=200 characters beside `scope: "stored"`.
                // Archived rows arrive with the page (the app filters them itself); the older
                // polling dialect takes neither `scope` nor `query`, lists stored rows anyway, and
                // pages up to 1,000 - so it keeps the sidebar's wider history window.
                let input = params.as_object_mut().ok_or("Invalid stock session list parameters")?;
                let ceiling = if legacy { 1_000 } else { 200 };
                let limit = input.get("limit").and_then(Value::as_i64).unwrap_or(ceiling).clamp(1, ceiling);
                let query = input.get("query").and_then(Value::as_str).map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(|text| text.chars().take(200).collect::<String>());
                let title = input.get("title").filter(|value| value.is_string()).cloned();
                let hidden = input.get("include_hidden").filter(|value| value.is_boolean()).cloned();
                input.clear();
                match (title, legacy) {
                    // A title is an identity lookup on both dialects, and the canonical one refuses
                    // it beside a scope.
                    (Some(title), _) => {
                        input.insert("title".into(), title);
                        input.insert("limit".into(), json!(limit));
                    }
                    (None, true) => { input.insert("limit".into(), json!(limit)); }
                    (None, false) => {
                        input.insert("scope".into(), json!("stored"));
                        input.insert("limit".into(), json!(limit));
                        // Per-row `workspace`/`cwd`: the sidebar groups chats by project folder.
                        input.insert("picker".into(), json!(true));
                        if let Some(query) = query { input.insert("query".into(), json!(query)); }
                    }
                }
                if let Some(hidden) = hidden { input.insert("include_hidden".into(), hidden); }
            }
            "session.create" => {
                let input = params.as_object_mut().ok_or("Invalid stock session creation parameters")?;
                input.remove("generation_options");
                input.remove("profile");
                // Both dialects key a creation, but by different names: the canonical gateway takes
                // `request_id` (and `project_id`), the polling one only `idempotency_key`.
                if legacy {
                    if let Some(request) = input.remove("request_id") {
                        input.insert("idempotency_key".into(), request);
                    }
                    input.remove("project_id");
                }
            }
            "prompt.submit" | "session.title" | "session.interrupt" | "file.attach" | "approval.respond" => {
                let stored = params["session_id"].as_str().ok_or("Missing stored session ID")?;
                let runtime = match self.stock_runtime(stored, true) {
                    Some(runtime) => runtime,
                    None => self.resume(stored, false).await?["session_id"].as_str()
                        .ok_or("The gateway returned no live session ID")?.to_owned(),
                };
                params["session_id"] = json!(runtime);
                let input = params.as_object_mut().expect("session parameters form an object");
                match method {
                    "prompt.submit" => input.retain(|key, _| matches!(key.as_str(), "session_id" | "text" | "queued" | "surface")),
                    "approval.respond" => { input.remove("prompt_id"); }
                    _ => {}
                }
                input.remove("execution_generation");
            }
            _ => {}
        }
        self.address_profile(method, params);
        Ok(())
    }
    /// Address the route's profile on the shared, host-scoped stock socket. Only the methods whose
    /// contracts declare `profile` get it; the RPC trace shows it on the wire.
    fn address_profile(&self, method: &str, params: &mut Value) {
        if let Some(profile) = self.route.stock_profile()
            && matches!(method, "session.list" | "session.create" | "session.resume" | "prompt.submit"
                | "approval.respond" | "session.interrupt" | "session.title" | "file.attach" | "session.history")
            && let Some(input) = params.as_object_mut() {
            input.insert("profile".into(), json!(profile));
        }
    }
    pub async fn request_reason(&self, method: &str, params: Value) -> Result<Value, (String, Option<String>)> {
        self.connect().await.map_err(|error| (error, None))?;
        self.client.request(method, params).await.map_err(|error| {
            let reason = error.reason().map(str::to_owned);
            (describe_error(method, &error), reason)
        })
    }
    async fn selected_settings(
        &self, sid: &str, provider: &Config, options: &hermes_engine::models::GenerationOptions, selection: u64,
    ) -> Result<Value, String> {
        self.selection_is_current(selection)?;
        let owner = hermes_gateway::owner::ensure_configured(&self.root, provider)
            .await.map_err(|e| format!("Could not apply provider settings: {e:#}"))?;
        self.selection_is_current(selection)?;
        let same_owner = self.owner_instance.lock().unwrap().as_deref() == Some(owner.instance_id());
        if !same_owner || self.client.connection_state() != ConnectionState::Open {
            owner.connect(&self.client).await.map_err(|e| e.to_string())?;
            *self.owner_instance.lock().unwrap() = Some(owner.instance_id().to_owned());
        }
        *self.provider.lock().unwrap() = provider.clone();
        let desired = json!({"model":provider.model,"generation_options":options});
        for _ in 0..3 {
            let mut snapshot = self.resume(sid, false).await?;
            self.selection_is_current(selection)?;
            if snapshot["info"]["model"] != desired["model"]
                || snapshot["info"]["generation_options"] != desired["generation_options"] {
                let mutation = json!({"session_id":sid,"operation":"model","payload":desired,
                    "request_id":uuid::Uuid::new_v4().to_string(),
                    "expected_revision":snapshot["revision"],"expected_generation":snapshot["execution_generation"]});
                match self.client.request("session.mutate", mutation).await {
                    Ok(receipt) => {
                        snapshot["revision"] = receipt["revision"].clone();
                        snapshot["execution_generation"] = receipt["execution_generation"].clone();
                        snapshot["info"]["model"] = desired["model"].clone();
                        snapshot["info"]["generation_options"] = desired["generation_options"].clone();
                    }
                    Err(error) if matches!(error.reason(), Some("revision_conflict" | "stale_generation")) => continue,
                    Err(error) => return Err(format!("Could not apply session model settings: {error}")),
                }
            }
            snapshot["expected_instance_id"] = json!(owner.instance_id());
            self.selection_is_current(selection)?;
            return Ok(snapshot);
        }
        Err("Session settings changed in another client; retry your selection".into())
    }
    /// Apply only the chosen fields to the gateway's current settings. A fenced retry
    /// rereads those settings so it preserves edits made to other fields in another window.
    pub async fn configure_remote_options(
        &self, sid: &str, changes: &Map<String, Value>,
    ) -> Result<Value, String> {
        let _configuration = self.configuration.lock().await;
        for _ in 0..3 {
            let mut snapshot = self.resume(sid, false).await?;
            let current = &snapshot["info"]["generation_options"];
            let mut desired = current.clone();
            desired.as_object_mut().ok_or("The gateway did not provide generation options")?.extend(changes.clone());
            if *current == desired {
                return Ok(snapshot);
            }
            let mutation = json!({
                "session_id":sid, "operation":"model",
                "payload":{"model":snapshot["info"]["model"],"generation_options":desired},
                "request_id":uuid::Uuid::new_v4().to_string(),
                "expected_revision":snapshot["revision"],
                "expected_generation":snapshot["execution_generation"],
            });
            match self.client.request("session.mutate", mutation).await {
                Ok(_) => {
                    snapshot["info"]["generation_options"] = desired;
                    return Ok(snapshot);
                }
                Err(error) if matches!(error.reason(), Some("revision_conflict" | "stale_generation")) => continue,
                Err(error) => return Err(format!("Could not apply chat settings: {error}")),
            }
        }
        Err("Session settings changed in another client; retry your selection".into())
    }
    pub async fn configure_session(
        &self, sid: &str, provider: &Config, options: &hermes_engine::models::GenerationOptions, selection: u64,
    ) -> Result<Value, String> {
        let _configuration = self.configuration.lock().await;
        let _connecting = self.connecting.lock().await;
        self.selected_settings(sid, provider, options, selection).await
    }
    pub async fn submit_selected(
        &self, sid: &str, mut params: Value, provider: &Config, options: &hermes_engine::models::GenerationOptions, selection: u64,
        explicit: bool, text_only_endpoint: Option<&str>,
    ) -> Result<Value, String> {
        let _configuration = self.configuration.lock().await;
        let _connecting = self.connecting.lock().await;
        self.selection_is_current(selection)?;
        let owner = hermes_gateway::owner::ensure_local(&self.root, provider).await.map_err(|e| format!("{e:#}"))?;
        if !owner.is_native() {
            if explicit { return Err("Apply model and provider changes through this gateway's own controls".into()); }
            let same_owner = self.owner_instance.lock().unwrap().as_deref() == Some(owner.instance_id());
            if !same_owner || self.client.connection_state() != ConnectionState::Open {
                owner.connect(&self.client).await.map_err(|e| e.to_string())?;
                *self.owner_instance.lock().unwrap() = Some(owner.instance_id().to_owned());
            }
            self.selection_is_current(selection)?;
            self.resume(sid, false).await?;
            return self.client.request("prompt.submit", params).await.map_err(|e| format!("prompt.submit: {e}"));
        }
        if text_only_endpoint.is_some_and(|endpoint| super::models::image_endpoint(provider).as_deref() == Some(endpoint))
            && let Ok(settings) = hermes_engine::settings::ProfileSettings::load(&self.root)
            && !hermes_engine::fallback::has_primary_fallbacks(&self.root, &settings)
        {
            self.selection_is_current(selection)?;
            return Err("This model does not support image attachments. Choose an image-capable model or remove the image before sending.".into());
        }
        let snapshot = self.selected_settings(sid, provider, options, selection).await?;
        params["expected_instance_id"] = snapshot["expected_instance_id"].clone();
        params["expected_revision"] = snapshot["revision"].clone();
        params["expected_generation"] = snapshot["execution_generation"].clone();
        // No reconnect between the acknowledged settings and admission. The
        // server also fences this request against another client's mutation.
        self.client.request("prompt.submit", params).await.map_err(|e| format!("prompt.submit: {e}"))
    }
    async fn resume(&self, sid: &str, detach_others: bool) -> Result<Value, String> {
        if self.is_stock() {
            // The canonical gateway resumes a stored chat with `session.resume` alone and answers
            // `session.activate` with `unknown method`; only the older polling dialect serves it.
            if self.legacy.load(Ordering::SeqCst) && let Some(runtime) = self.stock_runtime(sid, false) {
                if let Some(barrier) = self.client.session_replay_barrier(&runtime) {
                    match barrier.wait().await {
                        true => {}
                        false => return Err("Gateway disconnected during replay".into()),
                    }
                }
                let mut activate = json!({"session_id":runtime});
                self.address_profile("session.activate", &mut activate);
                match self.client.request("session.activate", activate).await {
                    Ok(snapshot) => {
                        self.remember_stock_session(sid, &snapshot)?;
                        return Ok(snapshot);
                    }
                    Err(error) if activation_is_recoverable(&error) => {}
                    Err(ClientError::Rpc { code: Some(4007), .. }) => {}
                    Err(error) => return Err(resume_error(error)),
                }
            }
            let mut resume = json!({"session_id":sid});
            self.address_profile("session.resume", &mut resume);
            let snapshot = self.client.request("session.resume", resume)
                .await.map_err(resume_error)?;
            self.remember_stock_session(sid, &snapshot)?;
            return Ok(snapshot);
        }
        if let Some(barrier) = self.client.session_replay_barrier(sid)
            && !barrier.wait().await
        {
            return Err("Gateway disconnected during replay".into());
        }
        if detach_others {
            let reply = self.client.request("session.resume", json!({"session_id":sid,"detach_others":true})).await;
            // Older gateways may reject the optional parameter.
            if !matches!(&reply, Err(ClientError::Rpc { code: Some(-32602), .. })) {
                return reply.map_err(resume_error);
            }
        }
        self.client
            .request("session.resume", json!({"session_id":sid}))
            .await
            .map_err(resume_error)
    }
    pub fn watch(
        self: Arc<Self>,
        sid: String,
        epoch: u64,
        detach: CancellationToken,
        mode: tokio::sync::watch::Receiver<super::stream_pacing::Mode>,
    ) -> Task<Message> {
        let stream = iced::stream::channel::<Update>(64, async move |mut out| {
            let mut delay = 250;
            loop {
                let mut events = self.client.subscribe();
                let attach = async {
                    self.connect().await?;
                    self.resume(&sid, true).await
                };
                let result =
                    tokio::select! { _ = detach.cancelled() => return, result = attach => result };
                let error = match result {
                    Err(error) => error,
                    Ok(snap) => {
                        delay = 250;
                        let stock = self.is_stock();
                        let mut runtime = if stock { snap["session_id"].as_str().unwrap_or(&sid).to_owned() } else { sid.clone() };
                        let mut watermark = snap["last_sequence"].as_u64().unwrap_or(0);
                        if out.send(Update::Snapshot(snap)).await.is_err() {
                            return;
                        }
                        loop {
                            let message = tokio::select! { _ = detach.cancelled() => return, event = events.recv() => event };
                            let fetch = match message {
                                Ok(ClientMessage::Event(frame)) => {
                                    let event = frame.get("params").unwrap_or(&frame);
                                    if event["session_id"].as_str() != Some(runtime.as_str()) {
                                        continue;
                                    }
                                    let seq = event["seq"].as_u64();
                                    if seq.is_some_and(|s| s <= watermark) {
                                        continue;
                                    }
                                    let gap =
                                        seq.is_some_and(|s| watermark != 0 && s > watermark + 1);
                                    if let Some(seq) = seq {
                                        watermark = seq;
                                    }
                                    let kind = event["type"].as_str().unwrap_or_default();
                                    if !gap
                                        && matches!(
                                            kind,
                                            "message.start"
                                                | "message.delta"
                                                | "message.correction"
                                                | "message.complete"
                                                | "error"
                                                | "message.error"
                                                | "message.warning"
                                                | "subagent.progress"
                                        )
                                    {
                                        if out.send(Update::Event(event.clone())).await.is_err() {
                                            return;
                                        }
                                    }
                                    gap || matches!(
                                        kind,
                                        "message.start"
                                            | "session.info"
                                            | "session.updated"
                                            | "message.complete"
                                            | "tool.start"
                                            | "tool.complete"
                                            | "approval.request"
                                            | "approval.settled"
                                            | "approval.cancelled"
                                            | "session.replay_gap"
                                            | "session.snapshot_required"
                                            | "replay.snapshot_required"
                                    )
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                                Ok(ClientMessage::State(
                                    ConnectionState::Closed | ConnectionState::Error,
                                ))
                                | Err(_) => break "Gateway disconnected".into(),
                                _ => continue,
                            };
                            if fetch {
                                let result = tokio::select! { _ = detach.cancelled() => return, result = self.resume(&sid, false) => result };
                                match result {
                                    Ok(snap) => {
                                        if stock && let Some(session_id) = snap["session_id"].as_str() {
                                            runtime = session_id.to_owned();
                                        }
                                        watermark =
                                            snap["last_sequence"].as_u64().unwrap_or(watermark);
                                        if out.send(Update::Snapshot(snap)).await.is_err() {
                                            return;
                                        }
                                    }
                                    Err(error) => break error,
                                }
                            }
                        }
                    }
                };
                if error == POLICY_INVALID {
                    let _ = out.send(Update::PolicyChanged).await;
                    return;
                }
                if super::gateway_oauth::expired(&error) {
                    let _ = out.send(Update::AccessWithdrawn).await;
                    return;
                }
                if out.send(Update::Offline(error)).await.is_err() {
                    return;
                }
                tokio::select! { _ = detach.cancelled() => return, _ = tokio::time::sleep(Duration::from_millis(delay)) => () }
                delay = (delay * 2).min(5000);
            }
        });
        Task::run(super::stream_pacing::paced(stream, mode), move |update| Message::Gateway(epoch, update))
    }
}

#[derive(Clone)]
pub(super) enum Update {
    Snapshot(Value),
    Event(Value),
    Deltas(Vec<Value>),
    Offline(String),
    PolicyChanged,
    AccessWithdrawn,
    SignedOut,
    Created(Result<String, String>),
    Submitted(String, Result<Value, String>),
    Renamed(Result<String, String>),
    Controlled(Result<Value, String>),
    Listed(Result<Value, String>),
    StockProfiles(Result<Vec<StockProfile>, String>),
    Projects(Result<Value, String>),
    Configured(u64, Result<Value, String>),
    HeldProviderPushed(Result<Value, String>),
    HeldSettingsApplied(bool),
}

// Only UI state lives under this directory. Remote strings never become literal paths.
pub fn cache(root: &Path, key: &str) -> PathBuf {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let mut path = root.to_owned();
    let encoded = URL_SAFE_NO_PAD.encode(key);
    for part in encoded.as_bytes().chunks(64) {
        path.push(format!(
            "k-{}",
            std::str::from_utf8(part).expect("base64 is ASCII")
        ));
    }
    path
}

fn session_timestamp(value: &Value) -> Option<String> {
    let at = if let Some(value) = value.as_str() {
        chrono::DateTime::parse_from_rfc3339(value)
            .ok()?
            .with_timezone(&chrono::Utc)
    } else if let Some(seconds) = value.as_i64() {
        chrono::DateTime::from_timestamp(seconds, 0)?
    } else {
        // Native gateway rows carry epoch seconds as a float, with millisecond precision.
        let seconds = value.as_f64().filter(|seconds| seconds.is_finite())?;
        chrono::DateTime::from_timestamp_millis((seconds * 1000.0).round() as i64)?
    };
    // Recency compares these strings, so all accepted representations use the same UTC format.
    Some(at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
}

pub fn remote_summary(
    root: &Path,
    origin: &str,
    row: &Value,
) -> Option<hermes_library::SessionSummary> {
    let id = row["session_id"].as_str().or_else(|| row["id"].as_str())?;
    if id.is_empty() || id.len() > 256 {
        return None;
    }
    let profile = cache(&root.join("gateway-views"), origin);
    let directory = cache(&profile.join("sessions"), id);
    // A stored session can have no title yet (an empty chat the desktop created on launch, or a
    // platform session that never got a message); the stock list sends "" and a blank row is a
    // worse label than the composer's own placeholder.
    let title = row["title"].as_str().filter(|title| !title.trim().is_empty())
        .unwrap_or("New chat").to_owned();
    let created_at = session_timestamp(&row["started_at"]).unwrap_or_default();
    let last_active = session_timestamp(&row["last_active_at"])
        .or_else(|| session_timestamp(&row["last_active"]));
    let updated_at = last_active.clone().unwrap_or_else(|| created_at.clone());
    Some(hermes_library::SessionSummary {
        id: id.into(),
        title,
        project_id: row["project_id"].as_str().map(Into::into),
        directory,
        created_at,
        updated_at,
        last_active,
        bot: None,
        source: hermes_library::SessionSource::Native,
        archived: row["archived"].as_bool().unwrap_or(false),
        pinned: row["pinned"].as_bool().unwrap_or(false),
        member_readable: None,
        roster_audience: row.get("roster_audience").and_then(|value|serde_json::from_value(value.clone()).ok()),
    })
}

pub(super) fn scoped_sessions(sessions: Vec<hermes_library::SessionSummary>, scope: Option<&str>) -> Vec<hermes_library::SessionSummary> {
    sessions.into_iter().filter(|session| session.roster_audience.is_none() && session.project_id.as_deref() == scope).collect()
}

mod inflight;

pub(super) fn history(snapshot: &Value) -> Result<History, String> {
    if let Some(native) = snapshot.get("native_history") {
        return serde_json::from_value(native.clone())
            .map_err(|e| format!("Invalid gateway history: {e}"));
    }
    let rows = snapshot["messages"]
        .as_array()
        .ok_or("The gateway returned no session history")?;
    let mut history = History::default();
    let model = snapshot["info"]["model"].as_str().unwrap_or_default();
    let live = (snapshot["running"] == true).then_some(&snapshot["inflight"])
        .filter(|live| live["display_kind"] != "hidden")
        .and_then(|live| Some((live, live["user"].as_str().filter(|s| !s.is_empty())?)));
    let saved_prompt = live.and_then(|(live, _)| inflight::saved_prompt(rows, live));
    for (index, row) in rows.iter().enumerate() {
        let hidden = row["display_kind"] == "hidden";
        let text = row["text"]
            .as_str()
            .or_else(|| row["content"].as_str())
            .unwrap_or_default()
            .to_owned();
        match row["role"].as_str() {
            Some("user") if !hidden && saved_prompt.is_some_and(|prompt| index > prompt) => {
                if let Some(turn) = history.turns.last_mut() { turn.entries.push(Entry::User { text }); }
            }
            Some("user") if !hidden => history.turns.push(Turn {
                message_times: vec![],
                context: String::new(),
                attachments: vec![],
                prompt: text,
                model: row["model"].as_str().unwrap_or(model).into(),
                entries: vec![],
                status: Status::Complete,
            }),
            Some("assistant") => {
                if let Some(turn) = history.turns.last_mut() {
                    let metadata = &row["display_metadata"];
                    let parsed = metadata
                        .as_str()
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
                    let interrupted = parsed.as_ref().unwrap_or(metadata)["interrupted"] == true;
                    if interrupted {
                        turn.status = Status::Interrupted;
                    }
                    if hidden {
                        continue;
                    }

                    let calls: Vec<_> = row["tool_calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|call| ToolCall {
                            id: call["id"].as_str().unwrap_or_default().into(),
                            name: call["function"]["name"].as_str().unwrap_or_default().into(),
                            arguments: call["function"]["arguments"]
                                .as_str()
                                .unwrap_or_default()
                                .into(),
                        })
                        .collect();
                    // Model-only rows can precede a continuation. The visible reply has gone on
                    // only after the gateway stores more assistant text or a new tool call.
                    if !interrupted && (!text.trim().is_empty() || !calls.is_empty()) {
                        turn.status = Status::Complete;
                    }
                    turn.entries.push(Entry::Assistant { continuation: None, text, calls });
                }
            }
            Some("tool") if !hidden => {
                if let Some(turn) = history.turns.last_mut() {
                    turn.entries.push(Entry::Tool {
                        content: None,
                        id: row["tool_call_id"].as_str().unwrap_or_default().into(),
                        name: row["name"].as_str().unwrap_or_default().into(),
                        approved: row["approved"].as_bool().unwrap_or(true),
                        result: text,
                    });
                }
            }
            _ => {}
        }
    }
    if let Some((live, prompt)) = live {
        inflight::restore(&mut history, live, prompt, saved_prompt.is_some(), model);
    }
    if let Some(last) = history.turns.last_mut() {
        if snapshot["running"] == true {
            last.status = Status::Running;
        } else if let Some(status) = terminal_status(&snapshot["latest_outcome"]) {
            last.status = status;
        }
    }
    Ok(history)
}

/// The turn a frame belongs to. Gateways older than the execution generation omit it, so a frame
/// without one belongs to the turn the chat is already on.
pub(super) fn frame_generation(frame: &Value, current: u64) -> u64 {
    frame["execution_generation"].as_u64().unwrap_or(current)
}

pub(super) fn terminal_status(payload: &Value) -> Option<Status> {
    Some(match payload["status"].as_str()? {
        "complete" | "completed" => Status::Complete,
        "interrupted" | "cancelled" => Status::Interrupted,
        "failed" | "error" => Status::Failed(
            payload["error"]
                .as_str()
                .or_else(|| payload["message"].as_str())
                .unwrap_or("The gateway turn failed")
                .into(),
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_gateway_times_keep_fractional_creation_and_recent_activity() {
        use crate::{date_groups, session_order::SessionOrder};

        let active = chrono::DateTime::parse_from_rfc3339("2026-12-05T12:00:00.125Z").unwrap();
        for created in ["2026-12-05T12:00:00.125Z", "2026-11-01T12:00:00.375Z"] {
            let created = chrono::DateTime::parse_from_rfc3339(created).unwrap();
            // Match session.list's epoch_time serialization, including the JSON wire round trip.
            let wire = serde_json::to_vec(&json!({
                "id":"remote-chat", "session_id":"remote-chat", "title":"Remote chat",
                "started_at":created.timestamp_millis() as f64 / 1000.0,
                "last_active_at":active.timestamp_millis() as f64 / 1000.0,
                "message_count":2, "project_id":null, "audience":{"kind":"general"},
                "archived":false, "pinned":false,
            }))
            .unwrap();
            let row: Value = serde_json::from_slice(&wire).unwrap();
            let summary = remote_summary(Path::new("cache"), "gateway", &row).unwrap();
            assert_eq!(
                date_groups::millis(&summary.created_at),
                created.timestamp_millis()
            );
            assert_eq!(
                summary.last_active.as_deref(),
                Some("2026-12-05T12:00:00.125000000Z")
            );
            assert_eq!(
                date_groups::millis(SessionOrder::Updated.time(&summary).unwrap()),
                active.timestamp_millis()
            );
            assert_eq!(
                date_groups::millis(SessionOrder::Created.time(&summary).unwrap()),
                created.timestamp_millis()
            );
            assert_eq!(summary.updated_at, summary.last_active.as_deref().unwrap());
            let now = active.timestamp_millis() + 60_000;
            assert_eq!(
                now - date_groups::millis(summary.recency()),
                60_000,
                "the sidebar age follows the recent activity even for an older chat"
            );
        }
    }

    #[test]
    fn stock_profile_names_are_single_safe_segments() {
        // The name is an RPC parameter now, so any naming scheme the gateway serves is fine:
        for name in ["a", "0", "staff-2_dev", "Staff", "team.alpha", &"a".repeat(64)] {
            assert!(valid_stock_profile(name), "{name}");
        }
        // ...and only a name that could address another directory, or none at all, is refused.
        for name in ["", ".", "..", " a", "a ", "a/b", "a\\b", "a\u{1}b", &"a".repeat(65)] {
            assert!(!valid_stock_profile(name), "{name}");
        }
    }

    #[test]
    fn remote_creation_time_accepts_integer_float_and_legacy_dates() {
        use crate::date_groups;

        for (started_at, expected) in [
            (json!(1_796_472_000), 1_796_472_000_000),
            (json!(1_796_472_000.0), 1_796_472_000_000),
            (json!(1_796_472_000.125), 1_796_472_000_125),
            (json!("2026-12-05T23:00:00.125+11:00"), 1_796_472_000_125),
        ] {
            let row = json!({"id":"remote-chat", "started_at":started_at});
            let summary = remote_summary(Path::new("cache"), "gateway", &row).unwrap();
            assert_eq!(date_groups::millis(&summary.created_at), expected);
            assert_eq!(
                summary.last_active, None,
                "older gateways can omit activity"
            );
            assert_eq!(summary.updated_at, summary.created_at);
            assert_eq!(summary.recency(), summary.created_at);
        }
    }

    #[test]
    fn remote_activity_prefers_the_canonical_field_and_accepts_legacy_dates() {
        use crate::date_groups;

        let mut row = json!({
            "id":"remote-chat", "started_at":1_796_472_000,
            "last_active_at":1_796_472_060.25,
            "last_active":"2026-12-05T23:00:30+11:00",
        });
        let summary = remote_summary(Path::new("cache"), "gateway", &row).unwrap();
        assert_eq!(date_groups::millis(summary.recency()), 1_796_472_060_250);
        row["last_active_at"] = Value::Null;
        let summary = remote_summary(Path::new("cache"), "gateway", &row).unwrap();
        assert_eq!(
            summary.last_active.as_deref(),
            Some("2026-12-05T12:00:30.000000000Z")
        );
        assert_eq!(date_groups::millis(summary.recency()), 1_796_472_030_000);
    }

    #[test]
    fn stock_continuations_keep_one_visible_reply_and_preserve_a_real_stop() {
        let stop = json!({"role":"assistant","display_kind":"hidden","display_metadata":r#"{"interrupted":true}"#});
        let mut rows = vec![json!({"role":"user","content":"question"}), json!({"role":"assistant","content":"Checking"}), stop];
        let project = |rows: &[Value]| history(&json!({"messages":rows})).unwrap();
        assert_eq!(project(&rows).turns[0].status, Status::Interrupted);
        rows.push(json!({"role":"user","display_kind":"hidden","content":"Background heartbeat"}));
        assert_eq!(project(&rows).turns[0].status, Status::Interrupted);
        rows.push(json!({"role":"user","display_kind":"hidden","content":"Continue where you left off."}));
        rows.push(json!({"role":"assistant","content":"  "}));
        assert_eq!(project(&rows).turns[0].status, Status::Interrupted);
        rows.pop();

        let tool_start = json!({"role":"assistant","tool_calls":[{
            "id":"lookup","function":{"name":"search","arguments":"{}"}
        }]});
        rows.push(tool_start);
        assert_eq!(project(&rows).turns[0].status, Status::Complete);
        rows.pop();

        rows.push(json!({"role":"assistant","content":"Answer"}));
        let continued = project(&rows);
        assert_eq!(continued.turns.len(), 1);
        assert_eq!(continued.turns[0].entries.len(), 2);
        assert_eq!(continued.turns[0].status, Status::Complete);
        rows.push(json!({"role":"assistant","content":"Stopped midway","display_metadata":{"interrupted":true}}));
        rows.push(json!({"role":"tool","display_kind":"hidden","content":"Internal result"}));
        rows.push(json!({"role":"user","content":"Next question"}));
        let stopped = project(&rows);
        assert_eq!(stopped.turns[0].status, Status::Interrupted);
        assert_eq!(stopped.turns[0].entries.len(), 3);
        assert_eq!(stopped.turns[1].prompt, "Next question");
    }

    #[test]
    fn a_stored_session_without_a_title_reads_as_the_composer_placeholder() {
        let root = tempfile::tempdir().unwrap();
        let title = |row: Value| remote_summary(root.path(), "view", &row).unwrap().title;
        assert_eq!(title(json!({"id":"a","title":""})), "New chat", "an empty stored title is not a blank row");
        assert_eq!(title(json!({"id":"b","title":"   "})), "New chat");
        assert_eq!(title(json!({"id":"c"})), "New chat");
        assert_eq!(title(json!({"id":"d","title":"Real chat"})), "Real chat");
    }

    #[test]
    fn a_remote_row_keeps_the_gateway_pin() {
        let root = tempfile::tempdir().unwrap();
        let row = |pinned| remote_summary(root.path(), "view", &json!({"id":"a","pinned":pinned})).unwrap().pinned;
        assert!(row(json!(true)));
        assert!(!row(json!(false)));
        assert!(!remote_summary(root.path(), "view", &json!({"id":"a"})).unwrap().pinned, "an older gateway sends no flag");
    }
    #[tokio::test]
    async fn stock_profiles_share_the_dashboard_login_and_use_distinct_session_ids() {
        use axum::{
            Json, Router,
            extract::{WebSocketUpgrade, ws::Message as WsMessage},
            http::HeaderMap,
            routing::{get, post},
        };

        async fn ticket(headers: HeaderMap) -> Json<Value> {
            assert_eq!(headers["authorization"], "Bearer stock-fixture");
            Json(json!({"ticket":"profile-fixture"}))
        }

        let router = Router::new()
            .route("/api/auth/ws-ticket", post(ticket))
            .route("/p/worker/api/auth/ws-ticket", post(ticket))
            .route("/api/profiles", get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer stock-fixture");
                // A host serves any number of profiles; three here, one of them invalid.
                Json(json!({"profiles":[
                    {"name":"default","model":null},
                    {"name":"worker","model":"fixture-model"},
                    {"name":"../other"},
                ]}))
            }))
            // The dashboard authorizes the whole host: one root socket serves every profile, and
            // the frame's `profile` parameter picks the sibling (a `/p/<name>` mount is a
            // cookie-only page a bearer client cannot open).
            .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                    let mut unkeyed_attempts = 0;
                    while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                        let request: Value = serde_json::from_str(&text).unwrap();
                        let mut params = request["params"].clone();
                        let profile = params.as_object_mut().and_then(|object| object.remove("profile"));
                        assert_eq!(profile.as_ref().and_then(Value::as_str), Some("worker"),
                            "the shared socket selects the profile by parameter");
                        let params = &params;
                        let outcome = match request["method"].as_str().unwrap() {
                            "session.list" => {
                                assert_eq!(params, &json!({"scope":"stored","limit":10,"picker":true}));
                                json!({"sessions":[{"id":"saved-old","title":"Saved chat"}]})
                            }
                            "session.create" => {
                                match params["title"].as_str().unwrap() {
                                    "New chat" => {
                                        assert_eq!(params, &json!({"title":"New chat","source":"gui","request_id":"creation"}));
                                        json!({"stored_session_id":"saved-new","session_id":"live-new"})
                                    }
                                    "Legacy" if params.get("idempotency_key").is_some() => {
                                        let reply = json!({"jsonrpc":"2.0","id":request["id"],"error":{
                                            "code":-32602,"message":"Unknown parameter idempotency_key"
                                        }});
                                        socket.send(WsMessage::Text(reply.to_string().into())).await.unwrap();
                                        continue;
                                    }
                                    "Legacy" => json!({"stored_session_id":"saved-legacy","session_id":"live-legacy"}),
                                    "Rejected" | "Unkeyed" => {
                                        let message = if params["title"] == "Rejected" {
                                            "bad title"
                                        } else {
                                            unkeyed_attempts += 1;
                                            if unkeyed_attempts == 1 { "idempotency_key requires a newer gateway" } else { "unexpected retry" }
                                        };
                                        let reply = json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32602,"message":message}});
                                        socket.send(WsMessage::Text(reply.to_string().into())).await.unwrap();
                                        continue;
                                    }
                                    title => panic!("unexpected creation title {title}"),
                                }
                            }
                            "session.activate" => {
                                match params["session_id"].as_str() {
                                    Some("live-new") => json!({"stored_session_id":"saved-new","session_id":"live-new","messages":[]}),
                                    Some("live-old") => json!({"stored_session_id":"saved-old","session_id":"live-old","messages":[]}),
                                    session => panic!("unexpected activation: {session:?}"),
                                }
                            }
                            "session.resume" => {
                                // The canonical gateway resumes by stored id and serves no
                                // `session.activate`; this fixture answers both the same way.
                                match params["session_id"].as_str() {
                                    Some("saved-old") => json!({"stored_session_id":"saved-old","session_id":"live-old","messages":[]}),
                                    Some("saved-new") => json!({"stored_session_id":"saved-new","session_id":"live-new","messages":[]}),
                                    session => panic!("unexpected resume: {session:?}"),
                                }
                            }
                            "prompt.submit" => {
                                assert_eq!(params, &json!({"session_id":"live-old","text":"Hello"}));
                                json!({"status":"streaming"})
                            }
                            "approval.respond" => {
                                assert_eq!(params, &json!({"session_id":"live-old","choice":"once"}));
                                json!({"ok":true})
                            }
                            method => panic!("unexpected method {method}"),
                        };
                        let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":outcome});
                        if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                    }
                })
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        super::super::gateway_oauth::save_stock_fixture_login(root.path(), &base);
        let route = Route::remote(root.path(), &base, "").unwrap();
        assert!(route.is_stock());
        assert!(route.clone().for_stock_profile("../other").is_err());
        let dashboard = Connection::new(root.path().to_owned(), route.clone(), Config::default());
        let profiles = dashboard.stock_profiles().await.unwrap();
        assert_eq!(profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["default", "worker"]);

        let worker = route.clone().for_stock_profile("worker").unwrap();
        assert_eq!(worker.auth_origin(), Some(base.as_str()));
        assert_ne!(route.view_key(), worker.view_key());
        assert!(worker.clone().for_stock_profile("default").unwrap() == route);
        let worker = Connection::new(root.path().to_owned(), worker, Config::default());
        let list = worker.request("session.list", json!({"scope":"stored","archive":"active","query":"","limit":10})).await.unwrap();
        assert_eq!(list["sessions"][0]["id"], "saved-old");
        let created = worker.request("session.create", json!({"title":"New chat","source":"gui","request_id":"creation"})).await.unwrap();
        assert_eq!(created["stored_session_id"], "saved-new");
        let legacy = worker.request("session.create", json!({"title":"Legacy","request_id":"legacy-key"})).await.unwrap();
        assert_eq!(legacy["stored_session_id"], "saved-legacy");
        let bad = worker.request("session.create", json!({"title":"Rejected","request_id":"invalid"})).await.unwrap_err();
        assert!(bad.contains("bad title"), "{bad}");
        let unkeyed = worker.request("session.create", json!({"title":"Unkeyed"})).await.unwrap_err();
        assert!(unkeyed.contains("idempotency_key"), "{unkeyed}");
        assert_eq!(worker.resume("saved-new", true).await.unwrap()["session_id"], "live-new");
        assert_eq!(worker.resume("saved-old", true).await.unwrap()["session_id"], "live-old");
        assert_eq!(worker.stock_runtime("saved-old", true).as_deref(), Some("live-old"));
        let submitted = worker.request("prompt.submit", json!({
            "session_id":"saved-old","text":"Hello","submission_id":"send","client_model":"fixture"
        })).await.unwrap();
        assert_eq!(submitted["status"], "streaming");
        let approval = worker.request("approval.respond", json!({
            "session_id":"saved-old","choice":"once","prompt_id":"ui","execution_generation":3
        })).await.unwrap();
        assert_eq!(approval["ok"], true);
        worker.stock_sessions.lock().unwrap().get_mut("saved-old").unwrap().attached = false;
        assert!(worker.stock_runtime("saved-old", true).is_none());
        assert_eq!(worker.stock_runtime("saved-old", false).as_deref(), Some("live-old"));
        let attached = worker.request("prompt.submit", json!({"session_id":"saved-old","text":"Hello"})).await.unwrap();
        assert_eq!(attached["status"], "streaming");
        assert_eq!(worker.stock_runtime("saved-old", true).as_deref(), Some("live-old"));
        worker.close();
        dashboard.close();
        server.abort();
    }

    #[tokio::test]
    async fn each_stock_dialect_gets_the_payload_its_contract_declares() {
        let root = tempfile::tempdir().unwrap();
        let origin = "http://127.0.0.1:1".to_owned();
        let conn = Connection::new(root.path().to_owned(), Route::Remote {
            profile: None,
            origin: origin.clone(), stock_base: Some(origin), token: "fixture".into(),
            binding: "fixture".into(), tls_ca: None, tls_pin: None,
        }, Config::default());
        let list = || json!({"scope":"stored","query":"","archive":"active","limit":1000});
        // The canonical gateway (`hermes-gateway-v1`) refuses `archive`, caps `limit` at 200 and
        // treats an empty `query` as invalid; archived rows come back with the page.
        let mut canonical = list();
        conn.prepare_stock_request("session.list", &mut canonical).await.unwrap();
        assert_eq!(canonical, json!({"scope":"stored","limit":200,"picker":true}),
            "the picker fields are what the sidebar groups by folder");
        let mut search = json!({"scope":"stored","query":"  inbox  ","limit":5000});
        conn.prepare_stock_request("session.list", &mut search).await.unwrap();
        assert_eq!(search, json!({"scope":"stored","limit":200,"query":"inbox","picker":true}));
        let mut titled = json!({"scope":"stored","title":"Saved chat","limit":10});
        conn.prepare_stock_request("session.list", &mut titled).await.unwrap();
        assert_eq!(titled, json!({"title":"Saved chat","limit":10}), "a title lookup takes no scope");
        // A creation is keyed by `request_id`, and only the polling dialect renames it.
        let mut created = json!({"title":"New chat","source":"gui","request_id":"r","project_id":"p","generation_options":{}});
        conn.prepare_stock_request("session.create", &mut created).await.unwrap();
        assert_eq!(created, json!({"title":"New chat","source":"gui","request_id":"r","project_id":"p"}));
        // The older polling contract: no `scope`/`query`, `idempotency_key`, no project.
        conn.legacy.store(true, Ordering::SeqCst);
        let mut polling = list();
        conn.prepare_stock_request("session.list", &mut polling).await.unwrap();
        assert_eq!(polling, json!({"limit":1000}), "the polling dialect has no picker and pages to 1,000");
        let mut legacy = json!({"title":"New chat","source":"gui","request_id":"r","project_id":"p"});
        conn.prepare_stock_request("session.create", &mut legacy).await.unwrap();
        assert_eq!(legacy, json!({"title":"New chat","source":"gui","idempotency_key":"r"}));
    }

    #[test]
    fn only_a_parameter_contract_refusal_is_read_as_a_stock_gateway() {
        let rpc = |message: &str| ClientError::Rpc { code: Some(4001), message: message.into(), data: Value::Null };
        // Each spelling the two stock dialects use, on its own, must be enough.
        assert!(stock_refusal(&rpc("invalid_params")));
        assert!(stock_refusal(&rpc("invalid params for session.list: scope is unknown")));
        assert!(stock_refusal(&rpc("scope: Extra inputs are not permitted")));
        assert!(!stock_refusal(&rpc("session scope is not available on this gateway")));
        assert!(!stock_refusal(&ClientError::Timeout));
    }

    #[test]
    fn a_refusal_message_names_the_keys_the_gateway_refused() {
        let refused = |data: Value| ClientError::Rpc { code: Some(4001), message: "invalid_params".into(), data };
        assert_eq!(describe_error("session.list", &refused(json!({"fields":["archive"]}))),
            "session.list: invalid_params [fields: [\"archive\"]]");
        assert!(describe_error("session.list", &refused(json!({"field":"query"}))).contains("[field: query]"));
        assert!(describe_error("prompt.submit", &refused(json!({"detail":"queued is not a boolean"})))
            .contains("[detail: queued is not a boolean]"));
        assert_eq!(describe_error("session.list", &refused(json!({"reason":"invalid_params"}))),
            "session.list: invalid_params", "a bare reason adds nothing to the message");
        assert_eq!(describe_error("session.list", &ClientError::Timeout), "session.list: gateway request timed out");
    }

    #[tokio::test]
    async fn every_profile_bound_call_names_its_profile() {
        let root = tempfile::tempdir().unwrap();
        let origin = "https://stock.example".to_owned();
        let conn = Connection::new(root.path().to_owned(), Route::Remote {
            profile: Some("worker".into()), origin: origin.clone(), stock_base: Some(origin),
            token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
        }, Config::default());
        for method in ["session.list", "session.create", "session.resume", "prompt.submit",
            "approval.respond", "session.interrupt", "session.title", "file.attach", "session.history"] {
            let mut params = json!({"session_id":"s"});
            conn.address_profile(method, &mut params);
            assert_eq!(params["profile"], "worker", "{method} must name its profile");
        }
        for method in ["session.mutate", "session.context.refresh"] {
            let mut params = json!({"session_id":"s"});
            conn.address_profile(method, &mut params);
            assert!(params.get("profile").is_none(), "{method} does not declare profile");
        }
    }

    #[test]
    fn a_profile_less_route_keeps_the_view_key_it_wrote_before_profiles_existed() {
        let route = |profile: Option<&str>| Route::Remote {
            origin: "https://host".into(), stock_base: None, profile: profile.map(str::to_owned),
            token: "t".into(), binding: "b".into(), tls_ca: None, tls_pin: None,
        };
        assert_eq!(route(None).view_key().unwrap(), format!("{}:{}:{}", 12, "https://host", "b"),
            "an existing gateway-views directory keeps its name");
        assert_eq!(route(Some("worker")).view_key().unwrap(), format!("{}:{}:{}:worker", 12, "https://host", "b"));
        assert_eq!(route(Some("worker")).profile(), Some("worker"));
        assert_eq!(route(None).profile(), None);
    }

    #[tokio::test]
    async fn the_polling_dialect_keeps_the_sidebars_wide_history_window() {
        let root = tempfile::tempdir().unwrap();
        let origin = "https://stock.example".to_owned();
        let conn = Connection::new(root.path().to_owned(), Route::Remote {
            profile: None, origin: origin.clone(), stock_base: Some(origin),
            token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
        }, Config::default());

        let mut polling = json!({"scope":"stored","limit":1000,"query":""});
        conn.prepare_stock_request_for("session.list", &mut polling, true).await.unwrap();
        assert_eq!(polling, json!({"limit":1000}), "the polling handler pages to 1,000");
        let mut canonical = json!({"scope":"stored","limit":1000,"query":""});
        conn.prepare_stock_request_for("session.list", &mut canonical, false).await.unwrap();
        assert_eq!(canonical, json!({"scope":"stored","limit":200,"picker":true}), "the canonical page caps at 200");
    }

    #[tokio::test]
    async fn building_the_other_shape_does_not_commit_the_connection_to_it() {
        let root = tempfile::tempdir().unwrap();
        let origin = "https://stock.example".to_owned();
        let conn = Connection::new(root.path().to_owned(), Route::Remote {
            profile: None, origin: origin.clone(), stock_base: Some(origin),
            token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
        }, Config::default());

        let mut probe = json!({"scope":"stored","limit":10,"query":"x"});
        conn.prepare_stock_request_for("session.list", &mut probe, true).await.unwrap();
        assert!(!conn.legacy.load(Ordering::SeqCst), "a payload built for a probe latches nothing");
        let mut next = json!({"scope":"stored","limit":10,"query":"x"});
        conn.prepare_stock_request("session.list", &mut next).await.unwrap();
        assert_eq!(next, json!({"scope":"stored","limit":10,"picker":true,"query":"x"}),
            "the next canonical listing is intact");
    }

    #[test]
    fn an_activation_the_backend_cannot_serve_still_resumes() {
        let rpc = |code: Option<i64>, data: Value| ClientError::Rpc { code, message: "refused".into(), data };
        assert!(activation_is_recoverable(&rpc(Some(-32601), Value::Null)), "no such method here");
        assert!(activation_is_recoverable(&rpc(Some(4001), json!({"reason":"not_found"}))), "a stale runtime id");
        assert!(!activation_is_recoverable(&rpc(Some(4003), json!({"reason":"permission_denied"}))),
            "a refusal has to surface");
        assert!(!activation_is_recoverable(&ClientError::Timeout));
    }

    #[test]
    fn a_backend_that_lacks_a_method_says_so_by_code_or_by_message() {
        let rpc = |code: Option<i64>, message: &str| ClientError::Rpc { code, message: message.into(), data: Value::Null };
        assert!(unknown_method(&rpc(Some(-32601), "no such method")), "the JSON-RPC code alone");
        assert!(unknown_method(&rpc(Some(4001), "unknown method: session.activate - not available on this Hermes backend")),
            "this backend's own wording alone");
        assert!(!unknown_method(&rpc(Some(4007), "session not found")));
        assert!(!unknown_method(&ClientError::Timeout));
    }

    #[tokio::test]
    async fn a_remote_that_refuses_the_mercury_shape_replays_as_stock_and_keeps_it() {
        use axum::{
            Json, Router,
            extract::{State, WebSocketUpgrade, ws::Message as WsMessage},
            http::HeaderMap,
            routing::{get, post},
        };
        use std::sync::atomic::AtomicUsize;

        async fn ticket(headers: HeaderMap) -> Json<Value> {
            assert_eq!(headers["authorization"], "Bearer pasted-token");
            Json(json!({"ticket":"dialect-fixture"}))
        }
        async fn socket(State(refusals): State<Arc<AtomicUsize>>, ws: WebSocketUpgrade) -> axum::response::Response {
            ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let params = request["params"].clone();
                    let reply = match request["method"].as_str().unwrap() {
                        "session.list" => {
                            // The rules measured on the live canonical gateway: a closed key set,
                            // `limit` in 1..=200, and a non-empty `query` only beside scope=stored.
                            let declared = ["limit", "title", "include_hidden", "scope", "workspace", "picker", "query", "cursor"];
                            let unknown: Vec<&str> = params.as_object().unwrap().keys()
                                .map(String::as_str).filter(|key| !declared.contains(key)).collect();
                            let limit = params.get("limit").and_then(Value::as_i64);
                            let query = params.get("query").and_then(Value::as_str);
                            let refusal = if !unknown.is_empty() {
                                Some(json!({"reason":"invalid_params","fields":unknown}))
                            } else if limit.is_none_or(|limit| !(1..=200).contains(&limit)) {
                                Some(json!({"reason":"invalid_params"}))
                            } else if params.get("query").is_some()
                                && (params["scope"] != "stored" || query.is_none_or(|text| text.trim().is_empty())) {
                                Some(json!({"reason":"invalid_params","field":"query"}))
                            } else {
                                None
                            };
                            match refusal {
                                Some(data) => {
                                    refusals.fetch_add(1, Ordering::SeqCst);
                                    json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":4001,"message":"invalid_params","data":data}})
                                }
                                None => {
                                    assert_eq!(params, json!({"scope":"stored","limit":10,"picker":true}), "a latched connection lists in the stock shape");
                                    json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessions":[{"id":"saved","title":"Saved chat"}]}})
                                }
                            }
                        }
                        "session.create" => {
                            assert_eq!(params, json!({"title":"New chat","source":"gui","request_id":"creation"}),
                                "the refused list latched the dialect before the create");
                            json!({"jsonrpc":"2.0","id":request["id"],"result":{"stored_session_id":"saved","session_id":"live"}})
                        }
                        "session.resume" => {
                            assert_eq!(params, json!({"session_id":"saved"}),
                                "the canonical backend resumes by stored id, with no session.activate");
                            json!({"jsonrpc":"2.0","id":request["id"],"result":{"stored_session_id":"saved","session_id":"saved","messages":[]}})
                        }
                        method => panic!("unexpected method {method}"),
                    };
                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                }
            })
        }

        let refusals = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route("/api/auth/ws-ticket", post(ticket))
            .route("/api/ws", get(socket))
            .with_state(refusals.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        // A pasted token: the route has no sign-in record to read a dialect from, so its first
        // call is the Mercury shape and the gateway's refusal is the only evidence there is.
        let conn = Connection::new(root.path().to_owned(), Route::Remote {
            profile: None,
            origin: base, stock_base: None, token: "pasted-token".into(), binding: "pasted".into(), tls_ca: None, tls_pin: None,
        }, Config::default());
        assert!(!conn.is_stock());
        let list = conn.request("session.list", json!({"scope":"stored","query":"","archive":"active","limit":10})).await.unwrap();
        assert_eq!(list["sessions"][0]["id"], "saved");
        assert!(conn.is_stock(), "a refused Mercury shape proves the gateway is stock");
        let again = conn.request("session.list", json!({"scope":"stored","query":"","archive":"active","limit":10})).await.unwrap();
        assert_eq!(again["sessions"][0]["id"], "saved");
        assert_eq!(refusals.load(Ordering::SeqCst), 1, "a latched connection never asks twice");
        let created = conn.request("session.create", json!({"title":"New chat","source":"gui","request_id":"creation"})).await.unwrap();
        assert_eq!(created["stored_session_id"], "saved");
        assert_eq!(conn.resume("saved", true).await.unwrap()["session_id"], "saved");
        conn.close();
        server.abort();
    }

    #[tokio::test]
    async fn a_refused_replay_latches_nothing_and_the_fallback_keeps_the_page() {
        use axum::{
            Json, Router,
            extract::{State, WebSocketUpgrade, ws::Message as WsMessage},
            http::HeaderMap,
            routing::{get, post},
        };
        use std::sync::atomic::AtomicUsize;

        // Mode 0: every list is refused, so both shapes fail. Mode 1: the canonical shape is
        // refused and the polling shape is accepted, and it must still carry the asked page.
        async fn ticket(headers: HeaderMap) -> Json<Value> {
            assert_eq!(headers["authorization"], "Bearer pasted-token");
            Json(json!({"ticket":"replay-fixture"}))
        }
        async fn socket(State(mode): State<Arc<AtomicUsize>>, ws: WebSocketUpgrade) -> axum::response::Response {
            ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let params = request["params"].clone();
                    let reply = match request["method"].as_str().unwrap() {
                        "session.list" => {
                            let polling = params.get("scope").is_none();
                            let refuse = mode.load(Ordering::SeqCst) == 0 || !polling;
                            if refuse {
                                json!({"jsonrpc":"2.0","id":request["id"],
                                    "error":{"code":4001,"message":"invalid_params","data":{"reason":"invalid_params"}}})
                            } else {
                                assert_eq!(params["limit"], json!(1_000),
                                    "the fallback keeps the page the sidebar asked for");
                                json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessions":[]}})
                            }
                        }
                        method => panic!("unexpected method {method}"),
                    };
                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                }
            })
        }

        for (mode_value, expect_ok, expect_latched) in [(0usize, false, false), (1usize, true, true)] {
            let mode = Arc::new(AtomicUsize::new(mode_value));
            let router = Router::new()
                .route("/api/auth/ws-ticket", post(ticket))
                .route("/api/ws", get(socket))
                .with_state(mode.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let root = tempfile::tempdir().unwrap();
            let conn = Connection::new(root.path().to_owned(), Route::Remote {
                profile: None, origin: base, stock_base: None, token: "pasted-token".into(),
                binding: "pasted".into(), tls_ca: None, tls_pin: None,
            }, Config::default());
            // A route already known to be stock: its first listing is the canonical shape, which is
            // what the older gateway refuses before the polling shape is tried.
            conn.stock.store(true, Ordering::SeqCst);
            let asked = json!({"scope":"stored","query":"","archive":"active","limit":1_000});
            let reply = conn.request("session.list", asked).await;
            assert_eq!(reply.is_ok(), expect_ok, "mode {mode_value}");
            assert_eq!(conn.legacy.load(Ordering::SeqCst), expect_latched,
                "only a replay that succeeded latches the dialect (mode {mode_value})");
            conn.close();
            server.abort();
        }
    }

    #[tokio::test]
    async fn an_activation_the_backend_cannot_serve_falls_through_or_surfaces() {
        use axum::{
            Json, Router,
            extract::{State, WebSocketUpgrade, ws::Message as WsMessage},
            http::HeaderMap,
            routing::{get, post},
        };
        use std::sync::atomic::AtomicUsize;

        // Mode 0: the backend has no `session.activate`; mode 1: it refuses it outright.
        async fn ticket(headers: HeaderMap) -> Json<Value> {
            assert_eq!(headers["authorization"], "Bearer pasted-token");
            Json(json!({"ticket":"activate-fixture"}))
        }
        async fn socket(State(mode): State<Arc<AtomicUsize>>, ws: WebSocketUpgrade) -> axum::response::Response {
            ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let reply = match request["method"].as_str().unwrap() {
                        "session.activate" => match mode.load(Ordering::SeqCst) {
                            0 => json!({"jsonrpc":"2.0","id":request["id"],
                                "error":{"code":-32601,"message":"unknown method: session.activate"}}),
                            _ => json!({"jsonrpc":"2.0","id":request["id"],
                                "error":{"code":4003,"message":"permission_denied","data":{"reason":"permission_denied"}}}),
                        },
                        "session.resume" => json!({"jsonrpc":"2.0","id":request["id"],
                            "result":{"stored_session_id":"saved","session_id":"saved","messages":[]}}),
                        method => panic!("unexpected method {method}"),
                    };
                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                }
            })
        }

        for (mode_value, expect_ok) in [(0usize, true), (1usize, false)] {
            let mode = Arc::new(AtomicUsize::new(mode_value));
            let router = Router::new()
                .route("/api/auth/ws-ticket", post(ticket))
                .route("/api/ws", get(socket))
                .with_state(mode.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let root = tempfile::tempdir().unwrap();
            let conn = Connection::new(root.path().to_owned(), Route::Remote {
                profile: None, origin: base, stock_base: None, token: "pasted-token".into(),
                binding: "pasted".into(), tls_ca: None, tls_pin: None,
            }, Config::default());
            // A polling connection with a live runtime: resume() takes the activation path.
            conn.stock.store(true, Ordering::SeqCst);
            conn.legacy.store(true, Ordering::SeqCst);
            conn.remember_stock_session("saved", &json!({"session_id":"live"})).unwrap();
            conn.connect().await.unwrap();
            let resumed = conn.resume("saved", true).await;
            assert_eq!(resumed.is_ok(), expect_ok, "mode {mode_value}: {resumed:?}");
            if expect_ok { assert_eq!(resumed.unwrap()["session_id"], "saved"); }
            conn.close();
            server.abort();
        }
    }

    #[tokio::test]
    async fn a_rejected_dashboard_sign_in_refreshes_the_root_ticket_once() {
        use axum::{Json, Router, extract::WebSocketUpgrade, http::{HeaderMap, StatusCode},
            response::IntoResponse, routing::{get, post}};
        use std::sync::atomic::AtomicUsize;

        // One root socket serves every profile, so one sign-in and one ticket belong to the host,
        // not to a `/p/<name>` mount: a rejected ticket rotates that gateway's token exactly once.
        let refreshes = Arc::new(AtomicUsize::new(0));
        let count = refreshes.clone();
        let router = Router::new()
            .route("/auth/native/refresh", post(move |Json(body): Json<Value>| {
                count.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(body["refresh_token"], "stock-refresh-fixture");
                    Json(json!({"access_token":"renewed","expires_at":chrono::Utc::now().timestamp()+3600}))
                }
            }))
            .route("/api/auth/ws-ticket", post(|headers: HeaderMap| async move {
                match headers["authorization"].to_str().unwrap() {
                    "Bearer renewed" => Json(json!({"ticket":"renewed-ticket"})).into_response(),
                    _ => StatusCode::UNAUTHORIZED.into_response(),
                }
            }))
            .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                    while socket.recv().await.is_some() {}
                })
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        super::super::gateway_oauth::save_stock_fixture_login(root.path(), &base);
        let dashboard = Route::remote(root.path(), &base, "").unwrap();
        let worker = dashboard.clone().for_stock_profile("worker").unwrap();
        assert_eq!(worker.auth_origin(), Some(base.as_str()), "a profile shares the host's sign-in");
        assert_ne!(dashboard.view_key(), worker.view_key(), "each profile is its own view");
        assert_eq!(worker.stock_profile(), Some("worker"));
        let worker = Connection::new(root.path().into(), worker, Config::default());
        worker.connect().await.unwrap();
        assert_eq!(refreshes.load(Ordering::SeqCst), 1, "one rejection rotates the token once");
        worker.close();
        server.abort();
    }

    #[tokio::test]
    async fn two_gateway_connections_remain_independent() {
        use axum::{Router, Json, extract::{State, WebSocketUpgrade, ws::Message as WsMessage}, http::HeaderMap, routing::{get, post}};
        async fn fixture(label: &'static str) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let app = Router::new().route("/api/auth/ws-ticket", post(|State(label): State<&'static str>, headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], format!("Bearer {label}"));
                Json(json!({"ticket":label}))
            })).route("/api/ws", get(|State(label): State<&'static str>, ws: WebSocketUpgrade| async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                    while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                        let request: Value = serde_json::from_str(&text).unwrap();
                        let mut reply = json!({"jsonrpc":"2.0","id":request["id"]});
                        if request["method"] == "session.create" {
                            let message = if request["params"]["idempotency_key"] == "native-key" {
                                "idempotency_key is a stock-only compatibility parameter"
                            } else {
                                "unexpected retry"
                            };
                            reply["error"] = json!({"code":-32602,"message":message});
                        } else {
                            reply["result"] = json!({"gateway":label});
                        }
                        if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                    }
                })
            })).with_state(label);
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
            base
        }
        let first = fixture("first").await;
        let second = fixture("second").await;
        let root = tempfile::tempdir().unwrap();
        let a = Connection::new(root.path().to_owned(), Route::Remote { profile: None, origin:first, stock_base: None, token:"first".into(), binding:"a".into(), tls_ca: None, tls_pin: None }, Config::default());
        let b = Connection::new(root.path().to_owned(), Route::Remote { profile: None, origin:second, stock_base: None, token:"second".into(), binding:"b".into(), tls_ca: None, tls_pin: None }, Config::default());
        let (a_result, b_result) = tokio::join!(a.request("session.list", json!({})), b.request("session.list", json!({})));
        assert_eq!(a_result.unwrap()["gateway"], "first");
        assert_eq!(b_result.unwrap()["gateway"], "second");
        assert!(a.is_open() && b.is_open());
        assert_eq!(a.request("session.list", json!({})).await.unwrap()["gateway"], "first");
        let error = a.request("session.create", json!({"idempotency_key":"native-key"})).await.unwrap_err();
        assert!(error.contains("stock-only compatibility parameter"), "{error}");
        a.close(); b.close();
    }

    #[tokio::test]
    async fn remote_settings_retry_fences_and_return_other_errors_without_retrying() {
        use axum::{Json, Router, extract::{State, WebSocketUpgrade, ws::Message as WsMessage}, routing::{get, post}};
        type Requests = Arc<std::sync::Mutex<Vec<Value>>>;
        let requests: Requests = Arc::default();
        let router = Router::new()
            .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"settings-fixture"})) }))
            .route("/api/ws", get(|State(requests): State<Requests>, ws: WebSocketUpgrade| async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                    while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                        let request: Value = serde_json::from_str(&text).unwrap();
                        let method = request["method"].as_str().unwrap();
                        let sid = &request["params"]["session_id"];
                        let attempt = {
                            let mut seen = requests.lock().unwrap();
                            seen.push(request.clone());
                            seen.iter().filter(|call| call["method"] == method && call["params"]["session_id"] == *sid).count()
                        };
                        let mut reply = json!({"jsonrpc":"2.0", "id":request["id"]});
                        let conflict = match (method, sid.as_str(), attempt) {
                            ("session.resume", _, attempt) => {
                                reply["result"] = json!({"revision":attempt,"execution_generation":attempt+10,
                                    "info":{"model":"gateway-model","generation_options":{"temperature":attempt as f64/10.0,"provider_group":"xai"}}});
                                None
                            }
                            ("session.mutate", Some("chat"), 1) => Some("revision_conflict"),
                            ("session.mutate", Some("chat"), 2) => Some("stale_generation"),
                            ("session.mutate", Some("busy"), _) => Some("session_busy"),
                            _ => {
                                reply["result"] = json!({});
                                None
                            }
                        };
                        if let Some(reason) = conflict {
                            reply["error"] = json!({"code":-32000, "message":reason, "data":{"reason":reason}});
                        }
                        if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                    }
                })
            })).with_state(requests.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let connection = Connection::new(root.path().into(), Route::Remote {
            profile: None,
            origin, stock_base: None, token: "fixture".into(), binding: "test".into(), tls_ca: None, tls_pin: None,
        }, Config::default());
        connection.connect().await.unwrap();

        let edits = json!({"max_output_tokens":72}).as_object().unwrap().clone();
        let current = connection.configure_remote_options("chat", &edits).await.unwrap();
        let error = connection.configure_remote_options("busy", &edits).await.unwrap_err();
        assert!(error.contains("session_busy"), "{error}");
        let seen = requests.lock().unwrap();
        let edits: Vec<_> = seen.iter().filter(|call| call["method"] == "session.mutate").map(|call| &call["params"]).collect();
        assert_eq!(edits.len(), 4);
        for (revision, edit) in (1..=3).zip(&edits) {
            assert_eq!(edit["expected_revision"], revision);
            assert_eq!(edit["expected_generation"], revision + 10);
            assert_eq!(edit["payload"]["model"], "gateway-model");
            assert_eq!(edit["payload"]["generation_options"], json!({"max_output_tokens":72, "temperature":f64::from(revision)/10.0, "provider_group":"xai"}));
        }
        assert_eq!(edits[3]["session_id"], "busy");
        assert_eq!(current["info"]["generation_options"], edits[2]["payload"]["generation_options"]);
        drop(seen);
        connection.close();
        server.abort();
    }

    #[test]
    fn remote_cache_isolated_by_gateway_and_sign_in() {
        let root = tempfile::tempdir().unwrap();
        let route = |origin: &str, binding: &str| Route::Remote { profile: None, origin: origin.into(), stock_base: None, token: String::new(), binding: binding.into(), tls_ca: None, tls_pin: None };
        let a = route("https://a.example", "member-one");
        let b = route("https://b.example", "member-one");
        let c = route("https://a.example", "member-two");
        let path = |route: &Route| remote_summary(root.path(), &route.view_key().unwrap(), &json!({"id":"same"})).unwrap().directory;
        assert_ne!(path(&a), path(&b));
        assert_ne!(path(&a), path(&c));
    }
    #[test]
    fn scope_selection_uses_the_gateway_project_id() {
        let root = tempfile::tempdir().unwrap();
        let rows = [json!({"id":"general","project_id":null}), json!({"id":"project","project_id":"p1"}), json!({"id":"other","project_id":"p2"})];
        let sessions: Vec<_> = rows.iter().map(|row| remote_summary(root.path(), "binding", row).unwrap()).collect();
        assert_eq!(scoped_sessions(sessions.clone(), None)[0].id, "general");
        let selected = scoped_sessions(sessions, Some("p1"));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "project");
    }
    #[test]
    fn typed_audiences_never_put_roster_or_retired_chats_in_general() {
        let general=json!({"project_id":null,"audience":{"kind":"general"},"roster_audience":null});
        let project=json!({"project_id":"p1","audience":{"kind":"project","project_id":"p1"},"roster_audience":null});
        let bot=json!({"project_id":null,"audience":{"kind":"bot","registration_id":"b1","profile_name":"ada"}});
        let group=json!({"project_id":null,"audience":{"kind":"group","group_id":"g1"}});
        let retired=json!({"project_id":null,"audience":{"kind":"retired"}});
        assert!(in_project_scope(&general,None)); assert!(in_project_scope(&project,Some("p1")));
        for row in [&bot,&group,&retired,&json!({"project_id":null})] {assert!(!in_project_scope(row,None));}
        let expected=hermes_library::RosterAudience::Bot{registration_id:"b1".into(),profile_name:"ada".into()};
        assert!(snapshot_in_scope(&bot,None,Some(&expected),true));
        assert!(!snapshot_in_scope(&group,None,Some(&expected),true));
        assert!(!snapshot_in_scope(&json!({}),None,Some(&expected),false));
    }

    #[tokio::test]
    #[ignore = "requires HERMES_TEST_GATEWAY_EXE pointing at the bundled gateway worker"]
    async fn real_gateway_roster_opens_typed_bot_and_group_chats() {
        struct Worker(std::process::Child);
        impl Drop for Worker { fn drop(&mut self) {let _=self.0.kill();let _=self.0.wait();} }
        let home=tempfile::tempdir().unwrap();
        let library=hermes_library::Library::open(home.path()).unwrap();
        let a=library.create_bot("Ada", "", "", "").unwrap();
        let b=library.create_bot("Bo", "", "", "").unwrap();
        let a_id=library.bot_registration(&a.name).unwrap();
        let b_id=library.bot_registration(&b.name).unwrap();
        let workspace=home.path().join("project"); std::fs::create_dir(&workspace).unwrap();
        let project=library.add_project(&workspace).unwrap();
        let provider = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
        let executable=std::env::var_os("HERMES_TEST_GATEWAY_EXE").expect("set HERMES_TEST_GATEWAY_EXE");
        let mut command=std::process::Command::new(executable);
        command.args(["gateway","run","--ephemeral-token","--port","0","--data-dir"]).arg(home.path())
            .env("HERMES_HOME",home.path().join("stock-home")).env("HERMES_RUST_BASE_URL","http://127.0.0.1:1/v1").env("HERMES_RUST_MODEL","fixture")
            .env_remove("HERMES_RUST_API_KEY").env_remove("OPENAI_API_KEY").env_remove("OPENROUTER_API_KEY").env_remove("ANTHROPIC_API_KEY")
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        #[cfg(windows)] {use std::os::windows::process::CommandExt;command.creation_flags(0x08000000);}
        let _worker=Worker(command.spawn().unwrap());
        let deadline=tokio::time::Instant::now()+Duration::from_secs(15);
        loop {if hermes_gateway::owner::discover(home.path()).await.unwrap().is_some(){break;} assert!(tokio::time::Instant::now()<deadline,"gateway did not start");tokio::time::sleep(Duration::from_millis(50)).await;}
        let conn=Connection::new(home.path().to_owned(),Route::Local,provider);
        let bots=conn.request("bots.list",json!({})).await.unwrap();
        assert!(bots["bots"].as_array().unwrap().iter().any(|row|row["id"]==a_id));
        let opened=conn.request("bots.open",json!({"bot_id":a_id})).await.unwrap();
        let bot_session=opened["session_id"].as_str().unwrap();
        let bot=conn.request("session.resume",json!({"session_id":bot_session})).await.unwrap();
        let expected=hermes_library::RosterAudience::Bot{registration_id:a_id.clone(),profile_name:a.name};
        assert!(snapshot_in_scope(&bot,None,Some(&expected),true));
        let group=conn.request("groups.create",json!({"name":"Research","members":[a_id,b_id]})).await.unwrap();
        let group_id=group["group"]["id"].as_str().unwrap().to_owned();
        let updated=conn.request("groups.update",json!({"group_id":group_id,"name":"Research team","members":[a_id,b_id]})).await.unwrap();
        assert_eq!(updated["group"]["name"],"Research team");
        let groups=conn.request("groups.list",json!({})).await.unwrap();
        assert!(groups["groups"].as_array().unwrap().iter().any(|row|row["id"]==group_id));
        let opened=conn.request("groups.open",json!({"group_id":group_id})).await.unwrap();
        let group_session=opened["session_id"].as_str().unwrap();
        let snapshot=conn.request("session.resume",json!({"session_id":group_session})).await.unwrap();
        let audience=hermes_library::RosterAudience::Group{group_id:group_id.clone()};
        assert!(snapshot_in_scope(&snapshot,None,Some(&audience),true));
        let general=conn.request("session.create",json!({"source":"gui","title":"General"})).await.unwrap();
        let project_chat=conn.request("session.create",json!({"source":"gui","title":"Project","project_id":project.id})).await.unwrap();
        let list=conn.request("session.list",json!({"scope":"stored"})).await.unwrap();
        assert_eq!(list["audience_available"],true);
        let rows=list["sessions"].as_array().unwrap();
        let general_row=rows.iter().find(|row|row["id"]==general["session_id"]).unwrap();
        let project_row=rows.iter().find(|row|row["id"]==project_chat["session_id"]).unwrap();
        assert!(in_project_scope(general_row,None)); assert!(!in_project_scope(project_row,None));
        assert!(in_project_scope(project_row,Some(&project.id)));
        for row in list["sessions"].as_array().unwrap() { if row["id"]==bot_session || row["id"]==group_session {assert!(!in_project_scope(row,None));} }
        conn.request("groups.delete",json!({"group_id":group_id})).await.unwrap();
        let archived=conn.request("session.list",json!({"scope":"stored","archive":"all"})).await.unwrap();
        let retired=archived["sessions"].as_array().unwrap().iter().find(|row|row["id"]==group_session).expect("deleted group chat is retained");
        assert_eq!(retired["audience"]["kind"],"retired"); assert!(!in_project_scope(retired,None));
        conn.close();
    }
    #[test]
    fn failed_and_interrupted_completions_keep_their_outcomes() {
        assert_eq!(
            terminal_status(&json!({"status":"error","error":"provider offline"})),
            Some(Status::Failed("provider offline".into()))
        );
        assert_eq!(
            terminal_status(&json!({"status":"interrupted"})),
            Some(Status::Interrupted)
        );
    }
    #[test]
    fn stock_snapshot_preserves_tool_identity() {
        let h = history(&json!({"messages":[{"role":"user","content":"clock"},{"role":"assistant","tool_calls":[{"id":"x","function":{"name":"time","arguments":"{}"}}]},{"role":"tool","tool_call_id":"x","content":"ok"}]})).unwrap();
        assert!(
            matches!(&h.turns[0].entries[0], Entry::Assistant {calls,..} if calls[0].id == "x")
        );
        assert!(matches!(&h.turns[0].entries[1], Entry::Tool{id,..} if id == "x"));
    }
}
