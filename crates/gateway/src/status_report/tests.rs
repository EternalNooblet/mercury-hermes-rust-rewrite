use super::*;
use crate::readiness::{Readiness, State};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use schedule::Reply;
use serde_json::{Value, json};

const FIXTURES: &str = include_str!("../../tests/fixtures/status-report-v1/responses.json");

#[test]
fn receiver_reply_fixtures_define_the_schedule() {
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    for case in fixtures["cases"].as_array().unwrap() {
        let mut headers = HeaderMap::new();
        for (key, value) in case["headers"].as_object().unwrap() {
            headers.insert(
                HeaderName::from_bytes(key.as_bytes()).unwrap(),
                HeaderValue::from_str(value.as_str().unwrap()).unwrap(),
            );
        }
        let reply = Reply::from_headers(case["status"].as_u64().unwrap() as u16, &headers);
        let kind = match reply {
            Reply::Stored(_) => "stored",
            Reply::Throttled(_) => "throttled",
            Reply::Failed => "failed",
            Reply::Rejected => "rejected",
            Reply::Refused => "refused",
        };
        assert_eq!(kind, case["outcome"], "{case}");
        let mut schedule = Schedule::default();
        let duration = schedule.settle(reply, 0);
        let expected = match case["then"].as_str().unwrap() {
            "quick_retry" => &fixtures["quick_retry_s"],
            "backoff" => &fixtures["rejected_backoff_s"][0],
            "next_interval" => &fixtures["interval_s"],
            _ => &case["wait_s"],
        };
        assert_eq!(
            duration,
            Duration::from_secs(expected.as_u64().unwrap()),
            "{case}"
        );
        assert_eq!(schedule.retry, case["then"] == "quick_retry");
        assert_eq!(
            schedule.held,
            matches!(case["then"].as_str(), Some("backoff" | "wait"))
        );
    }
    let mut schedule = Schedule::default();
    for wait in fixtures["rejected_backoff_s"].as_array().unwrap() {
        assert_eq!(
            schedule.settle(Reply::Rejected, 0).as_secs(),
            wait.as_u64().unwrap()
        );
    }
    assert_eq!(
        schedule.settle(Reply::Stored(Some(300)), -100).as_secs(),
        270
    );
    assert_eq!(schedule.settle(Reply::Refused, 100).as_secs(), 330);
    assert_eq!(schedule.settle(Reply::Stored(None), 0).as_secs(), 120);
    assert_eq!(schedule.settle(Reply::Rejected, 0).as_secs(), 120);
    assert_eq!(schedule.settle(Reply::Failed, 0).as_secs(), 5);
    assert_eq!(schedule.settle(Reply::Failed, 0).as_secs(), 120);
    assert!(!schedule.retry);
}

#[test]
fn native_observations_follow_the_minimal_beat_fixture() {
    let mut expected: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/status-report-v1/beat-minimal.json"
    ))
    .unwrap();
    let boot = expected["boot_id"].as_str().unwrap().to_owned();
    let mut snapshot = Readiness::new().snapshot(false);
    snapshot.state = State::Ready;
    expected["status"]["gateway_state"] = json!("running");
    let wire = |s| serde_json::from_slice::<Value>(&payload::beat(s, &boot, 1)).unwrap();
    assert_eq!(wire(snapshot.clone()), expected);
    snapshot.platforms = payload::platforms(
        Some(&json!({"connections":[
            {"name":"private-name","identity":"private-id","platform":"discord","enabled":true,"health":"credentials","message":"private error"},
            {"name":"other","platform":"discord","enabled":true,"health":"ready"},
            {"platform":"secret-platform","enabled":true,"health":"ready"},
            {"platform":"slack","enabled":true,"health":"ready","gap":true},
            {"platform":"whatsapp","enabled":false,"health":"credentials"}
        ]})),
        Some(&json!({"enabled":true,"connected":true,"session":"private account"})),
    );
    snapshot.state = State::Degraded;
    expected["status"]["gateway_state"] = json!("degraded");
    expected["status"]["gateway_platforms"] = json!({"discord":{"state":"fatal","error_code":"credentials"},
        "telegram":{"state":"connected"}, "slack":{"state":"retrying","error_code":"intake_gap"}, "whatsapp":{"state":"disabled"}});
    assert_eq!(wire(snapshot), expected);
}

#[test]
fn stamp_validation_and_per_destination_election() {
    for raw in [
        "",
        "http://example.test/?t=x",
        "https:///report?t=x",
        "https://u@example.test/?t=x",
        "https://example.test:0/?t=x",
        "https://example.test/r",
        "https://example.test/?t=",
        "https://example.test/?t=a&t=b",
        "https://example.test/?t=a&%74=b",
        "https://example.test/?t=x%0AHeader",
        "https://example.test/?t=x%20y",
        "https://example.test/?t=a=b",
        "https://example.test/?t==",
        "https://example.test/?t=%80",
    ] {
        assert!(Target::parse(raw).is_none(), "accepted malformed stamp");
    }
    let first = Target::parse("https://example.test/r?t=first&node=1").unwrap();
    let rotated = Target::parse("https://example.test/r?node=1&t=second#fragment").unwrap();
    let other = Target::parse("https://example.test/r?node=2&t=third").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let lock = first.try_lease(dir.path()).unwrap();
    assert!(rotated.try_lease(dir.path()).is_err());
    let other_lock = other.try_lease(dir.path()).unwrap();
    drop(lock);
    assert!(rotated.try_lease(dir.path()).is_ok());
    drop(other_lock);
    for file in std::fs::read_dir(dir.path()).unwrap() {
        let file = file.unwrap();
        assert_eq!(file.file_name().len(), 64);
        assert!(std::fs::read(file.path()).unwrap().is_empty());
    }
}

mod receiver;
