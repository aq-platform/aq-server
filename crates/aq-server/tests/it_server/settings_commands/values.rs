//! S2: role-store value groups, field-level sets and owner-write keys.
use super::{Fixture, JOURNAL, assert_refusal, set};
use crate::common::supervisor::supervisor_token;
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

const LIMITS: &str = "global.supervisor_limits";
const DIGEST: &str = "global.supervisor_limits.digest_interval_ms";
const RESTART: &str = "global.supervisor_limits.server_restart_enabled";
const GLOBAL_DOCUMENT: &str = "global.documents.global_supervisor";

/// Every role-store value unit (design §3.1) and whether it has field keys.
const UNITS: &[(&str, bool)] = &[
    ("global.selection_defaults", true),
    ("global.store_limits", true),
    ("global.profiles_snapshot", true),
    ("global.documents.routing", false),
    ("global.documents.delivery", false),
    ("global.documents.project_supervisor", false),
    ("global.documents.global_supervisor", false),
    ("global.observation_limits", true),
    ("global.node_limits", true),
    ("global.authoring_limits", true),
    ("global.source_retention_limits", true),
    ("global.delivery_limits", true),
    ("global.supervisor_limits", true),
    #[cfg(feature = "project_environments")]
    ("global.environment_limits", true),
];

fn leaves(key: &str, value: &Value, out: &mut Vec<String>) {
    match value.as_object() {
        Some(fields) => {
            for (name, value) in fields {
                leaves(&format!("{key}.{name}"), value, out);
            }
        }
        None => out.push(key.to_owned()),
    }
}

impl Fixture {
    async fn legacy(&self, token: Option<&str>, name: &str, params: Value) -> (StatusCode, Value) {
        self.request(
            token,
            "POST",
            &format!("/api/v1/commands/settings.{name}"),
            json!({"params": params, "operation_id": Uuid::new_v4()}),
        )
        .await
    }

    async fn all(&self, prefix: &str) -> Vec<Value> {
        let mut entries = Vec::new();
        let mut after = Value::Null;
        loop {
            let mut params = json!({"prefix": prefix, "depth": "fields", "limit": 200});
            if !after.is_null() {
                params["after"] = after.clone();
            }
            let (status, page) = self
                .command(None, "list", json!({ "params": params }))
                .await;
            assert_eq!(status, StatusCode::OK, "{page}");
            entries.extend(page["entries"].as_array().unwrap().iter().cloned());
            after = page["next_after"].clone();
            if after.is_null() {
                return entries;
            }
        }
    }
}

#[tokio::test]
async fn a_field_set_changes_only_that_field_and_advances_the_unit() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let unit = f.get(None, LIMITS).await;
    assert_eq!(unit["revision"], "0");
    assert_eq!(unit["value"], unit["default"]);
    // A field the next set does not send: stored away from its default first.
    let (status, stored) = f
        .command(
            None,
            "set",
            set(
                LIMITS,
                json!({"heartbeat_stale_ms": 90_000}),
                &unit["revision"],
                "Owner",
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let before = f.get(None, LIMITS).await;
    assert_eq!(before["value"]["heartbeat_stale_ms"], 90_000);
    assert_eq!(before["revision"], stored["revision"]);

    let field = f.get(Some(&token), DIGEST).await;
    assert_eq!(field["unit"], LIMITS);
    assert_eq!(field["revision"], before["revision"]);
    assert_eq!(
        (field["value"].clone(), field["default"].clone()),
        (json!(600_000), json!(600_000))
    );
    assert_eq!(field["access"], json!({"read": true, "write": true}));
    let request = set(DIGEST, json!(60_000), &field["revision"], "Quieter digest");
    let (status, saved) = f.command(Some(&token), "set", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        (saved["key"].clone(), saved["unit"].clone()),
        (json!(DIGEST), json!(LIMITS))
    );
    assert_eq!(saved["previous_revision"], before["revision"]);
    assert_ne!(saved["revision"], before["revision"]);
    assert!(saved["digest"].as_str().is_some());
    let after = f.get(None, LIMITS).await;
    assert_eq!(after["revision"], saved["revision"]);
    let mut expected = before["value"].clone();
    expected["digest_interval_ms"] = json!(60_000);
    assert_eq!(after["value"], expected, "only the set field changed");
    let (limits, revision) = aq_role_settings::supervisor_limits(&f.pool).await.unwrap();
    assert_eq!(
        (limits.digest_interval_ms, limits.heartbeat_stale_ms),
        (60_000, 90_000)
    );
    assert_eq!(revision.to_string(), saved["revision"].as_str().unwrap());

    // A replay answers the first receipt and journals nothing more.
    let (status, replay) = f.command(Some(&token), "set", request).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["replayed"], true);
    let journal = f.get(None, JOURNAL).await;
    let entries = journal["value"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["changed_fields"], json!([DIGEST]));
    assert_eq!(entries[0]["unit"], LIMITS);
    assert_eq!(entries[0]["caller_kind"], "supervisor");
    assert_eq!(entries[0]["on_behalf_of"], json!(f.owner));
    assert_eq!(entries[0]["reason"], "Quieter digest");
    assert_eq!(
        entries[1]["changed_fields"],
        json!(["global.supervisor_limits.heartbeat_stale_ms"])
    );

    // Stale field sets are fenced by the unit revision; unknown fields are not keys.
    let stale = assert_refusal(
        f.command(
            None,
            "set",
            set(DIGEST, json!(1), &before["revision"], "Stale"),
        )
        .await,
        StatusCode::CONFLICT,
        "stale_revision",
    );
    assert_eq!(
        (
            stale["key"].clone(),
            stale["unit"].clone(),
            stale["current_revision"].clone()
        ),
        (json!(DIGEST), json!(LIMITS), saved["revision"].clone())
    );
    assert_refusal(
        f.command(
            None,
            "set",
            set(
                "global.supervisor_limits.nonexistent",
                json!(1),
                &saved["revision"],
                "No",
            ),
        )
        .await,
        StatusCode::NOT_FOUND,
        "unknown_setting",
    );
}

#[tokio::test]
async fn every_bad_field_is_named_with_its_range_and_nothing_is_stored() {
    let f = Fixture::new().await;
    let unit = f.get(None, LIMITS).await;
    let refused = assert_refusal(
        f.command(
            None,
            "set",
            set(DIGEST, json!(u64::MAX), &unit["revision"], "Bad"),
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    assert_eq!(refused["problems"].as_array().unwrap().len(), 1);
    assert_eq!(refused["problems"][0]["key"], DIGEST);
    let message = refused["problems"][0]["message"].as_str().unwrap();
    assert!(message.contains("between 0 and 604800000"), "{message}");

    let several = json!({"digest_interval_ms": u64::MAX, "inspect_actions": 0,
        "digest_throughput_drop_pct": 101});
    let refused = assert_refusal(
        f.command(None, "set", set(LIMITS, several, &unit["revision"], "Bad"))
            .await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    let mut named: Vec<_> = refused["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["key"].as_str().unwrap().to_owned())
        .collect();
    named.sort();
    assert_eq!(
        named,
        [
            "global.supervisor_limits.digest_interval_ms",
            "global.supervisor_limits.digest_throughput_drop_pct",
            "global.supervisor_limits.inspect_actions",
        ]
    );
    for problem in refused["problems"].as_array().unwrap() {
        assert!(
            problem["message"].as_str().unwrap().contains("between"),
            "{problem}"
        );
    }
    // A unit that replaces every field names the ones it leaves out.
    let node = f.get(None, "global.node_limits").await;
    let refused = assert_refusal(
        f.command(
            None,
            "set",
            set(
                "global.node_limits",
                json!({"build_cache_keys_kept": 0}),
                &node["revision"],
                "Bad",
            ),
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_setting",
    );
    let problems: Vec<_> = refused["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["key"].clone())
        .collect();
    for field in [
        "sandbox_headroom_bytes",
        "admission_deferral_attention_ms",
        "build_cache_keys_kept",
    ] {
        assert!(
            problems.contains(&json!(format!("global.node_limits.{field}"))),
            "{problems:?}"
        );
    }
    assert_eq!(f.get(None, LIMITS).await, unit);
    assert_eq!(f.get(None, JOURNAL).await["value"], json!([]));
}

#[tokio::test]
async fn owner_write_fields_are_the_owners_on_the_new_and_legacy_paths() {
    let f = Fixture::new().await;
    let token = supervisor_token(&f.state, &f.pool, None).await;
    let unit = f.get(Some(&token), LIMITS).await;
    let field = f.get(Some(&token), RESTART).await;
    assert_eq!(field["class"], "owner_write");
    assert_eq!(field["access"], json!({"read": true, "write": false}));

    let refused = assert_refusal(
        f.command(
            Some(&token),
            "set",
            set(RESTART, json!(1), &unit["revision"], "Restart"),
        )
        .await,
        StatusCode::FORBIDDEN,
        "setting_forbidden",
    );
    assert_eq!(
        (refused["key"].clone(), refused["needs"].clone()),
        (json!(RESTART), json!("owner"))
    );
    let mut whole = unit["value"].clone();
    whole["server_restart_enabled"] = json!(1);
    whole["inputs_per_hour"] = json!(7);
    let refused = assert_refusal(
        f.command(
            Some(&token),
            "set",
            set(LIMITS, whole, &unit["revision"], "Unit"),
        )
        .await,
        StatusCode::FORBIDDEN,
        "setting_forbidden",
    );
    assert_eq!(
        (refused["key"].clone(), refused["needs"].clone()),
        (json!(RESTART), json!("owner"))
    );
    assert_eq!(f.get(None, LIMITS).await["revision"], unit["revision"]);
    // The whole unit, owner-write fields unchanged, is the supervisor's to set.
    let mut unchanged = unit["value"].clone();
    unchanged["inputs_per_hour"] = json!(7);
    let (status, saved) = f
        .command(
            Some(&token),
            "set",
            set(LIMITS, unchanged, &unit["revision"], "Unit"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(f.get(None, LIMITS).await["value"]["inputs_per_hour"], 7);

    // The legacy command refuses the supervisor the same field, and only it.
    let legacy =
        |limits: Value, revision: &Value| json!({"limits": limits, "expected_revision": revision});
    let refused = assert_refusal(
        f.legacy(
            Some(&token),
            "supervisor_limits.set",
            legacy(json!({"server_deploy_enabled": 1}), &saved["revision"]),
        )
        .await,
        StatusCode::FORBIDDEN,
        "setting_forbidden",
    );
    assert_eq!(
        refused["key"],
        "global.supervisor_limits.server_deploy_enabled"
    );
    let (status, body) = f
        .legacy(
            Some(&token),
            "supervisor_limits.set",
            legacy(json!({"inputs_per_hour": 8}), &saved["revision"]),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revision = json!(body["revision"]);
    let document = f.get(Some(&token), GLOBAL_DOCUMENT).await;
    assert_eq!(document["class"], "owner_write");
    let refused = assert_refusal(
        f.legacy(
            Some(&token),
            "global_supervisor_document.set",
            json!({"markdown": "Act alone.", "expected_revision": document["revision"]}),
        )
        .await,
        StatusCode::FORBIDDEN,
        "setting_forbidden",
    );
    assert_eq!(refused["key"], GLOBAL_DOCUMENT);
    assert_refusal(
        f.command(
            Some(&token),
            "set",
            set(
                GLOBAL_DOCUMENT,
                json!("Act alone."),
                &document["revision"],
                "No",
            ),
        )
        .await,
        StatusCode::FORBIDDEN,
        "setting_forbidden",
    );

    // The owner sets them on both paths.
    let (status, body) = f
        .legacy(
            None,
            "supervisor_limits.set",
            legacy(json!({"server_deploy_enabled": 1}), &revision),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = f
        .command(
            None,
            "set",
            set(RESTART, json!(1), &json!(body["revision"]), "Owner opt-in"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (limits, _) = aq_role_settings::supervisor_limits(&f.pool).await.unwrap();
    assert_eq!(
        (
            limits.server_deploy_enabled,
            limits.server_restart_enabled,
            limits.inputs_per_hour
        ),
        (1, 1, 8)
    );
    let (status, body) = f
        .command(
            None,
            "set",
            set(
                GLOBAL_DOCUMENT,
                json!("Owner text."),
                &document["revision"],
                "Owner",
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.get(None, GLOBAL_DOCUMENT).await["value"], "Owner text.");
}

#[tokio::test]
async fn listing_with_fields_shows_every_field_of_every_role_store_group() {
    let f = Fixture::new().await;
    let entries = f.all("global").await;
    let keys: Vec<&str> = entries.iter().map(|e| e["key"].as_str().unwrap()).collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted, "entries are in key order across pages");
    for (unit, fields) in UNITS {
        let listed = entries
            .iter()
            .find(|e| e["key"] == *unit)
            .unwrap_or_else(|| panic!("{unit} is not listed"));
        assert_eq!(listed["kind"], "unit");
        let read = f.get(None, unit).await;
        assert_eq!(listed["revision"], read["revision"], "{unit}");
        if !fields {
            assert!(read["value"].is_string(), "{unit}");
            continue;
        }
        let mut expected = Vec::new();
        leaves(unit, &read["value"], &mut expected);
        assert!(!expected.is_empty(), "{unit}");
        for field in expected {
            let entry = entries
                .iter()
                .find(|e| e["key"] == field.as_str())
                .unwrap_or_else(|| panic!("{field} is not listed"));
            assert_eq!(
                (entry["kind"].clone(), entry["unit"].clone()),
                (json!("field"), json!(unit))
            );
            assert!(entry.get("revision").is_none(), "{field}");
            let value = f.get(None, &field).await;
            assert_eq!(value["unit"], *unit);
        }
    }
    let restart = entries.iter().find(|e| e["key"] == RESTART).unwrap();
    assert_eq!(restart["class"], "owner_write");
    let snapshot = f.get(None, "global.profiles_snapshot").await;
    assert_eq!(
        snapshot["value"]["active_digest"],
        json!(f.snapshot().await.snapshot.digest())
    );
    assert_refusal(
        f.command(
            None,
            "set",
            set(
                "global.profiles_snapshot",
                json!({}),
                &snapshot["revision"],
                "No",
            ),
        )
        .await,
        StatusCode::FORBIDDEN,
        "read_only_setting",
    );
    let units = f
        .command(None, "list", json!({"params": {"prefix": LIMITS}}))
        .await
        .1;
    assert_eq!(units["entries"].as_array().unwrap().len(), 1, "{units}");
}
