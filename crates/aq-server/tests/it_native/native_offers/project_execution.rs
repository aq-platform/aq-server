use crate::common::{
    native_offer::{Case, accept, acceptance, assembled, poll, setup, setup_projects},
    selection::call,
    supervisor::{supervised, supervisor_token},
};
use aq_admission::{control::ControlReply, startup::NativeOffer};
use aq_server::{
    build_admin_router, build_worker_router,
    profiled_execution::{config::ProjectPolicy, policies},
    terminal::{
        config::Loaded,
        protection::{KeyFile, Keyring, ProtectionConfig},
    },
};
use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, sync::Arc};
use uuid::Uuid;

const COMMAND: &str = "project.execution.set";

fn install_terminal_config(case: &mut Case) {
    let path = case
        .env
        .env
        ._dir
        .path()
        .join("project-execution-terminal-key");
    std::fs::write(&path, [41u8; 32]).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let config = Arc::make_mut(&mut case.env.env.state.config);
    config.terminals = Some(Arc::new(Loaded {
        keyring: Keyring::load(&ProtectionConfig {
            active_key_id: "project-execution-test".into(),
            keys: vec![KeyFile {
                id: "project-execution-test".into(),
                file: path,
            }],
        })
        .unwrap(),
        epoch_input: false,
        runtime_id: Uuid::new_v4(),
        runtime: Default::default(),
    }));
}

async fn remove_vault_entry(case: &mut Case, project: Uuid) -> ProjectPolicy {
    let state = &mut case.env.env.state;
    let vault = Arc::make_mut(
        Arc::make_mut(&mut state.config)
            .profiled_execution
            .as_mut()
            .unwrap(),
    );
    let position = vault
        .projects
        .iter()
        .position(|p| p.project_id == project)
        .unwrap();
    let policy = vault.projects.remove(position);
    vault.revision += 1;
    policies::install(state).await.unwrap();
    policy
}

async fn set(app: &Router, entry: &ProjectPolicy) -> (StatusCode, Value) {
    call(
        app,
        &format!("/api/v1/commands/{COMMAND}"),
        Some(json!({"params": entry})),
        "owner@localhost",
    )
    .await
}

async fn assert_empty(case: &Case) {
    let (status, body) = poll(case).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["body"]["offers"], json!([]), "{body}");
    assembled(case).await;
}

async fn assert_manual_project(app: &Router, project: Uuid, visible: bool) {
    let (status, body) = call(app, "/api/manual-agents", None, "owner@localhost").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == json!(project)),
        visible,
        "{body}"
    );
}

async fn first_offer(case: &Case) -> NativeOffer {
    let (status, first) = poll(case).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assembled(case).await;
    let (status, body) = poll(case).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ControlReply::Poll(mut page) = serde_json::from_value(body).unwrap() else {
        panic!("expected a poll page");
    };
    assert_eq!(page.offers.len(), 1, "worker received no offer");
    page.offers.remove(0)
}

#[tokio::test]
async fn a_stored_entry_lets_a_new_project_take_work_without_restart() {
    let mut case = setup().await;
    install_terminal_config(&mut case);
    let project = case.env.lineage.project_id;
    let entry = remove_vault_entry(&mut case, project).await;
    let app = build_admin_router(case.env.env.state.clone());
    assert_empty(&case).await;
    assert_manual_project(&app, project, false).await;
    let (status, body) = set(&app, &entry).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_manual_project(&app, project, true).await;
    let offer = first_offer(&case).await;
    assert_eq!(offer.offered.lifecycle_binding.project_id, project);
    accept(&case, &acceptance(&case, &offer)).await;
}

#[tokio::test]
async fn a_stored_entry_overrides_the_vault_entry() {
    let mut case = setup().await;
    install_terminal_config(&mut case);
    let state = &case.env.env.state;
    let mut entry = state.config.profiled_execution.as_ref().unwrap().projects[0].clone();
    let app = build_admin_router(state.clone());
    assert_manual_project(&app, entry.project_id, true).await;
    entry.enabled = false;
    let (status, body) = set(&app, &entry).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_empty(&case).await;
    assert_manual_project(&app, entry.project_id, false).await;
    let launch = format!(
        "/api/manual-agents/workers/{}/projects/{}",
        case.env.env.node, entry.project_id
    );
    let (status, body) = call(
        &app,
        &launch,
        Some(json!({"operation_id": Uuid::new_v4()})),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["message"], "Worker source setup is incomplete");
    // Re-enabling the same entry takes effect on the same server.
    entry.enabled = true;
    let (status, body) = set(&app, &entry).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        first_offer(&case)
            .await
            .offered
            .lifecycle_binding
            .project_id,
        entry.project_id
    );
}

#[tokio::test]
async fn adding_an_entry_does_not_change_another_projects_artifact() {
    let project = Uuid::new_v4();
    let mut case = setup_projects(Some(aq_selection::TaskLineage {
        project_id: project,
        workspace_id: Uuid::new_v4(),
        task_id: Uuid::new_v4(),
    }))
    .await;
    install_terminal_config(&mut case);
    let mut entry = remove_vault_entry(&mut case, project).await;
    let original = first_offer(&case).await;
    let state = &case.env.env.state;
    let pool = &case.env.env.pool;
    let other = case.env.lineage.project_id;
    let original_digest: String = sqlx::query_scalar(
        "SELECT policy_digest FROM admission_source_policies WHERE project_id=$1",
    )
    .bind(other)
    .fetch_one(pool)
    .await
    .unwrap();
    let token = supervisor_token(state, pool, None).await;
    let machine = build_worker_router(state.clone());
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE role='owner'")
        .fetch_one(pool)
        .await
        .unwrap();
    let writer = aq_role_settings::Writer::new(pool, owner, (state.clock)().timestamp_millis());
    let settings = aq_role_settings::settings(pool).await.unwrap();
    let mut limits = settings.limits;
    assert_eq!(limits.profiled_projects, 128);
    limits.profiled_projects = 1;
    let lowered = aq_role_settings::save_limits(
        writer.edit(settings.limits_revision, Uuid::new_v4()),
        &limits,
    )
    .await
    .unwrap();
    let (status, body) = supervised(&machine, &token, COMMAND, json!(entry)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    limits.profiled_projects = 128;
    aq_role_settings::save_limits(writer.edit(lowered.revision, Uuid::new_v4()), &limits)
        .await
        .unwrap();
    for priority in [-1, 5] {
        entry.priority = priority;
        let (status, body) = supervised(&machine, &token, COMMAND, json!(entry)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = supervised(&machine, &token, COMMAND, json!(entry)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revision: i64 =
        sqlx::query_scalar("SELECT revision FROM project_execution_entries WHERE project_id=$1")
            .bind(project)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        revision, 2,
        "an identical retry preserves the artifact revision"
    );
    policies::install(state).await.unwrap();
    let current_digest: String = sqlx::query_scalar(
        "SELECT policy_digest FROM admission_source_policies WHERE project_id=$1",
    )
    .bind(other)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(current_digest, original_digest);
    // The published offer still passes all of the original authority fences.
    accept(&case, &acceptance(&case, &original)).await;
}

#[tokio::test]
async fn a_project_supervisor_cannot_set_execution_config() {
    let case = setup().await;
    let state = &case.env.env.state;
    let mut entry = state.config.profiled_execution.as_ref().unwrap().projects[0].clone();
    entry.enabled = false;
    let token = supervisor_token(state, &case.env.env.pool, Some(entry.project_id)).await;
    let app = build_worker_router(state.clone());
    let (status, body) = supervised(&app, &token, COMMAND, json!(entry)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}
