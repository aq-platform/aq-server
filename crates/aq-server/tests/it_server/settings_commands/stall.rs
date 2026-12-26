use super::{Fixture, JOURNAL, assert_refusal, set};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

const UNIT: &str = "global.stall_limits";
const FIELD: &str = "global.stall_limits.harness_silence_secs";

#[tokio::test]
async fn stall_limit_preserves_toml_and_supports_revisioned_audited_runtime_edits() {
    let f = Fixture::with_config(|c| c.workers.harness_silence_secs = 21600).await;
    let first = f.get(None, FIELD).await;
    assert_eq!(first["value"], 21600);
    assert_eq!(first["default"], 3600);
    let (status, listed) = f
        .command(
            None,
            "list",
            json!({"params":{"prefix":UNIT,"depth":"fields"}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(
        listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["key"] == FIELD)
    );

    let request = set(
        FIELD,
        json!(120),
        &first["revision"],
        "Adjust harness silence",
    );
    let (status, saved) = f.command(None, "set", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["previous_revision"], first["revision"]);
    assert_ne!(saved["revision"], first["revision"]);
    assert_eq!(f.get(None, FIELD).await["value"], 120);
    // The old TOML is still 21600: subsequent reads and sweeps must not reseed it.
    aq_server::stall::runtime::Sweep::default()
        .tick_current(&f.state, 1)
        .await
        .unwrap();
    assert_eq!(f.get(None, FIELD).await["value"], 120);
    let (status, replay) = f.command(None, "set", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["revision"], saved["revision"]);
    assert_refusal(
        f.command(
            None,
            "set",
            set(FIELD, json!(60), &first["revision"], "Stale"),
        )
        .await,
        StatusCode::CONFLICT,
        "stale_revision",
    );

    for invalid in [
        json!(0),
        json!(604801),
        json!(-1),
        json!(1.5),
        json!("120"),
        Value::Null,
    ] {
        assert_refusal(
            f.command(
                None,
                "set",
                set(FIELD, invalid, &saved["revision"], "Invalid"),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "invalid_setting",
        );
    }
    let journal = f.get(None, JOURNAL).await;
    let entries = journal["value"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["key"], FIELD);
    assert_eq!(entries[0]["value"], 120);
    assert_eq!(entries[0]["caller_id"], json!(f.owner));
    assert_eq!(entries[0]["reason"], "Adjust harness silence");
    let operation: Uuid = serde_json::from_value(request["operation_id"].clone()).unwrap();
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM command_audit WHERE command='settings.set' AND operation_id=$1 AND decision='allow'")
        .bind(operation).fetch_one(&f.pool).await.unwrap();
    assert_eq!(audits, 2);
    for bound in [1, 604800] {
        // A unit set supplies every field.
        let current = f.get(None, UNIT).await;
        let mut unit = current["value"].clone();
        unit["harness_silence_secs"] = json!(bound);
        let (status, saved) = f
            .command(
                None,
                "set",
                set(UNIT, unit, &current["revision"], "Boundary"),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(f.get(None, FIELD).await["value"], bound);
    }
}

#[tokio::test]
async fn stall_limit_defaults_to_one_hour_without_a_toml_override() {
    let f = Fixture::new().await;
    assert_eq!(f.get(None, FIELD).await["value"], 3600);
}

#[tokio::test]
async fn replacement_ceiling_is_a_field_defaulting_to_one_with_zero_for_none() {
    const CEILING: &str = "global.stall_limits.replacement_ceiling";
    let f = Fixture::new().await;
    let first = f.get(None, CEILING).await;
    assert_eq!(first["value"], 1);
    assert_eq!(first["default"], 1);
    let mut revision = first["revision"].clone();
    for ceiling in [2, 0] {
        let (status, saved) = f
            .command(
                None,
                "set",
                set(CEILING, json!(ceiling), &revision, "Ceiling"),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(f.get(None, CEILING).await["value"], ceiling);
        revision = saved["revision"].clone();
    }
    for invalid in [json!(-1), json!(1.5), json!("2"), Value::Null] {
        assert_refusal(
            f.command(None, "set", set(CEILING, invalid, &revision, "Invalid"))
                .await,
            StatusCode::BAD_REQUEST,
            "invalid_setting",
        );
    }
}

/// The ladder's other limits are fields with the values they had as constants, and 0
/// switches one off where it has an off value.
#[tokio::test]
async fn the_other_ladder_limits_are_fields_with_zero_for_off() {
    let f = Fixture::new().await;
    let unit = f.get(None, UNIT).await;
    assert_eq!(
        unit["value"],
        json!({"harness_silence_secs": 3600, "replacement_ceiling": 1,
            "evidence_window_secs": 900, "grace_secs": 300, "nudge_limit": 2,
            "nudge_backoff_secs": 300, "max_deferrals": 3, "notify_grace_secs": 600,
            "stop_confirm_secs": 300, "long_check_secs": 3600, "report_overdue_secs": 1800,
            "deadline_notice_secs": 900})
    );
    assert_eq!(unit["default"], unit["value"]);
    let mut revision = unit["revision"].clone();
    for field in [
        "evidence_window_secs",
        "nudge_limit",
        "nudge_backoff_secs",
        "max_deferrals",
        "notify_grace_secs",
        "stop_confirm_secs",
        "long_check_secs",
        "deadline_notice_secs",
    ] {
        let key = format!("{UNIT}.{field}");
        let (status, saved) = f
            .command(None, "set", set(&key, json!(0), &revision, "Off"))
            .await;
        assert_eq!(status, StatusCode::OK, "{field}: {saved}");
        assert_eq!(f.get(None, &key).await["value"], 0);
        revision = saved["revision"].clone();
    }
    // The grace is also the age at which telemetry counts as missing: it has no off value.
    // A deadline notice is sent at most an hour ahead.
    for (field, invalid) in [
        ("grace_secs", 0),
        ("nudge_limit", 9),
        ("deadline_notice_secs", 3601),
    ] {
        assert_refusal(
            f.command(
                None,
                "set",
                set(
                    &format!("{UNIT}.{field}"),
                    json!(invalid),
                    &revision,
                    "Invalid",
                ),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "invalid_setting",
        );
    }
    // The sweep runs under the saved limits.
    aq_server::stall::runtime::Sweep::default()
        .tick_current(&f.state, 1)
        .await
        .unwrap();
}
