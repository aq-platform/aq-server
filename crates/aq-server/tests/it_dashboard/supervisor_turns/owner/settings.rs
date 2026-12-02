//! Settings commands are global authority and retain the HTTP write contract.
use super::*;

fn groups() -> Vec<(&'static str, &'static str)> {
    aq_server::commands::registry()
        .commands()
        .iter()
        .filter_map(|command| {
            command
                .name
                .strip_prefix("settings.")?
                .strip_suffix(".show")?;
            Some((command.name, command.owner.unwrap().path))
        })
        .collect()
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
    for (show, path) in groups() {
        let (status, value) = o.command(show, json!({"params":{}})).await;
        assert_eq!(status, StatusCode::OK, "{show}: {value}");
        let (_, direct) = call(&o.owner, "GET", path, As::Owner { csrf: false }, None).await;
        assert_eq!(value, direct, "{show}");
        let set = show.replace(".show", ".set");
        let mut params = value.clone();
        params.as_object_mut().unwrap().remove("revision");
        params["expected_revision"] = value["revision"].clone();
        let (status, saved) = o
            .command(
                &set,
                json!({
                    "operation_id":Uuid::new_v4(), "params":params
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{set}: {saved}");
        let (status, read) = o.command(show, json!({"params":{}})).await;
        assert_eq!(status, StatusCode::OK, "{show}: {read}");
        let mut expected = value.clone();
        expected["revision"] = saved["revision"].clone();
        assert_ne!(expected["revision"], value["revision"], "{set}");
        assert_eq!(read, expected, "{set}");
        let (status, stale) = o
            .command(
                &set,
                json!({
                    "operation_id":Uuid::new_v4(), "params":params
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{set}: {stale}");
        let (status, after) = o.command(show, json!({"params":{}})).await;
        assert_eq!(status, StatusCode::OK, "{show}: {after}");
        assert_eq!(after, read, "{set}: stale write changed the value");
    }

    let show = "settings.source_retention_limits.show";
    let (_, before) = o.command(show, json!({"params":{}})).await;
    let (status, invalid) = o
        .command(
            "settings.source_retention_limits.set",
            json!({
                "operation_id":Uuid::new_v4(), "params":{
                    "expected_revision":before["revision"],
                    "limits":{"max_staging_bytes":0,"max_bundle_bytes":1}
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    let (_, after) = o.command(show, json!({"params":{}})).await;
    assert_eq!(after, before);
}

#[tokio::test]
async fn project_supervisor_cannot_show_or_set_any_settings_value() {
    let o = project_owner().await;
    for (show, _) in groups() {
        for name in [show.to_owned(), show.replace(".show", ".set")] {
            let (status, out) = o
                .command(
                    &name,
                    json!({
                        "operation_id":Uuid::new_v4(), "params":{}
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {out}");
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
