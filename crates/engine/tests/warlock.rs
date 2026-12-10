#![cfg(feature = "warlock")]

use std::{
    collections::BTreeSet,
    convert::Infallible,
    fs,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::State,
    response::{Sse, sse::Event as SseEvent},
    routing::post,
};
use futures_util::stream;
use hermes_engine::{
    CancellationToken, Config, Entry, Event, Session, Status, settings::ProfileSettings,
};
use serde_json::{Value, json};
use tempfile::tempdir;

type Requests = Arc<Mutex<Vec<Value>>>;

async fn model(
    State(requests): State<Requests>,
    Json(body): Json<Value>,
) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    requests.lock().unwrap().push(body.clone());
    let last = body["messages"].as_array().unwrap().last().unwrap();
    let (delta, finish) = match last["content"].as_str() {
        Some("index") if last["role"] == "user" => (
            json!({"tool_calls":[{
                "index":0,"id":"warlock-init","type":"function",
                "function":{"name":"warlock_lexicon_init","arguments":"{\"languages\":[\"python\"]}"}
            }]}),
            "tool_calls",
        ),
        Some("skills") if last["role"] == "user" => (
            json!({"tool_calls":[{
                "index":0,"id":"warlock-skills","type":"function",
                "function":{"name":"skills_list","arguments":"{}"}
            }]}),
            "tool_calls",
        ),
        _ => (json!({"content":"Done"}), "stop"),
    };
    let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    Sse::new(stream::iter([
        Ok(SseEvent::default().data(data.to_string())),
        Ok(SseEvent::default().data("[DONE]")),
    ]))
}

#[tokio::test]
async fn native_warlock_discovery_requires_checkout_approval_and_serves_skills() {
    let requests = Requests::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(model))
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let fixture = tempdir().unwrap();
    let repo = fixture.path().join("repo");
    let profiles = fixture.path().join("profile");
    let chat = fixture.path().join("chat");
    let bundle = fixture.path().join("bundle");
    for directory in [&repo, &profiles, &chat, &bundle.join("adapters")] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(repo.join("worker.py"), "def respond():\n    return 200\n").unwrap();
    let profile = |enabled| {
        ProfileSettings::update(&profiles, json!({
            "approval_mode":"off", "mcp_tools":false, "warlock":{"enabled":enabled,"bundle":bundle}
        }).as_object().unwrap()).unwrap();
    };
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: url,
        api_key: String::new(),
        model: "warlock-fixture".into(),
    };
    let (events, _receiver) = async_channel::unbounded();
    profile(false);
    let mut session = Session::open_for_profile(&chat, Some(&repo), &profiles).unwrap();
    session
        .turn(
            config.clone(),
            "disabled".into(),
            events,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let tools = |request: &Value| {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .filter(|name| name.starts_with("warlock_"))
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
    };
    assert!(tools(&requests.lock().unwrap()[0]).is_empty());
    profile(true);

    for approve in [false, true] {
        let (events, receiver) = async_channel::unbounded();
        let cfg = config.clone();
        let task = tokio::spawn(async move {
            session
                .turn(cfg, "index".into(), events, CancellationToken::new())
                .await
                .unwrap();
            session
        });
        let mut approvals = 0;
        while let Ok(event) = receiver.recv().await {
            if let Event::Approval { call, answer } = event {
                approvals += 1;
                assert_eq!(call.name, "warlock_lexicon_init");
                let review: Value = serde_json::from_str(&call.arguments).unwrap();
                assert_eq!(review["arguments"]["languages"], json!(["python"]));
                assert!(!repo.join(".lexicon").exists());
                answer.send(approve).await.unwrap();
            }
        }
        session = task.await.unwrap();
        assert_eq!(approvals, 1);
        let turn = session.history().turns.last().unwrap();
        assert_eq!(turn.status, Status::Complete);
        let result = turn
            .entries
            .iter()
            .find_map(|entry| match entry {
                Entry::Tool {
                    approved, result, ..
                } => {
                    assert_eq!(*approved, approve);
                    Some(serde_json::from_str::<Value>(result).unwrap())
                }
                _ => None,
            })
            .unwrap();
        if approve {
            assert_eq!(result["state"]["graph_matches_lexicon"], true, "{result}");
            assert!(repo.join(".lexicon/CURRENT").is_file());
            assert!(repo.join(".arcana/CURRENT").is_file());
        } else {
            assert_eq!(result["error"]["code"], "approval_required");
            assert!(!repo.join(".lexicon").exists());
        }
    }
    let (events, _receiver) = async_channel::unbounded();
    session
        .turn(config, "skills".into(), events, CancellationToken::new())
        .await
        .unwrap();
    let turn = session.history().turns.last().unwrap();
    let skills = turn
        .entries
        .iter()
        .find_map(|entry| match entry {
            Entry::Tool { result, .. } => serde_json::from_str::<Value>(result).ok(),
            _ => None,
        })
        .unwrap();
    let bundled = skills["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|skill| skill["source"] == "warlock")
        .collect::<Vec<_>>();
    assert_eq!(bundled.len(), 5);

    for request in &requests.lock().unwrap()[1..] {
        let names = tools(request);
        assert_eq!(names.len(), 58);
        assert_eq!(names.iter().collect::<BTreeSet<_>>().len(), 58);
    }
    server.abort();
}
