mod support;

use hermes_engine::settings::{MemoryProvider, ProfileSettings};
use hermes_gateway::{
    client::{ClientError, GatewayClient},
    owner::OwnerConnection,
};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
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

async fn admin_outcome(command: Command, args: &[&str]) -> Result<Value, Value> {
    let output = invoke(command, args).await;
    if output.status.success() {
        Ok(parse_json(&output.stdout))
    } else {
        Err(parse_json(&output.stderr))
    }
}

fn assert_admin_rpc_refusal(
    outcome: Result<Value, Value>,
    expected: &ClientError,
    code: i64,
    reason: &str,
) {
    let refusal = outcome.expect_err("admin unexpectedly succeeded");
    let ClientError::Rpc { code: native_code, message, data } = expected else {
        panic!("expected a native RPC refusal, got {expected}");
    };
    assert_eq!(*native_code, Some(code), "{expected}");
    assert_eq!(data["reason"], reason, "{expected}");
    let error = &refusal["error"];
    assert_eq!(error["stage"], "rpc", "{refusal}");
    assert_eq!(error["code"], code, "{refusal}");
    assert_eq!(error["message"].as_str(), Some(message.as_str()), "{refusal}");
    assert_eq!(&error["data"], data, "{refusal}");
}

fn missing_names<'a>(
    control: impl Iterator<Item = &'a str>,
    cli: impl Iterator<Item = &'a str>,
) -> Vec<&'a str> {
    let cli: BTreeSet<_> = cli.collect();
    let mut missing: Vec<_> = control.filter(|name| !cli.contains(name)).collect();
    missing.sort_unstable();
    missing
}

fn aliases(catalog: &Value) -> impl Iterator<Item = &str> {
    catalog["canon"].as_object().unwrap().iter().filter_map(|(name, canonical)| {
        (canonical.as_str() != Some(name.as_str())).then_some(name.as_str())
    })
}

fn completion_names(completion: &Value) -> impl Iterator<Item = &str> {
    completion["items"].as_array().unwrap().iter().map(|item| item["text"].as_str().unwrap())
}

fn scope_counts(commands: &Map<String, Value>) -> BTreeMap<&str, usize> {
    let mut counts = BTreeMap::from([("profile", 0), ("chat", 0), ("local_chat", 0)]);
    for command in commands.values() {
        *counts.entry(command["scope"].as_str().unwrap()).or_default() += 1;
    }
    counts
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

#[tokio::test]
async fn admin_discovers_commands_for_selected_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("agent-settings.json"), r#"{"checkpoints_enabled":true}"#).unwrap();
    let (_process, owner) = start_owner(root, None).await;
    let cli = || local(root, None);
    let created = success(cli(), &["command", "/new Discovery census"]).await;
    let session_id = created["result"]["session_id"].as_str().unwrap();
    let params = json!({"session_id": session_id}).to_string();

    let native = GatewayClient::default();
    owner.connect(&native).await.unwrap();
    let resumed = native
        .request("session.resume", json!({"session_id": session_id, "omit_messages": true}))
        .await
        .unwrap();
    assert_eq!(resumed["session_id"], session_id);
    let control = native
        .request("commands.catalog", json!({"session_id": session_id}))
        .await
        .unwrap();
    let control_title = native
        .request("command.resolve", json!({"session_id": session_id, "name": "title"}))
        .await
        .unwrap();
    let control_alias = native
        .request("command.resolve", json!({"session_id": session_id, "name": "/ctx"}))
        .await
        .unwrap();
    let control_completion = native
        .request("command.complete", json!({"session_id": session_id, "prefix": ""}))
        .await
        .unwrap();

    let catalog = success(cli(), &["commands", "--params", &params]).await;
    let title = admin_outcome(cli(), &["resolve", "title", "--params", &params]).await;
    let alias = admin_outcome(cli(), &["resolve", "/ctx", "--params", &params]).await;
    let completion = success(cli(), &["complete", "", "--params", &params]).await;
    let control_commands = control["commands"].as_object().unwrap();
    let cli_commands = catalog["commands"].as_object().unwrap();
    let control_plugins = control["plugin_commands"].as_object().unwrap();
    let cli_plugins = catalog["plugin_commands"].as_object().unwrap();
    let catalog_matches = catalog == control;
    let title_matches = title.as_ref().ok() == Some(&control_title);
    let alias_matches = alias.as_ref().ok() == Some(&control_alias);
    let completion_matches = completion == control_completion;
    let readback = json!({
        "missing_catalog": missing_names(
            control_commands.keys().map(String::as_str), cli_commands.keys().map(String::as_str),
        ),
        "missing_aliases": missing_names(aliases(&control), aliases(&catalog)),
        "missing_completion": missing_names(completion_names(&control_completion), completion_names(&completion)),
        "control_count": control_commands.len(),
        "cli_count": cli_commands.len(),
        "control_scopes": scope_counts(control_commands),
        "cli_scopes": scope_counts(cli_commands),
        "title_error": title.as_ref().err().and_then(|refusal| refusal["error"]["data"]["reason"].as_str()),
        "title_expected": control_title["canonical"],
        "plugin_missing": missing_names(
            control_plugins.keys().map(String::as_str), cli_plugins.keys().map(String::as_str),
        ),
        "plugin_control_count": control_plugins.len(),
        "catalog_matches": catalog_matches,
        "title_matches": title_matches,
        "alias_matches": alias_matches,
        "completion_matches": completion_matches,
    });
    println!("DISCOVERY_READBACK {readback}");
    assert!(
        catalog_matches && title_matches && alias_matches && completion_matches,
        "session-filtered discovery differs from attached owner: {readback}",
    );
    assert_eq!(control_title["canonical"], "/title");
    assert_eq!(control_alias["canonical"], "/context");
    assert!(control_commands.contains_key("/rollback"), "checkpoint gate is enabled");
}

#[tokio::test]
async fn admin_session_discovery_preserves_native_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("agent-settings.json"), r#"{"checkpoints_enabled":false}"#).unwrap();
    let (_process, owner) = start_owner(root, None).await;
    let cli = || local(root, None);
    let native = GatewayClient::default();
    owner.connect(&native).await.unwrap();

    let nonexistent = "01234567-89ab-cdef-0123-456789abcdef";
    let missing_params = json!({"session_id": nonexistent});
    let missing = native
        .request("session.resume", missing_params.clone())
        .await
        .unwrap_err();
    let missing_params = missing_params.to_string();
    for (args, method, mut params) in [
        (&["commands"][..], "commands.catalog", json!({})),
        (&["resolve", "title"][..], "command.resolve", json!({"name": "title"})),
        (&["complete", "/ti"][..], "command.complete", json!({"prefix": "/ti"})),
    ] {
        let profile = native.request(method, params.clone()).await.unwrap();
        assert_eq!(success(cli(), args).await, profile, "{method} without session_id");
        if method == "commands.catalog" {
            assert!(profile["commands"].get("/rollback").is_none(), "checkpoint gate is disabled");
        }

        params["session_id"] = Value::Null;
        let null = native.request(method, params.clone()).await.unwrap();
        assert_eq!(null, profile, "{method} native null session_id");
        let null_args = [args, &["--params", r#"{"session_id":null}"#]].concat();
        assert_eq!(success(cli(), &null_args).await, null, "{method} with null session_id");

        params["session_id"] = json!(42);
        let invalid = native.request(method, params).await.unwrap_err();
        let invalid_args = [args, &["--params", r#"{"session_id":42}"#]].concat();
        assert_admin_rpc_refusal(admin_outcome(cli(), &invalid_args).await, &invalid, -32602, "invalid_params");
        let missing_args = [args, &["--params", missing_params.as_str()]].concat();
        assert_admin_rpc_refusal(admin_outcome(cli(), &missing_args).await, &missing, 4004, "not_found");
    }

    for (key, selector, code, reason) in [
        ("profile", json!("other-profile"), 4001, "unsupported_profile"),
        ("profile_id", json!("other-profile"), 4001, "unsupported_profile"),
        ("ref", json!({"profile_id": "other-profile"}), 4001, "unsupported_profile"),
        ("ref", json!({"profile_id": 42}), -32602, "invalid_params"),
    ] {
        let mut params = json!({"session_id": nonexistent});
        params[key] = selector;
        let expected = native.request("commands.catalog", params.clone()).await.unwrap_err();
        let raw = params.to_string();
        let outcome = admin_outcome(cli(), &["commands", "--params", &raw]).await;
        assert_admin_rpc_refusal(outcome, &expected, code, reason);
    }

    let created = success(cli(), &["command", "/new Discovery refusals"]).await;
    let session_id = created["result"]["session_id"].as_str().unwrap();
    native
        .request("session.resume", json!({"session_id": session_id, "omit_messages": true}))
        .await
        .unwrap();
    let name = "/no-such-admin-command";
    let unknown = native
        .request("command.resolve", json!({"session_id": session_id, "name": name}))
        .await
        .unwrap_err();
    let params = json!({"session_id": session_id}).to_string();
    let outcome = admin_outcome(cli(), &["resolve", name, "--params", &params]).await;
    assert_admin_rpc_refusal(outcome, &unknown, 4004, "unknown_command");
}
