use hermes_gateway::{
    client::{ClientOptions, GatewayClient},
    owner,
};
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
    let owner = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(owner) = owner::discover(root).await.unwrap() {
                break owner;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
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
