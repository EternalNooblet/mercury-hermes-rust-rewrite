use super::operator::Target;
use crate::client::{ClientMessage, ConnectionState, DEFAULT_REQUEST_TIMEOUT, GatewayClient};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{self, Write};
use tokio::sync::broadcast::{Receiver, error::RecvError};

const USAGE: &str = "Usage: hermes-gateway chat [TARGET] [--title TITLE] [--model MODEL] MESSAGE
       hermes-gateway chat [TARGET] --session ID MESSAGE
       hermes-gateway chat [TARGET] --session ID --resume [--round GROUP_ROUND_ID] [--after N [--epoch E]]
       hermes-gateway chat [TARGET] --session ID --respond PROMPT_ID --generation N --choice once|deny [--after N [--epoch E]]

Target: --data-dir PATH [--profile NAME] or --url URL [--token-file PATH] [--tls-ca PATH].
Output is JSON Lines. Keep the latest seq and replay_epoch for --resume or --respond.
Save group_round_id from the prompt receipt and pass it with --resume --round to stop at that round's result.
Disconnecting does not cancel a turn. Resume never submits a message or decides an approval.";

struct Chat {
    session: Option<String>,
    after: Option<u64>,
    epoch: Option<String>,
    action: Action,
}

enum Action {
    Submit { text: String, title: Option<String>, model: Option<String> },
    Resume { round: Option<String> },
    Respond { prompt: String, generation: u64, choice: String },
}

impl Chat {
    fn parse(args: Vec<String>) -> Result<Option<Self>> {
        let (mut session, mut message, mut title, mut model) = (None, None, None, None);
        let (mut after, mut epoch, mut prompt, mut generation, mut choice) = (None, None, None, None, None);
        let mut round = None;
        let mut resume = false;
        let mut positional = false;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let option = match arg.as_str() {
                "--help" | "-h" if !positional => return Ok(None),
                "--" if !positional => {
                    positional = true;
                    continue;
                }
                "--resume" if !positional => {
                    ensure!(!resume, "--resume was supplied more than once");
                    resume = true;
                    continue;
                }
                _ if positional || !arg.starts_with('-') => {
                    ensure!(message.is_none(), "Pass one message, quoted if it contains spaces");
                    message = Some(arg);
                    continue;
                }
                "--session" => &mut session,
                "--title" => &mut title,
                "--model" => &mut model,
                "--after" => &mut after,
                "--epoch" => &mut epoch,
                "--round" => &mut round,
                "--respond" => &mut prompt,
                "--generation" => &mut generation,
                "--choice" => &mut choice,
                _ => bail!("Unknown chat option: {arg}"),
            };
            ensure!(option.is_none(), "{arg} was supplied more than once");
            *option = Some(args.next().filter(|v| !v.trim().is_empty())
                .with_context(|| format!("{arg} requires a value"))?);
        }
        ensure!(epoch.is_none() || after.is_some(), "--epoch requires --after");
        ensure!(round.is_none() || resume, "--round requires --resume");
        let after = after.map(|s| s.parse::<u64>().context("--after must be a sequence number")).transpose()?;
        let action = if resume || prompt.is_some() {
            ensure!(session.is_some(), "--resume and --respond require --session");
            ensure!(message.is_none() && title.is_none() && model.is_none(), "Resume and response do not take a message, title or model");
            if let Some(prompt) = prompt {
                ensure!(!resume, "Use either --resume or --respond");
                let generation = generation.context("--respond requires --generation")?
                    .parse().context("--generation must be an execution generation number")?;
                let choice = choice.filter(|s| matches!(s.as_str(), "once" | "deny"))
                    .context("--respond requires --choice once or --choice deny")?;
                Action::Respond { prompt, generation, choice }
            } else {
                ensure!(generation.is_none() && choice.is_none(), "--generation and --choice require --respond");
                Action::Resume { round }
            }
        } else {
            ensure!(generation.is_none() && choice.is_none(), "--generation and --choice require --respond");
            ensure!(after.is_none(), "--after requires --resume or --respond");
            ensure!(session.is_none() || (title.is_none() && model.is_none()), "--title and --model only apply to a new chat");
            let text = message.filter(|s| !s.trim().is_empty()).context("Pass a message, --resume or --respond")?;
            Action::Submit { text, title, model }
        };
        Ok(Some(Self { session, after, epoch, action }))
    }
}

pub(super) async fn run(target: Target, args: Vec<String>) -> Result<()> {
    let Some(chat) = Chat::parse(args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let requested_round = match &chat.action {
        Action::Resume { round } => round.as_deref(),
        _ => None,
    };
    let (client, events) = connect(&target).await?;
    let snapshot = if let Some(session) = &chat.session {
        resume(&client, session, chat.after, chat.epoch.as_deref(), requested_round).await?
    } else {
        let Action::Submit { title, model, .. } = &chat.action else { unreachable!("validated new chat") };
        client.request("session.create", json!({
            "request_id":crate::new_id(), "source":"cli", "title":title, "model":model,
        })).await.context("session.create")?
    };
    let session = snapshot["session_id"].as_str().context("Missing owner session ID")?.to_owned();
    ensure!(chat.session.as_ref().is_none_or(|id| id == &session), "Owner returned a different session");
    let pinned_outcome = requested_round.map(|round| group_outcome(&snapshot, round)).transpose()?;
    let mut stream = Stream::new(target, client, events, session, &snapshot)?;
    stream.write_snapshot(&snapshot)?;

    let follow = match chat.action {
        Action::Submit { text, .. } => {
            let receipt = stream.client.request("prompt.submit", json!({
                "session_id":stream.session, "submission_id":crate::new_id(), "text":text,
            })).await.context("prompt.submit")?;
            let id = receipt["admission_id"].as_str().context("Missing owner admission ID")?;
            write_line(&json!({
                "type":"prompt.accepted", "session_id":stream.session, "admission_id":id, "payload":receipt,
            }))?;
            (receipt["status"] == "started").then(|| Follow::from_receipt(&receipt, id))
        }
        Action::Resume { round } => round.map(Follow::Group).or_else(|| snapshot_follow(&snapshot, None)),
        Action::Respond { prompt, generation, choice } => {
            let reply = stream.client.request("approval.respond", json!({
                "session_id":stream.session, "prompt_id":prompt, "execution_generation":generation, "choice":choice,
            })).await.context("approval.respond")?;
            write_line(&json!({
                "type":"approval.respond", "session_id":stream.session, "prompt_id":prompt,
                "execution_generation":generation, "choice":choice, "payload":reply,
            }))?;
            snapshot_follow(&snapshot, Some(generation))
        }
    };
    stream.follow(follow.as_ref(), pinned_outcome).await
}

async fn connect(target: &Target) -> Result<(GatewayClient, Receiver<ClientMessage>)> {
    let client = target.connect().await?;
    let events = client.subscribe();
    Ok((client, events))
}

async fn resume(
    client: &GatewayClient, session: &str, after: Option<u64>, epoch: Option<&str>, round: Option<&str>,
) -> Result<Value> {
    let mut params = json!({"session_id":session});
    if let Some(after) = after {
        params["last_sequence"] = json!(after);
    }
    if let Some(epoch) = epoch {
        params["replay_epoch"] = json!(epoch);
    }
    if let Some(round) = round {
        params["group_round_id"] = json!(round);
    }
    Ok(client.request("session.resume", params).await.context("session.resume")?)
}

enum Follow {
    Turn(String),
    Group(String),
}

impl Follow {
    fn from_receipt(receipt: &Value, admission: &str) -> Self {
        match receipt["group_round_id"].as_str() {
            Some(round) => Self::Group(round.to_owned()),
            None => Self::Turn(admission.to_owned()),
        }
    }
}

fn active_receipt(snapshot: &Value, generation: Option<u64>) -> Option<&Value> {
    let current = snapshot["execution_generation"].as_u64()?;
    if snapshot["running"] != true || generation.is_some_and(|generation| generation != current) {
        return None;
    }
    snapshot["pending"].as_array()?.iter().find(|receipt| {
        receipt["status"] == "started" && receipt["execution_generation"].as_u64() == Some(current)
    })
}

fn snapshot_follow(snapshot: &Value, generation: Option<u64>) -> Option<Follow> {
    let active = active_receipt(snapshot, generation);
    let receipt = active.or_else(|| {
        // Between members the head can already be the next queued child,
        // although the owner has not yet claimed that admission.
        let head = snapshot["pending"].as_array()?.first()?;
        (generation.is_none() && snapshot["running"] == false && head["status"] == "queued"
            && head["group_round_id"].is_string() && head["group_round_id"] != head["admission_id"]).then_some(head)
    })?;
    let admission = receipt["admission_id"].as_str()?;
    let outcome = &snapshot["group_round"];
    if outcome["group_round_id"].is_string() && outcome["group_round_id"] == receipt["group_round_id"]
        && outcome["status"].as_str().is_some_and(|status| status != "pending")
    {
        // Reactivating a parked member does not reopen its original round.
        return active.map(|_| Follow::Turn(admission.to_owned()));
    }
    Some(Follow::from_receipt(receipt, admission))
}

// A resolved round can have a tail entirely after its boundary. Hold the
// bounded replay until we know which part, if any, belongs to the watch.
struct SettledReplay {
    after: u64,
    result: Result<()>,
    events: Vec<Value>,
    parked: bool,
    parked_through: usize,
}

impl SettledReplay {
    fn from_outcome(outcome: &Value, after: u64) -> Option<Self> {
        (outcome["status"] != "pending").then(|| Self {
            after, result: group_result(outcome), events: Vec::new(),
            parked: outcome["status"] == "parked", parked_through: 0,
        })
    }

    fn finish(self) -> Result<()> {
        for event in self.events.iter().take(self.parked_through) {
            write_line(event)?;
        }
        self.result
    }
}

struct Cursor {
    seq: u64,
    replay_through: u64,
    epoch: String,
}

impl Cursor {
    fn from_snapshot(snapshot: &Value) -> Result<Self> {
        let head = snapshot["last_sequence"].as_u64().context("Missing owner sequence")?;
        let epoch = snapshot["replay_epoch"].as_str().context("Missing owner replay epoch")?;
        // The snapshot is current, but its replay tail has not been printed yet.
        let seq = snapshot["replay_from_sequence"].as_u64().unwrap_or(head);
        Ok(Self { seq, replay_through: head, epoch: epoch.to_owned() })
    }

    fn replaying(&self) -> bool {
        self.seq < self.replay_through
    }
}

struct Stream {
    target: Target,
    client: GatewayClient,
    events: Receiver<ClientMessage>,
    session: String,
    cursor: Cursor,
}

#[derive(Serialize)]
struct SnapshotLine<'a> {
    r#type: &'static str,
    session_id: &'a str,
    seq: u64,
    replay_epoch: &'a str,
    payload: &'a Value,
}

impl Stream {
    fn new(target: Target, client: GatewayClient, events: Receiver<ClientMessage>, session: String, snapshot: &Value) -> Result<Self> {
        Ok(Self { target, client, events, session, cursor: Cursor::from_snapshot(snapshot)? })
    }

    fn write_snapshot(&self, snapshot: &Value) -> Result<()> {
        write_line(&SnapshotLine {
            r#type: "session.resume",
            session_id: &self.session,
            seq: self.cursor.seq,
            replay_epoch: &self.cursor.epoch,
            payload: snapshot,
        })
    }

    async fn recover(&mut self, round: Option<&str>) -> Result<Value> {
        // A still-live owner lane won't replay just because this local receiver lagged.
        // Reattach a fresh socket at the last delivered cursor, without resending a turn or choice.
        self.client.close();
        (self.client, self.events) = connect(&self.target).await?;
        let snapshot = resume(&self.client, &self.session, Some(self.cursor.seq), Some(&self.cursor.epoch), round).await?;
        ensure!(snapshot["session_id"].as_str() == Some(&self.session), "Owner returned a different session");
        self.cursor = Cursor::from_snapshot(&snapshot)?;
        self.write_snapshot(&snapshot)?;
        Ok(snapshot)
    }

    async fn follow(&mut self, follow: Option<&Follow>, pinned_outcome: Option<&Value>) -> Result<()> {
        let mut running = follow.is_some();
        let (admission, round) = match follow {
            Some(Follow::Turn(id)) => (Some(id.as_str()), None),
            Some(Follow::Group(id)) => (None, Some(id.as_str())),
            None => (None, None),
        };
        let initial_group_cut = round.filter(|_| pinned_outcome.is_none())
            .map(|_| (self.cursor.epoch.clone(), self.cursor.replay_through));
        let mut settled_replay = pinned_outcome.and_then(|outcome| SettledReplay::from_outcome(outcome, self.cursor.seq));
        let mut result = Ok(());
        while running || self.cursor.replaying() {
            if !self.cursor.replaying() && let Some(replay) = settled_replay.take() {
                return replay.finish();
            }
            let next = if self.cursor.replaying() {
                tokio::time::timeout(DEFAULT_REQUEST_TIMEOUT, self.events.recv()).await
                    .context("Timed out waiting for the owner's replay tail")?
            } else {
                self.events.recv().await
            };
            match next {
                Ok(ClientMessage::Event(event)) => {
                    if event["session_id"].as_str() != Some(&self.session) {
                        continue;
                    }
                    let kind = event["type"].as_str().unwrap_or_default();
                    if kind != "session.replay_gap" {
                        let Some(seq) = event["seq"].as_u64() else { continue };
                        let same_epoch = event["replay_epoch"].as_str() == Some(&self.cursor.epoch);
                        if same_epoch && seq <= self.cursor.seq {
                            continue;
                        }
                        if same_epoch && seq == self.cursor.seq + 1 {
                            let replaying = self.cursor.replaying();
                            let event_admission = event["admission_id"].as_str();
                            let current = admission.is_some() && event_admission == admission;
                            let matching_round = matches!(kind, "group.round.settled" | "group.round.parked")
                                && round.is_some_and(|round| event["payload"]["group_round_id"].as_str() == Some(round))
                                && initial_group_cut.as_ref().is_none_or(|(epoch, cutoff)| self.cursor.epoch != *epoch || seq > *cutoff);
                            // A replayed pause may have been superseded by a resume.
                            // Live parking ends the watch; historical parking only
                            // ends it at the last pause when the snapshot is still parked.
                            let parking = matching_round && event["payload"]["status"] == "parked";
                            let boundary = matching_round && (!parking || !replaying);
                            if let Some(replay) = &mut settled_replay {
                                if !boundary {
                                    self.cursor.seq = seq;
                                    replay.events.push(event);
                                    if parking && replay.parked {
                                        replay.parked_through = replay.events.len();
                                    }
                                    continue;
                                }
                                for event in &replay.events {
                                    write_line(event)?;
                                }
                            }
                            write_line(&event)?;
                            self.cursor.seq = seq;
                            if boundary {
                                return group_result(&event["payload"]);
                            }
                            match kind {
                                "message.complete" if current => {
                                    running = false;
                                    result = turn_result(&event["payload"]["status"], &event["payload"]["error"]);
                                    continue;
                                }
                                // Some owner failures stop execution without a scoped completion.
                                "error" if current && running => {}
                                "message.complete" if admission.is_some() && running && !replaying && event_admission.is_none() => {}
                                _ => continue,
                            }
                        }
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Ok(ClientMessage::State(ConnectionState::Closed | ConnectionState::Error)) | Err(RecvError::Closed) => {
                    bail!("Gateway disconnected; resume this session from its last cursor");
                }
                _ => continue,
            }
            if let Some(replay) = settled_replay.take() {
                // Recover from the last cursor actually printed, not from events still held.
                self.cursor.seq = replay.after;
            }
            let snapshot = self.recover(round).await?;
            if let Some(round) = round {
                // A valid tail contains the exact boundary; a later snapshot
                // must not cause us to drain beyond it into another round.
                let outcome = &snapshot["group_round"];
                if pinned_outcome.is_some() || outcome["status"] == "parked" {
                    settled_replay = SettledReplay::from_outcome(group_outcome(&snapshot, round)?, self.cursor.seq);
                } else if !self.cursor.replaying() && outcome["status"] != "pending" {
                    return group_result(outcome);
                }
            } else if let Some(id) = admission.filter(|_| running) {
                running = active_receipt(&snapshot, None).and_then(|receipt| receipt["admission_id"].as_str()) == Some(id);
                if !running {
                    let pending = snapshot["pending"].as_array().into_iter().flatten()
                        .find(|receipt| receipt["admission_id"].as_str() == Some(id));
                    let latest = &snapshot["latest_receipt"];
                    if let Some(receipt) = pending {
                        result = if receipt["status"] == "started" {
                            Err(anyhow::anyhow!("The owner stopped this turn without a terminal receipt; inspect the session snapshot"))
                        } else {
                            turn_result(&receipt["status"], &receipt["result"]["error"])
                        };
                    } else if latest["admission_id"].as_str() == Some(id) {
                        result = turn_result(&latest["outcome"], &latest["result"]["error"]);
                    } else if !self.cursor.replaying() {
                        // A snapshot only includes the most recent terminal receipt, which can
                        // belong to another turn by the time we recover a missing stream.
                        let receipt = self.client.request("prompt.receipt", json!({
                            "session_id":self.session, "admission_id":id, "include_result":true,
                        })).await.context("prompt.receipt")?;
                        write_line(&json!({
                            "type":"prompt.receipt", "session_id":self.session, "admission_id":id, "payload":receipt,
                        }))?;
                        result = turn_result(&receipt["outcome"], &receipt["result"]["error"]);
                    }
                }
            }
        }
        result
    }
}

fn turn_result(status: &Value, error: &Value) -> Result<()> {
    match status.as_str() {
        Some("error") => bail!("{}", error.as_str().unwrap_or("The owner's turn failed")),
        Some("interrupted") => bail!("The owner interrupted this turn"),
        Some("unknown") => bail!("The owner could not confirm this turn's outcome"),
        _ => Ok(()),
    }
}

fn group_outcome<'a>(snapshot: &'a Value, round: &str) -> Result<&'a Value> {
    let outcome = &snapshot["group_round"];
    ensure!(outcome["group_round_id"].as_str() == Some(round), "Unknown group round {round} in this session");
    Ok(outcome)
}

fn group_result(outcome: &Value) -> Result<()> {
    let error = &outcome["error"];
    match outcome["status"].as_str() {
        Some("complete") => Ok(()),
        Some("error") => bail!("{}", error.as_str().unwrap_or("The owner's group round failed")),
        Some("interrupted") => bail!("The owner interrupted this group round"),
        Some("cancelled") => bail!("The owner cancelled this group round"),
        Some("parked") => bail!("The owner parked this group round; inspect the session snapshot"),
        _ => bail!("The owner could not confirm this group round's outcome"),
    }
}

fn write_line(value: &impl Serialize) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
