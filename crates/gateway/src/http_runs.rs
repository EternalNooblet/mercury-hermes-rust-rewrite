//! Full-profile HTTP access to the owner's run authority.
use super::*;
use axum::extract::{DefaultBodyLimit, Path, rejection::{JsonRejection, QueryRejection}};

const MAX_BODY: usize = 1024 * 1024;

pub(super) fn routes() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/sessions/{session_id}/runs", post(submit))
        .route("/api/sessions/{session_id}/runs/{admission_id}", get(snapshot))
        .route("/api/sessions/{session_id}/runs/{admission_id}/approvals/{prompt_id}", post(approval))
        .route("/api/sessions/{session_id}/runs/{admission_id}/clarifications/{prompt_id}", post(clarification))
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileQuery { profile: Option<String> }

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotQuery {
    profile: Option<String>,
    last_sequence: Option<u64>,
    replay_epoch: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Submit {
    text: String,
    submission_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    queued: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attachments: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_generation: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval { choice: String, execution_generation: u64 }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clarification { answer: String, execution_generation: u64 }

fn reply(status: StatusCode, value: Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}
fn failure(status: StatusCode, code: i64, reason: &str, message: &str) -> Response {
    reply(status, json!({"error":{"code":code,"message":message,"data":{"reason":reason}}}))
}
fn invalid(message: &str) -> Response { failure(StatusCode::BAD_REQUEST, -32602, "invalid_params", message) }
fn authorize(access: Result<auth::Access, Response>, shared: &Shared, profile: Option<&str>) -> Result<auth::Access, Response> {
    let access = access.map_err(|response| {
        let status = response.status();
        failure(status, 4403, if status == StatusCode::UNAUTHORIZED { "unauthenticated" } else { "permission_denied" }, "Access denied")
    })?;
    if !rest::profile_matches(shared, profile, false) {
        return Err(failure(StatusCode::FORBIDDEN, 4403, "unsupported_profile", "This gateway serves a different profile"));
    }
    if access.revoked.as_ref().is_some_and(|token| token.is_cancelled()) {
        return Err(failure(StatusCode::UNAUTHORIZED, 4403, "unauthenticated", "Access revoked"));
    }
    Ok(access)
}
fn revoked(access: &auth::Access) -> bool {
    access.revoked.as_ref().is_some_and(|token| token.is_cancelled())
}
fn result(result: RpcResult, success: StatusCode, access: &auth::Access) -> Response {
    if revoked(access) { return failure(StatusCode::UNAUTHORIZED, 4403, "unauthenticated", "Access revoked"); }
    match result {
        Ok(value) => reply(success, value),
        Err(error) => {
            let reason = error.data["reason"].as_str().unwrap_or("");
            let status = match reason {
                "owner_draining" | "shutting_down" => StatusCode::SERVICE_UNAVAILABLE,
                "permission_denied" | "unsupported_profile" | "forbidden" => StatusCode::FORBIDDEN,
                "not_found" => StatusCode::NOT_FOUND,
                "invalid_params" | "unsupported_control" => StatusCode::BAD_REQUEST,
                _ if error.code == 4004 || error.code == 4044 => StatusCode::NOT_FOUND,
                _ if error.code == 4403 => StatusCode::FORBIDDEN,
                _ if error.code == -32602 => StatusCode::BAD_REQUEST,
                _ if error.code == -32603 => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::CONFLICT,
            };
            reply(status, json!({"error":error.value()}))
        }
    }
}
fn query<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, Response> {
    query.map(|Query(value)| value).map_err(|_| invalid("Invalid query parameters"))
}
fn body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    body.map(|Json(value)| value).map_err(|_| invalid("Invalid JSON body"))
}

async fn submit(
    access: Result<auth::Access, Response>, State(shared): State<Arc<Shared>>,
    Path(session_id): Path<String>, q: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<Submit>, JsonRejection>,
) -> Response {
    let q = match query(q) { Ok(q) => q, Err(e) => return e };
    let access = match authorize(access, &shared, q.profile.as_deref()) { Ok(a) => a, Err(e) => return e };
    let input = match body(input) { Ok(input) => input, Err(e) => return e };
    if input.submission_id.is_empty() || input.submission_id.len() > 256 { return invalid("submission_id must contain 1-256 bytes"); }
    let mut params = match serde_json::to_value(input) { Ok(value) => value, Err(_) => return invalid("Invalid JSON body") };
    params["session_id"] = json!(session_id);
    let response = shared.submit_http(&params).await;
    let status = match &response {
        Ok(receipt) if matches!(receipt["status"].as_str(), Some("terminal" | "unknown" | "parked")) => StatusCode::OK,
        _ => StatusCode::ACCEPTED,
    };
    result(response, status, &access)
}

async fn snapshot(
    access: Result<auth::Access, Response>, State(shared): State<Arc<Shared>>,
    Path((session_id, admission_id)): Path<(String, String)>, q: Result<Query<SnapshotQuery>, QueryRejection>,
) -> Response {
    let q = match query(q) { Ok(q) => q, Err(e) => return e };
    let access = match authorize(access, &shared, q.profile.as_deref()) { Ok(a) => a, Err(e) => return e };
    let response = shared.http_run_snapshot(&session_id, &admission_id, q.last_sequence.unwrap_or(0), q.replay_epoch.as_deref()).await;
    result(response, StatusCode::OK, &access)
}

async fn approval(
    access: Result<auth::Access, Response>, State(shared): State<Arc<Shared>>,
    Path((session_id, admission_id, prompt_id)): Path<(String, String, String)>, q: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<Approval>, JsonRejection>,
) -> Response {
    let q = match query(q) { Ok(q) => q, Err(e) => return e };
    let access = match authorize(access, &shared, q.profile.as_deref()) { Ok(a) => a, Err(e) => return e };
    let input = match body(input) { Ok(input) => input, Err(e) => return e };
    let response = match input.choice.as_str() {
        "once" => messaging::Response::Approve,
        "deny" => messaging::Response::Deny,
        _ => return invalid("choice must be once or deny"),
    };
    let response = shared.control_http_run(&session_id, &admission_id, &prompt_id, input.execution_generation, &response).await;
    result(response, StatusCode::OK, &access)
}

async fn clarification(
    access: Result<auth::Access, Response>, State(shared): State<Arc<Shared>>,
    Path((session_id, admission_id, prompt_id)): Path<(String, String, String)>, q: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<Clarification>, JsonRejection>,
) -> Response {
    let q = match query(q) { Ok(q) => q, Err(e) => return e };
    let access = match authorize(access, &shared, q.profile.as_deref()) { Ok(a) => a, Err(e) => return e };
    let input = match body(input) { Ok(input) => input, Err(e) => return e };
    let response = messaging::Response::Clarify(input.answer);
    let response = shared.control_http_run(&session_id, &admission_id, &prompt_id, input.execution_generation, &response).await;
    result(response, StatusCode::OK, &access)
}
