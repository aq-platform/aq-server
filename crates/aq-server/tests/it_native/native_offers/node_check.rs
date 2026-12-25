//! Self-repair R16, through real offers: a node is qualified by the project's
//! `node_check`, which tests the node and not main. `sandbox_check` gates
//! nothing, a pass stands while a new check runs, a job that could not run
//! refuses with its reason, and a pass ends the pair's launch failure streak.
use super::*;
use crate::common::native_offer::{Case, post};
use serde_json::json;

async fn set(c: &Case, name: &str, value: Value) {
    sqlx::query(
        "INSERT INTO scoped_playbook_settings(key,value,revision) VALUES($1,$2,1)
         ON CONFLICT(key) DO UPDATE SET value=EXCLUDED.value,revision=scoped_playbook_settings.revision+1",
    )
    .bind(format!("project.{}.{name}", c.env.lineage.project_id))
    .bind(value)
    .execute(&c.env.env.pool)
    .await
    .unwrap();
}

/// The node's one open qualification job: its id, harness and what it runs.
async fn open_job(c: &Case) -> (Uuid, String, Value) {
    sqlx::query_as(
        "SELECT job_id,harness,job FROM node_project_qualifications WHERE node_id=$1 AND passed IS NULL",
    )
    .bind(c.env.env.node)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap()
}

async fn answer(c: &Case, job: Uuid, passed: bool, output: &str) {
    let body = json!({"job_id": job, "passed": passed, "output": output});
    let r = post(
        &c.env.env.state,
        &c.env.env.credential,
        "/v1/worker/environments/qualify/complete",
        serde_json::to_vec(&body).unwrap(),
    )
    .await;
    assert_eq!(r.status(), 200);
}

/// A poll, after its assembly ended, published no attempt.
async fn not_offered(c: &Case) {
    let (status, body) = poll(c).await;
    assert_eq!(status, 200, "{body}");
    assembled(c).await;
    assert!(poll_offers(&body).is_empty(), "{body}");
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM execution_attempts")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 0, "no attempt published");
}

#[tokio::test]
async fn a_broken_main_and_a_roll_of_every_node_leave_the_projects_tasks_offered() {
    let c = setup().await;
    let pool = &c.env.env.pool;
    // What agents run before handing back fails on a broken main. The node
    // check does not build main, so it cannot.
    set(&c, "sandbox_check", json!(["cargo test --workspace"])).await;
    let check = json!(["cargo --version", "pg_isready"]);
    set(&c, "node_check", check.clone()).await;
    // A node that never passed runs its job first: the node check only.
    not_offered(&c).await;
    let (first, _, job) = open_job(&c).await;
    assert_eq!(job["commands"], check);
    answer(&c, first, true, "cargo 1.90.0\naccepting connections\n").await;
    // Main moves to a broken head, and every node is rolled to a new worker build.
    sqlx::query(
        "INSERT INTO profiled_main_syncs(project_id,repository_id,binding_generation,reference,retention_handle,head,synced_at_ms,recorded_at_ms)
         SELECT project_id,(binding->>'repository_id')::uuid,1,'refs/heads/main',$2,$3,9000000000000,9000000000000
           FROM project_execution_bindings WHERE project_id=$1 AND binding->>'repository_id' IS NOT NULL",
    )
    .bind(c.env.lineage.project_id)
    .bind(Uuid::new_v4())
    .bind("b".repeat(40))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE nodes SET worker_version=worker_version||'+rolled'")
        .execute(pool)
        .await
        .unwrap();
    // The project's task is still offered: the pass stands while the new check runs.
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(poll_offers(&body).len(), 1);
    let (second, _, job) = open_job(&c).await;
    assert_ne!(second, first, "the rolled node runs the check again");
    assert_eq!(job["commands"], check, "never the hand-back check");
}

#[tokio::test]
async fn a_job_that_could_not_run_refuses_with_its_reason_and_a_pass_ends_the_launch_streak() {
    let c = setup().await;
    let pool = &c.env.env.pool;
    set(&c, "node_check", json!(["pg_isready"])).await;
    not_offered(&c).await;
    let (job, harness, asked) = open_job(&c).await;
    assert_eq!(asked["limit_secs"], 600, "the Setting's default");
    // The node could not run the job: a failure with its reason, on the task.
    let reason = "aq-worker: the job's commit could not be checked out: connection refused\n";
    answer(&c, job, false, reason).await;
    not_offered(&c).await;
    let refusal: Value = sqlx::query_scalar(
        "SELECT refusal FROM task_offer_refusals WHERE refusal->>'code'='node_not_qualified'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(refusal["output_tail"], reason, "{refusal}");
    // The pair is also past its launch failure streak, inside its backoff.
    sqlx::query(
        "INSERT INTO node_harness_launch_health(node_id,harness,boot_id,worker_build,streak,last_attempt_id,last_error,last_failed_at_ms)
         SELECT id,$2,$3,worker_version,9,$4,'docker image pull failed',9000000000000 FROM nodes WHERE id=$1",
    )
    .bind(c.env.env.node)
    .bind(&harness)
    .bind(c.request.identity.boot_id)
    .bind(Uuid::new_v4())
    .execute(pool)
    .await
    .unwrap();
    // A changed time limit runs the failed check again, though the pair backs off.
    set(&c, "node_check_limit_secs", json!(900)).await;
    not_offered(&c).await;
    let (again, _, asked) = open_job(&c).await;
    assert_ne!(again, job);
    assert_eq!(asked["limit_secs"], 900);
    // Its pass ends the streak: the pair gets the task.
    answer(&c, again, true, "accepting connections\n").await;
    let streaks: i64 = sqlx::query_scalar("SELECT count(*) FROM node_harness_launch_health")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(streaks, 0);
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(poll_offers(&body).len(), 1);
}
