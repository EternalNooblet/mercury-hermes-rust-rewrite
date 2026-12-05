#[path = "../../../gateway/tests/support/mod.rs"]
mod support;

use hermes_gateway::client::{ClientOptions, GatewayClient};
use serde_json::json;
use std::{process::Stdio, time::Duration};
use tempfile::TempDir;

#[tokio::test]
async fn gateway_environment_overrides_a_preferred_profile_endpoint() {
    hermes_cliproxyapi_plugin::register();
    let profile = TempDir::new().unwrap();
    let root = profile.path();
    std::fs::write(
        root.join("config.yaml"),
        r#"
cliproxyapi:
  instances:
    work: {base_url: 'http://127.0.0.1:2', key_env: MERCURY_CPA_FIXTURE_KEY}
model: {provider: cpa-work, default: saved-model}
"#,
    )
    .unwrap();
    std::fs::write(root.join(".env"), "MERCURY_CPA_FIXTURE_KEY=fixture-client\n").unwrap();
    assert!(
        hermes_engine::models::configured_cliproxyapi(root)
            .iter()
            .any(|entry| entry.preferred && entry.config.model == "saved-model")
    );

    let mut process = tokio::process::Command::new(env!("CARGO_BIN_EXE_hermes-cliproxyapi-gateway"))
        .args(["gateway", "run", "--ephemeral-token", "--port", "0", "--data-dir"])
        .arg(root)
        .env("HERMES_RUST_PROVIDER_KIND", "auto")
        .env("HERMES_RUST_BASE_URL", "http://127.0.0.1:1/v1")
        .env("HERMES_RUST_MODEL", "operator-model")
        .env_remove("HERMES_RUST_API_KEY")
        .env_remove("HERMES_RUST_CLIPROXYAPI_SETTINGS")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let owner = support::wait_for_owner(root, Duration::from_secs(10)).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let session = client.request("session.create", json!({})).await.unwrap();
    let info = client
        .request("session.info", json!({"session_id": session["session_id"]}))
        .await
        .unwrap();
    assert_eq!(info["model"], "operator-model");
    client.close();
    owner.stop().await.unwrap();
    assert!(process.wait().await.unwrap().success());
}

#[tokio::test]
async fn gateway_discovery_retries_a_transient_timeout_before_ready() {
    let elapsed = tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
        .await
        .unwrap_err();
    let mut probes = std::collections::VecDeque::from([
        Ok(None),
        Err(anyhow::Error::new(elapsed).context("Local gateway control deadline exceeded")),
        Ok(Some("ready")),
    ]);
    let mut attempts = 0;
    let owner = support::wait_for_discovery(Duration::from_secs(10), || {
        attempts += 1;
        std::future::ready(probes.pop_front().expect("unexpected discovery retry"))
    })
    .await
    .unwrap();

    assert_eq!(owner, "ready");
    assert_eq!(attempts, 3);
}

#[tokio::test]
async fn gateway_discovery_preserves_a_permanent_error_without_retrying() {
    let mut attempts = 0;
    let error = support::wait_for_discovery(Duration::from_secs(10), || {
        attempts += 1;
        std::future::ready(if attempts == 1 {
            Err(anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid owner response",
            ))
            .context("Could not discover the profile owner"))
        } else {
            Ok(Some("unexpected retry"))
        })
    })
    .await
    .unwrap_err();

    assert_eq!(attempts, 1);
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(error.to_string(), "Could not discover the profile owner");
}

#[tokio::test]
async fn gateway_discovery_deadline_bounds_an_in_flight_probe() {
    let error = support::wait_for_discovery(
        Duration::ZERO,
        std::future::pending::<anyhow::Result<Option<()>>>,
    )
    .await
    .unwrap_err();

    assert!(error.is::<tokio::time::error::Elapsed>());
    assert!(
        error
            .to_string()
            .contains("gateway did not publish a profile endpoint")
    );
}
