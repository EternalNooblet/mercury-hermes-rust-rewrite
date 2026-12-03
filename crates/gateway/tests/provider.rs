mod support;

use axum::response::IntoResponse;
use hermes_engine::Config;
use hermes_gateway::{Gateway, GatewayConfig};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::{
    net::UdpSocket,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;

const DEPLOYMENT: &str = "remote-provider-integration-token-0123456789";
const KEY: &str = "sk-remote-provider-integration-secret";

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn provider_config() -> Config {
    Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "first-model".into(),
        api_key: "local-key".into(),
    }
}

fn provider(model: &str) -> Config {
    Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: model.into(),
        api_key: "local-key".into(),
    }
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn launch(root: &Path) -> Process {
    Process(
        Command::new(env!("CARGO_BIN_EXE_hermes-gateway"))
            .args([
                "gateway",
                "run",
                "--ephemeral-token",
                "--port",
                "0",
                "--host",
                "0.0.0.0",
                "--allow-remote",
                "--data-dir",
            ])
            .arg(root)
            .env("HERMES_RUST_BASE_URL", "http://127.0.0.1:1/v1")
            .env("HERMES_RUST_MODEL", "environment-model")
            .env("HERMES_RUST_API_KEY", "environment-key")
            .env("HERMES_DASHBOARD_SESSION_TOKEN", DEPLOYMENT)
            .env_remove("HERMES_DASHBOARD_PUBLIC_URL")
            .env_remove("HERMES_DASHBOARD_BASIC_AUTH_USERNAME")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

fn non_loopback() -> Option<std::net::IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("198.51.100.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback()).then_some(ip)
}

#[tokio::test]
async fn local_owner_reads_and_replaces_the_provider_without_echoing_the_key() {
    let dir = TempDir::new().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), provider("first-model")))
        .await
        .unwrap();
    let client = http();
    let base = gateway.http_url();
    let token = gateway.token();

    assert_eq!(
        client
            .get(format!("{base}/api/provider"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let current: Value = client
        .get(format!("{base}/api/provider"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(current["model"], "first-model");
    assert_eq!(current["has_key"], true);
    assert_eq!(current["source"], "environment");
    assert!(!current.to_string().contains("local-key"));

    let saved: Value = client
        .post(format!("{base}/api/provider"))
        .bearer_auth(token)
        .json(&json!({
            "base_url": "https://api.openai.com/v1",
            "model": "second-model",
            "api_key": KEY,
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["base_url"], "https://api.openai.com/v1");
    assert_eq!(saved["model"], "second-model");
    assert_eq!(saved["source"], "profile");
    assert!(!saved.to_string().contains(KEY));

    let error = client
        .post(format!("{base}/api/provider"))
        .bearer_auth(token)
        .json(&json!({
            "base_url": "https://openrouter.ai/api/v1",
            "model": "third-model",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert!(!error.text().await.unwrap().contains(KEY));

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn deployment_token_manages_the_provider_over_a_real_remote_peer_and_survives_restart() {
    let Some(ip) = non_loopback() else {
        eprintln!("skipping remote provider test: no non-loopback local address");
        return;
    };
    let home = TempDir::new().unwrap();
    let _process = launch(home.path());
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    let port = owner
        .origin
        .rsplit_once(':')
        .unwrap()
        .1
        .parse::<u16>()
        .unwrap();
    let remote = format!("http://{ip}:{port}");
    let client = http();

    let anonymous = client
        .get(format!("{remote}/api/provider"))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let local_token = owner.local_token().await.unwrap();
    assert_eq!(
        client
            .post(format!("{remote}/api/provider"))
            .bearer_auth(&local_token)
            .json(&json!({
                "base_url": "https://api.openai.com/v1",
                "model": "local-token-model",
                "api_key": KEY,
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let saved: Value = client
        .post(format!("{remote}/api/provider"))
        .bearer_auth(DEPLOYMENT)
        .json(&json!({
            "base_url": "https://api.openai.com/v1",
            "model": "remote-model",
            "api_key": KEY,
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["base_url"], "https://api.openai.com/v1");
    assert_eq!(saved["model"], "remote-model");
    assert_eq!(saved["has_key"], true);
    assert!(!saved.to_string().contains(KEY));

    owner.stop().await.unwrap();
    drop(_process);

    let _process = launch(home.path());
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    let port = owner
        .origin
        .rsplit_once(':')
        .unwrap()
        .1
        .parse::<u16>()
        .unwrap();
    let remote = format!("http://{ip}:{port}");
    let persisted: Value = client
        .get(format!("{remote}/api/provider"))
        .bearer_auth(DEPLOYMENT)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(persisted["base_url"], "https://api.openai.com/v1");
    assert_eq!(persisted["model"], "remote-model");
    assert_eq!(persisted["has_key"], true);
    assert_eq!(persisted["source"], "profile");
    assert!(!persisted.to_string().contains(KEY));

    owner.stop().await.unwrap();
}

/// A minimal OpenAI-compatible streaming endpoint that records the credential
/// and model used by the next turn.
struct FakeProvider {
    address: std::net::SocketAddr,
    authorization: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    model: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeProvider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone)]
struct Capture {
    authorization: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    model: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

async fn completion(
    axum::extract::State(capture): axum::extract::State<Capture>,
    headers: axum::http::HeaderMap,
    axum::Json(request): axum::Json<Value>,
) -> axum::response::Response {
    *capture.authorization.lock().unwrap() = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    *capture.model.lock().unwrap() = request["model"].as_str().map(str::to_owned);
    let body = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
        .into_response()
}

impl FakeProvider {
    async fn start() -> Self {
        use axum::routing::post;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let capture = Capture {
            authorization: Default::default(),
            model: Default::default(),
        };
        let state = capture.clone();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new()
                    .route("/v1/chat/completions", post(completion))
                    .with_state(state),
            )
            .await
            .unwrap();
        });
        Self {
            address,
            authorization: capture.authorization,
            model: capture.model,
            task,
        }
    }
}

#[tokio::test]
async fn the_next_turn_uses_the_provider_saved_over_the_gateway_api() {
    use hermes_gateway::client::{ClientMessage, ClientOptions, GatewayClient};

    let provider = FakeProvider::start().await;
    let dir = TempDir::new().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), provider_config()))
        .await
        .unwrap();
    let client = http();
    let base = gateway.http_url();
    let token = gateway.token().to_owned();
    client
        .post(format!("{base}/api/provider"))
        .bearer_auth(&token)
        .json(&json!({
            "base_url": format!("http://{}/v1", provider.address),
            "model": "saved-model",
            "api_key": "saved-key",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let gateway_client = GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        ..ClientOptions::default()
    });
    let mut events = gateway_client.subscribe();
    gateway_client.connect_remote(&base, &token).await.unwrap();
    let sid = gateway_client
        .request("session.create", json!({"source":"gui"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway_client
        .request(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"provider-turn","text":"hello"}),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let Ok(ClientMessage::Event(event)) = events.recv().await else {
                continue;
            };
            if event["type"] == "message.complete" {
                break;
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(
        provider.authorization.lock().unwrap().as_deref(),
        Some("Bearer saved-key")
    );
    assert_eq!(
        provider.model.lock().unwrap().as_deref(),
        Some("saved-model")
    );

    gateway_client.close();
    gateway.shutdown().await.unwrap();
}
