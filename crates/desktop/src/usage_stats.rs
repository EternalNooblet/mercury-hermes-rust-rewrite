//! "Share usage stats?" (discovery/usage-stats-dialog.tsx, usage-stats-copy.ts, store/shared-metrics.ts):
//! an opt-in offered from the notifications tray, explained in "Help improve Hermes", and switched
//! off again in Settings › About. Nothing is sent unless the person chose Share.
//!
//! What is shared is one package a day in the shared-metrics v3 format
//! (hermes_cli/observability/schemas/hermes.shared_metrics.v3.schema.json): a random install ID,
//! the machine's OS family and architecture, the app version, and a single `hermes.client.active`
//! counter for the day. No chats, files, prompts, models or names. The answer and the ID are kept
//! in this agent's data folder, so each agent answers for itself as upstream's profile-scoped one does.
use super::{Hermes, Message, Session};
use crate::appearance::{DISPLAY_FONT, text};
use crate::portal_shell::roles;
use crate::ui::medium;
use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};
use iced::{
    Alignment, Border, Color, Element, Fill, Task,
    widget::{Space, button, column, container, mouse_area, row, stack},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;

const ENDPOINT: &str = "https://telemetry.nousresearch.com/v1/telemetry";
const DOCS: &str = "https://hermes-agent.nousresearch.com/docs/developer-guide/relay-shared-metrics";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Answer { Shared, Declined }

#[derive(Clone, Debug)]
pub(super) enum Action {
    /// The tray's Review: open "Help improve Hermes".
    Review,
    Close,
    Answer(Answer),
    /// Settings › About's switch.
    Toggle(bool),
    OpenDocs,
    /// The hourly look at whether today's package is due.
    Due,
    Sent(NaiveDate, Result<(), String>),
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    answer: Option<Answer>,
    #[serde(default)]
    install_id: Option<String>,
    #[serde(default)]
    package_id: Option<String>,
    #[serde(default)]
    /// The UTC day (YYYY-MM-DD) whose package was accepted.
    last_sent: Option<String>,
}

#[derive(Default)]
pub(super) struct State {
    saved: Saved,
    pub(super) dialog: bool,
    sending: bool,
}

fn path() -> Option<PathBuf> { Session::default_dir().ok().map(|dir| dir.join("usage-stats.json")) }

impl State {
    pub fn load() -> Self {
        let saved = path().and_then(|path| std::fs::read(path).ok()).and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        Self { saved, ..Self::default() }
    }
    fn save(&self) {
        let Some(path) = path() else { return };
        if let Some(folder) = path.parent() && std::fs::create_dir_all(folder).is_ok()
            && let Ok(file) = tempfile::NamedTempFile::new_in(folder)
            && serde_json::to_writer(file.as_file(), &self.saved).is_ok() {
            let _ = file.persist(path);
        }
    }
    pub(super) fn sharing(&self) -> bool { self.saved.answer == Some(Answer::Shared) }
    /// The tray offers the question until it has an answer.
    pub(super) fn unanswered(&self) -> bool { self.saved.answer.is_none() }
}

/// One day's package in the v3 shape: the window it covers ends now.
pub(super) fn package(install_id: &str, package_id: &str, now: DateTime<Utc>) -> Value {
    let stamp = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Secs, true);
    let architecture = match std::env::consts::ARCH { "aarch64" => "arm64", "x86_64" => "x86_64", "x86" => "x86", "arm" => "arm", _ => "unknown" };
    let os_family = match std::env::consts::OS { "macos" => "macos", "linux" => "linux", "windows" => "windows", _ => "unknown" };
    json!({
        "schema_version": "hermes.shared_metrics.v3",
        "package_id": package_id,
        "install_id": install_id,
        "period_start": stamp(now - Duration::days(1)),
        "period_end": stamp(now),
        "generated_at": stamp(now),
        "resource": { "architecture": architecture, "hermes_version": format!("rust-{}", crate::updates::current()), "install_method": "unknown", "os_family": os_family },
        "metrics": [{ "name": "hermes.client.active", "type": "counter", "dimensions": {}, "value": 1 }],
    })
}

async fn post(body: Value) -> Result<(), String> {
    let response = reqwest::Client::new().post(ENDPOINT).header("User-Agent", "hermes-agent-shared-metrics/1").json(&body)
        .timeout(std::time::Duration::from_secs(20)).send().await.map_err(|e| e.to_string())?;
    if response.status().is_success() { Ok(()) } else { Err(format!("HTTP {}", response.status())) }
}

pub(super) fn update(app: &mut Hermes, action: Action) -> Task<Message> {
    let state = &mut app.usage_stats;
    match action {
        Action::Review => { state.dialog = true; app.tray.open = false; }
        Action::Close => state.dialog = false,
        Action::OpenDocs => if let Err(error) = super::open_url(DOCS) { app.error(error); },
        Action::Answer(answer) => {
            state.dialog = false;
            state.saved.answer = Some(answer);
            state.save();
            return update(app, Action::Due);
        }
        Action::Toggle(on) => {
            state.saved.answer = Some(if on { Answer::Shared } else { Answer::Declined });
            state.save();
            return update(app, Action::Due);
        }
        Action::Due => {
            let today = Utc::now().date_naive();
            if !state.sharing() || state.sending || state.saved.last_sent.as_deref() == Some(today.to_string().as_str()) || cfg!(test) { return Task::none(); }
            let install_id = state.saved.install_id.get_or_insert_with(|| uuid::Uuid::new_v4().to_string()).clone();
            // A package keeps its ID until it is accepted, so a retry is the same package.
            let package_id = state.saved.package_id.get_or_insert_with(|| uuid::Uuid::new_v4().to_string()).clone();
            state.save();
            state.sending = true;
            let body = package(&install_id, &package_id, Utc::now());
            return Task::perform(post(body), move |result| Message::UsageStats(Action::Sent(today, result)));
        }
        Action::Sent(day, result) => {
            state.sending = false;
            if result.is_ok() { state.saved.last_sent = Some(day.to_string()); state.saved.package_id = None; state.save(); }
        }
    }
    Task::none()
}

/// "Help improve Hermes": what is shared, then Share stats / Not now.
pub(super) fn dialog(app: &Hermes) -> Option<Element<'_, Message>> {
    if !app.usage_stats.dialog { return None; }
    let dark = app.dark;
    let act = Message::UsageStats;
    let brand = crate::shell_art::accent().fill();
    let line = |words: &'static str| text(words).size(14).color(roles::ink(dark, 0.72));
    let share = button(text("Share stats").size(14).font(medium())).padding([10, 18]).on_press(act(Action::Answer(Answer::Shared)))
        .style(move |_, status| button::Style {
            background: Some(if matches!(status, button::Status::Hovered) { crate::appearance::srgb_mix(brand, Color::WHITE, 0.12) } else { brand }.into()),
            text_color: Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() });
    let quiet = |label: &'static str, message: Message| button(text(label).size(14).font(medium())).padding([10, 18]).on_press(message)
        .style(move |_, status| button::Style { background: Some(roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.1 } else { 0.06 }).into()),
            text_color: roles::ink(dark, 0.95), border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() });
    let link = button(text("See what’s shared").size(14).color(if dark { crate::appearance::srgb_mix(brand, Color::WHITE, 0.45) } else { brand })).padding(0).on_press(act(Action::OpenDocs)).style(|_, _| button::Style::default());
    let body = column![
        text("Help improve Hermes").size(28).font(DISPLAY_FONT),
        line("Share usage stats so we can find bugs and see what works. Your chats and files are never shared."),
        line("Sent once a day with a random ID. Turn it off anytime in Settings."),
        link,
        row![Space::new().width(Fill), quiet("No thanks", act(Action::Answer(Answer::Declined))), quiet("Not now", act(Action::Close)), share].spacing(8).align_y(Alignment::Center),
    ].spacing(14);
    let panel = container(body).padding(28).max_width(460).style(move |_| container::Style {
        background: Some(roles::sidebar(dark).into()), border: Border { radius: 8.0.into(), width: 1.0, color: roles::ink(dark, 0.1) }, ..Default::default() });
    let scrim = mouse_area(container(Space::new().width(Fill).height(Fill)).width(Fill).height(Fill)
        .style(|_| container::Style { background: Some(Color { a: 0.45, ..Color::BLACK }.into()), ..Default::default() })).on_press(act(Action::Close));
    Some(stack![scrim, container(mouse_area(panel).on_press(Message::Tray(super::tray::Action::Hold))).center(Fill)].into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_days_package_carries_only_the_install_the_machine_and_that_it_was_used() {
        let id = uuid::Uuid::new_v4().to_string();
        let package = package(&id, &uuid::Uuid::new_v4().to_string(), Utc::now());
        if let Ok(path) = std::env::var("HERMES_USAGE_PACKAGE_OUT") { std::fs::write(path, package.to_string()).unwrap(); }
        assert_eq!(package["schema_version"], "hermes.shared_metrics.v3");
        assert_eq!(package["install_id"], id.as_str());
        let keys: Vec<&String> = package.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 8, "{keys:?}");
        assert_eq!(package["metrics"], json!([{ "name": "hermes.client.active", "type": "counter", "dimensions": {}, "value": 1 }]));
        assert!(package["resource"]["hermes_version"].as_str().unwrap().starts_with("rust-"));
    }
}
