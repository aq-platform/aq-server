//! Self-repair R10: a pause or a delivery hold names the merge, deploy or task it waits for
//! (`until`) and ends when that has happened; a pending question closes with its task.
//! `hold_ends::sweep` is the server's minute check, called here directly.
use super::holds::{failed_once, hold_rows, owner_action, owner_actions, system_comments};
use crate::common::native_offer::{self, Case, poll, poll_offered};
use aq_machine_control::holds;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use tower::ServiceExt;
use uuid::Uuid;

const PULL_REQUEST: i64 = 1103;

async fn sweep(c: &Case) -> (u64, u64, u64) {
    aq_server::hold_ends::sweep(&c.env.env.state).await
}

/// Delivery records the merge of the case's pull request as commit `sha`.
async fn merged(c: &Case, sha: &str) {
    sqlx::query(
        "INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,
            target_ref,expected_head_sha,merge_sha,observed_at_ms)
         VALUES(gen_random_uuid(),$1,gen_random_uuid(),$2,'{}','refs/heads/main',$3,$4,1)",
    )
    .bind(c.env.lineage.project_id)
    .bind(PULL_REQUEST)
    .bind("b".repeat(40))
    .bind(sha)
    .execute(&c.env.env.pool)
    .await
    .unwrap();
}

/// The server deployed commit `sha`.
async fn deployed(c: &Case, sha: &str) {
    sqlx::query(
        "INSERT INTO server_operations(operation_id,kind,commit_sha,reason,requested_by,
            requested_via,requested_at_ms,deadline_ms,boot_id,state,finished_at_ms)
         VALUES(gen_random_uuid(),'deploy',$1,'ship the fix',$2,'owner',1,2,gen_random_uuid(),
            'succeeded',3)",
    )
    .bind(sha)
    .bind(c.env.actor)
    .execute(&c.env.env.pool)
    .await
    .unwrap();
}

async fn owner_post(c: &Case, path: &str, body: Value) -> (axum::http::StatusCode, Value) {
    let res = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::post(path)
                .header("x-aq-dev-email", "owner@localhost")
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn hold(c: &Case, until: Value) -> (axum::http::StatusCode, Value) {
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    owner_post(
        c,
        &format!("/api/projects/{project}/tasks/{task}/delivery-holds"),
        json!({"operation_id":Uuid::new_v4(),"mode":"queue","reason":"Migration order",
            "release_condition":"merges after #1103","until":until}),
    )
    .await
}

async fn active_holds(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM delivery_admission_active_holds WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_queue_hold_ends_when_the_pull_request_it_names_is_merged() {
    let mut c = native_offer::setup().await;
    owner_actions(&mut c).await;
    // An end AQ cannot wait for is refused: a merge names a pull request or a task.
    let (status, body) = hold(&c, json!({"on":"merge","commit":"a".repeat(40)})).await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = hold(&c, json!({"on":"merge","pull_request":PULL_REQUEST})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["ends_on"],
        json!({"on":"merge","pull_request":PULL_REQUEST,"project_id":c.env.lineage.project_id})
    );
    assert_eq!(sweep(&c).await, (0, 0, 0), "not merged yet");
    assert_eq!(active_holds(&c).await, 1);

    merged(&c, &"a".repeat(40)).await;
    assert_eq!(sweep(&c).await, (0, 1, 0));
    assert_eq!(active_holds(&c).await, 0);
    let (actor, reason): (Value, String) = sqlx::query_as(
        "SELECT w.actor,w.reason FROM delivery_admission_withdrawals w
         JOIN delivery_admission_holds h USING(hold_id) WHERE h.task_id=$1",
    )
    .bind(c.env.lineage.task_id)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    assert_eq!(actor, json!({"kind":"aq"}));
    assert_eq!(
        reason,
        "AQ: the hold ended by itself: pull request #1103 is merged."
    );
    assert_eq!(sweep(&c).await, (0, 0, 0), "an ended hold is ended once");
    // The schema-checked owner read shows what the hold waited for and that AQ ended it.
    let shown = super::holds::human_read(&c, c.env.lineage.task_id, "work").await;
    let shown = &shown["data"]["delivery_holds"][0];
    assert_eq!(shown["ends_on"]["on"], "merge", "{shown}");
    assert_eq!(shown["active"], false, "{shown}");
    assert_eq!(
        shown["withdrawal"]["actor"],
        json!({"kind":"aq"}),
        "{shown}"
    );
}

fn pause(c: &Case, until: Value) -> Value {
    let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
    let operation = Uuid::new_v4();
    json!({"operation_id":operation,"kind":"task.pause","reason":"needs the fix",
        "subject":{"type":"task","id":task,"revision":"1"},"expected_versions":{"task":"1"},
        "payload":{"operation_id":operation,"project_id":project,"expected_version":"1",
            "until":until}})
}

#[tokio::test]
async fn a_pause_ends_when_the_merge_it_names_is_deployed() {
    let mut c = native_offer::setup().await;
    owner_actions(&mut c).await;
    let (task, project) = (c.env.lineage.task_id, c.env.lineage.project_id);
    // A pause cannot wait for its own task.
    let (status, body) = owner_action(&c, pause(&c, json!({"on":"task","task_id":task}))).await;
    assert_ne!(body["data"]["disposition"], "confirmed", "{status} {body}");
    let until = json!({"on":"deploy","pull_request":PULL_REQUEST});
    let (status, body) = owner_action(&c, pause(&c, until)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let held = holds::current(&c.env.env.pool, project, task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        held.ends_on,
        json!({"on":"command","command":"task.resume",
            "until":{"on":"deploy","pull_request":PULL_REQUEST,"project_id":project}})
    );
    assert_eq!(
        holds::ends_on_words(&held.ends_on),
        "Ends by itself when pull request #1103 runs in the deployed server, or on task.resume."
    );

    // Merged is not deployed: the fix is not usable yet.
    let sha = "c".repeat(40);
    merged(&c, &sha).await;
    assert_eq!(sweep(&c).await, (0, 0, 0));
    deployed(&c, &"d".repeat(40)).await;
    assert_eq!(sweep(&c).await, (0, 0, 0), "another commit is deployed");
    let (status, body) = poll(&c).await;
    native_offer::assembled(&c).await;
    assert_eq!(status, 200, "{body}");
    assert!(super::holds::offered_tasks(&body).is_empty(), "{body}");

    sqlx::query("UPDATE server_operations SET commit_sha=$1")
        .bind(&sha)
        .execute(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(sweep(&c).await, (1, 0, 0));
    assert_eq!(sweep(&c).await, (0, 0, 0));
    let rows = hold_rows(&c, task).await;
    assert!(
        rows.iter()
            .any(|r| r.0 == "paused" && r.3.as_deref() == Some("ended")),
        "{rows:?}"
    );
    let comments = system_comments(&c, task).await;
    assert!(
        comments.iter().any(|(_, b)| b
            == "AQ: this task's pause ended by itself: pull request #1103 runs in the deployed server."),
        "{comments:?}"
    );
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(super::holds::offered_tasks(&body), [task], "{body}");
}

#[tokio::test]
async fn a_pending_question_closes_when_its_task_completes() {
    let (mut c, predecessor) = failed_once(None).await;
    owner_actions(&mut c).await;
    let decision = super::self_clearing::ask(&c, predecessor).await;
    assert_eq!(sweep(&c).await, (0, 0, 0), "the task is still active");
    // AQ completed the task.
    c.mode.store(10, Ordering::SeqCst);
    assert_eq!(sweep(&c).await, (0, 0, 1));
    let (state, closed): (String, Option<i64>) =
        sqlx::query_as("SELECT state,closed_at_ms FROM question_decisions WHERE decision_id=$1")
            .bind(decision)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(state, "closed");
    assert!(closed.is_some());
    assert_eq!(sweep(&c).await, (0, 0, 0));
    // Nothing is left to answer.
    let (status, body) = owner_post(
        &c,
        "/api/v1/commands/question.answer",
        json!({"operation_id":Uuid::new_v4(),"params":{"decision_id":decision,
            "expected_revision":"1","answer":"The disposable one"}}),
    )
    .await;
    assert_eq!(body["data"]["disposition"], "conflict", "{status} {body}");
    let state: String =
        sqlx::query_scalar("SELECT state FROM question_decisions WHERE decision_id=$1")
            .bind(decision)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(state, "closed");
}
