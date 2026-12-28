//! Settings changes re-evaluate replacements under current policy and placement.
use crate::common::native_offer::{Case, assembled, fail_and_release, poll, poll_offered, setup};
use aq_admission::control::{ControlReply, decode_reply};
use aq_server::profiled_execution::replacement::{self, Assessment};
use serde_json::{Value, json};
use uuid::Uuid;

/// The one offer of a poll, as a worker polls.
async fn offered(c: &Case) -> Uuid {
    let (status, body) = poll_offered(c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    assert_eq!(page.offers.len(), 1, "{body}");
    page.offers[0].offered.offer.binding.attempt_id
}
/// A case whose task's only attempt failed and was released, as the next poll would.
async fn failed() -> (Case, Uuid) {
    let c = setup().await;
    let predecessor = offered(&c).await;
    fail_and_release(&c, predecessor).await;
    (c, predecessor)
}
/// What `project.set` keeps: each revision's record in the binding history.
async fn record_history(c: &Case) {
    sqlx::query("INSERT INTO project_execution_binding_history(project_id,revision,record,actor_id,created_at_ms) SELECT project_id,revision,jsonb_build_object('revision',revision,'binding',binding,'validated_at_ms',validated_at_ms,'validation',binding_observation),(SELECT id FROM users ORDER BY id LIMIT 1),1 FROM project_execution_bindings WHERE project_id=$1 ON CONFLICT DO NOTHING")
        .bind(c.env.lineage.project_id)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
}
/// A `project.set` that applies `change` to the binding: its next revision, recorded.
pub(super) async fn edit(c: &Case, change: impl FnOnce(&mut Value)) -> u64 {
    let (pool, project) = (&c.env.env.pool, c.env.lineage.project_id);
    record_history(c).await;
    let mut binding: Value =
        sqlx::query_scalar("SELECT binding FROM project_execution_bindings WHERE project_id=$1")
            .bind(project)
            .fetch_one(pool)
            .await
            .unwrap();
    change(&mut binding);
    let revision: i64 = sqlx::query_scalar("UPDATE project_execution_bindings SET revision=revision+1,binding=$2 WHERE project_id=$1 RETURNING revision")
        .bind(project)
        .bind(&binding)
        .fetch_one(pool)
        .await
        .unwrap();
    record_history(c).await;
    revision as u64
}
/// What the offer path decides for the task under `revision`.
async fn assess(c: &Case, revision: u64) -> Assessment {
    let state = &c.env.env.state;
    let now = (state.clock)().timestamp_millis() as u64;
    let task = c.env.lineage.task_id;
    (replacement::assess_task_for_revision(state, task, now, revision).await).unwrap()
}
fn replaces(assessment: &Assessment, predecessor: Uuid) -> bool {
    matches!(assessment, Assessment::Replace(r) if r.predecessor == predecessor)
}
/// The source export request `attempt` was launched with.
async fn export(c: &Case, attempt: Uuid) -> Value {
    sqlx::query_scalar("SELECT convert_from(e.request_bytes,'UTF8')::jsonb FROM profiled_launch_source_exports x JOIN profiled_source_exports e USING(operation_id) WHERE x.attempt_id=$1")
        .bind(attempt)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}
/// `next` replaced `predecessor` from its retained commit, exported again under `revision`.
async fn continues(c: &Case, predecessor: Uuid, next: Uuid, revision: u64) {
    assert_ne!(next, predecessor);
    let (old, new) = (export(c, predecessor).await, export(c, next).await);
    assert_eq!(new["project_revision"], revision, "{new}");
    assert_eq!(new["base"], old["base"], "the retained commit");
    assert_eq!(new["source_retention_handle"], old["operation_id"], "{new}");
    for same in ["repository_id", "binding_generation", "logical_identity"] {
        assert_eq!(new[same], old[same], "{same}");
    }
    let released: Vec<Uuid> =
        sqlx::query_scalar("SELECT attempt_id FROM profiled_replacement_releases WHERE task_id=$1")
            .bind(c.env.lineage.task_id)
            .fetch_all(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(released, [predecessor], "a replacement, not a fresh start");
}

#[tokio::test]
async fn adding_a_node_lets_the_replacement_continue_from_the_retained_source() {
    let (c, predecessor) = failed().await;
    let revision = edit(&c, |b| {
        let nodes = b["allowed_node_ids"].as_array_mut().unwrap();
        nodes.push(json!(Uuid::new_v4()));
    })
    .await;
    assert!(replaces(&assess(&c, revision).await, predecessor));
    let next = offered(&c).await;
    continues(&c, predecessor, next, revision).await;
}

/// Two placement edits in a row: the replacement follows the current node list, so this node,
/// left out by the first edit and allowed again by the second, takes it only then.
#[tokio::test]
async fn successive_placement_edits_offer_the_replacement_to_the_newly_allowed_node() {
    let (c, predecessor) = failed().await;
    let other = Uuid::new_v4();
    let first = edit(&c, |b| {
        b["allowed_node_ids"] = json!([other]);
        b["allow_enrolled_nodes"] = json!(false);
        b["allowed_worker_groups"] = json!([]);
    })
    .await;
    assert!(replaces(&assess(&c, first).await, predecessor));
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assembled(&c).await;
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(
        attempts, 1,
        "this node may not take it under the first edit"
    );
    let node = c.env.env.node;
    let second = edit(&c, |b| b["allowed_node_ids"] = json!([other, node])).await;
    let next = offered(&c).await;
    continues(&c, predecessor, next, second).await;
}

#[tokio::test]
async fn a_ceiling_change_mid_attempt_replaces_under_current_settings() {
    let c = setup().await;
    let predecessor = offered(&c).await;
    let revision = edit(&c, |b| {
        let wall = b["ceilings"]["wall_time_ms"].as_u64().unwrap();
        b["ceilings"]["wall_time_ms"] = json!(wall + 1);
    })
    .await;
    fail_and_release(&c, predecessor).await;
    assert!(replaces(&assess(&c, revision).await, predecessor));
    let next = offered(&c).await;
    continues(&c, predecessor, next, revision).await;
}

/// A cross-project workspace grant: what the target project's owner adds to its ceilings.
fn share(operation: &str, home: Uuid) -> Value {
    json!({"operation": operation, "scope_reference": format!("project:{home}")})
}

#[tokio::test]
async fn a_workspace_share_for_another_project_does_not_hold_the_replacement() {
    let (c, predecessor) = failed().await;
    let home = Uuid::new_v4();
    let granted = edit(&c, |b| {
        let permissions = b["ceilings"]["permissions"].as_array_mut().unwrap();
        permissions.push(share("workspace.share.read", home));
        permissions.push(share("workspace.share.request", home));
    })
    .await;
    assert!(replaces(&assess(&c, granted).await, predecessor));
    // Removing one, and adding a write grant for another project, change nothing either.
    let changed = edit(&c, |b| {
        let permissions = b["ceilings"]["permissions"].as_array_mut().unwrap();
        permissions.retain(|p| p["operation"] != "workspace.share.request");
        permissions.push(share("workspace.share.write", Uuid::new_v4()));
    })
    .await;
    assert!(replaces(&assess(&c, changed).await, predecessor));
    let next = offered(&c).await;
    continues(&c, predecessor, next, changed).await;
}

#[tokio::test]
async fn permission_changes_reassess_the_replacement() {
    let (c, predecessor) = failed().await;
    let home = Uuid::new_v4();
    // The project's own scope, another operation for another project, and a share
    // that is not scoped to a project are all part of how its tasks run.
    for permission in [
        share("workspace.share.read", c.env.lineage.project_id),
        share("task.read", home),
        json!({"operation": "workspace.share.read", "scope_reference": "task:any"}),
    ] {
        let revision = edit(&c, |b| {
            b["ceilings"]["permissions"]
                .as_array_mut()
                .unwrap()
                .push(permission.clone());
        })
        .await;
        assert!(replaces(&assess(&c, revision).await, predecessor));
    }
}

#[tokio::test]
async fn a_repository_generation_change_does_not_create_a_revision_hold() {
    let (c, predecessor) = failed().await;
    let placed = edit(&c, |b| b["allowed_node_ids"] = json!([c.env.env.node])).await;
    assert!(replaces(&assess(&c, placed).await, predecessor));
    let revision = edit(&c, |b| {
        let generation = b["repository_binding_generation"].as_u64().unwrap();
        b["repository_binding_generation"] = json!(generation + 1);
    })
    .await;
    assert!(replaces(&assess(&c, revision).await, predecessor));
    // The synthetic Git installation still serves generation one. A current
    // repository that is not verified cannot be offered; restoring it wakes
    // the task without any owner retry or fresh start.
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assembled(&c).await;
    let revision_hold: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM task_holds_current WHERE task_id=$1 AND reason='replacement_project_revision_changed')")
        .bind(c.env.lineage.task_id).fetch_one(&c.env.env.pool).await.unwrap();
    assert!(!revision_hold);

    let revision = edit(&c, |b| {
        let generation = b["repository_binding_generation"].as_u64().unwrap();
        b["repository_binding_generation"] = json!(generation - 1);
    })
    .await;
    let next = offered(&c).await;
    continues(&c, predecessor, next, revision).await;
}

#[tokio::test]
async fn additive_environment_permissions_keep_the_retained_source_with_current_placement() {
    let (c, predecessor) = failed().await;
    let prior = export(&c, predecessor).await["project_revision"]
        .as_u64()
        .unwrap();
    let revision = edit(&c, |binding| {
        binding["allowed_environments"]
            .as_array_mut()
            .unwrap()
            .push(json!("postgres17-canary@1"));
        binding["allowed_node_ids"]
            .as_array_mut()
            .unwrap()
            .push(json!(Uuid::new_v4()));
    })
    .await;
    assert!(replaces(&assess(&c, revision).await, predecessor));
    assert!(replaces(&assess(&c, prior).await, predecessor));
    let next = offered(&c).await;
    continues(&c, predecessor, next, revision).await;
}

#[tokio::test]
async fn removing_an_environment_or_editing_policy_reassesses_the_replacement() {
    let (c, predecessor) = failed().await;
    let mut original: Vec<Value> = sqlx::query_scalar::<_, Value>(
        "SELECT binding->'allowed_environments' FROM project_execution_bindings WHERE project_id=$1",
    )
    .bind(c.env.lineage.project_id)
    .fetch_one(&c.env.env.pool)
    .await.unwrap().as_array().unwrap().clone();
    original.push(json!("postgres17-canary@1"));
    let removed = edit(&c, |b| {
        b["allowed_environments"] = json!(["postgres17-canary@1"])
    })
    .await;
    assert!(replaces(&assess(&c, removed).await, predecessor));
    let refused = edit(&c, |b| {
        b["allowed_environments"] = json!(original);
        let next = b["policy"]["revision"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            + 1;
        b["policy"]["revision"] = json!(next.to_string());
    })
    .await;
    assert!(replaces(&assess(&c, refused).await, predecessor));
    assert_ne!(export(&c, predecessor).await["project_revision"], refused);
}

#[tokio::test]
async fn explicit_budget_mutations_still_refuse_a_stale_project_revision() {
    use aq_machine_control::holds::Override;
    let (c, predecessor) = failed().await;
    let revision = edit(&c, |b| {
        b["allowed_node_ids"] = json!([c.env.env.node]);
    })
    .await;
    let operation = Uuid::new_v4();
    let result = replacement::override_budget(
        &c.env.env.state,
        (c.env.lineage.project_id, c.env.lineage.task_id),
        "lineage_retry_budget_exhausted",
        Override {
            operation_id: operation,
            attempt_id: predecessor,
            hold_code: "lineage_retry_budget_exhausted".into(),
            reason: "retry requested under stale settings".into(),
            actor: "owner@localhost".into(),
            recorded_at_ms: (c.env.env.state.clock)().timestamp_millis(),
            spent_microunits: None,
        },
        revision - 1,
    )
    .await;
    assert!(
        matches!(result, Err(aq_server::error::AppError::Conflict(reason)) if reason == "project_revision_changed")
    );
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task_limit_overrides WHERE operation_id=$1)",
    )
    .bind(operation)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert!(!recorded);
    assert!(replaces(&assess(&c, revision).await, predecessor));
}

#[tokio::test]
async fn settings_races_do_not_persist_source_readiness_holds() {
    use aq_role_settings::refusals::{self, OfferRefusal, RefusedTask, SourceFailure};
    let (c, predecessor) = failed().await;
    let revision = edit(&c, |_| {}).await;
    for reason in [SourceFailure::BindingChanged, SourceFailure::PolicyChanged] {
        refusals::record(
            &c.env.env.pool,
            RefusedTask {
                task: c.env.lineage.task_id,
                project: c.env.lineage.project_id,
            },
            &OfferRefusal::SourceObservation {
                reason,
                claim_id: None,
                stage: None,
                git_operation_id: None,
                git_refusal: None,
                retained_source: None,
            },
            (c.env.env.state.clock)().timestamp_millis(),
        )
        .await;
        assert!(
            refusals::shown(&c.env.env.pool, c.env.lineage.task_id)
                .await
                .is_none()
        );
    }
    let next = offered(&c).await;
    continues(&c, predecessor, next, revision).await;
}
