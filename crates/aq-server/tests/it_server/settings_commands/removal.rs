//! S8: retired commands disappear while creation and dashboard REST survive.
use super::*;
use crate::settings_deprecation::REMOVED;

#[tokio::test]
async fn retired_names_are_unknown_for_owner_and_supervisors() {
    let f = Fixture::new().await;
    let global = supervisor_token(&f.state, &f.pool, None).await;
    let project_id = f.project("standard-high").await;
    let project = supervisor_token(&f.state, &f.pool, Some(project_id)).await;
    let published = aq_server::commands::document();
    for token in [None, Some(global.as_str()), Some(project.as_str())] {
        let (status, discovery) = f
            .request(token, "GET", "/api/v1/commands?all=true", Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK, "{discovery}");
        for name in REMOVED {
            for catalog in [&discovery, &published] {
                for field in ["commands", "unavailable"] {
                    if let Some(entries) = catalog[field].as_array() {
                        assert!(entries.iter().all(|c| c["name"] != *name), "{name}");
                    }
                }
            }
            assert_refusal(
                f.request(
                    token,
                    "POST",
                    &format!("/api/v1/commands/{name}"),
                    json!({"params":{}}),
                )
                .await,
                StatusCode::NOT_FOUND,
                "unknown_command",
            );
        }
    }
}

#[tokio::test]
async fn project_set_creates_and_refuses_edits_while_rest_can_edit() {
    let env = crate::common::selection::setup(false).await;
    let project = env.body["project_id"].as_str().unwrap();
    let create = json!({"operation_id":Uuid::new_v4(),"params":{
        "project_id":project,"expected_revision":0,"binding":env.body
    }});
    let (status, first) = crate::common::selection::call(
        &env.app,
        "/api/v1/commands/project.set",
        Some(create.clone()),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, replay) = crate::common::selection::call(
        &env.app,
        "/api/v1/commands/project.set",
        Some(create),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(first, replay);
    let revision: i64 =
        sqlx::query_scalar("SELECT revision FROM project_execution_bindings WHERE project_id=$1")
            .bind(Uuid::parse_str(project).unwrap())
            .fetch_one(&env.pool)
            .await
            .unwrap();
    let mut binding = env.body.clone();
    binding["name"] = json!("Changed through REST");
    let edit = json!({"operation_id":Uuid::new_v4(),"params":{
        "project_id":project,"expected_revision":revision,"binding":binding
    }});
    let refused = assert_refusal(
        crate::common::selection::call(
            &env.app,
            "/api/v1/commands/project.set",
            Some(edit),
            "owner@localhost",
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_request",
    );
    assert!(
        refused
            .to_string()
            .contains("settings.set project.<id>.binding"),
        "{refused}"
    );
    let (status, saved) = crate::common::selection::call(
        &env.app,
        &format!("/api/projects/{project}"),
        Some(json!({
            "operation_id":Uuid::new_v4(),"expected_revision":revision,"binding":binding
        })),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let name: String = sqlx::query_scalar(
        "SELECT binding->>'name' FROM project_execution_bindings WHERE project_id=$1",
    )
    .bind(Uuid::parse_str(project).unwrap())
    .fetch_one(&env.pool)
    .await
    .unwrap();
    assert_eq!(name, "Changed through REST");
}
