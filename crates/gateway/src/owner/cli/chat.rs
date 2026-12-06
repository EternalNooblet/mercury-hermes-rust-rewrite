use super::operator::Target;
use crate::client::{ClientMessage, ConnectionState, DEFAULT_REQUEST_TIMEOUT, GatewayClient};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{self, Write};
use tokio::sync::broadcast::{Receiver, error::RecvError};

const USAGE: &str = "Usage: hermes-gateway chat [TARGET] [--title TITLE] [--model MODEL] MESSAGE
       hermes-gateway chat [TARGET] --session ID MESSAGE
       hermes-gateway chat [TARGET] --session ID --resume [--after N [--epoch E]]
       hermes-gateway chat [TARGET] --session ID --respond PROMPT_ID --generation N --choice once|deny [--after N [--epoch E]]

Target: --data-dir PATH [--profile NAME] or --url URL [--token-file PATH] [--tls-ca PATH].
Output is JSON Lines. Keep the latest seq and replay_epoch for --resume or --respond.
Disconnecting does not cancel a turn. Resume never submits a message or decides an approval.";

struct Chat {
    session: Option<String>,
    after: Option<u64>,
    epoch: Option<String>,
    action: Action,
}

enum Action {
    Submit { text: String, title: Option<String>, model: Option<String> },
    Resume,
    Respond { prompt: String, generation: u64, choice: String },
}

impl Chat {
    fn parse(args: Vec<String>) -> Result<Option<Self>> {
        let (mut session, mut message, mut title, mut model) = (None, None, None, None);
        let (mut after, mut epoch, mut prompt, mut generation, mut choice) = (None, None, None, None, None);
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
                Action::Resume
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
    let (client, events) = connect(&target).await?;
    let snapshot = if let Some(session) = &chat.session {
        resume(&client, session, chat.after, chat.epoch.as_deref()).await?
    } else {
        let Action::Submit { title, model, .. } = &chat.action else { unreachable!("validated new chat") };
        client.request("session.create", json!({
            "request_id":crate::new_id(), "source":"cli", "title":title, "model":model,
        })).await.context("session.create")?
    };
    let session = snapshot["session_id"].as_str().context("Missing owner session ID")?.to_owned();
    ensure!(chat.session.as_ref().is_none_or(|id| id == &session), "Owner returned a different session");
    let mut stream = Stream::new(target, client, events, session, &snapshot)?;
    stream.write_snapshot(&snapshot)?;

    let admission = match chat.action {
        Action::Submit { text, .. } => {
            let receipt = stream.client.request("prompt.submit", json!({
                "session_id":stream.session, "submission_id":crate::new_id(), "text":text,
            })).await.context("prompt.submit")?;
            let id = receipt["admission_id"].as_str().context("Missing owner admission ID")?;
            write_line(&json!({
                "type":"prompt.accepted", "session_id":stream.session, "admission_id":id, "payload":receipt,
            }))?;
            (receipt["status"] == "started").then(|| id.to_owned())
        }
        Action::Resume => active_admission(&snapshot, None).map(str::to_owned),
        Action::Respond { prompt, generation, choice } => {
            let reply = stream.client.request("approval.respond", json!({
                "session_id":stream.session, "prompt_id":prompt, "execution_generation":generation, "choice":choice,
            })).await.context("approval.respond")?;
            write_line(&json!({
                "type":"approval.respond", "session_id":stream.session, "prompt_id":prompt,
                "execution_generation":generation, "choice":choice, "payload":reply,
            }))?;
            active_admission(&snapshot, Some(generation)).map(str::to_owned)
        }
    };
    stream.follow(admission.as_deref()).await
}

async fn connect(target: &Target) -> Result<(GatewayClient, Receiver<ClientMessage>)> {
    let client = target.connect().await?;
    let events = client.subscribe();
    Ok((client, events))
}

async fn resume(client: &GatewayClient, session: &str, after: Option<u64>, epoch: Option<&str>) -> Result<Value> {
    let mut params = json!({"session_id":session});
    if let Some(after) = after {
        params["last_sequence"] = json!(after);
    }
    if let Some(epoch) = epoch {
        params["replay_epoch"] = json!(epoch);
    }
    Ok(client.request("session.resume", params).await.context("session.resume")?)
}

fn active_admission(snapshot: &Value, generation: Option<u64>) -> Option<&str> {
    let current = snapshot["execution_generation"].as_u64()?;
    if snapshot["running"] != true || generation.is_some_and(|generation| generation != current) {
        return None;
    }
    snapshot["pending"].as_array()?.iter().find(|receipt| {
        receipt["status"] == "started" && receipt["execution_generation"].as_u64() == Some(current)
    })?["admission_id"].as_str()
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

    async fn recover(&mut self) -> Result<Value> {
        // A still-live owner lane won't replay just because this local receiver lagged.
        // Reattach a fresh socket at the last delivered cursor, without resending a turn or choice.
        self.client.close();
        (self.client, self.events) = connect(&self.target).await?;
        let snapshot = resume(&self.client, &self.session, Some(self.cursor.seq), Some(&self.cursor.epoch)).await?;
        ensure!(snapshot["session_id"].as_str() == Some(&self.session), "Owner returned a different session");
        self.cursor = Cursor::from_snapshot(&snapshot)?;
        self.write_snapshot(&snapshot)?;
        Ok(snapshot)
    }

    async fn follow(&mut self, admission: Option<&str>) -> Result<()> {
        let mut running = admission.is_some();
        let mut result = Ok(());
        while running || self.cursor.replaying() {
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
                            write_line(&event)?;
                            self.cursor.seq = seq;
                            match kind {
                                "message.complete" if current => {
                                    running = false;
                                    result = turn_result(&event["payload"]["status"], &event["payload"]["error"]);
                                    continue;
                                }
                                // Some owner failures stop execution without a scoped completion.
                                "error" if current && running => {}
                                "message.complete" if running && !replaying && event_admission.is_none() => {}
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
            let snapshot = self.recover().await?;
            if let Some(id) = admission.filter(|_| running) {
                running = active_admission(&snapshot, None) == Some(id);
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

fn write_line(value: &impl Serialize) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
