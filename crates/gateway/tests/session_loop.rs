mod support;

use axum::{
    Json, Router, body::Body, extract::State, http::header, response::Response, routing::post,
};
use hermes_engine::Config;
use hermes_gateway::{
    client::{ClientOptions, GatewayClient},
    owner::OwnerConnection,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    sync::Notify,
    time::{sleep, timeout},
};

#[derive(Default)]
struct Model {
    requests: Mutex<Vec<Value>>,
    holding: AtomicBool,
    release: Notify,
}
async fn answer(State(model): State<Arc<Model>>, Json(request): Json<Value>) -> Response {
    let text = request["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    model.requests.lock().unwrap().push(request);
    if text == "hold user turn" {
        model.holding.store(true, Ordering::SeqCst);
        model.release.notified().await;
    }
    let content = if text.starts_with("Evaluate this session loop stop condition.") {
        r#"{"verdict":"complete","reason":"The fixture condition was met"}"#
    } else if text.contains("marker fixture") {
        "Finished.\nLOOP_COMPLETE"
    } else {
        "Fixture reply"
    };
    let frame = json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":"stop"}]});
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(format!("data: {frame}\n\ndata: [DONE]\n\n")))
        .unwrap()
}
async fn fixture() -> (Arc<Model>, Config, tokio::task::JoinHandle<()>) {
    let model = Arc::new(Model::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let router = Router::new()
        .route("/v1/chat/completions", post(answer))
        .with_state(model.clone());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (
        model,
        Config {
            kind: Default::default(),
            cliproxyapi: None,
            base_url,
            model: "fixture".into(),
            api_key: String::new(),
        },
        task,
    )
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn launch(root: &Path, config: &Config) -> Process {
    Process(
        Command::new(env!("CARGO_BIN_EXE_hermes-gateway"))
            .args([
                "gateway",
                "run",
                "--ephemeral-token",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(root)
            .env("HERMES_RUST_BASE_URL", &config.base_url)
            .env("HERMES_RUST_MODEL", &config.model)
            .env_remove("HERMES_RUST_API_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    )
}
async fn connect(owner: &OwnerConnection) -> GatewayClient {
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    client
}
async fn command(client: &GatewayClient, sid: &str, text: &str) -> Value {
    let response = client
        .request("slash.exec", json!({"session_id":sid,"command":text}))
        .await
        .unwrap();
    assert_eq!(response["type"], "exec");
    assert!(response["output"].is_string());
    assert!(response["result"]["output"].is_string());
    response["result"]["loop"].clone()
}
async fn wait_status(client: &GatewayClient, sid: &str, status: &str, runs: u64) -> Value {
    timeout(Duration::from_secs(12), async {
        loop {
            let state = command(client, sid, "/loop status").await;
            if state["status"] == status && state["runs"] == runs {
                break state;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("loop did not reach expected status")
}
async fn start(root: &TempDir, config: &Config) -> (Process, OwnerConnection) {
    let process = launch(root.path(), config);
    let owner = support::wait_for_owner(root.path(), Duration::from_secs(10)).await;
    (process, owner)
}

#[tokio::test]
async fn interval_tick_waits_for_busy_turn_and_runs_exactly_once_in_session_history() {
    let (model, config, server) = fixture().await;
    let root = TempDir::new().unwrap();
    let (_gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    let sid = client
        .request("session.create", json!({"source":"tui"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let browser = GatewayClient::new(ClientOptions::default());
    browser
        .connect_native(&owner.origin, &owner.local_token().await.unwrap())
        .await
        .unwrap();
    browser
        .request("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();
    assert!(
        browser
            .request(
                "slash.exec",
                json!({"session_id":sid,"command":"/loop status"})
            )
            .await
            .is_err()
    );
    browser.close();
    client
        .request(
            "prompt.submit",
            json!({"session_id":sid,"text":"hold user turn"}),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        while !model.holding.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let state = command(&client, &sid, "/loop 1s loop occurrence --times 1").await;
    assert_eq!(state["status"], "running");
    assert!(state["id"].is_string());
    assert!(state["active"].is_null() || state["active"].is_object());
    sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        model.requests.lock().unwrap().len(),
        1,
        "a tick must not interrupt the held turn"
    );
    model.release.notify_one();
    wait_status(&client, &sid, "completed", 1).await;
    sleep(Duration::from_millis(1200)).await;
    let history = client
        .request("session.history", json!({"session_id":sid}))
        .await
        .unwrap();
    let messages = history["messages"].as_array().unwrap();
    let count = messages
        .iter()
        .filter(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("loop occurrence"))
        })
        .count();
    assert_eq!(
        count, 1,
        "the wake belongs to the same session exactly once: {messages:?}"
    );
    client.close();
    owner.stop().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn stopped_or_replaced_queued_tick_cannot_run() {
    for replacement in [false, true] {
        let (model, config, server) = fixture().await;
        let root = TempDir::new().unwrap();
        let (_gateway, owner) = start(&root, &config).await;
        let client = connect(&owner).await;
        let sid = client.request("session.create", json!({})).await.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        client
            .request(
                "prompt.submit",
                json!({"session_id":sid,"text":"hold user turn"}),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            while !model.holding.load(Ordering::SeqCst) {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let old = command(&client, &sid, "/loop 1s stale occurrence --times 1").await;
        sleep(Duration::from_millis(1200)).await;
        let changed = if replacement {
            command(&client, &sid, "/loop 1s replacement occurrence --times 1").await
        } else {
            command(&client, &sid, "/loop stop").await
        };
        if replacement {
            assert_ne!(old["id"], changed["id"]);
        } else {
            assert_eq!(changed["status"], "stopped");
        }
        model.release.notify_one();
        if replacement {
            wait_status(&client, &sid, "completed", 1).await;
        } else {
            sleep(Duration::from_millis(1500)).await;
        }
        let history = client
            .request("session.history", json!({"session_id":sid}))
            .await
            .unwrap();
        assert!(!history["messages"].to_string().contains("stale occurrence"));
        client.close();
        owner.stop().await.unwrap();
        server.abort();
    }
}

#[tokio::test]
async fn delayed_definition_survives_restart_and_marker_stops_repetition() {
    let (_model, config, server) = fixture().await;
    let root = TempDir::new().unwrap();
    let (_gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    let sid = client.request("session.create", json!({})).await.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let params = json!({"session_id":sid,"command":"/loop every 3s marker fixture --later --forever", "request_id":"loop-create-once"});
    let before =
        client.request("slash.exec", params.clone()).await.unwrap()["result"]["loop"].clone();
    assert_eq!(before["runs"], 0);
    assert!(before["next_due_ms"].is_number());
    client.close();
    owner.stop().await.unwrap();
    let (_gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    client
        .request("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();
    let replay = client.request("slash.exec", params).await.unwrap();
    assert_eq!(before["id"], replay["result"]["loop"]["id"]);
    let after = command(&client, &sid, "/loop").await;
    assert_eq!(before["id"], after["id"]);
    let completed = wait_status(&client, &sid, "completed", 1).await;
    assert_eq!(completed["id"], before["id"]);
    sleep(Duration::from_millis(1200)).await;
    assert_eq!(command(&client, &sid, "/loop status").await["runs"], 1);
    client.close();
    owner.stop().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn an_until_verdict_completes_without_adding_a_judge_turn() {
    let (model, config, server) = fixture().await;
    let root = TempDir::new().unwrap();
    let (_gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    let created = client.request("session.create", json!({})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap();

    command(
        &client,
        sid,
        "/loop 1s inspect the fixture --until the fixture is ready",
    )
    .await;
    let done = wait_status(&client, sid, "completed", 1).await;
    assert_eq!(done["reason"], "The fixture condition was met");
    assert!(done["next_due_ms"].is_null());
    let history = client
        .request("session.history", json!({"session_id":sid}))
        .await
        .unwrap();
    assert!(
        history["messages"]
            .to_string()
            .contains("inspect the fixture")
    );
    assert!(
        !history["messages"]
            .to_string()
            .contains("Evaluate this session loop stop condition")
    );
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    client.close();
    owner.stop().await.unwrap();
    server.abort();
}
