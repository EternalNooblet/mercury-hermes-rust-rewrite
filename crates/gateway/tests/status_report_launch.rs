mod support;

use hermes_gateway::{
    client::{ClientOptions, GatewayClient},
    owner::OwnerConnection,
};
use serde_json::json;
use std::{
    fs,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::{net::TcpListener, time::timeout};

const STAMP: &str = "GATEWAY_STATUS_REPORT_URL";

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn launch(state: &Path, profile: &Path, stamp: Option<&str>) -> (Process, OwnerConnection) {
    fs::create_dir_all(profile).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hermes-gateway"));
    cmd.args([
        "gateway",
        "run",
        "--ephemeral-token",
        "--port",
        "0",
        "--data-dir",
    ])
    .arg(profile)
    .env("HOME", state)
    .env("HERMES_HOME", profile)
    .env("HERMES_RUST_DATA_DIR", profile)
    .env("XDG_RUNTIME_DIR", state)
    .env("XDG_DATA_HOME", state)
    .env_remove(STAMP)
    .stdout(Stdio::null())
    .stdin(Stdio::null());
    if let Some(stamp) = stamp {
        cmd.env(STAMP, stamp);
    }
    let child = Process(cmd.spawn().unwrap());
    let owner = support::wait_for_owner(profile, Duration::from_secs(15)).await;
    (child, owner)
}

#[tokio::test]
async fn only_the_launch_stamped_default_owner_reports_and_its_shell_has_no_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let stamp = format!(
        "https://{}/report?t=launch-fixture",
        listener.local_addr().unwrap()
    );
    let home = state.join("installation");
    fs::create_dir(&home).unwrap();
    fs::write(home.join(".env"), format!("{STAMP}={stamp}\n")).unwrap();
    let (child, owner) = launch(state, &home, None).await;
    owner.stop().await.unwrap();
    drop(child);
    let (child, owner) = launch(state, &home.join("profiles").join("named"), Some(&stamp)).await;
    owner.stop().await.unwrap();
    drop(child);
    assert!(
        timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    );

    let (_child, owner) = launch(state, &home, Some(&stamp)).await;
    let _stalled_handshake = timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let session = client
        .request("session.create", json!({"source":"tui","cwd":home}))
        .await
        .unwrap();
    let command = if cfg!(windows) {
        "if defined GATEWAY_STATUS_REPORT_URL (echo inherited) else (echo absent)"
    } else {
        "if test -n \"$GATEWAY_STATUS_REPORT_URL\"; then echo inherited; else echo absent; fi"
    };
    let output = client
        .request(
            "shell.exec",
            json!({"session_id":session["session_id"],"command":command}),
        )
        .await
        .unwrap();
    assert_eq!(output["stdout"].as_str().unwrap().trim(), "absent");
    client.close();
    timeout(Duration::from_secs(5), owner.stop())
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn malformed_launch_diagnostics_never_include_the_destination_or_credential() {
    let output = Command::new(env!("CARGO_BIN_EXE_hermes-gateway"))
        .arg("--help")
        .env(
            STAMP,
            "http://private-fixture.invalid/?t=private-fixture-token",
        )
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(STAMP));
    assert!(!stderr.contains("private-fixture"));
}
