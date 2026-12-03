mod support;

use hermes_gateway::client::{ClientOptions, GatewayClient};
use reqwest::StatusCode;
use serde_json::json;
use std::{
    net::{IpAddr, UdpSocket},
    path::Path,
    process::{Child, Command, Output, Stdio},
    time::Duration,
};
use tempfile::TempDir;

const TOKEN: &str = "remote-integration-token-0123456789";

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes-gateway"));
    command
        .args([
            "gateway",
            "run",
            "--ephemeral-token",
            "--port",
            "0",
            "--data-dir",
        ])
        .arg(root)
        .env("HERMES_RUST_BASE_URL", "http://127.0.0.1:1/v1")
        .env("HERMES_RUST_MODEL", "remote-test")
        .env_remove("HERMES_RUST_API_KEY")
        .env_remove("HERMES_RUST_GATEWAY_TOKEN")
        .env_remove("HERMES_DASHBOARD_PUBLIC_URL")
        .env_remove("HERMES_DASHBOARD_SESSION_TOKEN")
        .env_remove("HERMES_DASHBOARD_BASIC_AUTH_USERNAME")
        .env_remove("HERMES_DASHBOARD_BASIC_AUTH_PASSWORD")
        .env_remove("HERMES_DASHBOARD_BASIC_AUTH_PASSWORD_HASH")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

fn failed(command: &mut Command, expected: &str) -> Output {
    let output = command.output().unwrap();
    assert!(!output.status.success(), "gateway unexpectedly started");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains(expected),
        "expected {expected:?} in stderr, got: {stderr}"
    );
    output
}

/// Pick a non-loopback local address without sending traffic. CI hosts
/// without a LAN address skip the real peer tests.
fn local_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("198.51.100.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback()).then_some(ip)
}

fn port(origin: &str) -> u16 {
    origin.rsplit_once(':').unwrap().1.parse().unwrap()
}

#[test]
fn a_non_loopback_host_requires_allow_remote() {
    let home = TempDir::new().unwrap();
    failed(
        command(home.path()).args(["--host", "0.0.0.0"]),
        "allow-remote",
    );
}

#[test]
fn remote_mode_requires_a_remote_credential() {
    let home = TempDir::new().unwrap();
    failed(
        command(home.path()).args(["--host", "0.0.0.0", "--allow-remote"]),
        "remote mode requires",
    );
}

#[test]
fn remote_mode_rejects_a_short_deployment_token() {
    let home = TempDir::new().unwrap();
    failed(
        command(home.path())
            .args(["--host", "0.0.0.0", "--allow-remote"])
            .env("HERMES_DASHBOARD_SESSION_TOKEN", "short-token"),
        "remote mode requires",
    );
}

#[tokio::test]
async fn remote_mode_serves_loopback_owners_and_keeps_the_local_token_local() {
    let home = TempDir::new().unwrap();
    let _process = Process(
        command(home.path())
            .args(["--host", "0.0.0.0", "--allow-remote"])
            .env("HERMES_DASHBOARD_SESSION_TOKEN", TOKEN)
            .spawn()
            .unwrap(),
    );
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    // The wildcard listener still advertises loopback to the local control plane.
    assert!(
        owner.origin.starts_with("http://127.0.0.1:"),
        "{}",
        owner.origin
    );
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let local_token = owner.local_token().await.unwrap();

    let profile = client
        .get(format!("{}/api/profiles", owner.origin))
        .bearer_auth(&local_token)
        .send()
        .await
        .unwrap();
    assert_eq!(profile.status(), StatusCode::OK);

    // The deployment token is not a local owner credential.
    let deployment = client
        .get(format!("{}/api/profiles", owner.origin))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(deployment.status(), StatusCode::UNAUTHORIZED);

    let health = client
        .get(format!("{}/health", owner.origin))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    owner.stop().await.unwrap();
}

#[tokio::test]
async fn remote_mode_authenticates_remote_peers_with_the_deployment_token() {
    let Some(ip) = local_address() else {
        return;
    };

    let home = TempDir::new().unwrap();
    let _process = Process(
        command(home.path())
            .args(["--host", "0.0.0.0", "--allow-remote"])
            .env("HERMES_DASHBOARD_SESSION_TOKEN", TOKEN)
            .spawn()
            .unwrap(),
    );
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    let remote = format!("http://{ip}:{}", port(&owner.origin));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let anonymous = client
        .get(format!("{remote}/api/profiles"))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let local_token = owner.local_token().await.unwrap();
    let owner_token = client
        .get(format!("{remote}/api/profiles"))
        .bearer_auth(&local_token)
        .send()
        .await
        .unwrap();
    assert_eq!(owner_token.status(), StatusCode::UNAUTHORIZED);

    let accepted = client
        .get(format!("{remote}/api/profiles"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    let profiles: serde_json::Value = accepted.json().await.unwrap();
    assert!(profiles.is_object() || profiles.is_array(), "{profiles}");

    let health = client
        .get(format!("{remote}/health"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let anonymous_health = client.get(format!("{remote}/health")).send().await.unwrap();
    assert_eq!(anonymous_health.status(), StatusCode::UNAUTHORIZED);

    // A browser Origin must match the authority it addressed.
    let cross_origin = client
        .get(format!("{remote}/api/profiles"))
        .header("origin", "http://evil.example")
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);
    let same_origin = client
        .get(format!("{remote}/api/profiles"))
        .header("origin", &remote)
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(same_origin.status(), StatusCode::OK);

    owner.stop().await.unwrap();
}

#[tokio::test]
async fn remote_client_uses_the_deployment_token_and_requires_http_opt_in() {
    let Some(ip) = local_address() else {
        return;
    };
    let home = TempDir::new().unwrap();
    let _process = Process(
        command(home.path())
            .args(["--host", "0.0.0.0", "--allow-remote"])
            .env("HERMES_DASHBOARD_SESSION_TOKEN", TOKEN)
            .spawn()
            .unwrap(),
    );
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    let remote = format!("http://{ip}:{}", port(&owner.origin));

    // Plain HTTP to a non-loopback peer requires the explicit opt-in.
    let client = GatewayClient::new(ClientOptions::default());
    assert!(client.connect_remote(&remote, TOKEN).await.is_err());
    client.connect_remote_http(&remote, TOKEN).await.unwrap();
    let reply = client.request("rpc.discover", json!({})).await.unwrap();
    assert_eq!(reply["implementation"], "hermes-rust");
    assert!(
        reply["methods"]
            .as_array()
            .is_some_and(|methods| methods.iter().any(|method| method == "session.list"))
    );
    client.close();

    // The owner token is not a remote credential.
    let wrong = GatewayClient::new(ClientOptions::default());
    assert!(
        wrong
            .connect_remote_http(&remote, &owner.local_token().await.unwrap())
            .await
            .is_err()
    );

    let output = Command::new(env!("CARGO_BIN_EXE_hermes-gateway"))
        .args(["client", "--url", &remote, "--allow-insecure-http"])
        .args(["--method", "rpc.discover"])
        .env("HERMES_DASHBOARD_SESSION_TOKEN", TOKEN)
        .env_remove("HERMES_GATEWAY_URL")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cli: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(cli["implementation"], "hermes-rust");

    // The same command without the flag never sends the token over plain HTTP.
    let gated = Command::new(env!("CARGO_BIN_EXE_hermes-gateway"))
        .args(["client", "--url", &remote, "--method", "rpc.discover"])
        .env("HERMES_DASHBOARD_SESSION_TOKEN", TOKEN)
        .env_remove("HERMES_GATEWAY_URL")
        .output()
        .unwrap();
    assert!(!gated.status.success());
    assert!(
        String::from_utf8_lossy(&gated.stderr).contains("HTTPS"),
        "{}",
        String::from_utf8_lossy(&gated.stderr)
    );

    owner.stop().await.unwrap();
}
