use anyhow::{Context, Result, bail};
use axum::{Json, Router, extract::State, http::header, routing::post};
use hermes_engine::settings::ProfileSettings;
use hermes_gateway::{
    client::{ClientMessage, ClientOptions, GatewayClient},
    owner,
};
use hermes_library::Library;
use serde_json::{Value, json};
use std::{
    io,
    path::Path,
    process::{ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::tempdir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader, Lines},
    net::TcpListener,
    process::{Child, ChildStdout, Command},
    sync::Notify,
    task::JoinHandle,
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(20);
const PROFILE: &str = "cli-clock";
const MODEL: &str = "fixture-model";
const PROMPT: &str = "Read the clock.";
const INTERIM: &str = "The clock needs approval.";
const ANSWER: &str = "Clock read successfully.";
const FAILURE_PROMPT: &str = "provider-error";
const FAILURE_MESSAGE: &str = "fixture rejected";
const GROUP_PROMPT: &str = "Review this plan.";
const GROUP_FAILURE_PROMPT: &str = "Review this plan. Fail at Grace.";
const GROUP_NEXT_PROMPT: &str = "Review the follow-up.";
const ADA_ANSWER: &str = "Ada found one risk.";
const GRACE_ANSWER: &str = "Grace addressed Ada's risk.";

struct Process {
    child: Child,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr: JoinHandle<io::Result<String>>,
}

struct Output {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Output {
    fn records(self) -> Vec<Value> {
        assert!(self.status.success(), "{}: {}", self.status, self.stderr);
        self.stdout_records()
    }

    fn stdout_records(&self) -> Vec<Value> {
        self.stdout
            .lines()
            .map(|line| {
                serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}"))
            })
            .collect()
    }
}

impl Process {
    fn start(command: &mut Command) -> Result<Self> {
        let mut child = command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut stderr = child.stderr.take().unwrap();
        let stderr = tokio::spawn(async move {
            let mut text = String::new();
            stderr.read_to_string(&mut text).await?;
            Ok(text)
        });
        Ok(Self {
            child,
            stdout,
            stderr,
        })
    }

    async fn record(&mut self, key: &str, expected: &str) -> Result<Value> {
        timeout(DEADLINE, async {
            while let Some(line) = self.stdout.next_line().await? {
                let record: Value = serde_json::from_str(&line).with_context(|| line.clone())?;
                if record[key] == expected {
                    return Ok(record);
                }
            }
            let status = self.child.wait().await?;
            let stderr = (&mut self.stderr).await??;
            bail!("process exited ({status}) before {key}={expected}: {stderr}");
        })
        .await
        .with_context(|| format!("waiting for {key}={expected} on stdout"))?
    }

    async fn finish(self) -> Result<Output> {
        timeout(DEADLINE, async {
            let Self {
                mut child,
                stdout,
                stderr,
            } = self;
            let mut text = String::new();
            stdout.into_inner().read_to_string(&mut text).await?;
            Ok(Output {
                status: child.wait().await?,
                stdout: text,
                stderr: stderr.await??,
            })
        })
        .await
        .context("waiting for process exit")?
    }

    async fn disconnect(mut self) -> Result<()> {
        timeout(DEADLINE, self.child.kill())
            .await
            .context("disconnecting chat process")??;
        Ok(())
    }
}

fn binary(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes-gateway"));
    command
        .current_dir(root)
        .env("HERMES_HOME", root)
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1");
    command
}

fn discovered_chat(root: &Path) -> Command {
    let mut command = binary(root);
    command
        .args(["gateway", "chat", "--data-dir"])
        .arg(root)
        .args(["--profile", PROFILE]);
    command
}

async fn start_owner(home: &Path, base_url: &str, token_file: &Path) -> Result<(Process, String)> {
    let mut gateway = Process::start(
        binary(home)
            .args(["gateway", "run", "--port", "0", "--data-dir"])
            .arg(home)
            .arg("--token-file")
            .arg(token_file)
            .env_remove("HERMES_RUST_GATEWAY_TOKEN")
            .env_remove("HERMES_RUST_PROVIDER_KIND")
            .env_remove("HERMES_RUST_API_KEY")
            .env("HERMES_RUST_BASE_URL", base_url)
            .env("HERMES_RUST_MODEL", MODEL),
    )?;
    let ready = gateway.record("implementation", "hermes-rust").await?;
    let origin = ready["http_url"].as_str().context("owner HTTP URL")?;
    Ok((gateway, origin.to_owned()))
}

async fn stop_owner(home: &Path, gateway: Process) -> Result<()> {
    timeout(DEADLINE, async {
        owner::discover(home)
            .await?
            .context("running test owner")?
            .stop()
            .await
    })
    .await
    .context("stopping test owner")??;
    let output = gateway.finish().await?;
    assert!(output.status.success(), "{}", output.stderr);
    Ok(())
}

#[derive(Default)]
struct ClockRequests {
    submissions: AtomicUsize,
    continuations: AtomicUsize,
    finish_ada: Notify,
    grace_started: Notify,
    finish_grace: Notify,
    next_round_started: Notify,
}

async fn fixture_model(
    State(requests): State<Arc<ClockRequests>>,
    Json(request): Json<Value>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    // Same OpenAI-compatible clock tool/continuation fixture as the native WebSocket tests.
    let messages = request["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    if last["content"] == FAILURE_PROMPT {
        requests.submissions.fetch_add(1, Ordering::Relaxed);
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {}\n\n", json!({"error":{"message":FAILURE_MESSAGE}})),
        );
    }
    let event = |delta: Value, finish: Option<&str>| {
        format!(
            "data: {}\n\n",
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
        )
    };
    let system = messages[0]["content"].as_str().unwrap_or_default();
    let group_reply = if system.contains("You are Ada, a named Hermes agent") {
        let prompt = last["content"].as_str().unwrap();
        if prompt.starts_with(GROUP_NEXT_PROMPT) {
            requests.next_round_started.notify_one();
            return std::future::pending().await;
        }
        assert!(prompt.starts_with(GROUP_PROMPT));
        requests.finish_ada.notified().await;
        Some(ADA_ANSWER)
    } else if system.contains("You are Grace, a named Hermes agent") {
        assert!(messages.iter().any(|message| message["content"].as_str().is_some_and(|text| text.contains(ADA_ANSWER))));
        requests.grace_started.notify_one();
        requests.finish_grace.notified().await;
        if messages.iter().any(|message| message["role"] == "user"
            && message["content"].as_str().is_some_and(|text| text.starts_with(GROUP_FAILURE_PROMPT)))
        {
            return (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("data: {}\n\n", json!({"error":{"message":FAILURE_MESSAGE}})),
            );
        }
        Some(GRACE_ANSWER)
    } else {
        None
    };
    if let Some(answer) = group_reply {
        let body = event(json!({"content":answer}), Some("stop"));
        return ([(header::CONTENT_TYPE, "text/event-stream")], format!("{body}data: [DONE]\n\n"));
    }
    let body = if last["role"] == "tool" && last["tool_call_id"] == "clock_call" {
        requests.continuations.fetch_add(1, Ordering::Relaxed);
        let clock: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert!(clock["utc"].as_str().unwrap().ends_with('Z'));
        event(json!({"content":ANSWER}), Some("stop"))
    } else {
        requests.submissions.fetch_add(1, Ordering::Relaxed);
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], PROMPT);
        format!(
            "{}{}",
            event(json!({"content":INTERIM}), None),
            event(
                json!({"tool_calls":[{"index":0,"id":"clock_call","function":{
                    "name":"get_current_time","arguments":"{}"
                }}]}),
                Some("tool_calls")
            )
        )
    };
    ([(header::CONTENT_TYPE, "text/event-stream")], format!("{body}data: [DONE]\n\n"))
}

async fn start_model() -> Result<(String, Arc<ClockRequests>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let base_url = format!("http://{}/v1", listener.local_addr()?);
    let requests = Arc::new(ClockRequests::default());
    let model = Router::new()
        .route("/v1/chat/completions", post(fixture_model))
        .with_state(requests.clone());
    tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });
    Ok((base_url, requests))
}

fn only_record<'a>(records: &'a [Value], kind: &str) -> &'a Value {
    let mut matching = records.iter().filter(|record| record["type"] == kind);
    let record = matching.next().unwrap_or_else(|| panic!("missing {kind}: {records:?}"));
    assert!(matching.next().is_none(), "duplicate {kind}: {records:?}");
    record
}

#[tokio::test]
async fn chat_reports_missing_owner_at_discovery() -> Result<()> {
    let root = tempdir()?;
    Library::open(root.path())?.create_profile(PROFILE)?;
    let output = Process::start(discovered_chat(root.path()).arg(PROMPT))?
        .finish()
        .await?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "{}", output.stdout);
    let error: Value = serde_json::from_str(&output.stderr).with_context(|| output.stderr.clone())?;
    assert_eq!(error["error"]["stage"], "discovery");
    assert!(error["error"]["message"].as_str().is_some_and(|message| !message.is_empty()));
    Ok(())
}

#[tokio::test]
async fn chat_returns_failure_for_live_turn_but_replays_its_terminal_event_successfully() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    ProfileSettings::update(
        &home,
        json!({"memory_provider":"off"}).as_object().unwrap(),
    )?;
    let (base_url, requests) = start_model().await?;
    let (gateway, _) = start_owner(&home, &base_url, &home.join("gateway.token")).await?;

    let output = Process::start(discovered_chat(root.path()).arg(FAILURE_PROMPT))?
        .finish()
        .await?;
    assert!(!output.status.success(), "failed live turn returned success");
    let error: Value = serde_json::from_str(&output.stderr).with_context(|| output.stderr.clone())?;
    assert_eq!(error["error"]["stage"], "command");
    assert!(error["error"]["message"].as_str().context("error message")?.contains(FAILURE_MESSAGE));

    let live = output.stdout_records();
    let snapshot = only_record(&live, "session.resume");
    let accepted = only_record(&live, "prompt.accepted");
    let failed = only_record(&live, "message.complete");
    let sid = accepted["session_id"].as_str().context("submitted session ID")?;
    let epoch = snapshot["replay_epoch"].as_str().context("initial replay epoch")?;
    let before = snapshot["seq"].as_u64().context("initial cursor")?;
    let terminal = failed["seq"].as_u64().context("failed completion cursor")?;
    assert_eq!(failed["session_id"], sid);
    assert_eq!(failed["replay_epoch"], epoch);
    assert!(terminal > before);
    assert_eq!(failed["payload"]["status"], "error");
    assert!(failed["payload"]["error"].as_str().context("provider failure")?.contains(FAILURE_MESSAGE));
    let mut previous = before;
    for event in live.iter().filter(|event| event["type"] != "session.resume") {
        if let Some(seq) = event["seq"].as_u64() {
            assert_eq!(seq, previous + 1, "stdout skipped a session event before {event}");
            previous = seq;
        }
    }

    let replay = Process::start(discovered_chat(root.path()).args([
        "--session", sid, "--resume", "--after", &before.to_string(), "--epoch", epoch,
    ]))?
    .finish()
    .await?
    .records();
    let idle = &only_record(&replay, "session.resume")["payload"];
    assert_eq!(idle["running"], false);
    assert_eq!(idle["latest_receipt"]["admission_id"], accepted["payload"]["admission_id"]);
    assert_eq!(idle["latest_receipt"]["outcome"], "error");
    let replayed = only_record(&replay, "message.complete");
    assert_eq!(replayed["session_id"], sid);
    assert_eq!(replayed["seq"], terminal);
    assert_eq!(replayed["replay_epoch"], epoch);
    assert_eq!(replayed["payload"], failed["payload"]);
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 1);
    stop_owner(&home, gateway).await?;
    Ok(())
}

#[tokio::test]
async fn chat_recovers_pending_approval_and_replays_one_durable_turn() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    ProfileSettings::update(
        &home,
        json!({"approval_mode":"manual","clock_tools":true,"memory_provider":"off"})
            .as_object()
            .unwrap(),
    )?;
    let (base_url, requests) = start_model().await?;
    let token_file = home.join("gateway.token");
    let (gateway, origin) = start_owner(&home, &base_url, &token_file).await?;

    let mut submitted = Process::start(
        discovered_chat(root.path()).args(["--title", "Clock check", "--model", MODEL, PROMPT]),
    )?;
    let accepted = submitted.record("type", "prompt.accepted").await?;
    let sid = accepted["session_id"].as_str().context("submitted session ID")?;
    let admission = accepted["payload"]["admission_id"].as_str().context("admission ID")?;
    let delta = submitted.record("type", "message.delta").await?;
    assert_eq!(delta["session_id"], sid);
    assert_eq!(delta["payload"]["text"], INTERIM);
    let approval = submitted.record("type", "approval.request").await?;
    assert_eq!(approval["session_id"], sid);
    assert_eq!(approval["payload"]["tool_name"], "get_current_time");
    let prompt_id = approval["payload"]["prompt_id"].as_str().context("pending prompt ID")?;
    let generation = approval["payload"]["execution_generation"].as_u64().context("execution generation")?.to_string();
    let seq = approval["seq"].as_u64().context("approval cursor")?;
    assert!(seq > delta["seq"].as_u64().context("delta cursor")?);
    let after = seq.to_string();
    let epoch = approval["replay_epoch"].as_str().context("approval replay epoch")?;
    submitted.disconnect().await?;

    let mut resumed = Process::start(discovered_chat(root.path()).args(["--session", sid, "--resume"]))?;
    let pending = resumed.record("type", "session.resume").await?;
    assert_eq!(pending["session_id"], sid);
    assert_eq!(pending["replay_epoch"], epoch);
    assert_eq!(pending["payload"]["running"], true);
    assert_eq!(pending["payload"]["info"]["profile_name"], PROFILE);
    assert_eq!(pending["payload"]["prompts"], json!([approval["payload"]]));
    resumed.disconnect().await?;

    // Intentionally omit discovery flags: this new terminal must use the configured URL/token.
    let answered = Process::start(
        binary(root.path())
            .args(["chat", "--url", &origin, "--token-file"])
            .arg(&token_file)
            .args([
                "--session", sid, "--respond", prompt_id, "--generation", &generation, "--choice",
                "once", "--after", &after, "--epoch", epoch,
            ]),
    )?
    .finish()
    .await?
    .records();
    let response = only_record(&answered, "approval.respond");
    assert_eq!(response["payload"]["status"], "resolved");
    let complete = only_record(&answered, "message.complete");
    assert_eq!(complete["session_id"], sid);
    assert_eq!(complete["payload"]["status"], "complete");
    assert_eq!(complete["payload"]["text"], ANSWER);
    assert!(complete["seq"].as_u64().context("completion cursor")? > seq);
    assert_eq!(complete["replay_epoch"], epoch);

    let replay = Process::start(discovered_chat(root.path()).args([
        "--session", sid, "--resume", "--after", &after, "--epoch", epoch,
    ]))?
    .finish()
    .await?
    .records();
    let replayed = only_record(&replay, "message.complete");
    assert_eq!(replayed["session_id"], sid);
    assert_eq!(replayed["seq"], complete["seq"]);
    assert_eq!(replayed["replay_epoch"], epoch);
    assert_eq!(replayed["payload"], complete["payload"]);
    assert!(replay.iter().all(|event| event["type"] != "approval.request"));
    let finished = &only_record(&replay, "session.resume")["payload"];
    assert_eq!(finished["running"], false);
    assert_eq!(finished["prompts"], json!([]));

    stop_owner(&home, gateway).await?;
    let (restarted, _) = start_owner(&home, &base_url, &token_file).await?;
    let restored = Process::start(discovered_chat(root.path()).args(["--session", sid, "--resume"]))?
        .finish()
        .await?
        .records();
    let durable = &only_record(&restored, "session.resume")["payload"];
    let messages = durable["messages"].as_array().context("restored transcript")?;
    let mut user_messages = messages.iter().filter(|message| message["role"] == "user");
    assert_eq!(user_messages.next().context("saved user prompt")?["text"], PROMPT);
    assert!(user_messages.next().is_none(), "prompt was resubmitted: {messages:?}");
    assert_eq!(messages.last().context("saved assistant reply")?["text"], ANSWER);
    assert_eq!(durable["latest_receipt"]["admission_id"], admission);
    assert_eq!(durable["latest_receipt"]["outcome"], "complete");
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 1);
    assert_eq!(requests.continuations.load(Ordering::Relaxed), 1);
    stop_owner(&home, restarted).await?;
    Ok(())
}

#[tokio::test]
async fn chat_prints_one_group_round_in_order_before_queued_work() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    ProfileSettings::update(&home, json!({"memory_provider":"off"}).as_object().unwrap())?;
    let library = Library::open(&home)?;
    let ada = library.create_bot("Ada", "", "Identify a risk.", "")?;
    let grace = library.create_bot("Grace", "", "Address the earlier review.", "")?;
    let group = library.create_group("Review", &[ada.name, grace.name])?;
    let chat = library.group_chat(&group.id)?;

    let (base_url, requests) = start_model().await?;
    let token_file = home.join("gateway.token");
    let (gateway, origin) = start_owner(&home, &base_url, &token_file).await?;
    let mut submitted = Process::start(discovered_chat(root.path()).args(["--session", &chat.id, GROUP_PROMPT]))?;
    let initial = submitted.record("type", "session.resume").await?;
    let accepted = submitted.record("type", "prompt.accepted").await?;
    let round = accepted["admission_id"].as_str().context("group admission ID")?;
    assert_eq!(accepted["payload"]["group_round_id"], round);

    let viewer = GatewayClient::new(ClientOptions::default());
    let token = tokio::fs::read_to_string(&token_file).await?;
    viewer.connect_native(&origin, token.trim()).await?;
    viewer.request("session.resume", json!({"session_id":chat.id})).await?;
    let queued = viewer.request("prompt.submit", json!({
        "session_id":chat.id,"submission_id":"follow-up","text":GROUP_NEXT_PROMPT,"queued":true,
    })).await?;
    assert_eq!(queued["status"], "queued");
    requests.finish_ada.notify_one();
    timeout(DEADLINE, requests.grace_started.notified()).await?;
    let after = initial["seq"].as_u64().context("initial cursor")?.to_string();
    let epoch = initial["replay_epoch"].as_str().context("initial replay epoch")?;
    let mut resumed = Process::start(discovered_chat(root.path()).args([
        "--session", &chat.id, "--resume", "--after", &after, "--epoch", epoch,
    ]))?;
    let active = resumed.record("type", "session.resume").await?;
    assert_ne!(active["payload"]["pending"][0]["admission_id"], round);
    assert_eq!(active["payload"]["pending"][0]["group_round_id"], round);
    let replayed = resumed.record("type", "message.complete").await?;
    assert_eq!(replayed["payload"]["text"], ADA_ANSWER);
    assert_eq!(replayed["replayed"], true);
    requests.finish_grace.notify_one();
    timeout(DEADLINE, requests.next_round_started.notified()).await?;
    let records = submitted.finish().await?.records();

    let replies: Vec<_> = records.iter().filter(|record| record["type"] == "message.complete")
        .map(|record| record["payload"]["text"].as_str().unwrap()).collect();
    let history = hermes_engine::read_history(&chat.directory)?;
    // The unrelated queued admission is already running and can have a draft assistant entry.
    // Compare the CLI with every durably completed turn; the held admission is checked below.
    let saved: Vec<_> = history.turns.iter()
        .filter(|turn| matches!(turn.status, hermes_engine::Status::Complete))
        .flat_map(|turn| &turn.entries)
        .filter_map(|entry| {
            if let hermes_engine::Entry::Assistant { text, .. } = entry { Some(text.as_str()) } else { None }
        })
        .collect();
    assert_eq!(saved, [ADA_ANSWER, GRACE_ANSWER]);
    assert_eq!(replies, saved);
    let boundary = only_record(&records, "group.round.settled");
    assert_eq!(boundary["payload"]["group_round_id"], round);
    assert_eq!(boundary["payload"]["status"], "complete");
    assert_eq!(records.last(), Some(boundary));
    let resumed = resumed.finish().await?.records();
    assert_eq!(only_record(&resumed, "message.complete")["payload"]["text"], GRACE_ANSWER);
    assert_eq!(resumed.last(), Some(boundary));
    let current = viewer.request("session.resume", json!({"session_id":chat.id})).await?;
    assert_eq!(current["running"], true, "the next round must still be active");
    assert_eq!(current["pending"][0]["admission_id"], queued["admission_id"]);
    let pinned = Process::start(discovered_chat(root.path()).args([
        "--session", &chat.id, "--resume", "--round", round, "--after", &after, "--epoch", epoch,
    ]))?.finish().await?.records();
    let (pinned_snapshot, pinned_events) = pinned.split_first().context("pinned resume snapshot")?;
    assert_eq!(pinned_snapshot["type"], "session.resume");
    assert_eq!(pinned_snapshot["payload"]["pending"][0]["group_round_id"], queued["admission_id"]);
    assert_eq!(pinned_snapshot["payload"]["group_round"], boundary["payload"]);
    assert!(pinned_snapshot["payload"]["last_sequence"].as_u64() > boundary["seq"].as_u64());
    let expected: Vec<_> = records.iter()
        .filter(|event| event["type"] != "session.resume" && event["seq"].is_number())
        .cloned().map(|mut event| {
            event["replayed"] = json!(true);
            event
        }).collect();
    assert_eq!(pinned_events, expected.as_slice());
    viewer.request("prompt.cancel", json!({
        "session_id":chat.id,"admission_id":queued["admission_id"],
    })).await?;
    viewer.close();
    stop_owner(&home, gateway).await?;
    Ok(())
}

#[tokio::test]
async fn chat_pinned_resume_keeps_failed_round_result_after_disconnect_and_replay_gap() -> Result<()> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    ProfileSettings::update(&home, json!({"memory_provider":"off"}).as_object().unwrap())?;
    let library = Library::open(&home)?;
    let ada = library.create_bot("Ada", "", "Identify a risk.", "")?;
    let grace = library.create_bot("Grace", "", "Address the earlier review.", "")?;
    let group = library.create_group("Review", &[ada.name, grace.name])?;
    let chat = library.group_chat(&group.id)?;

    let (base_url, requests) = start_model().await?;
    let token_file = home.join("gateway.token");
    let (gateway, origin) = start_owner(&home, &base_url, &token_file).await?;
    let mut submitted = Process::start(discovered_chat(root.path()).args([
        "--session", &chat.id, GROUP_FAILURE_PROMPT,
    ]))?;
    let initial = submitted.record("type", "session.resume").await?;
    let accepted = submitted.record("type", "prompt.accepted").await?;
    let round = accepted["payload"]["group_round_id"].as_str().context("saved group round ID")?;
    submitted.disconnect().await?;

    let viewer = GatewayClient::new(ClientOptions::default());
    let token = tokio::fs::read_to_string(&token_file).await?;
    viewer.connect_native(&origin, token.trim()).await?;
    let mut events = viewer.subscribe();
    viewer.request("session.resume", json!({"session_id":chat.id})).await?;
    let queued = viewer.request("prompt.submit", json!({
        "session_id":chat.id,"submission_id":"follow-up","text":GROUP_NEXT_PROMPT,"queued":true,
    })).await?;
    assert_eq!(queued["status"], "queued");
    requests.finish_ada.notify_one();
    timeout(DEADLINE, requests.grace_started.notified()).await?;
    requests.finish_grace.notify_one();
    timeout(DEADLINE, requests.next_round_started.notified()).await?;
    let boundary = timeout(DEADLINE, async {
        loop {
            if let ClientMessage::Event(event) = events.recv().await?
                && event["session_id"] == chat.id && event["type"] == "group.round.settled"
            {
                return Ok::<_, anyhow::Error>(event);
            }
        }
    }).await.context("waiting for live group round boundary")??;
    assert_eq!(boundary["payload"]["group_round_id"], round);
    assert_eq!(boundary["payload"]["status"], "error");
    assert!(boundary["payload"]["error"].as_str().context("round error")?.contains(FAILURE_MESSAGE));
    let mut replayed_boundary = boundary.clone();
    replayed_boundary["replayed"] = json!(true);

    let before = initial["seq"].as_u64().context("initial cursor")?;
    let settled = boundary["seq"].as_u64().context("boundary cursor")?;
    let epoch = initial["replay_epoch"].as_str().context("initial replay epoch")?;
    let current = viewer.request("session.resume", json!({"session_id":chat.id})).await?;
    assert_eq!(current["running"], true);
    assert_eq!(current["pending"][0]["admission_id"], queued["admission_id"]);
    assert!(current["last_sequence"].as_u64().context("running head")? > settled);

    for (label, cursor, replay_from, expect_boundary, gap) in [
        ("retained tail", Some((before, epoch)), Some(before), true, false),
        ("tail starts after settlement", Some((settled, epoch)), Some(settled), false, false),
        ("no cursor", None, None, false, false),
        ("stale epoch", Some((before, "stale-epoch")), None, false, true),
    ] {
        let mut command = discovered_chat(root.path());
        command.args(["--session", &chat.id, "--resume", "--round", round]);
        if let Some((seq, epoch)) = cursor {
            command.args(["--after", &seq.to_string(), "--epoch", epoch]);
        }
        let output = Process::start(&mut command)?.finish().await.with_context(|| label)?;
        assert!(!output.status.success(), "{label}: failed round returned success");
        let error: Value = serde_json::from_str(&output.stderr).with_context(|| output.stderr.clone())?;
        assert_eq!(error["error"]["stage"], "command", "{label}");
        assert_eq!(error["error"]["message"], boundary["payload"]["error"], "{label}");
        let records = output.stdout_records();
        let snapshot = only_record(&records, "session.resume");
        assert_eq!(snapshot["payload"]["running"], true, "{label}");
        assert_eq!(snapshot["payload"]["pending"], current["pending"], "{label}");
        assert_eq!(snapshot["payload"]["group_round"], boundary["payload"], "{label}");
        assert_eq!(snapshot["payload"]["replay_from_sequence"].as_u64(), replay_from, "{label}");
        assert_eq!(snapshot["payload"]["snapshot_required"] == true, gap, "{label}");
        assert!(records.iter().all(|event| event["type"] != "prompt.accepted"), "{label}");
        if expect_boundary {
            assert_eq!(only_record(&records, "group.round.settled"), &replayed_boundary, "{label}");
            assert_eq!(records.last(), Some(&replayed_boundary), "{label}");
        } else {
            assert_eq!(records.len(), 1, "{label}: printed unrelated replay: {records:?}");
        }
    }

    for (args, message) in [
        (vec!["--resume", "--round", "unknown-round"], "Unknown group round unknown-round"),
        (vec!["--round", round, GROUP_PROMPT], "--round requires --resume"),
        (vec!["--resume", "--round", round, GROUP_PROMPT], "Resume and response do not take a message"),
    ] {
        let output = Process::start(discovered_chat(root.path()).args(["--session", &chat.id]).args(args))?
            .finish().await?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty(), "{}", output.stdout);
        let error: Value = serde_json::from_str(&output.stderr).with_context(|| output.stderr.clone())?;
        assert!(error["error"]["message"].as_str().context("command error")?.contains(message), "{error}");
    }
    let after = viewer.request("session.resume", json!({"session_id":chat.id})).await?;
    assert_eq!(after["pending"], current["pending"]);
    viewer.request("prompt.cancel", json!({
        "session_id":chat.id,"admission_id":queued["admission_id"],
    })).await?;
    viewer.close();
    stop_owner(&home, gateway).await?;
    Ok(())
}
