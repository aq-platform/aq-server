//! Self-repair P46, R16: a node takes a project's work for a harness only
//! after the project's `node_check` passed there, in the attempt's sandbox
//! setup. A new boot, worker build or command list runs it again while the
//! earlier pass stands. The job travels on the environment-job transport.
use super::*;
use aq_environments::qualify::{Gate, Want, gate, untold_failure};

const OPEN: &str = "/v1/worker/environments/qualify";
const COMPLETE: &str = "/v1/worker/environments/qualify/complete";

/// The plain node (`NODE`) registered with `boot`.
async fn registered(h: &Harness, boot: Uuid) -> Uuid {
    let node = h.nodes[2];
    let mut tx = h.pool.begin().await.unwrap();
    // A synthetic registration in this disposable database, past the guards.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO execution_nodes(node_id,state) VALUES($1,jsonb_build_object('identity',jsonb_build_object('boot_id',$2::text)))
         ON CONFLICT(node_id) DO UPDATE SET state=EXCLUDED.state",
    )
    .bind(node)
    .bind(boot.to_string())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    node
}

fn want<'a>(h: &Harness, node: Uuid, boot: Uuid, commands: &'a [String], setup: Value) -> Want<'a> {
    Want {
        node,
        boot,
        project: h.project,
        harness: "claude",
        commands,
        limit_secs: 600,
        setup,
    }
}

async fn open(h: &Harness, bearer: &str) -> Vec<Value> {
    let (status, body) = send(h, OPEN, bearer, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["jobs"].as_array().unwrap().clone()
}

async fn complete(
    h: &Harness,
    bearer: &str,
    job: &Value,
    passed: bool,
    output: &str,
) -> StatusCode {
    let body = json!({"job_id": job["job_id"], "passed": passed, "output": output});
    send(h, COMPLETE, bearer, Some(body)).await.0
}

/// The node's one open job.
async fn the_job(h: &Harness) -> Value {
    let mut jobs = open(h, NODE).await;
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    jobs.remove(0)
}

/// A new main head of the project.
async fn main_moves(h: &Harness, head: &str) {
    sqlx::query(
        "INSERT INTO profiled_main_syncs(project_id,repository_id,binding_generation,reference,retention_handle,head,synced_at_ms,recorded_at_ms)
         SELECT $1,$2,1,'refs/heads/main',$3,$4,n,n FROM (SELECT count(*)+1 AS n FROM profiled_main_syncs) c",
    )
    .bind(h.project)
    .bind(h.repository)
    .bind(Uuid::new_v4())
    .bind(head)
    .execute(&h.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_first_check_queues_one_job_and_only_a_pass_qualifies() {
    let h = harness().await;
    let boot = Uuid::new_v4();
    let node = registered(&h, boot).await;
    let commands = vec!["pg_isready".to_owned()];
    let setup = json!({"environment": "postgres17", "postgres": true});
    let w = want(&h, node, boot, &commands, setup.clone());

    // An empty check qualifies at once and queues nothing.
    let none = want(&h, node, boot, &[], setup.clone());
    assert_eq!(gate(&h.pool, &none).await.unwrap(), Gate::Qualified);
    assert!(open(&h, NODE).await.is_empty());

    // The first ask queues one job; asking again does not queue another.
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Pending);
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Pending);
    let job = the_job(&h).await;
    assert_eq!(job["commands"], json!(commands));
    assert_eq!(job["setup"], setup);
    assert_eq!(job["limit_secs"], 600, "the time the node gives the check");
    assert_eq!(job["harness"], "claude");
    assert_eq!(job["repository_id"], json!(h.repository));
    assert_eq!(job["commit"], Value::Null, "no main head recorded yet");
    assert!(
        open(&h, BUILDER).await.is_empty(),
        "only the node's own jobs"
    );
    assert_eq!(
        complete(&h, BUILDER, &job, true, "").await,
        StatusCode::CONFLICT
    );

    // A failure keeps the node out and shows the last 4 KiB of output once.
    let output = format!("{}tail", "x".repeat(5000));
    assert_eq!(
        complete(&h, NODE, &job, false, &output).await,
        StatusCode::OK
    );
    assert_eq!(
        complete(&h, NODE, &job, false, &output).await,
        StatusCode::OK
    );
    assert_eq!(
        complete(&h, NODE, &job, true, "").await,
        StatusCode::CONFLICT
    );
    let Gate::Failed(tail) = gate(&h.pool, &w).await.unwrap() else {
        panic!("a failure does not qualify")
    };
    assert_eq!(tail.len(), 4096);
    assert!(tail.ends_with("tail"));
    assert!(
        open(&h, NODE).await.is_empty(),
        "a failure is not run again as is"
    );
    let told = untold_failure(&h.pool, &w).await.unwrap();
    assert_eq!(told, Some(tail.clone()));
    let again = untold_failure(&h.pool, &w).await.unwrap();
    assert_eq!(again, None, "the supervisor is told once");

    // A new main head runs it again; a failure leaves no pass standing.
    main_moves(&h, &"a".repeat(40)).await;
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Pending);
    let job = the_job(&h).await;
    assert_eq!(job["commit"], json!("a".repeat(40)));
    assert_eq!(complete(&h, NODE, &job, true, "ok\n").await, StatusCode::OK);
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Qualified);
    assert!(open(&h, NODE).await.is_empty());
}

/// R16: a reboot, a worker roll or a changed command list runs the check
/// again, and the node keeps the project's work while it runs.
#[tokio::test]
async fn an_old_pass_stays_valid_while_the_new_check_runs() {
    let h = harness().await;
    let boot = Uuid::new_v4();
    let node = registered(&h, boot).await;
    let commands = vec!["pg_isready".to_owned()];
    let setup = json!({"postgres": true});
    let w = want(&h, node, boot, &commands, setup.clone());
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Pending);
    let first = the_job(&h).await;
    assert_eq!(complete(&h, NODE, &first, true, "").await, StatusCode::OK);
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Qualified);

    // Changed commands: a new job, and the node stays qualified meanwhile.
    let changed = vec!["pg_isready".to_owned(), "psql -c 'select 1'".to_owned()];
    let w2 = want(&h, node, boot, &changed, setup.clone());
    assert_eq!(gate(&h.pool, &w2).await.unwrap(), Gate::Qualified);
    let job = the_job(&h).await;
    assert_ne!(job["job_id"], first["job_id"]);
    assert_eq!(job["commands"], json!(changed));

    // A new worker build before the node answered: the pass still stands.
    sqlx::query("UPDATE nodes SET worker_version='0.3.4' WHERE id=$1")
        .bind(node)
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(gate(&h.pool, &w2).await.unwrap(), Gate::Qualified);
    let rolled = the_job(&h).await;
    assert_ne!(rolled["job_id"], job["job_id"]);
    assert_eq!(
        complete(&h, NODE, &job, true, "").await,
        StatusCode::CONFLICT,
        "the replaced job"
    );
    assert_eq!(complete(&h, NODE, &rolled, true, "").await, StatusCode::OK);
    assert_eq!(gate(&h.pool, &w2).await.unwrap(), Gate::Qualified);
    assert!(open(&h, NODE).await.is_empty());

    // A new boot: qualified at once; the job is listed once the node registered it.
    let reboot = Uuid::new_v4();
    let w3 = want(&h, node, reboot, &changed, setup);
    assert_eq!(gate(&h.pool, &w3).await.unwrap(), Gate::Qualified);
    assert!(
        open(&h, NODE).await.is_empty(),
        "not for a boot the node has not registered"
    );
    registered(&h, reboot).await;
    let job = the_job(&h).await;
    let stale = json!({"job_id": Uuid::new_v4()});
    assert_eq!(
        complete(&h, NODE, &stale, true, "").await,
        StatusCode::CONFLICT
    );
    // The new check fails: the old pass no longer counts.
    assert_eq!(
        complete(&h, NODE, &job, false, "no response\n").await,
        StatusCode::OK
    );
    assert_eq!(
        gate(&h.pool, &w3).await.unwrap(),
        Gate::Failed("no response\n".into())
    );
}

/// R16: the result's key includes the sandbox setup, so a pass in one
/// environment does not qualify the node for another, nor a failure block it.
#[tokio::test]
async fn each_sandbox_setup_has_its_own_result() {
    let h = harness().await;
    let boot = Uuid::new_v4();
    let node = registered(&h, boot).await;
    let commands = vec!["node --version".to_owned()];
    let plain = want(&h, node, boot, &commands, json!({"environment": "base"}));
    let browser = want(&h, node, boot, &commands, json!({"environment": "browser"}));
    assert_eq!(gate(&h.pool, &plain).await.unwrap(), Gate::Pending);
    let job = the_job(&h).await;
    assert_eq!(complete(&h, NODE, &job, true, "").await, StatusCode::OK);
    assert_eq!(gate(&h.pool, &plain).await.unwrap(), Gate::Qualified);

    assert_eq!(gate(&h.pool, &browser).await.unwrap(), Gate::Pending);
    let job = the_job(&h).await;
    assert_eq!(job["setup"], json!({"environment": "browser"}));
    assert_eq!(
        complete(&h, NODE, &job, false, "no chromium\n").await,
        StatusCode::OK
    );
    assert_eq!(
        gate(&h.pool, &browser).await.unwrap(),
        Gate::Failed("no chromium\n".into())
    );
    assert_eq!(gate(&h.pool, &plain).await.unwrap(), Gate::Qualified);
    // Asking for one setup after the other queues nothing again.
    assert!(open(&h, NODE).await.is_empty());
    // The pass in the other setup does not hide this failure from the supervisor.
    let told = untold_failure(&h.pool, &browser).await.unwrap();
    assert_eq!(told.as_deref(), Some("no chromium\n"));
}

/// R16: a job the node could not run, or stopped at the time limit, arrives
/// as a failure with its reason, and a changed limit runs it again.
#[tokio::test]
async fn a_job_that_could_not_run_is_a_failure_with_its_reason_until_the_limit_changes() {
    let h = harness().await;
    let boot = Uuid::new_v4();
    let node = registered(&h, boot).await;
    let commands = vec!["cargo --version".to_owned()];
    let w = want(&h, node, boot, &commands, json!({}));
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Pending);
    let job = the_job(&h).await;
    let reason = "aq-worker: the check was stopped after 600 s (node_check_limit_secs)\n";
    assert_eq!(
        complete(&h, NODE, &job, false, reason).await,
        StatusCode::OK
    );
    assert_eq!(
        gate(&h.pool, &w).await.unwrap(),
        Gate::Failed(reason.into())
    );
    let longer = Want {
        limit_secs: 1200,
        ..want(&h, node, boot, &commands, json!({}))
    };
    assert_eq!(gate(&h.pool, &longer).await.unwrap(), Gate::Pending);
    assert_eq!(the_job(&h).await["limit_secs"], 1200);
}

/// R16: the check is the probe that brings a failing node and harness back.
#[tokio::test]
async fn a_pass_ends_the_launch_failure_streak_of_the_node_and_harness() {
    let h = harness().await;
    let boot = Uuid::new_v4();
    let node = registered(&h, boot).await;
    for harness in ["claude", "codex"] {
        sqlx::query(
            "INSERT INTO node_harness_launch_health(node_id,harness,boot_id,worker_build,streak,last_attempt_id,last_error,last_failed_at_ms)
             VALUES($1,$2,$3,'0.3.3',4,$4,'docker image pull failed',1)",
        )
        .bind(node)
        .bind(harness)
        .bind(boot)
        .bind(Uuid::new_v4())
        .execute(&h.pool)
        .await
        .unwrap();
    }
    let streaks = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT harness FROM node_harness_launch_health ORDER BY harness",
        )
        .fetch_all(&h.pool)
        .await
        .unwrap()
    };
    let commands = vec!["docker info".to_owned()];
    let w = want(&h, node, boot, &commands, json!({}));
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Pending);
    let job = the_job(&h).await;
    assert_eq!(
        complete(&h, NODE, &job, false, "no daemon\n").await,
        StatusCode::OK
    );
    assert_eq!(
        streaks().await,
        ["claude", "codex"],
        "a failure ends nothing"
    );
    main_moves(&h, &"b".repeat(40)).await;
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Pending);
    let job = the_job(&h).await;
    assert_eq!(complete(&h, NODE, &job, true, "").await, StatusCode::OK);
    assert_eq!(streaks().await, ["codex"], "only the job's own harness");
}

/// The node fetches its open job's commit through `/v1/git` with its node
/// credential and `AQ-Environment-Job`, as a builder fetches a build job's.
#[tokio::test]
async fn a_node_may_fetch_only_its_open_qualification_jobs_commit() {
    use aq_delivery::git_grant::fake::FakeGitHttp;
    let h = harness().await;
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGitHttp::start(dir.path(), h.repository, "refs/heads/main").await;
    sqlx::query(
        "INSERT INTO profiled_main_syncs(project_id,repository_id,binding_generation,reference,retention_handle,head,synced_at_ms,recorded_at_ms)
         VALUES($1,$2,1,'refs/heads/main',$3,$4,1,1)",
    )
    .bind(h.project)
    .bind(h.repository)
    .bind(Uuid::new_v4())
    .bind(&fake.base)
    .execute(&h.pool)
    .await
    .unwrap();
    let boot = Uuid::new_v4();
    let node = registered(&h, boot).await;
    let commands = vec!["true".to_owned()];
    let w = want(&h, node, boot, &commands, json!({}));
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Pending);
    let job = open(&h, NODE).await.remove(0);
    let id: Uuid = serde_json::from_value(job["job_id"].clone()).unwrap();
    let router = git_router(&h, &fake);
    let fetch = |token: &str| {
        let request = Request::builder()
            .uri(format!(
                "/v1/git/{}/info/refs?service=git-upload-pack",
                h.repository
            ))
            .header("authorization", format!("Bearer {token}"))
            .header("aq-environment-job", id.to_string())
            .body(Body::empty())
            .unwrap();
        let router = router.clone();
        async move { router.oneshot(request).await.unwrap().status() }
    };
    assert_eq!(fetch(NODE).await, StatusCode::OK);
    assert_eq!(
        fetch(BUILDER).await,
        StatusCode::FORBIDDEN,
        "another node's job"
    );
    assert_eq!(complete(&h, NODE, &job, true, "").await, StatusCode::OK);
    assert_eq!(fetch(NODE).await, StatusCode::FORBIDDEN, "an answered job");
}
