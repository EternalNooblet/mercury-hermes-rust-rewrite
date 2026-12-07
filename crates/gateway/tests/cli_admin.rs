mod support;

use hermes_engine::settings::{MemoryProvider, ProfileSettings};
use hermes_gateway::owner::OwnerConnection;
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Child, Command as OwnerCommand, Output, Stdio},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

const BINARY: &str = env!("CARGO_BIN_EXE_hermes-gateway");
const DEADLINE: Duration = Duration::from_secs(10);

struct OwnerProcess(Child);

impl Drop for OwnerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn start_owner(home: &Path, token_file: Option<&Path>) -> (OwnerProcess, OwnerConnection) {
    let mut command = OwnerCommand::new(BINARY);
    command
        .args(["gateway", "run", "--port", "0", "--data-dir"])
        .arg(home)
        .env("HERMES_RUST_DATA_DIR", home)
        .env("HERMES_RUST_BASE_URL", "http://127.0.0.1:1/v1")
        .env("HERMES_RUST_MODEL", "admin-fixture")
        .env_remove("HERMES_RUST_API_KEY")
        .env_remove("HERMES_RUST_PROVIDER_KIND")
        .env_remove("HERMES_RUST_GATEWAY_TOKEN")
        .env_remove("HERMES_DASHBOARD_PUBLIC_URL")
        .env_remove("HERMES_DASHBOARD_BASIC_AUTH_USERNAME")
        .env_remove("HERMES_DASHBOARD_BASIC_AUTH_PASSWORD")
        .env_remove("HERMES_DASHBOARD_BASIC_AUTH_PASSWORD_HASH")
        .env_remove("HERMES_DASHBOARD_SESSION_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if let Some(token_file) = token_file {
        command.arg("--token-file").arg(token_file);
    } else {
        command.arg("--ephemeral-token");
    }
    let process = OwnerProcess(command.spawn().unwrap());
    let owner = support::wait_for_owner(home, DEADLINE).await;
    (process, owner)
}

fn admin() -> Command {
    let mut command = Command::new(BINARY);
    command
        .arg("admin")
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

fn local(home: &Path, profile: Option<&str>) -> Command {
    let mut command = admin();
    command.arg("--data-dir").arg(home);
    if let Some(profile) = profile {
        command.args(["--profile", profile]);
    }
    command
}

async fn invoke(mut command: Command, args: &[&str]) -> Output {
    timeout(DEADLINE, command.args(args).output())
        .await
        .unwrap_or_else(|_| panic!("admin {args:?} did not exit"))
        .unwrap()
}

fn parse_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|error| {
        panic!("Expected one JSON value, got {error}: {}", String::from_utf8_lossy(bytes))
    })
}

async fn success(command: Command, args: &[&str]) -> Value {
    let output = invoke(command, args).await;
    assert!(
        output.status.success(),
        "admin {args:?} exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    parse_json(&output.stdout)
}

fn assert_memory_provider(config: &Value, provider: &str) {
    let expected = json!(["memory_provider", provider]);
    let sections = config["result"]["sections"].as_array().unwrap();
    assert!(
        sections.iter().any(|section| section["rows"]
            .as_array()
            .is_some_and(|rows| rows.contains(&expected))),
        "expected {expected} in {config}",
    );
}

#[tokio::test]
async fn admin_settings_change_only_the_selected_profile() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_default, _) = start_owner(root, None).await;
    let created = success(
        local(root, None),
        &["profiles", "create", "--params", r#"{"name":"work"}"#],
    )
    .await;
    assert_eq!(created["name"], "work");

    let profiles = success(local(root, None), &["profiles", "list"]).await;
    let names: Vec<_> = profiles["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|profile| profile["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["default", "work"]);
    let work_home = root.join("profiles").join("work");
    let (_work, _) = start_owner(&work_home, None).await;
    let work = || local(root, Some("work"));
    assert_memory_provider(&success(work(), &["settings", "show"]).await, "auto");

    success(
        work(),
        &["settings", "memory", "set", "--params", r#"{"provider":"off"}"#],
    )
    .await;
    assert_memory_provider(&success(work(), &["settings", "show"]).await, "off");
    assert_eq!(
        ProfileSettings::load(&work_home).unwrap().memory_provider,
        MemoryProvider::Off,
    );
    assert_memory_provider(
        &success(local(root, None), &["settings", "show"]).await,
        "auto",
    );
    assert_eq!(ProfileSettings::load(root).unwrap().memory_provider, MemoryProvider::Auto);
}

#[tokio::test]
async fn admin_lists_real_sessions_and_manages_routines() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let token_file = root.join("admin-token.txt");
    let (_process, owner) = start_owner(root, Some(&token_file)).await;
    let local = || local(root, None);

    let created = success(local(), &["command", "/new CLI review notes"]).await;
    let session_id = created["result"]["session_id"].as_str().unwrap();
    let mut configured = admin();
    configured
        .arg("--url")
        .arg(owner.api_base_url())
        .arg("--token-file")
        .arg(&token_file);
    let listed = success(configured, &["sessions", "list"]).await;
    assert!(listed["sessions"].as_array().unwrap().iter().any(|session| {
        session["id"] == session_id && session["title"] == "CLI review notes"
    }), "created session missing from catalog: {listed}");

    let params = json!({"session_id": session_id}).to_string();
    let detail = success(local(), &["sessions", "get", "--params", &params]).await;
    assert_eq!(detail["stored_session_id"], session_id);
    assert_eq!(detail["title"], "CLI review notes");

    let missing = invoke(
        local(),
        &[
            "sessions",
            "get",
            "--params",
            r#"{"session_id":"01234567-89ab-cdef-0123-456789abcdef"}"#,
        ],
    )
    .await;
    assert!(!missing.status.success(), "missing session unexpectedly succeeded");
    let refusal = parse_json(&missing.stderr);
    let error = &refusal["error"];
    assert_eq!(error["stage"], "rpc");
    assert_eq!(error["code"], 4004);
    assert_eq!(error["data"]["reason"], "not_found");
    assert!(error["message"].as_str().unwrap().starts_with("Cannot open session:"));

    let added = success(
        local(),
        &[
            "routines",
            "create",
            "--params",
            r#"{"name":"review-reminder","schedule":"in 30m","prompt":"Summarize review notes"}"#,
        ],
    )
    .await;
    let job_id = added["job_id"].as_str().unwrap();
    let listed = success(local(), &["routines", "list"]).await;
    assert!(listed["jobs"].as_array().unwrap().iter().any(|job| {
        job["job_id"] == job_id
            && job["name"] == "review-reminder"
            && job["prompt_preview"] == "Summarize review notes"
    }), "created routine missing from schedule: {listed}");
    let params = json!({"name": job_id}).to_string();
    success(local(), &["routines", "remove", "--params", &params]).await;
    assert_eq!(success(local(), &["routines", "list"]).await["jobs"], json!([]));
}

#[tokio::test]
async fn admin_session_command_renames_only_the_selected_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_process, _) = start_owner(root, None).await;
    let cli = || local(root, None);

    let created = success(cli(), &["command", "/new Original title"]).await;
    let session_id = created["result"]["session_id"].as_str().unwrap();
    let other = success(cli(), &["command", "/new Another conversation"]).await;
    let other_id = other["result"]["session_id"].as_str().unwrap();
    assert_ne!(session_id, other_id);

    let params = json!({"session_id": session_id}).to_string();
    let renamed = success(cli(), &["command", "/title First rename", "--params", &params]).await;
    assert_eq!(renamed["result"]["session_id"], session_id);
    assert_eq!(renamed["result"]["ok"], true);

    let listed = success(cli(), &["sessions", "list"]).await;
    let sessions = listed["sessions"].as_array().unwrap();
    for (id, title) in [(session_id, "First rename"), (other_id, "Another conversation")] {
        let session = sessions.iter().find(|session| session["id"] == id).unwrap();
        assert_eq!(session["title"], title, "stored title for {id}");
    }
}

#[tokio::test]
async fn admin_commands_with_stale_session_preserve_native_results() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_process, _) = start_owner(root, None).await;
    let params = r#"{"session_id":"01234567-89ab-cdef-0123-456789abcdef"}"#;

    let version = success(local(root, None), &["command", "/version"]).await;
    assert_eq!(version["type"], "exec");
    let version_with_stale_id =
        success(local(root, None), &["command", "/version", "--params", params]).await;
    assert_eq!(version_with_stale_id, version);

    for (command, code, reason) in [
        ("/version unexpected", -32602, "invalid_params"),
        ("/no-such-admin-command", 4004, "unknown_command"),
    ] {
        let output = invoke(local(root, None), &["command", command, "--params", params]).await;
        assert!(!output.status.success(), "admin unexpectedly accepted {command}");
        let refusal = parse_json(&output.stderr);
        let error = &refusal["error"];
        assert_eq!(error["stage"], "rpc");
        assert_eq!(error["code"], code, "{command}: {refusal}");
        assert_eq!(error["data"]["reason"], reason, "{command}: {refusal}");
    }
}

#[tokio::test]
async fn admin_session_command_preserves_gateway_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_process, _) = start_owner(root, None).await;

    for (params, code, reason) in [
        ("{}", -32602, "invalid_params"),
        (r#"{"session_id":42}"#, -32602, "invalid_params"),
        (r#"{"session_id":"01234567-89ab-cdef-0123-456789abcdef"}"#, 4004, "not_found"),
    ] {
        let output =
            invoke(local(root, None), &["command", "/title New title", "--params", params]).await;
        assert!(!output.status.success(), "admin unexpectedly accepted {params}");
        let refusal = parse_json(&output.stderr);
        let error = &refusal["error"];
        assert_eq!(error["stage"], "rpc");
        assert_eq!(error["code"], code);
        assert_eq!(error["data"]["reason"], reason);
    }
}
