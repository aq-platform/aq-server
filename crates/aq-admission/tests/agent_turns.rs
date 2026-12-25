//! `agent_turns` on stopped and result reports (aq-worker W1).
use aq_admission::{stopped::*, transport::*};
use serde_json::json;
fn request() -> Request {
    serde_json::from_str(include_str!("../artifacts/stopped.fixture.json")).unwrap()
}
#[test]
fn agent_turns_is_optional_round_trips_and_stays_out_of_the_schemas() {
    let fixture = include_str!("../artifacts/stopped.fixture.json");
    let absent = request();
    assert_eq!(absent.agent_turns, None);
    assert_eq!(
        serde_json::to_value(&absent).unwrap(),
        serde_json::from_str::<serde_json::Value>(fixture).unwrap()
    );
    let mut value: serde_json::Value = serde_json::from_str(fixture).unwrap();
    value["agent_turns"] = json!(0);
    let zero: Request = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(zero.agent_turns, Some(0));
    assert_eq!(serde_json::to_value(&zero).unwrap(), value);
    assert_ne!(zero.digest().unwrap(), absent.digest().unwrap());
    for schema in [request_schema(), transport_schema()] {
        assert!(!schema.to_string().contains("agent_turns"));
    }
}

/// Self-repair R11, R12: the typed provider-limit stop and the head the agent
/// started from are optional on a result report in the same way.
#[test]
fn provider_limit_and_started_head_are_optional_and_stay_out_of_the_schema() {
    let record: serde_json::Value =
        serde_json::from_str(include_str!("../artifacts/result-record.fixture.json")).unwrap();
    let mut report: ResultReport = serde_json::from_value(record["report"].clone()).unwrap();
    assert_eq!((report.provider_limit, &report.started_head), (None, &None));
    assert_eq!(serde_json::to_value(&report).unwrap(), record["report"]);
    report.provider_limit = Some(ProviderLimit { reset_at_ms: None });
    report.started_head = Some("a".repeat(40));
    aq_admission::result_record::validate_report(&report).unwrap();
    let mut sent = serde_json::to_value(&report).unwrap();
    assert_eq!(sent["provider_limit"], json!({}));
    sent["provider_limit"] = json!({"reset_at_ms": 1_800_000_000_000_u64});
    let read: ResultReport = serde_json::from_value(sent.clone()).unwrap();
    assert_eq!(
        read.provider_limit.unwrap().reset_at_ms,
        Some(1_800_000_000_000)
    );
    assert_eq!(serde_json::to_value(&read).unwrap(), sent);
    sent["provider_limit"] = json!({"retry": true});
    assert!(serde_json::from_value::<ResultReport>(sent.clone()).is_err());
    sent["provider_limit"] = json!({});
    for bad in ["main", "A".repeat(40).as_str(), "a".repeat(41).as_str()] {
        sent["started_head"] = json!(bad);
        assert!(serde_json::from_value::<ResultReport>(sent.clone()).is_err());
    }
    let schema = transport_schema().to_string();
    assert!(!schema.contains("provider_limit") && !schema.contains("started_head"));
}
