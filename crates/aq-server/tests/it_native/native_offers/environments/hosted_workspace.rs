use super::{
    super::handoff::{workspace_plan, workspace_refused, workspace_successor},
    TEMPLATE, definition_of, on_web, ready, republish,
};
use crate::common::{
    native_offer::{self, Case},
    roles, selection,
};
use aq_project_policy::USE_WORKSPACE_DEFAULTS;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

const ENVIRONMENT: &str = "postgres17-canary@2";
const HOLD: &str = "hosted_workspace_capacity_unavailable";

#[test]
fn aq_server_is_opted_in_by_default() {
    let config: aq_project_policy::ProjectConfig =
        serde_json::from_value(json!({"worker_groups":{}})).unwrap();
    assert_eq!(
        config.hosted_git_postgres_projects,
        [uuid::uuid!("a22afccc-d61a-5f77-aef8-9fd73311c68a")]
    );
}

fn opt_in(c: &mut Case) {
    Arc::make_mut(&mut c.env.env.state.config)
        .projects
        .hosted_git_postgres_projects
        .push(c.env.lineage.project_id);
}

async fn setup() -> Case {
    let mut c = native_offer::setup_hosted_workspace().await;
    on_web(&mut c).await;
    let (node, boot, project) = (
        c.request.identity.node_id,
        c.request.identity.boot_id,
        c.env.lineage.project_id,
    );
    opt_in(&mut c);
    let config = Arc::make_mut(&mut c.env.env.state.config);
    config.projects.hosted_git_postgres_nodes.insert(node, boot);
    config.delivery = Some(aq_delivery::github::DeliveryConfig {
        project_allowlist: [project].into(),
        git_http_socket: Some(c.env.env._dir.path().join("git-http.sock")),
        ..Default::default()
    });
    let env = &mut c.env.env;
    env.body["allowed_environments"] = json!([roles::ENVIRONMENT, ENVIRONMENT]);
    env.body["default_environment"] = json!(roles::ENVIRONMENT);
    let (status, body) = selection::call(
        &env.app,
        &selection::path(),
        Some(json!({"operation_id":Uuid::new_v4(),"expected_revision":4,"binding":env.body})),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    roles::save(
        &env.pool,
        c.env.actor,
        aq_profiles::roles::Kind::Execution,
        "sandbox",
        &roles::execution(8192).replace("confinement: native", "confinement: container"),
    )
    .await;
    sqlx::query(
        "UPDATE environment_versions SET environment_id='postgres17-canary',version='2',
         provides='[\"postgres\"]',platform_text='PostgreSQL 17 sandbox'
         WHERE environment_id='example.web'",
    )
    .execute(&env.pool)
    .await
    .unwrap();
    c
}

#[tokio::test]
async fn a_project_default_seals_git_and_postgres_before_admission() {
    let mut c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    let offer = workspace_successor(&mut c).await;
    assert!(offer.workspace_required);
    assert_eq!(
        offer.native.offered.offer.manifest.harness.environment,
        definition_of(&c).await
    );
    let attempt = offer.native.offered.offer.binding.attempt_id;
    let plan = json!({"workspaces":[],"read_only_git":true,"services":[{"service":"postgres"}]});
    assert_eq!(workspace_plan(&c, attempt).await, plan);
    let needs: Value = sqlx::query_scalar(
        "SELECT scope->'task_needs' FROM task_workspace_offer_fences WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(needs, json!([{"service":"postgres"}]));
    let has_git: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM delivery_git_grants WHERE attempt_id=$1)")
            .bind(attempt)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert!(has_git);
    let replay = workspace_successor(&mut c).await;
    assert_eq!(replay.native.offered.offer.binding.attempt_id, attempt);
    assert_eq!(workspace_plan(&c, attempt).await, plan);
}

#[tokio::test]
async fn a_task_can_opt_out_of_the_project_workspace_default() {
    let mut c = native_offer::setup().await;
    opt_in(&mut c);
    *c.metadata.lock().unwrap() = json!({USE_WORKSPACE_DEFAULTS: false});
    let offer = workspace_successor(&mut c).await;
    assert!(!offer.workspace_required);
    assert_eq!(
        offer
            .native
            .offered
            .offer
            .manifest
            .harness
            .environment
            .id
            .as_str(),
        roles::ENVIRONMENT
    );
}

#[tokio::test]
async fn a_project_default_holds_without_same_boot_postgres_capacity() {
    let mut c = setup().await;
    ready(&c, json!([TEMPLATE])).await;
    republish(&c).await;
    // The exact definition is in the inventory, but the ready report is stale.
    sqlx::query("UPDATE environment_ready SET boot_id=$1")
        .bind(Uuid::new_v4())
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    let reason = workspace_refused(&mut c, HOLD).await;
    assert!(
        reason["message"]
            .as_str()
            .unwrap()
            .contains("PostgreSQL 17")
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_launches")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}
