//! Self-repair P46: a node takes a project's work for a harness only after
//! the project's `sandbox_check` passed there at its current boot, worker
//! build and commands. The job travels on the environment-job transport.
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

#[tokio::test]
async fn a_new_boot_build_or_check_queues_one_job_and_only_a_pass_qualifies() {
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
    let jobs = open(&h, NODE).await;
    let [job] = jobs.as_slice() else {
        panic!("{jobs:?}")
    };
    assert_eq!(job["commands"], json!(commands));
    assert_eq!(job["setup"], setup);
    assert_eq!(job["harness"], "claude");
    assert_eq!(job["repository_id"], json!(h.repository));
    assert_eq!(job["commit"], Value::Null, "no main head recorded yet");
    assert!(
        open(&h, BUILDER).await.is_empty(),
        "only the node's own jobs"
    );
    assert_eq!(
        complete(&h, BUILDER, job, true, "").await,
        StatusCode::CONFLICT
    );

    // A failure keeps the node out and shows the last 4 KiB of output once.
    let output = format!("{}tail", "x".repeat(5000));
    assert_eq!(
        complete(&h, NODE, job, false, &output).await,
        StatusCode::OK
    );
    assert_eq!(
        complete(&h, NODE, job, false, &output).await,
        StatusCode::OK
    );
    assert_eq!(
        complete(&h, NODE, job, true, "").await,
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
    let told = untold_failure(&h.pool, node, h.project, "claude")
        .await
        .unwrap();
    assert_eq!(told, Some(tail.clone()));
    let again = untold_failure(&h.pool, node, h.project, "claude")
        .await
        .unwrap();
    assert_eq!(again, None, "the supervisor is told once");

    // A new main head runs it again; a pass qualifies.
    sqlx::query(
        "INSERT INTO profiled_main_syncs(project_id,repository_id,binding_generation,reference,retention_handle,head,synced_at_ms,recorded_at_ms)
         VALUES($1,$2,1,'refs/heads/main',$3,$4,1,1)",
    )
    .bind(h.project)
    .bind(h.repository)
    .bind(Uuid::new_v4())
    .bind("a".repeat(40))
    .execute(&h.pool)
    .await
    .unwrap();
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Pending);
    let jobs = open(&h, NODE).await;
    let [job] = jobs.as_slice() else {
        panic!("{jobs:?}")
    };
    assert_eq!(job["commit"], json!("a".repeat(40)));
    assert_eq!(complete(&h, NODE, job, true, "ok\n").await, StatusCode::OK);
    assert_eq!(gate(&h.pool, &w).await.unwrap(), Gate::Qualified);

    // Changed commands run again.
    let changed = vec!["pg_isready".to_owned(), "psql -c 'select 1'".to_owned()];
    let w2 = want(&h, node, boot, &changed, setup.clone());
    assert_eq!(gate(&h.pool, &w2).await.unwrap(), Gate::Pending);
    let job = open(&h, NODE).await.remove(0);
    assert_eq!(complete(&h, NODE, &job, true, "").await, StatusCode::OK);
    assert_eq!(gate(&h.pool, &w2).await.unwrap(), Gate::Qualified);

    // A new worker build runs it again.
    sqlx::query("UPDATE nodes SET worker_version='0.3.4' WHERE id=$1")
        .bind(node)
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(gate(&h.pool, &w2).await.unwrap(), Gate::Pending);
    let job = open(&h, NODE).await.remove(0);
    assert_eq!(complete(&h, NODE, &job, true, "").await, StatusCode::OK);
    assert_eq!(gate(&h.pool, &w2).await.unwrap(), Gate::Qualified);

    // A new boot runs it again; the job is listed once the node registered it.
    let reboot = Uuid::new_v4();
    let w3 = want(&h, node, reboot, &changed, setup);
    assert_eq!(gate(&h.pool, &w3).await.unwrap(), Gate::Pending);
    assert!(
        open(&h, NODE).await.is_empty(),
        "not for a boot the node has not registered"
    );
    registered(&h, reboot).await;
    let job = open(&h, NODE).await.remove(0);
    let stale = json!({"job_id": Uuid::new_v4()});
    assert_eq!(
        complete(&h, NODE, &stale, true, "").await,
        StatusCode::CONFLICT
    );
    assert_eq!(complete(&h, NODE, &job, true, "").await, StatusCode::OK);
    assert_eq!(gate(&h.pool, &w3).await.unwrap(), Gate::Qualified);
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
