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
