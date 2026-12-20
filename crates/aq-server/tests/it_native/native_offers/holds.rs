//! R6 (lessons W83, W87): a ready task the offer path does not offer for good (here the catalog
//! retry policy's `max_attempts` is used up) is held visibly: the hold is recorded on the task
//! once, named in exactly one system comment, shown in the task's work view and counted by the
//! swarm read (one shared definition), and the node takes other work. The hold clears when the
//! task gets a new attempt or is closed. The actual mounted poll, publication and human work
//! route run; the failure owner facts are synthetic (`fail_and_release`).
use crate::common::native_offer::{
    self, Case, fail_and_release, pin_policy, poll, poll_offered, setup,
};
use aq_admission::control::{ControlReply, decode_reply};
use aq_machine_control::holds::{self, Decision, Successor};
use http_body_util::BodyExt;
use serde_json::Value;
use std::sync::atomic::Ordering;
use tower::ServiceExt;
use uuid::Uuid;

/// The task's work view (`GET /api/human/projects/{p}/tasks/{t}/work`), checked against the
/// human-graph-1 schema.
pub(super) async fn work(c: &Case, task: Uuid) -> Value {
    let state = &c.env.env.state;
    let project = c.env.lineage.project_id;
    let app = aq_server::agent_access::human::routes(state).with_state(state.clone());
    let res = app
        .oneshot(
            axum::http::Request::get(format!("/api/human/projects/{project}/tasks/{task}/work"))
                .header("x-aq-dev-email", "owner@localhost")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let body: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, 200, "{body}");
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../../protocol/human-graph/v1/schema.json"
    ))
    .unwrap();
    assert!(
        aq_agent_api::check(&schema, &schema, &body),
        "schema: {body}"
    );
    body["data"]["readiness"].clone()
}
/// The `task_held` reason code in a work view's readiness, if any.
pub(super) fn held_reason(readiness: &Value) -> Option<String> {
    (readiness["reasons"].as_array().unwrap().iter())
        .find(|r| r["code"] == "task_held")
        .map(|r| r["hold_reason"].as_str().unwrap().to_owned())
}
/// What the swarm read counts for the case's project.
pub(super) async fn swarm(c: &Case) -> Vec<(Uuid, String, i64)> {
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    holds::counts(&mut conn, &[c.env.lineage.project_id])
        .await
        .unwrap()
}
/// W83: on the same data the swarm count equals the tasks whose work view shows a hold.
pub(super) async fn agree(c: &Case, tasks: &[Uuid]) -> i64 {
    let mut viewed = 0;
    for task in tasks {
        viewed += i64::from(held_reason(&work(c, *task).await).is_some());
    }
    let counted: i64 = swarm(c).await.iter().map(|(_, _, n)| n).sum();
    assert_eq!(counted, viewed, "the swarm counts what the task views show");
    counted
}
/// System comments on `task`.
pub(super) async fn system_comments(c: &Case, task: Uuid) -> Vec<(Uuid, String)> {
    sqlx::query_as(
        "SELECT comment_id,body FROM task_comments WHERE task_id=$1 AND author_kind='system' ORDER BY created_at",
    )
    .bind(task)
    .fetch_all(&c.env.env.pool)
    .await
    .unwrap()
}
/// Every hold row of `task` (reason, comment id, commented, cleared by).
pub(super) async fn hold_rows(c: &Case, task: Uuid) -> Vec<(String, Uuid, bool, Option<String>)> {
    sqlx::query_as(
        "SELECT reason,comment_id,commented,cleared_by FROM task_holds WHERE task_id=$1 ORDER BY held_at,comment_id",
    )
    .bind(task)
    .fetch_all(&c.env.env.pool)
    .await
    .unwrap()
}
pub(super) fn offered_tasks(body: &Value) -> Vec<Uuid> {
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(body).unwrap()).unwrap() else {
        panic!("{body}")
    };
    (page.offers.iter())
        .map(|o| o.offered.offer.manifest.bindings.task_id)
        .collect()
}
/// A case whose task's only attempt failed (attempt count 1) and was released, unless a budget
/// holds the task.
pub(super) async fn failed_once(max_attempts: Option<u32>) -> (Case, Uuid) {
    let mut c = setup().await;
    if let Some(n) = max_attempts {
        pin_policy(&mut c, |p| p.max_attempts = n).await;
    }
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    let predecessor = page.offers.remove(0).offered.offer.binding.attempt_id;
    fail_and_release(&c, predecessor).await;
    (c, predecessor)
}
fn decision(c: &Case, reason: &'static str, seen: i32) -> Option<Decision<'static>> {
    Some(Decision {
        project: c.env.lineage.project_id,
        task: c.env.lineage.task_id,
        reason,
        seen,
        attempt: None,
    })
}

#[tokio::test]
async fn a_task_past_its_policy_max_attempts_is_held_visibly_once_and_other_work_is_offered() {
    let (c, predecessor) = failed_once(Some(1)).await;
    let (task, second) = (c.env.lineage.task_id, c.second_task);
    // Before the decision: no hold, no comment, and the work view names none.
    assert_eq!(held_reason(&work(&c, task).await), None);
    assert!(hold_rows(&c, task).await.is_empty(), "nothing is held yet");
    // A refusal that is only a wait records nothing.
    let (pool, at) = (c.env.env.pool.clone(), (c.env.env.state.clock)());
    let wait = decision(&c, "replacement_prior_execution_uncertain", 1);
    holds::hold(&pool, wait, at).await;
    assert!(hold_rows(&c, task).await.is_empty(), "a wait is not a hold");

    // The decision, made by the actual poll, twice (a replay): no offer, one hold, one comment.
    for _ in 0..2 {
        let (status, body) = poll(&c).await;
        native_offer::assembled(&c).await;
        assert_eq!(status, 200, "{body}");
        assert!(offered_tasks(&body).is_empty(), "{body}");
    }
    let rows = hold_rows(&c, task).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (reason, comment_id, commented, cleared) = &rows[0];
    assert_eq!(reason, "lineage_retry_budget_exhausted");
    assert!(*commented && cleared.is_none());
    assert_eq!(*comment_id, Uuid::new_v5(&task, b"aq.task-hold/1/0"));
    let comments = system_comments(&c, task).await;
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert_eq!(comments[0].0, *comment_id);
    assert!(
        comments[0].1.contains(
            "its retry budget is exhausted (hold reason: lineage_retry_budget_exhausted)"
        ),
        "{comments:?}"
    );
    // Replaying the decision directly records and posts nothing more.
    let again = decision(&c, "lineage_retry_budget_exhausted", 1);
    holds::hold(&pool, again, at).await;
    let mut conn = pool.acquire().await.unwrap();
    let other = decision(&c, "lineage_cost_budget_exhausted", 1).unwrap();
    let noted = holds::note(&mut conn, &other, None, at).await.unwrap();
    assert_eq!(noted, None, "one hold per attempt history");
    drop(conn);
    assert_eq!(system_comments(&c, task).await.len(), 1);
    assert_eq!(hold_rows(&c, task).await.len(), 1);

    // The task's work view shows the hold as recorded; the swarm counts the same.
    let readiness = work(&c, task).await;
    assert_eq!(readiness["state"], "held", "{readiness}");
    let reason = (readiness["reasons"].as_array().unwrap().iter())
        .find(|r| r["code"] == "task_held")
        .unwrap_or_else(|| panic!("{readiness}"));
    assert_eq!(reason["hold_reason"], "lineage_retry_budget_exhausted");
    assert_eq!(reason["attempt_id"], serde_json::json!(predecessor));
    assert_eq!(readiness["recovery"]["owner"], "project_supervisor");
    assert_eq!(readiness["recovery"]["action"], "inspect_retry_exhaustion");
    let project = c.env.lineage.project_id;
    assert_eq!(
        swarm(&c).await,
        [(project, "lineage_retry_budget_exhausted".to_owned(), 1)]
    );
    let mut conn = pool.acquire().await.unwrap();
    let elsewhere = holds::counts(&mut conn, &[Uuid::new_v4()]).await.unwrap();
    assert!(elsewhere.is_empty(), "another project has none");
    drop(conn);

    // The node takes the other ready task; the held one is never offered.
    c.mode.store(7, Ordering::SeqCst);
    let (status, body) = native_offer::poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered_tasks(&body), [second], "{body}");
    assert_eq!(system_comments(&c, task).await.len(), 1);
    assert_eq!(agree(&c, &[task, second]).await, 1);

    // The sweep keeps the hold of an active task and clears it once Graph has it closed.
    let tasks = &c.env.env.state.agent_access;
    assert_eq!(holds::sweep(&pool, tasks, at).await.unwrap(), 0);
    assert_eq!(agree(&c, &[task, second]).await, 1, "still held");
    c.mode.store(8, Ordering::SeqCst);
    assert_eq!(holds::sweep(&pool, tasks, at).await.unwrap(), 1);
    assert_eq!(
        hold_rows(&c, task).await[0].3.as_deref(),
        Some("task_closed")
    );
    assert!(swarm(&c).await.is_empty(), "a closed task is not held");
    assert_eq!(held_reason(&work(&c, task).await), None);
    c.mode.store(0, Ordering::SeqCst);
    assert_eq!(
        agree(&c, &[task]).await,
        0,
        "the view agrees once it is open again"
    );
}

#[tokio::test]
async fn uncertain_effects_receive_due_recovery_without_restarting_the_worker() {
    use aq_server::profiled_execution::{expiry::check_attempt_recovery, replacement};
    use serde_json::json;
    use std::sync::{Arc, atomic::AtomicI64};

    let mut c = setup().await;
    super::node_slots::register(&c, 2, None).await;
    let offer = super::node_slots::offered(&c, 1).await;
    let attempt = offer.offered.offer.binding.attempt_id;
    let task = c.env.lineage.task_id;
    native_offer::fail(&c, attempt).await;
    let clock = Arc::new(AtomicI64::new((c.env.env.state.clock)().timestamp_millis()));
    c.env.env.state.clock = {
        let clock = clock.clone();
        Arc::new(move || {
            chrono::DateTime::from_timestamp_millis(clock.load(Ordering::SeqCst)).unwrap()
        })
    };
    let state = &c.env.env.state;
    let pool = &c.env.env.pool;
    let project_revision: i64 =
        sqlx::query_scalar("SELECT revision FROM project_execution_bindings WHERE project_id=$1")
            .bind(c.env.lineage.project_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let (guardian_id, launch_id, reservation_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let set_effects = |effects: Value| async move {
        // Seed the stopped attempt owner's evidence at the replacement boundary.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE profiled_authority_hot
                 SET state=jsonb_set(jsonb_set(state,'{effects}',$2),'{owner}',$3),
                     record_revision=record_revision+1 WHERE attempt_id=$1",
        )
        .bind(attempt)
        .bind(effects)
        .bind(json!({"guardian_id":guardian_id,"launch_id":launch_id,"reservation_id":reservation_id}))
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    };
    set_effects(json!({"kind":"unknown"})).await;
    let assessment = || {
        replacement::assess_task_for_revision(
            state,
            task,
            clock.load(Ordering::SeqCst) as u64,
            project_revision as u64,
        )
    };
    let attempts = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(task)
            .fetch_one(pool)
            .await
            .unwrap()
    };
    let notices = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM mailbox_operations
            WHERE response->>'contract'='internal-work-supervisor-notice-1'",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    };

    c.mode.store(7, Ordering::SeqCst);
    let independent = super::node_slots::offered(&c, 2).await;
    assert_eq!(
        independent.offered.offer.manifest.bindings.task_id,
        c.second_task
    );
    assert_eq!(attempts().await, 1);
    check_attempt_recovery(state).await.unwrap();
    let readiness = work(&c, task).await;
    assert_eq!(readiness["state"], "held");
    assert_eq!(readiness["recovery"]["owner"], "aq_worker");
    assert_eq!(readiness["recovery"]["action"], "reconcile_worker_effects");
    assert!(readiness["recovery"].get("owner_decision").is_none());
    assert_eq!(notices().await, 1);
    let first_due = chrono::DateTime::parse_from_rfc3339(
        readiness["recovery"]["next_check_at"].as_str().unwrap(),
    )
    .unwrap()
    .timestamp_millis();
    assert!(first_due > clock.load(Ordering::SeqCst));
    for at in [first_due - 1, first_due, first_due] {
        clock.store(at, Ordering::SeqCst);
        check_attempt_recovery(state).await.unwrap();
        assert_eq!(
            assessment().await.unwrap().blocked(),
            Some("replacement_effects_unreconciled")
        );
        assert!(holds_claim(&c, attempt).await);
        assert_eq!(attempts().await, 1);
        assert_eq!(notices().await, 1);
    }
    let (checked, next): (i64, i64) = sqlx::query_as(
        "SELECT last_checked_at_ms,next_check_at_ms FROM task_attempt_recovery WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(checked, first_due, "the fake clock made the inspection due");
    assert!(next > first_due);

    // The existing receipt gate is the only way this effect becomes quiescent.
    let receipt = crate::common::profiled::artifact(
        &format!("aq.replacement-effects/{attempt}"),
        &serde_json::to_vec(&(task, project_revision, &offer.offered.offer.binding)).unwrap(),
    );
    set_effects(json!({"kind":"quiescent","receipt":receipt})).await;
    clock.store(next, Ordering::SeqCst);
    check_attempt_recovery(state).await.unwrap();
    let replacement = assessment().await.unwrap();
    let replacement = replacement
        .replacement()
        .expect("verified effects permit replacement");
    assert_eq!(replacement.effect_reconciliation_receipt, receipt);
    assert_eq!(replacement.predecessor, attempt);
    assert!(holds_claim(&c, attempt).await);
    assert!(work(&c, task).await.get("recovery").is_none());
    assert_eq!(attempts().await, 1);
}

/// Spec 0014 §5.5 (step 3a): a task whose effective role is disabled gets no
/// offer and its work view says why; other work is offered, and the task is
/// offered once the role is enabled. No hold is recorded: it is read live.
#[tokio::test]
async fn a_task_whose_role_is_disabled_gets_no_offer_and_other_work_is_offered() {
    use crate::common::save_role;
    let c = setup().await;
    let (task, second) = (c.env.lineage.task_id, c.second_task);
    let (pool, owner) = (c.env.env.pool.clone(), c.env.actor);
    *c.metadata.lock().unwrap() = serde_json::json!({"aq:role":"reviewer"});
    save_role(&pool, owner, "reviewer", "reviewer", false).await;
    for _ in 0..2 {
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assert!(offered_tasks(&body).is_empty(), "{body}");
    }
    let readiness = work(&c, task).await;
    assert_eq!(readiness["state"], "held", "{readiness}");
    assert_eq!(readiness["reasons"][0]["code"], "role_disabled");
    assert_eq!(readiness["reasons"][0]["role"], "reviewer");
    assert!(
        hold_rows(&c, task).await.is_empty(),
        "read live, not recorded"
    );
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 0, "no offer was made");
    // The node takes the other ready task, which runs as the default role.
    c.mode.store(7, Ordering::SeqCst);
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered_tasks(&body), [second], "{body}");
}
/// P64: the work view shows the task's latest poll decision with its cause.
#[tokio::test]
async fn the_work_view_shows_the_latest_poll_decision_and_its_cause() {
    let c = setup().await;
    let task = c.env.lineage.task_id;
    assert!(work(&c, task).await.get("poll_decision").is_none());
    let now = (c.env.env.state.clock)().timestamp_millis();
    let refused = (Some(task), "composition_refused", Some("node_not_eligible"));
    aq_server::test_support::write_scheduling_decisions(&c.env.env.pool, &[refused], now)
        .await
        .unwrap();
    assert_eq!(
        work(&c, task).await["poll_decision"],
        serde_json::json!({"decision":"composition_refused","cause":"node_not_eligible",
            "observed_at_ms":now}),
    );
}
/// The same task is offered when its role is enabled, and a role that does
/// not exist holds it as a disabled one does.
#[tokio::test]
async fn a_task_is_offered_once_its_role_is_enabled_and_a_missing_role_holds_it() {
    use crate::common::save_role;
    let c = setup().await;
    let task = c.env.lineage.task_id;
    let (pool, owner) = (c.env.env.pool.clone(), c.env.actor);
    *c.metadata.lock().unwrap() = serde_json::json!({"aq:role":"tester"});
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(offered_tasks(&body).is_empty(), "{body}");
    assert_eq!(work(&c, task).await["reasons"][0]["code"], "role_missing");
    save_role(&pool, owner, "developer", "tester", false).await;
    let (_, body) = poll(&c).await;
    assert!(offered_tasks(&body).is_empty(), "{body}");
    assert_eq!(work(&c, task).await["reasons"][0]["code"], "role_disabled");
    save_role(&pool, owner, "developer", "tester", true).await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered_tasks(&body), [task], "{body}");
}

/// Owner ruling 4b (2026-11-13): a task the default policy completed with no file change
/// reads as such in its work view, from the server's `no_change` settlement evidence.
#[tokio::test]
async fn a_task_completed_with_no_change_says_so_in_its_work_view() {
    let c = setup().await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    let attempt = page.offers.remove(0).offered.offer.binding.attempt_id;
    let task = c.env.lineage.task_id;
    c.mode.store(10, Ordering::SeqCst);
    let work_view = work(&c, task).await;
    assert_eq!(work_view["state"], "completed", "{work_view}");
    let flag = |view: &Value| view.get("completed_without_changes").cloned();
    assert_eq!(
        flag(&full_work(&c, task).await),
        None,
        "nothing settled yet"
    );
    // A synthetic confirmed default-policy settlement (owner trigger bypassed).
    let mut tx = c.env.env.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,evidence,operation_id,workspace_id,task_id,expected_version,expected_content_revision,payload_bytes,receipt,created_at_ms,updated_at_ms) VALUES($1,$2,'aq.settlement.default-policy@1','confirmed',$3,$4,$4,$5,1,1,'\\x7b7d','{}',1000,1000)")
        .bind(Uuid::new_v4()).bind(attempt)
        .bind(serde_json::json!({"delivery":{"policy":"required","state":"no_change"}}))
        .bind(Uuid::new_v4()).bind(task)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        flag(&full_work(&c, task).await),
        Some(serde_json::json!(true))
    );
}
/// The whole work view data of `task` (schema-checked by [`work`]).
pub(super) async fn full_work(c: &Case, task: Uuid) -> Value {
    work(c, task).await;
    let state = &c.env.env.state;
    let project = c.env.lineage.project_id;
    let app = aq_server::agent_access::human::routes(state).with_state(state.clone());
    let res = app
        .oneshot(
            axum::http::Request::get(format!("/api/human/projects/{project}/tasks/{task}/work"))
                .header("x-aq-dev-email", "owner@localhost")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    body["data"].clone()
}

/// The owner's `task.retry` dashboard action on the case's task, with the action's `reason`.
pub(super) async fn retry(
    c: &Case,
    operation: Uuid,
    reason: Option<&str>,
) -> (axum::http::StatusCode, Value) {
    retry_with(c, operation, reason, false).await
}
/// [`retry`], with the payload's `fresh` option when asked for.
pub(super) async fn retry_with(
    c: &Case,
    operation: Uuid,
    reason: Option<&str>,
    fresh: bool,
) -> (axum::http::StatusCode, Value) {
    let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
    let mut action = serde_json::json!({"operation_id":operation,"kind":"task.retry",
        "subject":{"type":"task","id":task,"revision":"1"},"expected_versions":{"task":"1"},
        "payload":{"operation_id":operation,"project_id":project,"expected_version":"1"}});
    if fresh {
        action["payload"]["fresh"] = true.into();
    }
    if let Some(reason) = reason {
        action["reason"] = reason.into();
    }
    let res = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::post("/api/v1/actions")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(action.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}
/// Owner task actions need the configured Graph mutation identity.
pub(super) async fn owner_actions(c: &mut Case) {
    let config = aq_server::agent_access::AgentAccessConfig {
        graph_url: c.graph_url.clone(),
        graph_token_file: c.env.env._dir.path().join("graph-token"),
        credential_ttl_ms: 10000,
        mutation_actor_id: Some("synthetic-owner-actions".into()),
    };
    let runtime = aq_server::agent_access::Runtime::new(&config)
        .await
        .unwrap();
    c.env.env.state.agent_access = Some(std::sync::Arc::new(runtime));
}
/// A case whose task's only attempt failed and is held by the budget `code`. Each limit is the
/// Settings value the attempt's launch pinned.
pub(super) async fn budget_held(code: &str) -> (Case, Uuid) {
    let mut c = setup().await;
    pin_policy(&mut c, |p| p.max_attempts = 1).await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    let predecessor = page.offers.remove(0).offered.offer.binding.attempt_id;
    // The failed attempt keeps its claim: B4 releases nothing while a budget holds the task.
    // The hold is recorded as the poll's decision records it (the fixture's synthetic stop
    // frees no compute, so its node cannot poll while the attempt holds the task).
    native_offer::fail(&c, predecessor).await;
    let (pool, at) = (c.env.env.pool.clone(), (c.env.env.state.clock)());
    let d = Decision {
        project: c.env.lineage.project_id,
        task: c.env.lineage.task_id,
        reason: code,
        seen: 1,
        attempt: None,
    };
    holds::hold(&pool, Some(d), at).await;
    (c, predecessor)
}

/// Owner decision 2026-11-18 (task S5): Retry on a task a budget holds is the owner's explicit
/// decision and always releases it. Until then it was refused (M2), and raising the Settings
/// limit did not help because the budget is the one the last attempt pinned. The override is
/// recorded with the owner's reason and named in the task's history, the budget starts again,
/// and the offer path's own assessment admits the next attempt.
#[tokio::test]
async fn an_owner_retry_overrides_each_budget_hold_and_records_the_reason() {
    use aq_server::profiled_execution::replacement::{self, Assessment};
    for code in ["lineage_retry_budget_exhausted"] {
        let (mut c, predecessor) = budget_held(code).await;
        let task = c.env.lineage.task_id;
        let pool = c.env.env.pool.clone();
        owner_actions(&mut c).await;
        assert_eq!(held_reason(&work(&c, task).await).as_deref(), Some(code));
        let revision = replacement::predecessor_project_revision(&pool, predecessor)
            .await
            .unwrap()
            .unwrap();
        let assess = || async {
            let state = &c.env.env.state;
            let now = (state.clock)().timestamp_millis() as u64;
            replacement::assess_task_for_revision(state, task, now, revision)
                .await
                .unwrap()
        };
        assert_eq!(assess().await, Assessment::Blocked(code));

        let operation = Uuid::new_v4();
        let (status, body) = retry(&c, operation, Some("S5 was making progress")).await;
        assert_eq!(status, 200, "{code}: {body}");
        assert_eq!(body["data"]["disposition"], "confirmed", "{code}: {body}");
        // The record: who, which hold, why. One row per operation; a replay adds none.
        let (status, replay) = retry(&c, operation, Some("S5 was making progress")).await;
        assert_eq!(status, 200, "{code}: {replay}");
        let mut conn = pool.acquire().await.unwrap();
        let recorded = holds::overrides(&mut conn, task).await.unwrap();
        drop(conn);
        assert_eq!(recorded.len(), 1, "{code}: {recorded:?}");
        let o = &recorded[0];
        assert_eq!(
            (o.operation_id, o.attempt_id, o.hold_code.as_str()),
            (operation, predecessor, code)
        );
        assert_eq!(
            (o.reason.as_str(), o.actor.as_str()),
            ("S5 was making progress", "owner@localhost")
        );
        // The task's history shows it, once.
        let comments = system_comments(&c, task).await;
        let shown: Vec<_> = (comments.iter())
            .filter(|(_, body)| body.contains("overrode this task's hold"))
            .collect();
        assert_eq!(shown.len(), 1, "{code}: {comments:?}");
        assert!(
            shown[0].1.contains(&format!("(hold reason: {code})"))
                && shown[0]
                    .1
                    .ends_with("Owner's reason: S5 was making progress"),
            "{comments:?}"
        );
        // The hold is gone, the claim is released, and the budget started again: nothing
        // before the override is charged, so the offer path's assessment admits a successor.
        assert_eq!(held_reason(&work(&c, task).await), None, "{code}");
        assert!(swarm(&c).await.is_empty(), "{code}");
        let Assessment::Replace(r) = assess().await else {
            panic!("{code}: the next offer assessment is not blocked");
        };
        assert_eq!((r.attempts_started, r.exempt_attempts), (1, 1), "{code}");
        assert_eq!((r.elapsed_ms, r.needs_release), (0, false));
        let rows = hold_rows(&c, task).await;
        assert_eq!(rows.len(), 1, "{code}: {rows:?}");
        assert!(rows[0].3.is_some(), "{code}: the hold is cleared: {rows:?}");
        let holding: bool =
            sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
                .bind(predecessor)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!holding, "{code}: the predecessor's claim is released");
        // The record cannot be changed.
        let changed = sqlx::query("UPDATE task_limit_overrides SET reason='x' WHERE task_id=$1")
            .bind(task)
            .execute(&pool)
            .await;
        assert!(changed.is_err(), "{code}: overrides are immutable");
        // The real offer path: the node polls and is offered the task again.
        let (status, body) = poll_offered(&c).await;
        assert_eq!(status, 200, "{code}: {body}");
        assert_eq!(offered_tasks(&body), [task], "{code}: {body}");
        let attempts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
                .bind(task)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, 2, "{code}: a new attempt of the task");
    }
}

#[tokio::test]
async fn a_grant_backed_retry_seals_only_its_exact_predecessors_failed_check_in_startup() {
    use aq_playbook_domain::retry_check;
    let mut c = setup().await;
    pin_policy(&mut c, |p| p.max_attempts = 1).await;
    let repository = c.env.frozen.project.binding.repository_id;
    let git_root = c
        .env
        .env
        .state
        .source_retention
        .as_ref()
        .unwrap()
        .config
        .git_root
        .clone();
    let git =
        aq_delivery::git_grant::fake::FakeGitHttp::start(&git_root, repository, "refs/heads/main")
            .await;
    let (previous, grant) = super::git_grant::granted_offer(&mut c, &git).await;
    let predecessor = previous.offered.lifecycle_binding.attempt_id;
    native_offer::fail(&c, predecessor).await;
    let result = seed_failed_check(&c, predecessor, &grant).await;

    let pool = c.env.env.pool.clone();
    let lineage = &c.env.lineage;
    let scope = (lineage.project_id, lineage.workspace_id, lineage.task_id);
    let generation = c.env.frozen.project.binding.repository_binding_generation;
    let evidence =
        |attempt| retry_check::read(&pool, scope, (repository, generation), Some(attempt));
    assert!(
        evidence(predecessor).await.is_none(),
        "the prior claim still holds"
    );
    let code = "lineage_retry_budget_exhausted";
    holds::hold(&pool, decision(&c, code, 1), (c.env.env.state.clock)()).await;
    owner_actions(&mut c).await;
    let (status, response) =
        retry(&c, Uuid::new_v4(), Some("Repair the recorded failed check")).await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["data"]["disposition"], "confirmed", "{response}");
    assert!(evidence(Uuid::new_v4()).await.is_none());
    for repo in [(Uuid::new_v4(), generation), (repository, generation + 1)] {
        assert!(
            retry_check::read(&pool, scope, repo, Some(predecessor))
                .await
                .is_none()
        );
    }
    for (head, matches) in [("2".repeat(40), false), (grant.base.clone(), true)] {
        sqlx::query("UPDATE delivery_pull_requests SET checks_log_head=$2 WHERE task_id=$1")
            .bind(scope.2)
            .bind(head)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(evidence(predecessor).await.is_some(), matches);
    }
    // A merge the queue took out for failed merge-group checks carries the
    // log as well; another merge conflict does not.
    for (note, matches) in [(None, false), (Some("merge_group_failed"), true)] {
        sqlx::query("UPDATE playbook_host_operations SET command_name='pull_request.merge',status='conflict',request=(request-'result_head'-'answer_note')||jsonb_build_object('expected_head_sha',$2::text,'answer_note',$3::text) WHERE subject_id=$1::uuid::text")
            .bind(scope.2)
            .bind(&grant.base)
            .bind(note)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(evidence(predecessor).await.is_some(), matches, "{note:?}");
    }

    let (successor, _) = super::git_grant::granted_offer(&mut c, &git).await;
    assert_ne!(successor.offered.lifecycle_binding.attempt_id, predecessor);
    let payload = super::launches::startup_text(&c, &successor).await;
    successor
        .startup
        .verify_payload(payload.as_bytes())
        .unwrap();
    assert!(payload.contains(&result.to_string()) && payload.contains(&grant.base));
    assert!(payload.contains("untrusted CI output") && payload.contains("FAILED exact check"));
    assert!(
        successor
            .offered
            .offer
            .manifest
            .context
            .references
            .iter()
            .any(|r| { r.provenance.as_str() == "aq.previous-delivery-check" && r.bytes <= 8192 })
    );
}

async fn seed_failed_check(
    c: &Case,
    attempt: Uuid,
    grant: &aq_delivery::git_grant::GitGrant,
) -> Uuid {
    let lineage = &c.env.lineage;
    let (report, namespace, operation) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut tx = c.env.env.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    // Like `fail`, this supplies synthetic stop-owner data in the fixture DB.
    let bytes = br#"{"outcome":"success"}"#.as_slice();
    sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id) VALUES($1,$2,$3,$4,$5,encode(sha256($5),'hex'),'{}'::bytea,$4)")
        .bind(report).bind(attempt).bind(c.env.env.node).bind(Uuid::new_v4()).bind(bytes).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_result_heads VALUES($1,$2)")
        .bind(attempt)
        .bind(report)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head) VALUES($1,$2,$3,$4)")
        .bind(report).bind(attempt).bind(&grant.task_ref).bind(&grant.base).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms,update_from_main) VALUES($1,$2,'returned','checks_failed',1000,false)")
        .bind(report).bind(lineage.task_id).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,checks_log_head,checks_log_tail,updated_at_ms) VALUES($1,228,'https://example.test/pr/228','open','mergeable','failed','[\"unit\"]',$2,$3,1000)")
        .bind(lineage.task_id).bind(&grant.base).bind("running unit\nFAILED exact check").execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'retry',$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(namespace).bind(lineage.workspace_id).bind(lineage.project_id).bind(c.env.actor).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'pull_request.await_checks',$4,0,$5,'failed','{}',1000,1000)")
        .bind(operation).bind(namespace).bind(operation.to_string()).bind(lineage.task_id.to_string())
        .bind(serde_json::json!({"result_ready":{"result_id":report,"attempt_id":attempt},"result_head":grant.base}))
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    report
}

/// A retry that states no reason still releases the task (the owner is never stuck), and the
/// record says that none was given.
#[tokio::test]
async fn an_owner_retry_without_a_reason_overrides_and_says_none_was_given() {
    let (mut c, _) = budget_held("lineage_retry_budget_exhausted").await;
    let task = c.env.lineage.task_id;
    owner_actions(&mut c).await;
    let (status, body) = retry(&c, Uuid::new_v4(), None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let recorded = holds::overrides(&mut conn, task).await.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].reason, "owner retry (no reason given)");
}

/// An explicit owner retry clears the quarantine, preserving the retained source
/// and the ordinary B4 replacement checks. Missing or blank reasons admit nothing.
#[tokio::test]
async fn retry_on_a_quarantined_task_requires_a_reason_and_releases_once() {
    let (mut c, predecessor) = budget_held("lineage_retry_budget_exhausted").await;
    let task = c.env.lineage.task_id;
    owner_actions(&mut c).await;
    let pool = &c.env.env.pool;
    sqlx::query("INSERT INTO stall_quarantines(attempt_id,lineage_id,reason,escalation,held,action_id,created_at_ms) VALUES($1,$2,'test quarantine','owner','{}',$3,1)")
        .bind(predecessor).bind(task).bind(Uuid::new_v4()).execute(pool).await.unwrap();
    for reason in [None, Some("  ")] {
        let (status, body) = retry(&c, Uuid::new_v4(), reason).await;
        assert_eq!(status, 422, "{body}");
        assert_eq!(body["code"], "stall_quarantined");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("explicit reason")
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM dashboard_operations WHERE kind='task.retry'"
        )
        .fetch_one(pool)
        .await
        .unwrap(),
        0
    );
    let operation = Uuid::new_v4();
    for _ in 0..2 {
        let (status, body) = retry(&c, operation, Some("observation gap repaired")).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    }
    assert!(!holds_claim(&c, predecessor).await);
    let mut conn = pool.acquire().await.unwrap();
    let recorded = holds::overrides(&mut conn, task).await.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].hold_code, "stall_quarantined");
    assert_eq!(recorded[0].reason, "observation gap repaired");
    assert!(
        !aq_profiled_state::replacement_sql::lineage_quarantined(&mut conn, task)
            .await
            .unwrap()
    );
    drop(conn);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM stall_quarantines")
            .fetch_one(pool)
            .await
            .unwrap(),
        1,
        "quarantine evidence is retained"
    );
    // A later quarantine is not cleared by the old approval.
    sqlx::query("UPDATE stall_quarantines SET created_at_ms=$2 WHERE attempt_id=$1")
        .bind(predecessor)
        .bind(recorded[0].recorded_at_ms + 1)
        .execute(pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        aq_profiled_state::replacement_sql::lineage_quarantined(&mut conn, task)
            .await
            .unwrap()
    );
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn global_supervisor_can_retry_quarantine_with_a_reason() {
    let (mut c, predecessor) = budget_held("lineage_retry_budget_exhausted").await;
    owner_actions(&mut c).await;
    let (task, project, pool) = (
        c.env.lineage.task_id,
        c.env.lineage.project_id,
        &c.env.env.pool,
    );
    sqlx::query("INSERT INTO stall_quarantines(attempt_id,lineage_id,reason,escalation,held,action_id,created_at_ms) VALUES($1,$2,'test quarantine','owner','{}',$3,1)")
        .bind(predecessor).bind(task).bind(Uuid::new_v4()).execute(pool).await.unwrap();
    let token = crate::common::supervisor::supervisor_token(&c.env.env.state, pool, None).await;
    let operation = Uuid::new_v4();
    let request = serde_json::json!({"operation_id":operation,"reason":"observation gap repaired",
        "params":{"project_id":project,"task_id":task,"expected_version":"1"}});
    for _ in 0..2 {
        let body = supervisor_command(&c, &token, "task.retry", &request).await;
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    }
    assert!(!holds_claim(&c, predecessor).await);
    let mut conn = pool.acquire().await.unwrap();
    let recorded = holds::overrides(&mut conn, task).await.unwrap();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].operation_id, operation);
    assert_eq!(recorded[0].attempt_id, predecessor);
    assert_eq!(recorded[0].hold_code, "stall_quarantined");
    assert_eq!(recorded[0].reason, "observation gap repaired");
    assert!(
        !aq_profiled_state::replacement_sql::lineage_quarantined(&mut conn, task)
            .await
            .unwrap()
    );
}

/// I1, I3, M7: a hold is recorded only against the attempt count its decision saw, racing
/// recorders write one row and one comment, a lost mark is repaired without a second comment,
/// and only an explicit owner retry allows a new attempt past the hold.
#[tokio::test]
async fn hold_records_race_free_and_post_their_stored_comment_once() {
    let (c, predecessor) = failed_once(None).await;
    let (task, pool) = (c.env.lineage.task_id, c.env.env.pool.clone());
    let at = (c.env.env.state.clock)();
    // M7: eight polls race to record and post the same hold.
    let racers: Vec<_> = (0..8)
        .map(|_| {
            let (pool, d) = (
                pool.clone(),
                decision(&c, "lineage_retry_budget_exhausted", 1),
            );
            tokio::spawn(async move { holds::hold(&pool, d, at).await })
        })
        .collect();
    for r in racers {
        r.await.unwrap();
    }
    let rows = hold_rows(&c, task).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].2, "commented");
    assert_eq!(system_comments(&c, task).await.len(), 1);
    assert_eq!(agree(&c, &[task]).await, 1);

    // I3: the post succeeded but its mark was lost. The next decision, whatever its own reason,
    // posts the stored comment (a replay of the same id) and marks it, with no second comment.
    let unmark = "UPDATE task_holds SET commented=FALSE WHERE task_id=$1";
    sqlx::query(unmark).bind(task).execute(&pool).await.unwrap();
    holds::hold(&pool, decision(&c, "lineage_cost_budget_exhausted", 1), at).await;
    assert!(hold_rows(&c, task).await[0].2, "marked again");
    let comments = system_comments(&c, task).await;
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert!(
        comments[0]
            .1
            .contains("hold reason: lineage_retry_budget_exhausted")
    );
    // An id already taken by another body counts as posted too, and is marked once.
    sqlx::query(
        "UPDATE task_holds SET commented=FALSE,comment_body='AQ: another body' WHERE task_id=$1",
    )
    .bind(task)
    .execute(&pool)
    .await
    .unwrap();
    holds::hold(&pool, decision(&c, "lineage_retry_budget_exhausted", 1), at).await;
    assert!(
        hold_rows(&c, task).await[0].2,
        "an id conflict is marked posted"
    );
    assert_eq!(system_comments(&c, task).await.len(), 1);
    let mut conn = pool.acquire().await.unwrap();
    let marked = decision(&c, "lineage_retry_budget_exhausted", 1).unwrap();
    assert_eq!(
        holds::note(&mut conn, &marked, None, at).await.unwrap(),
        None
    );

    // A new attempt cannot itself authorize retrying held work.
    let refused = sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,FALSE,'{}')")
        .bind(Uuid::new_v4()).bind(task).bind(c.env.env.node).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .execute(&pool).await;
    assert!(
        matches!(refused, Err(sqlx::Error::Database(ref e)) if e.code().as_deref()==Some("23514")),
        "{refused:?}"
    );
    assert_eq!(holds::attempts(&pool, task).await, Some(1));
    assert_eq!(
        agree(&c, &[task]).await,
        1,
        "the refused insert keeps the hold"
    );

    // Record the explicit retry through the same helper as the owner command. Comment
    // posting is tested above; this fixture only needs the durable authorization.
    let authorization = holds::Override {
        operation_id: Uuid::new_v4(),
        attempt_id: predecessor,
        hold_code: "lineage_retry_budget_exhausted".into(),
        reason: "owner authorizes another attempt".into(),
        actor: "owner@localhost".into(),
        recorded_at_ms: at.timestamp_millis(),
        spent_microunits: Some(0),
    };
    holds::record_override(&mut conn, task, &authorization, at)
        .await
        .unwrap();
    assert_eq!(
        holds::overrides(&mut conn, task).await.unwrap(),
        [authorization]
    );
    assert_eq!(
        hold_rows(&c, task).await[0].3.as_deref(),
        Some("owner_override")
    );
    assert_eq!(
        agree(&c, &[task]).await,
        0,
        "explicit retry clears both reads"
    );

    // I1: B counts the task's attempts (1), node A then publishes attempt 2, then B records
    // its decision. B's decision against the old count must not recreate the hold.
    let seen = holds::attempts(&pool, task).await;
    assert_eq!(seen, Some(1));
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,FALSE,'{}')")
        .bind(Uuid::new_v4()).bind(task).bind(c.env.env.node).bind(Uuid::new_v4()).bind(Uuid::new_v4())
        .execute(&pool).await.unwrap();
    let rows = hold_rows(&c, task).await;
    assert_eq!(rows[0].3.as_deref(), Some("owner_override"), "{rows:?}");
    assert_eq!(
        agree(&c, &[task]).await,
        0,
        "the authorized attempt leaves both reads clear"
    );
    let stale = decision(&c, "lineage_retry_budget_exhausted", 1).unwrap();
    assert_eq!(
        holds::note(&mut conn, &stale, None, at).await.unwrap(),
        None
    );
    holds::hold(&pool, Some(stale), at).await;
    assert_eq!(
        hold_rows(&c, task).await.len(),
        1,
        "B's stale decision is not recorded"
    );
    // The same decision against the current count is (a positive control).
    let fresh = Decision {
        seen: 2,
        attempt: Some(predecessor),
        ..stale
    };
    holds::hold(&pool, Some(fresh), at).await;
    assert_eq!(agree(&c, &[task]).await, 1);
    assert_eq!(
        system_comments(&c, task).await.len(),
        2,
        "a new hold, its own comment"
    );
}

/// M5: a successor is held as stuck only after it has been skipped on every poll for ten
/// minutes and at least 20 times. Many nodes skipping it quickly do not trip it sooner.
#[tokio::test]
async fn a_stuck_successor_needs_ten_minutes_of_skips_not_only_twenty() {
    let (c, predecessor) = failed_once(None).await;
    let task = c.env.lineage.task_id;
    let pool = c.env.env.pool.clone();
    let s = Successor {
        project: c.env.lineage.project_id,
        task,
        predecessor,
        seen: holds::history(&pool, task).await,
    };
    let t0 = (c.env.env.state.clock)();
    let at = |seconds: i64| t0 + chrono::Duration::seconds(seconds);
    // A fleet skipping it 60 times in its first minute.
    for i in 0..60 {
        holds::skipped(&pool, s, "test refusal", at(i)).await;
    }
    assert!(
        hold_rows(&c, task).await.is_empty(),
        "60 skips in a minute are not stuck"
    );
    // Then one skip every 30 s, never a gap of five minutes.
    for i in 1..20 {
        holds::skipped(&pool, s, "test refusal", at(30 * i)).await;
        assert!(
            hold_rows(&c, task).await.is_empty(),
            "not stuck at {}s",
            30 * i
        );
    }
    holds::skipped(&pool, s, "test refusal", at(600)).await;
    let rows = hold_rows(&c, task).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, "replacement_successor_stuck");
    // A gap of five minutes starts the count again.
    let mut conn = pool.acquire().await.unwrap();
    let gap = holds::skip(&mut conn, task, predecessor, at(600 + 301))
        .await
        .unwrap();
    assert_eq!(gap, (1, None), "a five-minute gap restarts the count");
}

/// The never-granted bound is Settings › Selection defaults `max_never_granted_offers`, and an
/// owner retry overrides its hold too: the count starts again and the node is offered the task
/// through the real poll.
#[tokio::test]
async fn an_owner_retry_overrides_the_never_granted_bound_and_the_task_is_offered_again() {
    use aq_server::profiled_execution::no_grant;
    let mut c = setup().await;
    pin_policy(&mut c, |p| p.max_never_granted_offers = 1).await;
    let (task, pool) = (c.env.lineage.task_id, c.env.env.pool.clone());
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    let first = page.offers.remove(0).offered.offer.binding.attempt_id;
    // The offer expires without a grant and is closed as never granted.
    c.env.env.time.fetch_add(30_000, Ordering::SeqCst);
    let node = c.env.env.node;
    no_grant::close_expired(&c.env.env.state, node, first)
        .await
        .unwrap()
        .unwrap();
    // The fixture's node observations are fresh for five seconds only, so the case clock goes
    // back and the closure's instant with it (synthetic; its guards are bypassed).
    c.env.env.time.fetch_sub(30_000, Ordering::SeqCst);
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_never_granted_closures SET closed_at_ms=closed_at_ms-30000 WHERE attempt_id=$1")
        .bind(first)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let counts = no_grant::attempt_counts(&pool, task).await.unwrap();
    assert_eq!((counts.never_granted, counts.max_never_granted), (1, 1));
    // The poll holds the task at the bound.
    let (status, body) = poll(&c).await;
    native_offer::assembled(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(offered_tasks(&body).is_empty(), "{body}");
    owner_actions(&mut c).await;
    let code = "never_granted_retry_bound_exhausted";
    assert_eq!(held_reason(&work(&c, task).await).as_deref(), Some(code));

    let (status, body) = retry(&c, Uuid::new_v4(), Some("the node was down")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let mut conn = pool.acquire().await.unwrap();
    let recorded = holds::overrides(&mut conn, task).await.unwrap();
    drop(conn);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(
        (recorded[0].hold_code.as_str(), recorded[0].reason.as_str()),
        (code, "the node was down")
    );
    assert_eq!(recorded[0].attempt_id, first);
    assert_eq!(held_reason(&work(&c, task).await), None);
    let counts = no_grant::attempt_counts(&pool, task).await.unwrap();
    assert_eq!(counts.never_granted, 0, "the count starts again");
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered_tasks(&body), [task], "{body}");
    let successor = super::handoff::sole_offer(&body)
        .offered
        .lifecycle_binding
        .attempt_id;
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        aq_machine_control::owner_retry::single_start_lineage(&mut conn, task, successor)
            .await
            .unwrap(),
        "an override-only retry also grants just one start"
    );
    drop(conn);
    native_offer::fail(&c, successor).await;
    second_slot(&c).await;
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 2);
}

/// A selector can finish after a retry but before a replacement is offered. Only a
/// decision made on the new budget can then record a new hold on the same attempt.
#[tokio::test]
async fn a_confirmed_budget_retry_fences_the_previous_selection_decision() {
    let (mut c, predecessor) = failed_once(None).await;
    let (task, pool) = (c.env.lineage.task_id, c.env.env.pool.clone());
    let project = c.env.lineage.project_id;
    let at = (c.env.env.state.clock)();
    let code = "lineage_retry_budget_exhausted";
    let before = holds::history(&pool, task).await.unwrap();
    let refusal = |reason| holds::SelectionRefusal {
        project,
        task,
        reason,
    };
    holds::selection_hold(&pool, Some(before), refusal(code), at).await;
    owner_actions(&mut c).await;
    let (status, body) = retry(&c, Uuid::new_v4(), Some("verified replacement")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    holds::selection_hold(&pool, Some(before), refusal(code), at).await;
    let successor = holds::Successor {
        project,
        task,
        predecessor,
        seen: Some(before),
    };
    holds::selection_refused(&pool, successor, &[code.to_owned()], at).await;
    assert!(
        holds::current(&pool, project, task)
            .await
            .unwrap()
            .is_none()
    );
    let after = holds::history(&pool, task).await.unwrap();
    assert_eq!(before.attempts, after.attempts);
    let cost = "lineage_cost_budget_exhausted";
    holds::selection_hold(&pool, Some(after), refusal(cost), at).await;
    assert_eq!(
        holds::current(&pool, project, task)
            .await
            .unwrap()
            .unwrap()
            .reason,
        cost
    );
    // Replaying the original operation cannot clear the newer decision.
    let mut conn = pool.acquire().await.unwrap();
    let recorded = holds::overrides(&mut conn, task).await.unwrap();
    holds::record_override(&mut conn, task, &recorded[0], at)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        holds::current(&pool, project, task)
            .await
            .unwrap()
            .unwrap()
            .reason,
        cost
    );
}

/// A cost hold is recorded by selection, not by B4's assessment, so the retry reads the
/// recorded hold. Overriding it is the owner's decision to spend more: the reason and the
/// lineage's spend at that moment are recorded, and only later spend counts against the cost
/// budget (`holds::cost_baseline`, which the selection budget snapshot subtracts).
#[tokio::test]
async fn an_owner_retry_overrides_a_recorded_cost_hold_and_starts_the_cost_budget_again() {
    let (mut c, predecessor) = failed_once(None).await;
    let (task, pool) = (c.env.lineage.task_id, c.env.env.pool.clone());
    let code = "lineage_cost_budget_exhausted";
    holds::hold(&pool, decision(&c, code, 1), (c.env.env.state.clock)()).await;
    owner_actions(&mut c).await;
    assert_eq!(held_reason(&work(&c, task).await).as_deref(), Some(code));
    assert_eq!(holds::cost_baseline(&pool, task).await.unwrap(), 0);

    let (status, body) = retry(&c, Uuid::new_v4(), Some("spend more on this one")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let mut conn = pool.acquire().await.unwrap();
    let recorded = holds::overrides(&mut conn, task).await.unwrap();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(
        (recorded[0].hold_code.as_str(), recorded[0].attempt_id),
        (code, predecessor)
    );
    assert_eq!(recorded[0].reason, "spend more on this one");
    drop(conn);
    assert_eq!(held_reason(&work(&c, task).await), None);
    // A later override that saw 700 microunits spent: the cost budget counts from there.
    let mut conn = pool.acquire().await.unwrap();
    let later = holds::Override {
        operation_id: Uuid::new_v4(),
        recorded_at_ms: recorded[0].recorded_at_ms + 1,
        spent_microunits: Some(700),
        ..recorded[0].clone()
    };
    let at = (c.env.env.state.clock)();
    holds::record_override(&mut conn, task, &later, at)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(holds::cost_baseline(&pool, task).await.unwrap(), 700);
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered_tasks(&body), [task], "{body}");
}

/// Pre-migration data: a failed attempt with a manually seeded legacy revision
/// hold, used to exercise recovery of old records. New polls never produce it.
async fn binding_changed() -> (Case, Uuid, i64) {
    let mut c = setup().await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    let predecessor = page.offers.remove(0).offered.offer.binding.attempt_id;
    native_offer::fail(&c, predecessor).await;
    // The fixture's binding is not at revision 1, so the change is relative.
    let revision: i64 = sqlx::query_scalar(
        "UPDATE project_execution_bindings SET revision=revision+1,binding=jsonb_set(binding,'{ceilings,wall_time_ms}',to_jsonb((binding#>>'{ceilings,wall_time_ms}')::bigint+1)) WHERE project_id=$1 RETURNING revision",
    )
    .bind(c.env.lineage.project_id)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    let (pool, at) = (c.env.env.pool.clone(), (c.env.env.state.clock)());
    holds::hold(
        &pool,
        decision(&c, "replacement_project_revision_changed", 1),
        at,
    )
    .await;
    owner_actions(&mut c).await;
    (c, predecessor, revision)
}

/// A legacy revision hold cannot require an owner to opt into fresh source.
#[tokio::test]
async fn a_legacy_revision_hold_allows_an_ordinary_retry_under_current_settings() {
    let (c, predecessor, revision) = binding_changed().await;
    let (task, pool) = (c.env.lineage.task_id, c.env.env.pool.clone());
    let (status, body) = retry(&c, Uuid::new_v4(), Some("continue under current settings")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered_tasks(&body), [task], "{body}");
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    let next = page.offers[0].offered.offer.binding.attempt_id;
    assert_ne!(next, predecessor);
    assert_eq!(
        aq_server::profiled_execution::replacement::predecessor_project_revision(&pool, next)
            .await
            .unwrap(),
        Some(revision as u64)
    );
    assert_eq!(held_reason(&work(&c, task).await), None);
    let fresh: i64 = sqlx::query_scalar("SELECT count(*) FROM task_fresh_starts WHERE task_id=$1")
        .bind(task)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(fresh, 0, "an ordinary replacement preserves its lineage");
}

/// Fresh retry accepts only holds requiring new source: unrelated budget and quarantine
/// holds are refused with a clear reason and nothing is admitted or recorded.
#[tokio::test]
async fn a_fresh_owner_retry_is_refused_for_any_other_hold() {
    let (mut c, predecessor) = budget_held("lineage_retry_budget_exhausted").await;
    let (task, pool) = (c.env.lineage.task_id, c.env.env.pool.clone());
    owner_actions(&mut c).await;
    let (status, body) = retry_with(&c, Uuid::new_v4(), Some("try"), true).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], "lineage_retry_budget_exhausted");
    let message = body["message"].as_str().unwrap();
    assert!(message.starts_with("Fresh retry needs"), "{message}");
    assert!(message.contains("changed binding"), "{message}");
    assert!(message.contains("oversized retry patch"), "{message}");
    // A quarantine is refused the same way.
    sqlx::query("INSERT INTO stall_quarantines(attempt_id,lineage_id,reason,escalation,held,action_id,created_at_ms) VALUES($1,$2,'test quarantine','owner','{}',$3,1)")
        .bind(predecessor)
        .bind(task)
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = retry_with(&c, Uuid::new_v4(), None, true).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], "stall_quarantined");
    let admitted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dashboard_operations WHERE kind='task.retry'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(admitted, 0);
    let fresh: i64 = sqlx::query_scalar("SELECT count(*) FROM task_fresh_starts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(fresh, 0);
}

#[tokio::test]
async fn a_settings_change_preserves_the_concrete_budget_hold_and_owner_override() {
    let (mut c, _) = budget_held("lineage_retry_budget_exhausted").await;
    owner_actions(&mut c).await;
    sqlx::query("UPDATE project_execution_bindings SET revision=revision+1,binding=jsonb_set(binding,'{ceilings,wall_time_ms}',to_jsonb((binding#>>'{ceilings,wall_time_ms}')::bigint+1)) WHERE project_id=$1")
        .bind(c.env.lineage.project_id)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(
        held_reason(&work(&c, c.env.lineage.task_id).await).as_deref(),
        Some("lineage_retry_budget_exhausted")
    );
    let (status, body) = retry(&c, Uuid::new_v4(), Some("raise budget")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
}

/// An owner action on the case's task, as the dashboard posts it.
pub(super) async fn owner_action(c: &Case, action: Value) -> (axum::http::StatusCode, Value) {
    let res = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::post("/api/v1/actions")
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(action.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}
/// `task.dependency.add` with `resume_held`: the case's second task blocks its task.
async fn wait_on(c: &Case, operation: Uuid) -> (axum::http::StatusCode, Value) {
    let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
    owner_action(
        c,
        serde_json::json!({"operation_id":operation,"kind":"task.dependency.add",
        "subject":{"type":"task","id":task,"revision":"1"},"expected_versions":{"task":"1"},
        "payload":{"operation_id":operation,"project_id":project,"expected_version":"1",
            "blocker_id":c.second_task,"resume_held":true}}),
    )
    .await
}
pub(super) async fn attempts(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}
pub(super) async fn holds_claim(c: &Case, attempt: Uuid) -> bool {
    sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
        .bind(attempt)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}
/// The node gets a second slot, which polls while the held attempt keeps the first.
pub(super) async fn second_slot(c: &Case) {
    super::node_slots::register(c, 2, None).await;
}
/// The second slot's poll is offered nothing.
pub(super) async fn nothing_offered(c: &Case) {
    assert!(super::node_slots::poll_slot(c, 2).await.is_empty());
    native_offer::assembled(c).await;
    assert!(super::node_slots::poll_slot(c, 2).await.is_empty());
}

/// Keep work moving (2026-11-24): `task.dependency.add` with `resume_held` turns a limit hold
/// into a wait. The edge is added first, then the hold's override is recorded under the same
/// operation id; the stopped attempt keeps the claim, so while the blocker is open (Graph does
/// not list the task as ready) nothing is replaced. When the blocker completes, the ordinary
/// poll replaces the attempt exactly once. A replay records nothing new.
#[tokio::test]
async fn resume_held_waits_on_the_blocker_and_the_poll_replaces_the_task_once_it_completes() {
    resume_held_readiness(false).await;
}

#[tokio::test]
async fn cross_project_resume_held_waits_then_replaces_once_the_remote_blocker_completes() {
    resume_held_readiness(true).await;
}

async fn resume_held_readiness(cross_project: bool) {
    let code = "lineage_retry_budget_exhausted";
    let (mut c, predecessor) = budget_held(code).await;
    let task = c.env.lineage.task_id;
    owner_actions(&mut c).await;
    second_slot(&c).await;
    let operation = Uuid::new_v4();
    let remote = Uuid::new_v4();
    let token = if cross_project {
        c.metadata.lock().unwrap()["aq:project_id"] = serde_json::json!(c.env.lineage.project_id);
        sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
            SELECT $2,revision,binding || jsonb_build_object('project_id',$2::uuid,'graph_workspace_id',$3::uuid),validated_at_ms,binding_observation
            FROM project_execution_bindings WHERE project_id=$1")
            .bind(c.env.lineage.project_id).bind(remote).bind(Uuid::new_v4())
            .execute(&c.env.env.pool).await.unwrap();
        Some(
            crate::common::supervisor::supervisor_token(
                &c.env.env.state,
                &c.env.env.pool,
                Some(c.env.lineage.project_id),
            )
            .await,
        )
    } else {
        None
    };
    for _ in 0..2 {
        let (status, body) = if let Some(token) = &token {
            let request = serde_json::json!({"operation_id":operation,"params":{
                "project_id":c.env.lineage.project_id,"task_id":task,"expected_version":"1",
                "blocker_project_id":remote,"blocker_id":c.second_task,"resume_held":true}});
            (
                axum::http::StatusCode::OK,
                supervisor_command(&c, token, "task.dependency.cross_project.add", &request).await,
            )
        } else {
            wait_on(&c, operation).await
        };
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    }
    let edges = c.edges.lock().unwrap().clone();
    assert_eq!(edges.len(), 1, "{edges:?}");
    assert_eq!(
        [
            &edges[0]["source"],
            &edges[0]["target"],
            &edges[0]["edge_type"]
        ],
        [
            &serde_json::json!(c.second_task),
            &serde_json::json!(task),
            &serde_json::json!("blocks")
        ]
    );
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    let recorded = holds::overrides(&mut conn, task).await.unwrap();
    drop(conn);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(
        (
            recorded[0].operation_id,
            recorded[0].attempt_id,
            recorded[0].hold_code.as_str()
        ),
        (operation, predecessor, code)
    );
    assert_eq!(
        recorded[0].reason,
        format!("waits on task {}", c.second_task)
    );
    assert_eq!(held_reason(&work(&c, task).await), None, "no longer held");
    assert!(holds_claim(&c, predecessor).await, "the claim stays");
    // The blocker is open: Graph does not list the task as ready.
    c.mode.store(3, Ordering::SeqCst);
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 1);
    assert!(holds_claim(&c, predecessor).await);
    // The blocker completed.
    c.mode.store(0, Ordering::SeqCst);
    let successor = super::node_slots::offered(&c, 2).await;
    assert_eq!(successor.offered.offer.manifest.bindings.task_id, task);
    assert!(!holds_claim(&c, predecessor).await);
    assert!(super::node_slots::poll_slot(&c, 1).await.is_empty());
    native_offer::assembled(&c).await;
    assert_eq!(attempts(&c).await, 2, "exactly one successor");
}

/// A command as a supervisor sends it, on the machine listener's command surface.
pub(super) async fn supervisor_command(
    c: &Case,
    token: &str,
    name: &str,
    request: &Value,
) -> Value {
    let state = c.env.env.state.clone();
    #[cfg(not(feature = "supervisor_full_access"))]
    let machine = aq_server::build_worker_router(state);
    #[cfg(feature = "supervisor_full_access")]
    let machine = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state),
    );
    let res = machine
        .oneshot(
            axum::http::Request::post(format!("/api/v1/commands/{name}"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(request.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let body: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status, 200, "{name}: {body}");
    body
}

/// Live 2026-11-24: every supervisor `task.dependency.add` and `task.edit` (all task actions on
/// the supervisor's machine route) was refused 503 `unavailable` before the Graph write: the
/// journal's principal check admitted only the create kinds for a supervisor session. A project
/// supervisor now makes the held task wait on the active blocker, a replay records nothing new,
/// and its edit is journaled too.
#[tokio::test]
async fn a_project_supervisor_resumes_a_held_task_and_edits_it_through_the_command_surface() {
    let (mut c, predecessor) = budget_held("lineage_retry_budget_exhausted").await;
    let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
    owner_actions(&mut c).await;
    let (state, pool) = (&c.env.env.state, &c.env.env.pool);
    let token = crate::common::supervisor::supervisor_token(state, pool, Some(project)).await;
    let operation = Uuid::new_v4();
    let request = serde_json::json!({"operation_id":operation,"params":{"project_id":project,
        "task_id":task,"expected_version":"1","blocker_id":c.second_task,"resume_held":true}});
    for _ in 0..2 {
        let body = supervisor_command(&c, &token, "task.dependency.add", &request).await;
        assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    }
    assert_eq!(c.edges.lock().unwrap().len(), 1);
    let mut conn = pool.acquire().await.unwrap();
    let recorded = holds::overrides(&mut conn, task).await.unwrap();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(
        (recorded[0].operation_id, recorded[0].attempt_id),
        (operation, predecessor)
    );
    drop(conn);
    assert_eq!(held_reason(&work(&c, task).await), None, "no longer held");
    let edit = serde_json::json!({"operation_id":Uuid::new_v4(),"params":{"project_id":project,
        "task_id":task,"expected_version":"1","story_points":5}});
    let body = supervisor_command(&c, &token, "task.edit", &edit).await;
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
}

/// A hold no retry overrides is not turned into a wait, and a task that is not held has nothing
/// to resume: each is refused with its reason, and neither the edge nor an override is written.
#[tokio::test]
async fn resume_held_refuses_a_safety_hold_or_no_hold_and_adds_no_edge() {
    let (mut c, predecessor) = budget_held("lineage_retry_budget_exhausted").await;
    let task = c.env.lineage.task_id;
    owner_actions(&mut c).await;
    sqlx::query("INSERT INTO stall_quarantines(attempt_id,lineage_id,reason,escalation,held,action_id,created_at_ms) VALUES($1,$2,'test quarantine','owner','{}',$3,1)")
        .bind(predecessor)
        .bind(task)
        .bind(Uuid::new_v4())
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    let (status, body) = wait_on(&c, Uuid::new_v4()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "rejected", "{body}");
    assert_eq!(body["data"]["reason"], "stall_quarantined", "{body}");
    assert!(c.edges.lock().unwrap().is_empty());
    let mut conn = c.env.env.pool.acquire().await.unwrap();
    assert!(holds::overrides(&mut conn, task).await.unwrap().is_empty());
    drop(conn);
    assert!(holds_claim(&c, predecessor).await);

    drop(c);
    // An attempt that has not stopped holds the task without a hold.
    let mut c = setup().await;
    owner_actions(&mut c).await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = wait_on(&c, Uuid::new_v4()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "rejected", "{body}");
    assert_eq!(
        body["data"]["reason"], "replacement_prior_execution_uncertain",
        "{body}"
    );
    assert!(c.edges.lock().unwrap().is_empty());
}

/// A result the delivery playbook held at its return limit, with its stopped attempt proven,
/// is not replaced by the poll. An owner retry still releases it as before: it overrides the
/// return limit, starts the return count again, and the poll offers the task.
#[tokio::test]
async fn a_held_delivery_result_waits_for_an_owner_retry_which_resets_its_returns() {
    let mut c = setup().await;
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(mut page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("{body}")
    };
    let predecessor = page.offers.remove(0).offered.offer.binding.attempt_id;
    native_offer::fail(&c, predecessor).await;
    let (task, pool) = (c.env.lineage.task_id, c.env.env.pool.clone());
    let report = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    // Like `fail`, synthetic rows of the result and delivery owners.
    sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id) VALUES($1,$2,$3,$4,$5,encode(sha256($5),'hex'),'{}'::bytea,$4)")
        .bind(report).bind(predecessor).bind(c.env.env.node).bind(Uuid::new_v4())
        .bind(br#"{"outcome":"failed"}"#.as_slice()).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO profiled_result_heads VALUES($1,$2)")
        .bind(predecessor)
        .bind(report)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref) VALUES($1,$2,repeat('c',40),$3)")
        .bind(predecessor).bind(c.env.frozen.project.binding.repository_id)
        .bind(aq_delivery::commands::task_branch(task)).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','returns_exhausted',1000)")
        .bind(report).bind(task).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO delivery_tasks(task_id,returns) VALUES($1,3)")
        .bind(task)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    second_slot(&c).await;
    nothing_offered(&c).await;
    assert!(
        holds_claim(&c, predecessor).await,
        "the held result keeps its claim"
    );
    owner_actions(&mut c).await;
    let (status, body) = retry(&c, Uuid::new_v4(), Some("The sandbox has a database now")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let returns: i32 = sqlx::query_scalar("SELECT returns FROM delivery_tasks WHERE task_id=$1")
        .bind(task)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(returns, 0);
    let mut conn = pool.acquire().await.unwrap();
    let recorded = holds::overrides(&mut conn, task).await.unwrap();
    drop(conn);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].hold_code, "returns_exhausted");
    assert!(!holds_claim(&c, predecessor).await);
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered_tasks(&body), [task], "{body}");
    assert_eq!(attempts(&c).await, 2);
}

async fn delivery_retry_case(
    reason: &str,
) -> (Case, aq_delivery::git_grant::fake::FakeGitHttp, Uuid, Uuid) {
    let mut c = setup().await;
    let repository = c.env.frozen.project.binding.repository_id;
    let git_root = &c
        .env
        .env
        .state
        .source_retention
        .as_ref()
        .unwrap()
        .config
        .git_root;
    let git =
        aq_delivery::git_grant::fake::FakeGitHttp::start(git_root, repository, "refs/heads/main")
            .await;
    let (offer, grant) = super::git_grant::granted_offer(&mut c, &git).await;
    let attempt = offer.offered.lifecycle_binding.attempt_id;
    native_offer::fail(&c, attempt).await;
    let report = seed_failed_check(&c, attempt, &grant).await;
    sqlx::query(
        "UPDATE delivery_decisions SET decision='held',reason=$2,update_from_main=NULL WHERE result_id=$1",
    )
    .bind(report)
    .bind(reason)
    .execute(&c.env.env.pool)
    .await
    .unwrap();
    second_slot(&c).await;
    (c, git, attempt, report)
}

pub(super) async fn record_delivery_return_settlement(
    pool: &sqlx::PgPool,
    predecessor: Uuid,
    report: Uuid,
) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('aq.settlement_owner','aq.settlement-owner.auto.1',true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO profiled_auto_settlements
         (report_id,attempt_id,policy_actor,disposition,reason,evidence,created_at_ms,updated_at_ms)
         VALUES($1,$2,'aq.settlement.default-policy@1','rework_required','checks_failed',
                '{\"decided_by\":\"playbook\",\"decision\":\"work.return\"}',1000,1000)
         ON CONFLICT(report_id) DO UPDATE SET disposition=EXCLUDED.disposition,
           reason=EXCLUDED.reason,evidence=EXCLUDED.evidence,updated_at_ms=EXCLUDED.updated_at_ms",
    )
    .bind(report)
    .bind(predecessor)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn explicit_redispatch_keeps_the_stopped_results_claim_until_retry() {
    use aq_delivery::retained_publication;
    use aq_server::profiled_execution::replacement;
    let (mut c, _git, predecessor, report) = delivery_retry_case("actorless_lineage").await;
    let pool = c.env.env.pool.clone();
    let task = c.env.lineage.task_id;
    let revision: String =
        sqlx::query_scalar("SELECT report_digest FROM profiled_result_reports WHERE report_id=$1")
            .bind(report)
            .fetch_one(&pool)
            .await
            .unwrap();
    let identity = retained_publication::identity(
        &mut pool.acquire().await.unwrap(),
        c.env.lineage.project_id,
        report,
        &revision,
        c.env.frozen.project.binding.repository_id,
    )
    .await
    .unwrap();
    // An earlier dispatch exists. The authorized redispatch therefore takes
    // the existing-dispatch path, even before the delivery playbook runs again.
    sqlx::query(
        "WITH prior AS (
           UPDATE playbook_host_operations SET command_name='branch.publish',status='refused'
           WHERE request#>>'{result_ready,result_id}'=$1::uuid::text
           RETURNING operation_id,request
         )
         INSERT INTO retained_publication_dispatches(report_id,operation_id,request,target)
         SELECT $1,operation_id,request,'{}' FROM prior",
    )
    .bind(report)
    .execute(&pool)
    .await
    .unwrap();
    record_delivery_return_settlement(&pool, predecessor, report).await;
    let redispatch =
        retained_publication::authorize_redispatch(&pool, &identity, Uuid::new_v4(), c.env.actor)
            .await
            .unwrap();
    assert_eq!(redispatch["state"], "authorized");
    assert_eq!(redispatch["hold_cleared"], true);
    let state = &c.env.env.state;
    let at = (state.clock)().timestamp_millis() as u64;
    let assessment = replacement::assess_task(state, task, at).await.unwrap();
    let candidate = assessment.replacement().expect("B4 proofs are present");
    assert!(matches!(
        replacement::release(state, task, candidate).await,
        Err(aq_server::error::AppError::Conflict(reason))
            if reason == aq_delivery::git_grant::PUBLICATION_REDISPATCH_PENDING
    ));
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 1);
    assert!(holds_claim(&c, predecessor).await);

    // Delivery projects the old return after redispatch. This projection does
    // not stand for a new policy decision on the redispatched result.
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms,update_from_main)
         SELECT $1,$2,'returned','checks_failed',(extract(epoch FROM created_at)*1000)::bigint+1,false
         FROM retained_publication_redispatch_requests WHERE report_id=$1",
    )
    .bind(report)
    .bind(task)
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(
        replacement::release(state, task, candidate).await,
        Err(aq_server::error::AppError::Conflict(reason))
            if reason == aq_delivery::git_grant::PUBLICATION_REDISPATCH_PENDING
    ));
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 1);
    assert!(holds_claim(&c, predecessor).await);

    owner_actions(&mut c).await;
    let (status, response) = retry(&c, Uuid::new_v4(), Some("Replace this result")).await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["data"]["disposition"], "confirmed", "{response}");
    let successor = super::node_slots::offered(&c, 2).await;
    assert_eq!(successor.offered.offer.manifest.bindings.task_id, task);
    assert_eq!(attempts(&c).await, 2);
}

#[tokio::test]
async fn held_results_are_never_offered_even_after_a_legacy_claim_release() {
    for reason in ["actorless_lineage", "not_mergeable", "policy"] {
        let (c, _git, predecessor, _) = delivery_retry_case(reason).await;
        nothing_offered(&c).await;
        assert!(holds_claim(&c, predecessor).await, "{reason}");
        let pool = &c.env.env.pool;
        // Model a retained claim-release receipt written by the old scheduler.
        // The delivery decision still belongs to this exact result.
        sqlx::query(
            "INSERT INTO profiled_replacement_releases
             SELECT a.attempt_id,a.task_id,'failed_attempt_replacement',
                h.state#>>'{stop,receipt,digest}',h.state#>>'{retention,receipt,digest}',
                h.state#>>'{effects,receipt,digest}',1,$2
             FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
             WHERE a.attempt_id=$1",
        )
        .bind(predecessor)
        .bind((c.env.env.state.clock)().timestamp_millis())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
            .bind(predecessor)
            .execute(pool)
            .await
            .unwrap();
        nothing_offered(&c).await;
        assert_eq!(attempts(&c).await, 1, "{reason}");
    }
}

#[tokio::test]
async fn a_recorded_delivery_return_can_retry_and_history_names_its_policy() {
    let (c, _git, predecessor, report) = delivery_retry_case("checks_failed").await;
    let pool = &c.env.env.pool;
    // A completed delivery return has both the exact settlement and its
    // projected decision. Stop, source and effect proofs were already present.
    record_delivery_return_settlement(pool, predecessor, report).await;
    sqlx::query(
        "UPDATE delivery_decisions SET decision='returned',update_from_main=false WHERE result_id=$1",
    )
    .bind(report)
    .execute(pool)
    .await
    .unwrap();
    let offer = super::node_slots::offered(&c, 2).await;
    let successor = offer.offered.lifecycle_binding.attempt_id;
    let starts = aq_human_work::history::starts(pool, &[successor])
        .await
        .unwrap();
    assert_eq!(
        starts[&successor].view(),
        serde_json::json!({
            "mechanism": "delivery_return",
            "actor": "aq.delivery.playbook",
            "reason": "checks_failed",
            "predecessor_attempt_id": predecessor,
        })
    );
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        aq_delivery::result_guard::hold_if_protected(
            &mut conn,
            (c.env.lineage.task_id, successor, Uuid::new_v4()),
            None,
            (c.env.env.state.clock)().timestamp_millis(),
        )
        .await
        .unwrap(),
        None,
        "a documented policy return does not make the successor actorless",
    );
}

/// S8's delivery driver released the claim. Reopening the store and reconnecting the
/// worker must not turn that held task into a new attempt/session, even when Graph is ready.
#[tokio::test]
async fn owner_gates_survive_server_restart_and_worker_reconnect_after_claim_release() {
    use aq_server::profiled_execution::replacement::{self, Assessment};
    for reason in [
        "delivery_policy_held",
        "returns_exhausted",
        "lineage_retry_budget_exhausted",
        "owner_question_pending",
    ] {
        let (mut c, predecessor) = failed_once(None).await;
        let (pool, task, project) = (
            c.env.env.pool.clone(),
            c.env.lineage.task_id,
            c.env.lineage.project_id,
        );
        let at = (c.env.env.state.clock)();
        let d = Decision {
            project,
            task,
            reason,
            seen: 1,
            attempt: Some(predecessor),
        };
        let mut conn = pool.acquire().await.unwrap();
        holds::note(&mut conn, &d, None, at).await.unwrap();
        drop(conn);
        let original = holds::current(&pool, project, task).await.unwrap().unwrap();
        for _ in 0..2 {
            c.env.env.state.store =
                aq_server::store::Store::connect_with((*pool.connect_options()).clone())
                    .await
                    .unwrap();
            let registered = super::node_slots::register(&c, 1, Some(Uuid::new_v4())).await;
            c.request.identity = registered.identity;
            c.request.operation_id = Uuid::new_v4();
            // A reconnect advertises inventory for its new boot before polling.
            // Keeping the old boot's inventory correctly refuses the poll as stale.
            let target = aq_selection::ExecutionTarget::Worker {
                node_id: c.request.identity.node_id,
                boot_id: c.request.identity.boot_id,
            };
            sqlx::query("UPDATE intelligence_node_snapshots SET boot_id=$2,snapshot=jsonb_set(snapshot,'{target}',$3) WHERE node_id=$1")
                .bind(c.request.identity.node_id)
                .bind(c.request.identity.boot_id)
                .bind(serde_json::json!(target))
                .execute(&pool)
                .await
                .unwrap();
            let assessed =
                replacement::assess_task(&c.env.env.state, task, at.timestamp_millis() as u64)
                    .await
                    .unwrap();
            assert_eq!(assessed, Assessment::Blocked(reason), "{reason}");
            let (status, body) = poll(&c).await;
            assert_eq!(status, 200, "{body}");
            assert!(offered_tasks(&body).is_empty(), "{reason}: {body}");
            native_offer::assembled(&c).await;
            // The poll's first re-check records the Graph version the hold saw.
            let now = holds::current(&pool, project, task).await.unwrap().unwrap();
            assert_eq!(
                (now.reason, now.attempt_id, now.held_at),
                (
                    original.reason.clone(),
                    original.attempt_id,
                    original.held_at
                )
            );
            let attempts: i64 =
                sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
                    .bind(task)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(attempts, 1, "{reason}: no new recovery attempt/session");
        }
        if holds::is_budget_hold(reason) {
            let mut conn = pool.acquire().await.unwrap();
            holds::record_override(
                &mut conn,
                task,
                &holds::Override {
                    operation_id: Uuid::new_v4(),
                    attempt_id: predecessor,
                    hold_code: reason.into(),
                    reason: "owner authorizes retry".into(),
                    actor: "owner@localhost".into(),
                    recorded_at_ms: at.timestamp_millis(),
                    spent_microunits: None,
                },
                at,
            )
            .await
            .unwrap();
            assert_eq!(holds::gate(&mut conn, task).await.unwrap(), None);
        }
    }
}

/// Expire the offer, then keep inventory fresh and the next offer strictly later.
async fn expire_retry_offer(c: &mut Case, offer: &aq_admission::startup::NativeOffer) {
    let attempt = offer.offered.lifecycle_binding.attempt_id;
    let state = &mut c.env.env.state;
    let now = (state.clock)();
    state.clock = std::sync::Arc::new(move || now + chrono::Duration::seconds(30));
    aq_server::profiled_execution::no_grant::close_expired(state, c.env.env.node, attempt)
        .await
        .unwrap()
        .unwrap();
    state.clock = std::sync::Arc::new(move || now + chrono::Duration::milliseconds(1));
    let mut tx = c.env.env.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_never_granted_closures SET closed_at_ms=closed_at_ms-30000 WHERE attempt_id=$1")
        .bind(attempt).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn owner_budget_override_after_closed_offers_names_the_released_attempt() {
    let (mut c, predecessor) = failed_once(None).await;
    let task = c.env.lineage.task_id;
    let pool = c.env.env.pool.clone();
    second_slot(&c).await;
    for _ in 0..2 {
        let offer = super::node_slots::offered(&c, 2).await;
        expire_retry_offer(&mut c, &offer).await;
    }
    let code = "never_granted_retry_bound_exhausted";
    holds::hold(&pool, decision(&c, code, 3), (c.env.env.state.clock)()).await;
    assert_eq!(
        holds::current(&pool, c.env.lineage.project_id, task)
            .await
            .unwrap()
            .unwrap()
            .reason,
        code
    );
    owner_actions(&mut c).await;
    let op = Uuid::new_v4();
    let (_, receipt) = retry(&c, op, Some("worker recovered")).await;
    assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
    let anchor = aq_machine_control::owner_retry::anchor(&pool, op)
        .await
        .unwrap()
        .unwrap();
    assert!(anchor.overridden && anchor.released);
    assert_eq!(anchor.predecessor, Some(predecessor));
    assert_eq!(attempts(&c).await, 3);
}

/// An old expiry return lacks the evidence required for automatic retry today.
/// Its last offer closed without a grant after the result's claim was released.
#[tokio::test]
async fn retry_after_a_closed_offer_names_the_result_and_requires_a_new_owner_action() {
    use aq_machine_control::owner_retry;

    let (mut c, _git, predecessor, report) = delivery_retry_case("checks_failed").await;
    let pool = c.env.env.pool.clone();
    let task = c.env.lineage.task_id;
    record_delivery_return_settlement(&pool, predecessor, report).await;
    sqlx::query(
        "UPDATE delivery_decisions SET decision='returned',update_from_main=false WHERE result_id=$1",
    )
    .bind(report)
    .execute(&pool)
    .await
    .unwrap();
    let offer = super::node_slots::offered(&c, 2).await;
    let closed = offer.offered.lifecycle_binding.attempt_id;
    assert!(!holds_claim(&c, predecessor).await);
    owner_actions(&mut c).await;

    // A live offer keeps its claim. A stale operation cannot later
    // authorize work on a different attempt when this offer expires.
    let refused = Uuid::new_v4();
    let (_, original) = retry(&c, refused, Some("pending")).await;
    assert_eq!(original["data"]["disposition"], "pending", "{original}");
    let anchor = owner_retry::anchor(&pool, refused).await.unwrap().unwrap();
    assert_eq!(anchor.predecessor, Some(closed));
    assert!(holds_claim(&c, closed).await);
    expire_retry_offer(&mut c, &offer).await;

    // Reproduce the historical return without an expired_hold_reason.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('aq.settlement_owner','aq.settlement-owner.auto.1',true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_auto_settlements SET reason='hold_expired' WHERE report_id=$1")
        .bind(report)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE delivery_decisions SET reason='hold_expired' WHERE result_id=$1")
        .bind(report)
        .execute(&mut *tx)
        .await
        .unwrap();
    // Preserve the terminal operation recorded against the expired offer.
    sqlx::query("UPDATE dashboard_operations SET disposition='conflict',
                 response=response||jsonb_build_object('disposition','conflict','recovery','refresh_and_review')
                 WHERE operation_id=$1")
        .bind(refused)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let (_, replay) = retry(&c, refused, Some("pending")).await;
    assert_eq!(replay["data"]["disposition"], "conflict", "{replay}");
    assert!(
        !owner_retry::anchor(&pool, refused)
            .await
            .unwrap()
            .unwrap()
            .released
    );
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 2);

    let operation = Uuid::new_v4();
    let (_, receipt) = retry(&c, operation, Some("one start")).await;
    assert_eq!(receipt["data"]["disposition"], "confirmed", "{receipt}");
    assert_eq!(
        receipt["data"]["receipt_refs"],
        serde_json::json!([
            {"type":"existing_replacement_release", "id":predecessor}
        ])
    );
    let approved = owner_retry::anchor(&pool, operation)
        .await
        .unwrap()
        .unwrap();
    assert!(approved.released);
    assert_eq!(approved.predecessor, Some(predecessor));
    assert!(
        !anchor
            .matches(&pool, task, anchor.project_revision as u64)
            .await
            .unwrap()
    );
    assert_eq!(attempts(&c).await, 2, "the retry itself starts nothing");
    let next = super::node_slots::offered(&c, 2).await;
    let successor = next.offered.lifecycle_binding.attempt_id;
    let starts = aq_human_work::history::starts(&pool, &[successor])
        .await
        .unwrap();
    assert_eq!(starts[&successor].view()["mechanism"], "task_retry");
    assert_eq!(
        starts[&successor].view()["predecessor_attempt_id"],
        serde_json::json!(predecessor)
    );
    let grant = super::handoff::granted(&mut c, &next).await;
    super::handoff::start(&c, &grant).await;
    native_offer::fail(&c, successor).await;
    let (_, replay) = retry(&c, operation, Some("one start")).await;
    assert_eq!(
        replay["data"]["receipt_refs"],
        receipt["data"]["receipt_refs"]
    );
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 3);
}

/// The first two attempts here both started and were released. A clock tie
/// or reversal cannot move a retry back across the intervening real start.
async fn assert_retry_ordering(c: &Case, first: Uuid, started: Uuid, closed: Uuid) {
    use aq_machine_control::owner_retry;
    let task = c.env.lineage.task_id;
    let mut tx = c.env.env.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    for offset in [0, 1] {
        sqlx::query(
            "UPDATE profiled_launches l SET graph_task_observation=jsonb_set(
               graph_task_observation,'{native_offer,offered,clock,server_time_ms}',
               to_jsonb(1000+CASE WHEN l.attempt_id=$1 THEN $2::int ELSE 0 END))
             FROM execution_attempts a WHERE l.attempt_id=a.attempt_id AND a.task_id=$3",
        )
        .bind(first)
        .bind(offset)
        .bind(task)
        .execute(&mut *tx)
        .await
        .unwrap();
        assert_eq!(
            owner_retry::predecessor(&mut tx, task).await.unwrap(),
            Some(started)
        );
    }
    sqlx::query("DELETE FROM profiled_never_granted_closures WHERE attempt_id=$1")
        .bind(closed)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(
        owner_retry::predecessor(&mut tx, task).await.unwrap(),
        Some(closed)
    );
    tx.rollback().await.unwrap();
}

/// The incident's gen8 owner retry must not admit the gen9 delivery return.
/// Repeated retries can acknowledge one pending release; only the next explicit
/// retry may start the later (gen11 in the incident) run.
#[tokio::test]
async fn owner_retry_delivery_return_requires_another_single_start_authorization() {
    use aq_playbook_domain::delivery_decisions::Settled;
    use aq_server::profiled_execution::settlement;

    let (mut c, git, predecessor, _) = delivery_retry_case("returns_exhausted").await;
    owner_actions(&mut c).await;
    let first_operation = Uuid::new_v4();
    let (_, first) = retry(&c, first_operation, Some("one start")).await;
    assert_eq!(first["data"]["disposition"], "confirmed", "{first}");
    assert_eq!(
        first["data"]["receipt_refs"],
        serde_json::json!([
            {"type":"replacement_release", "id":predecessor}
        ])
    );
    assert_eq!(first["data"]["affected_entities"], serde_json::json!([]));
    let (_, duplicate) = retry(&c, Uuid::new_v4(), Some("same pending retry")).await;
    assert_eq!(duplicate["data"]["disposition"], "confirmed", "{duplicate}");
    assert_eq!(
        duplicate["data"]["receipt_refs"],
        serde_json::json!([
            {"type":"existing_replacement_release", "id":predecessor}
        ])
    );
    let stale = aq_server::profiled_execution::replacement::assess_task(
        &c.env.env.state,
        c.env.lineage.task_id,
        (c.env.env.state.clock)().timestamp_millis() as u64,
    )
    .await
    .unwrap()
    .replacement()
    .unwrap()
    .clone();
    let gen7 = super::node_slots::offered(&c, 2).await;
    expire_retry_offer(&mut c, &gen7).await;
    let gen8 = super::node_slots::offered(&c, 2).await;
    assert_eq!(
        gen8.offered.offer.binding.assignment_generation,
        gen7.offered.offer.binding.assignment_generation + 1
    );
    let attempt = gen8.offered.lifecycle_binding.attempt_id;
    assert!(super::node_slots::poll_slot(&c, 1).await.is_empty());
    let task_ref = aq_delivery::commands::task_branch(c.env.lineage.task_id);
    aq_delivery::git_grant::fake::git(&git.repository, &["update-ref", &task_ref, &git.base]);
    let report = super::handoff::failed_with_push(&mut c, &gen8, &git.base).await;
    assert!(
        aq_server::profiled_execution::replacement::release(
            &c.env.env.state,
            c.env.lineage.task_id,
            &stale,
        )
        .await
        .is_err(),
        "a stale prepared offer cannot reuse the consumed release"
    );
    record_delivery_return_settlement(&c.env.env.pool, attempt, report).await;
    let mut tx = c.env.env.pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('aq.settlement_owner','aq.settlement-owner.auto.1',true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_auto_settlements SET disposition='held',reason='checks_failed',evidence='{}' WHERE report_id=$1")
        .bind(report).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','checks_failed',1000) ON CONFLICT(result_id) DO UPDATE SET decision='held',reason='checks_failed'")
        .bind(report).bind(c.env.lineage.task_id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        settlement::return_by_playbook(&c.env.env.state, report, "checks_failed")
            .await
            .unwrap(),
        Settled::Stale,
        "delivery cannot authorize an extra start after the owner's one start",
    );
    // Retained decisions from before this fix must be fenced at admission too.
    record_delivery_return_settlement(&c.env.env.pool, attempt, report).await;
    sqlx::query("UPDATE delivery_decisions SET decision='returned',reason='checks_failed',update_from_main=false WHERE result_id=$1 RETURNING result_id")
        .bind(report).fetch_one(&c.env.env.pool).await.unwrap();
    let facts = settlement::record_replacement_facts(&c.env.env.state, report)
        .await
        .unwrap();
    assert!(facts.source_retained && facts.effects_quiescent);
    nothing_offered(&c).await;
    // Legacy scheduling already released this exact claim before the
    // authorization check. Neither its return nor the release grants a run.
    let task = c.env.lineage.task_id;
    let now = (c.env.env.state.clock)().timestamp_millis() as u64;
    let assessment =
        aq_server::profiled_execution::replacement::assess_task(&c.env.env.state, task, now)
            .await
            .unwrap();
    let prior = assessment.replacement().unwrap();
    assert_eq!(prior.predecessor, attempt);
    assert!(prior.needs_release);
    let mut tx = c.env.env.pool.begin().await.unwrap();
    aq_profiled_state::replacement_sql::record_release(&mut tx, task, prior, now)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(!holds_claim(&c, attempt).await);
    let blocked = work(&c, task).await;
    assert_eq!(blocked["state"], "held", "{blocked}");
    assert_eq!(
        held_reason(&blocked).as_deref(),
        Some("replacement_result_retry_required")
    );
    assert_eq!(
        blocked["reasons"][0]["result_id"],
        serde_json::json!(report)
    );
    assert_eq!(
        blocked["reasons"][0]["attempt_id"],
        serde_json::json!(attempt)
    );
    let clock = c.env.env.state.clock.clone();
    let mode = c
        .mode
        .swap(native_offer::READY_WITHOUT_BLOCKERS, Ordering::SeqCst);
    // Cover one full candidate rotation without a worker poll. A second
    // pass off the discovery bucket must keep the same review alive.
    let mut later = clock() + chrono::Duration::minutes(31);
    while later.timestamp_millis() / 60_000 % 5 != (task.as_u128() % 5) as i64 {
        later += chrono::Duration::minutes(1);
    }
    crate::common::supervisor::session_token(
        &c.env.env.pool,
        None,
        later.timestamp_millis() as u64 - 1,
    )
    .await;
    for at in [later, later + chrono::Duration::minutes(1)] {
        c.env.env.state.clock = std::sync::Arc::new(move || at);
        aq_server::stall::followthrough::sweep(&c.env.env.state, &axum::Router::new())
            .await
            .unwrap();
        let view = work(&c, task).await;
        assert_eq!(
            view["recovery"]["action"], "review_retained_result_before_retry",
            "{view}"
        );
        assert!(view["recovery"]["last_progress_at"].is_string());
        assert!(view["recovery"]["next_check_at"].is_string());
    }
    c.env.env.state.clock = clock;
    c.mode.store(mode, Ordering::SeqCst);
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 3, "no unauthorized gen9");
    let (_, explicit) = retry(&c, Uuid::new_v4(), Some("one more start")).await;
    assert_eq!(explicit["data"]["disposition"], "confirmed", "{explicit}");
    assert_eq!(held_reason(&work(&c, task).await), None);
    let gen10 = super::node_slots::offered(&c, 2).await;
    expire_retry_offer(&mut c, &gen10).await;
    assert_retry_ordering(
        &c,
        predecessor,
        attempt,
        gen10.offered.lifecycle_binding.attempt_id,
    )
    .await;
    let (_, duplicate) = retry(&c, Uuid::new_v4(), Some("same pending retry")).await;
    assert_eq!(duplicate["data"]["disposition"], "confirmed", "{duplicate}");
    assert_eq!(
        duplicate["data"]["receipt_refs"],
        serde_json::json!([
            {"type":"existing_replacement_release", "id":attempt}
        ])
    );
    let gen11 = super::node_slots::offered(&c, 2).await;
    assert_ne!(gen11.offered.lifecycle_binding.attempt_id, attempt);
    let grant = super::handoff::granted(&mut c, &gen11).await;
    super::handoff::start(&c, &grant).await;
    nothing_offered(&c).await;
    native_offer::fail(&c, gen11.offered.lifecycle_binding.attempt_id).await;
    nothing_offered(&c).await;
    assert_eq!(attempts(&c).await, 5);
    let (_, replay) = retry(&c, first_operation, Some("one start")).await;
    assert_eq!(
        replay["data"]["receipt_refs"],
        first["data"]["receipt_refs"]
    );
}

#[tokio::test]
async fn binding_change_recovers_a_missing_check_without_inheriting_retry_authority() {
    use aq_server::profiled_execution::expiry::check_attempt_recovery;
    let (c, predecessor, revision) = binding_changed().await;
    let (pool, state) = (&c.env.env.pool, &c.env.env.state);
    let task = c.env.lineage.task_id;
    for current in [revision, revision + 1] {
        if current != revision {
            sqlx::query("UPDATE project_execution_bindings SET revision=$2 WHERE project_id=$1")
                .bind(c.env.lineage.project_id)
                .bind(current)
                .execute(pool)
                .await
                .unwrap();
        }
        for _ in 0..2 {
            check_attempt_recovery(state).await.unwrap();
        }
        let r = work(&c, task).await;
        assert_eq!(r["state"], "held");
        assert_eq!(r["recovery"]["action"], "review_project_revision", "{r}");
        assert!(r["recovery"]["next_check_at"].is_string());
        assert!(holds_claim(&c, predecessor).await);
        let jobs: Vec<(i64, bool, bool)> = sqlx::query_as(
            "SELECT project_revision,retry_operation_id IS NULL,last_checked_at_ms IS NOT NULL
             FROM task_attempt_recovery WHERE attempt_id=$1 AND next_check_at_ms IS NOT NULL",
        )
        .bind(predecessor)
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(jobs, vec![(current, true, true)]);
    }
    let launches: i64 =
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(task)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(launches, 1);
    assert_eq!(
        held_reason(&work(&c, task).await).as_deref(),
        Some("replacement_project_revision_changed")
    );
}

#[tokio::test]
async fn overdue_revision_hold_reaches_supervisor_and_work_without_another_poll() {
    let (mut c, predecessor, _) = binding_changed().await;
    c.mode
        .store(native_offer::READY_WITHOUT_BLOCKERS, Ordering::SeqCst);
    let now = (c.env.env.state.clock)() + chrono::Duration::minutes(31);
    c.env.env.state.clock = std::sync::Arc::new(move || now);
    let state = &c.env.env.state;
    let pool = &c.env.env.pool;
    crate::common::supervisor::session_token(pool, None, now.timestamp_millis() as u64 - 1).await;
    let task = c.env.lineage.task_id;
    for _ in 0..2 {
        aq_server::stall::followthrough::sweep(state, &axum::Router::new())
            .await
            .unwrap();
        let r = work(&c, task).await;
        assert_eq!(r["recovery"]["owner"], "global_supervisor", "{r}");
        assert_eq!(r["recovery"]["action"], "review_project_revision");
        assert!(r["recovery"]["next_check_at"].is_string());
        assert!(holds_claim(&c, predecessor).await);
    }
}

#[tokio::test]
async fn a_task_level_hold_is_rechecked_even_after_a_verified_claim_release() {
    use aq_server::profiled_execution::expiry::check_attempt_recovery;
    let (c, predecessor) = failed_once(None).await;
    let (pool, state) = (&c.env.env.pool, &c.env.env.state);
    let task = c.env.lineage.task_id;
    assert!(!holds_claim(&c, predecessor).await);
    sqlx::query("UPDATE project_execution_bindings SET revision=revision+1 WHERE project_id=$1")
        .bind(c.env.lineage.project_id)
        .execute(pool)
        .await
        .unwrap();
    holds::hold(
        pool,
        decision(&c, "replacement_project_revision_changed", 1),
        (state.clock)(),
    )
    .await;
    check_attempt_recovery(state).await.unwrap();
    assert!(!holds_claim(&c, predecessor).await);
    assert_eq!(
        work(&c, task).await["recovery"]["action"],
        "review_project_revision"
    );
    assert_eq!(attempts(&c).await, 1);
}

/// A completed upstream project can leave a waiter whose Graph blockers have
/// cleared but whose own placement is still held, even without a current claim.
#[tokio::test]
async fn pickup_respects_a_current_task_hold_after_claim_release() {
    use serde_json::json;
    let (c, predecessor) = failed_once(None).await;
    let (pool, state) = (&c.env.env.pool, &c.env.env.state);
    let task = c.env.lineage.task_id;
    assert!(!holds_claim(&c, predecessor).await);
    c.mode
        .store(native_offer::READY_WITHOUT_BLOCKERS, Ordering::SeqCst);
    let now = (state.clock)();
    let ms = now.timestamp_millis();
    let id = Uuid::new_v4();
    let finding = json!({
        "id":id,"cause":{"mechanism":"delivery_event","stage":"attempt","task":Uuid::new_v4(),
            "project":Uuid::new_v4(),"subject":Uuid::new_v4(),"state":"result_ready",
            "since_ms":ms-2,"expected_by_ms":ms-1},
        "owner":{"kind":"global_supervisor"},"status":{"kind":"resolved","at_ms":ms},
        "affected":{},"tracked_waiters":{(task.to_string()):c.env.lineage.project_id},
        "evidence":[],"next_action":"","next_check_ms":ms,"opened_at_ms":ms-1,
        "failed_mechanisms":[],"actions":[],"notices":0,"escalations":0,
        "resolution_notified":true
    });
    sqlx::query(
        "INSERT INTO supervisor_followthrough(singleton,ledger) VALUES(true,$1)
                 ON CONFLICT(singleton) DO UPDATE SET ledger=excluded.ledger",
    )
    .bind(json!({"format":1,"findings":{(id.to_string()):finding},"outbox":[]}))
    .execute(pool)
    .await
    .unwrap();

    holds::hold(
        pool,
        decision(&c, "replacement_project_revision_changed", 1),
        now,
    )
    .await;
    for expected in ["resolved", "verifying"] {
        aq_server::stall::followthrough::sweep(state, &axum::Router::new())
            .await
            .unwrap();
        let row: Value = sqlx::query_scalar(
            "SELECT ledger->'findings'->$1 FROM supervisor_followthrough WHERE singleton",
        )
        .bind(id.to_string())
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(row["status"]["kind"], expected, "{row}");
        assert_eq!(
            row["tracked_waiters"][task.to_string()],
            json!(c.env.lineage.project_id)
        );
        if expected == "resolved" {
            assert!(row["affected"].as_object().unwrap().is_empty());
            // Simulate clearing the independent gate. The next sweep must
            // still check for a real start even without a live dependency edge.
            holds::clear_closed(pool, task, now).await;
        } else {
            assert_eq!(row["affected"][task.to_string()]["state"], "ready");
        }
    }
}

#[tokio::test]
async fn ready_task_exposes_only_its_own_pickup_check_schedule() {
    use serde_json::json;
    let (c, predecessor) = failed_once(None).await;
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    let (pool, state) = (&c.env.env.pool, &c.env.env.state);
    assert!(!holds_claim(&c, predecessor).await);
    c.mode
        .store(native_offer::READY_WITHOUT_BLOCKERS, Ordering::SeqCst);

    let now = (state.clock)().timestamp_millis();
    let next = now + 60_000;
    let next_at = chrono::DateTime::from_timestamp_millis(next)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for (review_project, status, visible) in [
        (Uuid::new_v4(), "verifying", false),
        (project, "resolved", false),
        (project, "verifying", true),
    ] {
        let cause = aq_stall_ladder::followthrough::holds::review(
            review_project,
            task,
            predecessor,
            "policy".into(),
            (now - 120_000) as u64,
            String::new(),
        );
        let finding = json!({
            "cause":cause,
            "owner":{"kind":"global_supervisor"},
            "status":{"kind":status,"cleared_at_ms":now-1000},
            "last_reviewed_at_ms":now-2000,
            "next_check_ms":next,
        });
        sqlx::query(
            "INSERT INTO supervisor_followthrough(singleton,ledger) VALUES(true,$1)
                     ON CONFLICT(singleton) DO UPDATE SET ledger=excluded.ledger",
        )
        .bind(json!({"findings":{"review":finding}}))
        .execute(pool)
        .await
        .unwrap();

        let view = work(&c, task).await;
        assert_eq!(view["state"], "ready", "{view}");
        if visible {
            assert_eq!(
                view["recovery"],
                json!({"owner":"global_supervisor","action":"verify_pickup","next_check_at":next_at})
            );
        } else {
            assert!(view.get("recovery").is_none(), "{view}");
        }
    }
}

#[tokio::test]
async fn unscheduled_direct_hold_review_uses_the_exact_receipt_progress() {
    use serde_json::json;
    let (mut c, offer) = native_offer::published().await;
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    let attempt = offer.offered.lifecycle_binding.attempt_id;
    let report = super::handoff::unpublished(&mut c, &offer, &"5".repeat(40)).await;
    let pool = &c.env.env.pool;
    let progress: i64 = sqlx::query_scalar(
        "SELECT greatest((convert_from(s.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint,
                         (convert_from(r.receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint)
         FROM profiled_result_reports r JOIN profiled_stopped_receipts s USING (attempt_id)
         WHERE r.report_id=$1",
    )
    .bind(report)
    .fetch_one(pool)
    .await
    .unwrap();
    let checked = progress + 60_000;
    let at = chrono::DateTime::from_timestamp_millis(checked).unwrap();
    let iso = |time: chrono::DateTime<chrono::Utc>| {
        time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let expected_progress = json!(iso(
        chrono::DateTime::from_timestamp_millis(progress).unwrap()
    ));
    let expected_checked = json!(iso(at));
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
         VALUES($1,$2,'held','policy',$3)
         ON CONFLICT(result_id) DO UPDATE SET decision='held',reason='policy',update_from_main=NULL",
    )
    .bind(report)
    .bind(task)
    .bind(checked)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_attempt_recovery(project_id,project_revision,task_id,attempt_id,
            blocker,owner,action,last_checked_at_ms)
         SELECT project_id,revision,$2,$3,'delivery_policy_held','aq_worker','verify_retained_source',$4
         FROM project_execution_bindings WHERE project_id=$1
         ON CONFLICT(attempt_id,project_revision) DO UPDATE
           SET next_check_at_ms=NULL,last_checked_at_ms=EXCLUDED.last_checked_at_ms",
    )
    .bind(project)
    .bind(task)
    .bind(attempt)
    .bind(checked + 1000)
    .execute(pool)
    .await
    .unwrap();

    let check = async |identity, reason: &str, expected_action| {
        for (subject, current) in [(Uuid::new_v4(), false), (identity, true)] {
            let cause = aq_stall_ladder::followthrough::holds::review(
                project,
                task,
                subject,
                reason.into(),
                checked as u64,
                String::new(),
            );
            let finding = json!({
                "cause":cause,
                "owner":{"kind":"project_supervisor","project":project},
                "status":{"kind":"escalated"},
                "last_reviewed_at_ms":checked,
                "next_check_ms":checked+1000,
            });
            sqlx::query(
                "INSERT INTO supervisor_followthrough(singleton,ledger) VALUES(true,$1)
                         ON CONFLICT(singleton) DO UPDATE SET ledger=EXCLUDED.ledger",
            )
            .bind(json!({"findings":{"review":finding}}))
            .execute(pool)
            .await
            .unwrap();
            let view = work(&c, task).await;
            assert_eq!(view["state"], "held", "{view}");
            if current {
                let recovery = &view["recovery"];
                assert_eq!(recovery["owner"], "global_supervisor", "{view}");
                assert_eq!(recovery["action"], expected_action);
                assert_eq!(recovery["last_progress_at"], expected_progress);
                assert_eq!(recovery["last_checked_at"], expected_checked);
            } else {
                assert!(view.get("recovery").is_none(), "{view}");
            }
        }
    };
    check(report, "policy", "review_delivery_policy").await;

    // Retain the result but release its claim. Only the new task hold pins it.
    sqlx::query(
        "INSERT INTO profiled_replacement_releases
         SELECT a.attempt_id,a.task_id,'failed_attempt_replacement',
                h.state#>>'{stop,receipt,digest}',h.state#>>'{retention,receipt,digest}',
                h.state#>>'{effects,receipt,digest}',1,$2
         FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id)
         WHERE a.attempt_id=$1",
    )
    .bind(attempt)
    .bind(checked)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
        .bind(attempt)
        .execute(pool)
        .await
        .unwrap();
    holds::hold(pool, decision(&c, "stall_quarantined", 1), at).await;
    let comment: Uuid = sqlx::query_scalar(
        "SELECT comment_id FROM task_holds_current WHERE (task_id,attempt_id)=($1,$2)",
    )
    .bind(task)
    .bind(attempt)
    .fetch_one(pool)
    .await
    .unwrap();
    check(
        comment,
        "stall_quarantined",
        "verify_disposition_and_protected_delivery",
    )
    .await;
}

#[tokio::test]
async fn grouped_review_only_exposes_the_waiting_tasks_schedule() {
    use serde_json::json;
    let (c, _, _) = binding_changed().await;
    let pool = &c.env.env.pool;
    let task = c.env.lineage.task_id;
    let project = c.env.lineage.project_id;
    let root = Uuid::new_v4();
    let other = Uuid::new_v4();
    let now = (c.env.env.state.clock)().timestamp_millis();
    let finding = json!({
        "cause":{"mechanism":"hold_review","task":root,"project":other,"state":"private_reason","since_ms":now-999999},
        "owner":{"kind":"project_supervisor","project":other},
        "last_reviewed_at_ms":now-1000,
        "status":{"kind":"recovering"}, "next_check_ms":now+60000,
        "affected":{(task.to_string()):{"project":project,"state":"waiting"}}
    });
    for (target, status, phase, action) in [
        (other, "recovering", "waiting", None),
        (project, "resolved", "waiting", None),
        (project, "recovering", "picked_up", None),
        (
            project,
            "recovering",
            "waiting",
            Some("review_prerequisite"),
        ),
        (project, "escalated", "waiting", Some("review_prerequisite")),
    ] {
        let mut row = finding.clone();
        row["affected"][task.to_string()]["project"] = json!(target);
        row["affected"][task.to_string()]["state"] = json!(phase);
        row["status"]["kind"] = json!(status);
        sqlx::query(
            "INSERT INTO supervisor_followthrough(singleton,ledger) VALUES(true,$1)
                     ON CONFLICT(singleton) DO UPDATE SET ledger=excluded.ledger",
        )
        .bind(json!({"findings":{(root.to_string()):row}}))
        .execute(pool)
        .await
        .unwrap();
        let view = work(&c, task).await;
        assert_eq!(view["recovery"]["action"].as_str(), action, "{view}");
        if action.is_some() {
            let owner = if status == "escalated" {
                "global_supervisor"
            } else {
                "project_supervisor"
            };
            assert_eq!(view["recovery"]["owner"], owner);
            assert!(view["recovery"]["next_check_at"].is_string());
            for field in ["last_progress_at", "last_checked_at", "blocked_since"] {
                assert!(view["recovery"].get(field).is_none());
            }
        }
        for private in [root.to_string(), other.to_string(), "private_reason".into()] {
            assert!(!view.to_string().contains(&private));
        }
    }

    // A direct review can expose its own completed check even without a
    // scheduled attempt. It carries no evidence of forward progress.
    let (reason, comment, _, _) = hold_rows(&c, task).await.pop().unwrap();
    let cause = aq_stall_ladder::followthrough::holds::review(
        project,
        task,
        comment,
        reason,
        (now - 999999) as u64,
        String::new(),
    );
    let mut direct = finding.clone();
    direct["cause"] = json!(cause);
    direct["status"]["kind"] = json!("escalated");
    direct["affected"] = json!({});
    sqlx::query("UPDATE supervisor_followthrough SET ledger=$1 WHERE singleton")
        .bind(json!({"findings":{(root.to_string()):direct}}))
        .execute(pool)
        .await
        .unwrap();
    let view = work(&c, task).await;
    let recovery = &view["recovery"];
    assert_eq!(recovery["owner"], "global_supervisor");
    assert_eq!(recovery["action"], "review_project_revision");
    assert!(recovery["last_checked_at"].is_string());
    assert!(recovery.get("last_progress_at").is_none());

    let reason = aq_stall_ladder::followthrough::holds::DRAFT_REVIEW;
    let subject = aq_stall_ladder::followthrough::holds::review(
        project,
        task,
        root,
        reason.into(),
        1,
        String::new(),
    )
    .subject;
    direct["cause"]["state"] = json!(reason);
    direct["cause"]["subject"] = json!(subject);
    sqlx::query("UPDATE supervisor_followthrough SET ledger=$1 WHERE singleton")
        .bind(json!({"findings":{(root.to_string()):direct}}))
        .execute(pool)
        .await
        .unwrap();
    for (gate, satisfied, state, expected) in [
        (root, false, "draft", true),
        (other, false, "draft", false),
        (root, true, "draft", false),
        (root, false, "active", false),
    ] {
        let waiting = json!({"state":"waiting","blockers":[{"id":gate,"satisfied":satisfied,"task_state":state}]});
        let review = aq_human_work::recovery::read(pool, project, task, now, &waiting)
            .await
            .unwrap();
        assert_eq!(review.is_some(), expected);
        if let Some(view) = review {
            assert_eq!(view["owner"], "global_supervisor");
            assert_eq!(view["action"], "review_draft_after_receipt_reconciliation");
        }
    }
}
