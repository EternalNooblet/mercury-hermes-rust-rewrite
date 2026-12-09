use std::process::Command;

#[test]
fn desktop_dispatches_gateway_help_and_consumes_the_launch_stamp() {
    let output = Command::new(env!("CARGO_BIN_EXE_hermes-desktop"))
        .args(["gateway", "--help"])
        .env("GATEWAY_STATUS_REPORT_URL", "invalid-launch-stamp")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("--hosted-rooms"));
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostic.contains("Ignoring malformed GATEWAY_STATUS_REPORT_URL"));
    assert!(!diagnostic.contains("invalid-launch-stamp"));
}
