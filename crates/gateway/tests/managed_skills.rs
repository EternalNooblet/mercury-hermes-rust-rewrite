//! Headless native managed-skill lifecycle fixtures.
//!
//! The model provider is deliberately a loopback SSE server.  It asks for the
//! native `skill_manage` tool, then asks for ordinary `skills_list` and
//! `skill_view` reads.  Review mutations use the private owner connection; the
//! ordinary native ticket must not be able to forward them.

use axum::{
    Json, Router,
    body::Body,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::{SinkExt, StreamExt};
use hermes_engine::{Config, settings::ProfileSettings};
use hermes_gateway::{Gateway, GatewayConfig, RunningGateway};
use hermes_gateway::{
    client::{ClientOptions, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Client {
    socket: Socket,
    events: Vec<Value>,
    id: u64,
}

impl Client {
    async fn native(gateway: &RunningGateway) -> Self {
        let http = reqwest::Client::new();
        let ticket: Value = http
            .post(format!("{}/api/auth/ws-ticket", gateway.http_url()))
            .bearer_auth(gateway.token())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut request = format!("{}?native_dial=1", gateway.websocket_url())
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            "sec-websocket-protocol",
            HeaderValue::from_str(&format!(
                "hermes-gateway-v1, hermes-gateway-ticket.{}",
                ticket["ticket"].as_str().unwrap(),
            ))
            .unwrap(),
        );
        let (socket, response) = connect_async(request).await.unwrap();
        assert_eq!(
            response.headers()["sec-websocket-protocol"],
            "hermes-gateway-v1"
        );
        let mut client = Self {
            socket,
            events: vec![],
            id: 0,
        };
        let ready = client.frame("gateway.ready").await;
        assert_eq!(ready["params"]["type"], "gateway.ready");
        assert_eq!(ready["params"]["payload"]["session_authority"], true);
        client
    }

    async fn frame(&mut self, waiting_for: &str) -> Value {
        loop {
            let frame = timeout(Duration::from_secs(30), self.socket.next())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {waiting_for}"))
                .expect("gateway closed")
                .unwrap();
            if let Message::Text(text) = frame {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.socket
            .send(Message::Text(
                json!({
                    "jsonrpc":"2.0", "id":id, "method":method, "params":params,
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        loop {
            let frame = self.frame(method).await;
            if frame["id"] == id {
                return frame;
            }
            self.events.push(frame["params"].clone());
        }
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        let frame = self.call(method, params).await;
        assert!(frame["error"].is_null(), "{method}: {frame}");
        frame["result"].clone()
    }

    async fn event(&mut self, name: &str) -> Value {
        if let Some(index) = self.events.iter().position(|e| e["type"] == name) {
            return self.events.remove(index);
        }
        loop {
            let frame = self.frame(name).await;
            assert_eq!(frame["method"], "event", "unexpected frame: {frame}");
            let event = frame["params"].clone();
            if event["type"] == name {
                return event;
            }
            self.events.push(event);
        }
    }
}

#[derive(Default)]
struct ProbeState {
    list_results: Vec<Value>,
    view_results: Vec<Value>,
    advertised_manage: bool,
}

struct SkillProvider {
    address: SocketAddr,
    state: Arc<Mutex<ProbeState>>,
    task: JoinHandle<()>,
}

impl Drop for SkillProvider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SkillProvider {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(ProbeState::default()));
        let task_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/v1/chat/completions",
                    post(move |Json(request): Json<Value>| {
                        respond(request, Arc::clone(&task_state))
                    }),
                ),
            )
            .await
            .unwrap();
        });
        Self {
            address,
            state,
            task,
        }
    }

    fn config(&self) -> Config {
        Config {
            base_url: format!("http://{}/v1", self.address),
            model: "managed-skills-fixture".into(),
            api_key: String::new(),
        }
    }

    fn clear_reads(&self) {
        let mut state = self.state.lock().unwrap();
        state.list_results.clear();
        state.view_results.clear();
    }
}

const SKILL: &str = "---\nname: aurora\ndescription: A bounded Aurora review procedure.\n---\n# Aurora\n\nUse the Aurora checklist.\n";
const UPDATED_SKILL: &str = "---\nname: aurora\ndescription: A bounded Aurora review procedure.\n---\n# Aurora\n\nUse the updated Aurora checklist.\n";
const GUIDE: &str = "The Aurora support guide.\n";

fn sse(delta: Value, finish: &str) -> Response {
    let event = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from(format!("data: {event}\n\ndata: [DONE]\n\n")),
    )
        .into_response()
}

fn tool(id: &str, name: &str, args: Value) -> Value {
    json!({"index":0,"id":id,"function":{"name":name,"arguments":args.to_string()}})
}

async fn respond(request: Value, state: Arc<Mutex<ProbeState>>) -> Response {
    let messages = request["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    let user = last["content"].as_str().unwrap_or_default();
    let has_tool = |name: &str| {
        request["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|spec| spec["function"]["name"] == name))
    };

    if last["role"] == "user" && user.contains("stage create") {
        assert!(
            has_tool("skill_manage"),
            "attended native turn did not advertise skill_manage"
        );
        state.lock().unwrap().advertised_manage = true;
        return sse(
            json!({"tool_calls":[tool("skill-create", "skill_manage", json!({
                "action":"propose", "operations":[{"name":"aurora","action":"create","files":[
                    {"action":"put","path":"SKILL.md","content":SKILL},
                    {"action":"put","path":"references/guide.txt","content":GUIDE},
                ]}],
            }))]}),
            "tool_calls",
        );
    }
    if last["role"] == "user" && user.contains("stage edit") {
        assert!(
            has_tool("skill_manage"),
            "edit turn did not advertise skill_manage"
        );
        return sse(
            json!({"tool_calls":[tool("skill-edit", "skill_manage", json!({
                "action":"propose", "operations":[{"name":"aurora","action":"edit","expected_revision":1,"files":[
                    {"action":"put","path":"SKILL.md","content":UPDATED_SKILL},
                ]}],
            }))]}),
            "tool_calls",
        );
    }
    if last["role"] == "user" && user.contains("discover managed skill") {
        assert!(has_tool("skills_list"));
        return sse(
            json!({"tool_calls":[tool("skill-list", "skills_list", json!({}))]}),
            "tool_calls",
        );
    }
    if last["tool_call_id"] == "skill-create" || last["tool_call_id"] == "skill-edit" {
        return sse(
            json!({"content":"The managed-skill review is staged."}),
            "stop",
        );
    }
    if last["tool_call_id"] == "skill-list" {
        let listing: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        state.lock().unwrap().list_results.push(listing.clone());
        if listing.to_string().contains("managed:aurora") {
            assert!(has_tool("skill_view"));
            return sse(
                json!({"tool_calls":[tool("skill-main", "skill_view", json!({"name":"managed:aurora"}))]}),
                "tool_calls",
            );
        }
        return sse(
            json!({"content":"No approved managed skill is visible."}),
            "stop",
        );
    }
    if last["tool_call_id"] == "skill-main" {
        let view: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert!(
            view.to_string().contains("Aurora"),
            "approved SKILL.md was not readable: {view}"
        );
        state.lock().unwrap().view_results.push(view);
        return sse(
            json!({"tool_calls":[tool("skill-support", "skill_view", json!({
                "name":"managed:aurora", "file_path":"references/guide.txt"
            }))]}),
            "tool_calls",
        );
    }
    if last["tool_call_id"] == "skill-support" {
        let view: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert!(
            view.to_string().contains(GUIDE.trim()),
            "support file was not readable: {view}"
        );
        state.lock().unwrap().view_results.push(view);
        return sse(
            json!({"content":"Managed skill discovery complete."}),
            "stop",
        );
    }
    sse(json!({"content":"Fixture complete."}), "stop")
}

async fn start_gateway(home: &Path, provider: &SkillProvider) -> RunningGateway {
    let mut changes = serde_json::Map::new();
    changes.insert("approval_mode".into(), json!("manual"));
    changes.insert("skill_tools".into(), json!(true));
    ProfileSettings::update(home, &changes).unwrap();
    Gateway::start(GatewayConfig::new(home, provider.config()))
        .await
        .unwrap()
}

async fn private_request(home: &Path, method: &str, params: Value) -> anyhow::Result<Value> {
    let control = owner::discover(home).await?.expect("owner control socket");
    let client = GatewayClient::new(ClientOptions::default());
    control.connect(&client).await?;
    let result = client.request(method, params).await;
    client.close();
    Ok(result?)
}

async fn approve_tool(client: &mut Client, session_id: &str, name: &str) {
    let request = client.event("approval.request").await;
    assert_eq!(request["payload"]["tool_name"], name);
    client
        .ok(
            "approval.respond",
            json!({
                "session_id":session_id,
                "prompt_id":request["payload"]["prompt_id"],
                "execution_generation":request["execution_generation"],
                "choice":"once",
            }),
        )
        .await;
}

async fn run_turn(client: &mut Client, session_id: &str, submission_id: &str, text: &str) {
    client
        .ok(
            "prompt.submit",
            json!({
                "session_id":session_id, "submission_id":submission_id, "text":text,
            }),
        )
        .await;
    let complete = client.event("message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
}

async fn run_tool_turn(
    client: &mut Client,
    session_id: &str,
    submission_id: &str,
    text: &str,
    tool_name: &str,
) {
    client
        .ok(
            "prompt.submit",
            json!({
                "session_id":session_id, "submission_id":submission_id, "text":text,
            }),
        )
        .await;
    approve_tool(client, session_id, tool_name).await;
    let complete = client.event("message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
}

#[tokio::test]
async fn managed_skill_review_is_private_exact_and_persistent() {
    let provider = SkillProvider::start().await;
    let home = TempDir::new().unwrap();
    let gateway = start_gateway(home.path(), &provider).await;
    let mut public = Client::native(&gateway).await;
    let session = public
        .ok("session.create", json!({"title":"Managed skill fixture"}))
        .await;
    let sid = session["session_id"].as_str().unwrap().to_owned();

    // A canonical public/native ticket is still not the private owner grant.
    let forwarded = public.call("skill.review.list", json!({})).await;
    assert_eq!(
        forwarded["error"]["data"]["reason"], "permission_denied",
        "{forwarded}"
    );

    run_tool_turn(
        &mut public,
        &sid,
        "managed-create",
        "stage create",
        "skill_manage",
    )
    .await;
    assert!(provider.state.lock().unwrap().advertised_manage);

    // A staged proposal never enters ordinary discovery, even before the
    // private operator settles its review.
    let mut next = Client::native(&gateway).await;
    let next_session = next
        .ok("session.create", json!({"title":"Before approval"}))
        .await;
    let next_sid = next_session["session_id"].as_str().unwrap().to_owned();
    run_turn(
        &mut next,
        &next_sid,
        "hidden-before-approval",
        "discover managed skill",
    )
    .await;
    assert!(
        provider
            .state
            .lock()
            .unwrap()
            .list_results
            .iter()
            .any(|row| !row.to_string().contains("managed:aurora"))
    );

    let reviews = private_request(home.path(), "skill.review.list", json!({}))
        .await
        .unwrap();
    let review = reviews["reviews"]
        .as_array()
        .unwrap()
        .first()
        .unwrap()
        .clone();
    let proposal_id = review["id"].as_str().unwrap().to_owned();
    let review_revision = review["revision"].clone();
    let detail = private_request(
        home.path(),
        "skill.review.get",
        json!({"proposal_id":proposal_id}),
    )
    .await
    .unwrap();
    assert_eq!(detail["id"], proposal_id);
    assert!(
        detail["changes"]
            .to_string()
            .contains("references/guide.txt")
    );
    assert!(detail["changes"].to_string().contains("Aurora"));
    let approved = private_request(
        home.path(),
        "skill.review.approve",
        json!({
            "proposal_id":proposal_id, "expected_revision":review_revision,
        }),
    )
    .await
    .unwrap();
    assert_eq!(approved["id"], proposal_id);
    assert_eq!(approved["status"], "approved");
    drop((public, next));
    gateway.shutdown().await.unwrap();

    // Reopen the same profile and use a fresh session: approved main and
    // supporting files are now visible through the ordinary tools.
    provider.clear_reads();
    let gateway = start_gateway(home.path(), &provider).await;
    let mut reopened = Client::native(&gateway).await;
    let fresh = reopened
        .ok("session.create", json!({"title":"After restart"}))
        .await;
    let fresh_sid = fresh["session_id"].as_str().unwrap().to_owned();
    run_turn(
        &mut reopened,
        &fresh_sid,
        "visible-after-restart",
        "discover managed skill",
    )
    .await;
    let state = provider.state.lock().unwrap();
    assert!(
        state
            .list_results
            .iter()
            .any(|row| row.to_string().contains("managed:aurora"))
    );
    assert!(
        state
            .view_results
            .iter()
            .any(|row| row.to_string().contains("Use the Aurora checklist"))
    );
    assert!(
        state
            .view_results
            .iter()
            .any(|row| row.to_string().contains(GUIDE.trim()))
    );
    drop(reopened);

    // Stage an edit, reject that exact immutable review, and verify the
    // previously approved revision remains the one discovery exposes.
    let mut editor = Client::native(&gateway).await;
    let edited = editor
        .ok("session.create", json!({"title":"Rejected edit"}))
        .await;
    let edited_sid = edited["session_id"].as_str().unwrap().to_owned();
    run_tool_turn(
        &mut editor,
        &edited_sid,
        "managed-edit",
        "stage edit",
        "skill_manage",
    )
    .await;
    let pending = private_request(home.path(), "skill.review.list", json!({}))
        .await
        .unwrap();
    let pending = pending["reviews"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["status"] == "pending")
        .unwrap()
        .clone();
    let edit_id = pending["id"].as_str().unwrap().to_owned();
    let edit_revision = pending["revision"].clone();
    let rejected = private_request(
        home.path(),
        "skill.review.reject",
        json!({
            "proposal_id":edit_id, "expected_revision":edit_revision,
        }),
    )
    .await
    .unwrap();
    assert_eq!(rejected["id"], edit_id);
    assert_eq!(rejected["status"], "rejected");
    drop(editor);
    provider.clear_reads();
    let mut after_reject = Client::native(&gateway).await;
    let session = after_reject
        .ok("session.create", json!({"title":"After reject"}))
        .await;
    let sid = session["session_id"].as_str().unwrap().to_owned();
    run_turn(
        &mut after_reject,
        &sid,
        "visible-after-reject",
        "discover managed skill",
    )
    .await;
    let state = provider.state.lock().unwrap();
    assert!(
        state
            .view_results
            .iter()
            .any(|row| row.to_string().contains("Use the Aurora checklist"))
    );
    assert!(
        !state
            .view_results
            .iter()
            .any(|row| row.to_string().contains("updated Aurora checklist"))
    );
    drop(after_reject);
    gateway.shutdown().await.unwrap();
}
