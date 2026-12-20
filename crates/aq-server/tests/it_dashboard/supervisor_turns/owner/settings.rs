//! Settings commands are global authority and retain the HTTP write contract.
use super::*;

// Keep this inventory independent of the command registry: the uniform commands
// cover all these REST values even after the per-group commands are removed.
fn groups() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "global.selection_defaults",
            "/api/settings/selection-defaults",
        ),
        ("global.store_limits", "/api/settings/profiles/limits"),
        ("global.documents.routing", "/api/settings/routing-document"),
        (
            "global.documents.delivery",
            "/api/settings/delivery-document",
        ),
        (
            "global.documents.project_supervisor",
            "/api/settings/supervisor-document",
        ),
        (
            "global.documents.global_supervisor",
            "/api/settings/global-supervisor-document",
        ),
        (
            "global.observation_limits",
            "/api/settings/observation-limits",
        ),
        ("global.node_limits", "/api/settings/node-limits"),
        ("global.authoring_limits", "/api/settings/authoring-limits"),
        (
            "global.source_retention_limits",
            "/api/settings/source-retention-limits",
        ),
        ("global.delivery_limits", "/api/settings/delivery-limits"),
        (
            "global.supervisor_limits",
            "/api/settings/supervisor-limits",
        ),
    ]
}

#[tokio::test]
async fn global_supervisor_can_show_and_set_every_settings_value() {
    let o = owner().await;
    // The supervisor fixture uses a historical store profile, which skips
    // Settings startup. Selection defaults and profile limits validate the
    // whole role set, so install it as a running server does before saving.
    let startup = aq_role_settings::startup(&o.f.pool, 1_000_000)
        .await
        .unwrap();
    assert!(startup.problems.is_empty(), "{:?}", startup.problems);
    for (key, path) in groups() {
        let get = json!({"params":{"key":key}});
        let (status, value) = o.command("settings.get", get.clone()).await;
        assert_eq!(status, StatusCode::OK, "{key}: {value}");
        let (status, direct) = call(&o.owner, "GET", path, As::Owner { csrf: false }, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {direct}");
        let direct_value = match key {
            "global.selection_defaults" => &direct["selection_defaults"],
            key if key.starts_with("global.documents.") => &direct["markdown"],
            _ => &direct["limits"],
        };
        assert_eq!(&value["value"], direct_value, "{key}: {direct}");
        assert_eq!(value["revision"], direct["revision"], "{key}");
        let params = json!({"key":key,"value":value["value"],
            "expected_revision":value["revision"]});
        let (status, saved) = o
            .command(
                "settings.set",
                json!({
                    "operation_id":Uuid::new_v4(), "params":params
                }),
            )
            .await;
        if key == "global.documents.global_supervisor" {
            assert_eq!(value["access"]["write"], false, "{value}");
            assert_eq!(status, StatusCode::FORBIDDEN, "{key}: {saved}");
            assert_eq!(saved["code"], "setting_forbidden", "{saved}");
            let (_, after) = o.command("settings.get", get.clone()).await;
            assert_eq!(after, value, "{key}");
            continue;
        }
        assert_eq!(value["access"]["write"], true, "{value}");
        assert_eq!(status, StatusCode::OK, "{key}: {saved}");
        let (status, read) = o.command("settings.get", get.clone()).await;
        assert_eq!(status, StatusCode::OK, "{key}: {read}");
        let mut expected = value.clone();
        expected["revision"] = saved["revision"].clone();
        assert_ne!(expected["revision"], value["revision"], "{key}");
        assert_eq!(read, expected, "{key}");
        let (status, stale) = o
            .command(
                "settings.set",
                json!({
                    "operation_id":Uuid::new_v4(), "params":params
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{key}: {stale}");
        assert_eq!(stale["code"], "stale_revision", "{stale}");
        let (status, after) = o.command("settings.get", get.clone()).await;
        assert_eq!(status, StatusCode::OK, "{key}: {after}");
        assert_eq!(after, read, "{key}: stale write changed the value");
    }

    let key = "global.source_retention_limits";
    let get = json!({"params":{"key":key}});
    let (_, before) = o.command("settings.get", get.clone()).await;
    let (status, invalid) = o
        .command(
            "settings.set",
            json!({
                "operation_id":Uuid::new_v4(), "params":{
                    "expected_revision":before["revision"],
                    "key":key,"value":{"max_staging_bytes":0,"max_bundle_bytes":1}
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    assert_eq!(invalid["code"], "invalid_setting", "{invalid}");
    let (_, after) = o.command("settings.get", get.clone()).await;
    assert_eq!(after, before);
}

#[tokio::test]
async fn project_supervisor_cannot_show_or_set_any_settings_value() {
    let o = project_owner().await;
    for (key, _) in groups() {
        for name in ["settings.get", "settings.set"] {
            let mut params = json!({"key":key});
            if name == "settings.set" {
                params["value"] = json!({});
                params["expected_revision"] = json!("0");
            }
            let (status, out) = o
                .command(
                    name,
                    json!({
                        "operation_id":Uuid::new_v4(), "params":params
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{name} {key}: {out}");
            assert_eq!(out["code"], "setting_forbidden", "{out}");
        }
    }
}

#[test]
fn settings_routes_are_outside_project_supervisor_authority() {
    let project = Uuid::new_v4();
    for (_, path) in groups() {
        for method in [axum::http::Method::GET, axum::http::Method::PUT] {
            assert!(
                !aq_supervisor_control::owner::names_only(project, &method, path, None),
                "{method} {path}"
            );
        }
    }
}
