//! Task 353e5757 (live 2026-12-21, task f7c06f8f, attempt 2b87668a): the
//! attempt was admitted at task v3, the supervisor narrowed only the title and
//! acceptance criteria (v4), and PR #1017 merged the exact retained head. The
//! completion expected v3, Graph refused it (`graph_version_conflict`), and
//! `attempt.settle_external` answered `verified_merge_settlement_pending`, so
//! only `attempt.abandon` could release the claim. The supervisor's settlement
//! now completes the task at the current version with an audited receipt; a
//! substantive edit (dependencies, workspace needs) keeps the hold and names
//! the conflict.
use super::stuck_merge::external_settlement;
use super::*;

const MERGE_SHA: &str = "8888888888888888888888888888888888888888";

/// A verified exact merge held on `graph_version_conflict` after the task
/// moved from the admitted version, on a Graph that applies a write only at
/// the task's current version.
async fn held_on_version_conflict(edit: impl FnOnce(&mut Value)) -> Case {
    let env = compare_and_set_env().await;
    env.recovery.edit_task(|node| {
        edit(node);
        node["content_revision"] = json!(node["content_revision"].as_u64().unwrap() + 1);
    });
    assert_eq!(complete(&env).await, Settled::Stale);
    check_version_conflict(&env).await;
    assert_eq!(env.writes.load(Ordering::SeqCst), 1);
    Case::from_env(env).await
}

fn narrow(node: &mut Value) {
    node["title"] = json!("Settle verified external merges (server half)");
    node["acceptance_criteria"] = json!("1. The server settles the merge.");
}

fn request(reason: &str) -> Value {
    json!({"operation_id":Uuid::new_v4(),"published_head":MERGE_SHA,"reason":reason})
}

async fn refused_with_conflict(c: &Case, request: &Value) -> String {
    let (status, body) = external_settlement(c, request).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "graph_version_conflict", "{body}");
    let detail = body.to_string();
    assert!(
        !detail.contains("verified_merge_settlement_pending"),
        "{detail}"
    );
    detail
}

#[tokio::test]
async fn f7c06f8f_a_metadata_only_edit_settles_the_verified_merge_at_the_current_version() {
    let c = held_on_version_conflict(narrow).await;
    let admitted = c.env.expected_version;
    assert!(c.env.holds_task().await);
    let request = request("Exact merge e4b03a0a of PR #1017; v4 only narrowed title and criteria");
    let mut first = None;
    for _ in 0..2 {
        let (status, body) = external_settlement(&c, &request).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["delivery_decision"], "completed");
        assert_eq!(body["admitted_task_version"], json!(admitted));
        assert_eq!(body["completed_task_version"], json!(admitted + 1));
        assert_eq!(body["merge_sha"], MERGE_SHA);
        assert_eq!(body["reason"], request["reason"]);
        assert_eq!(body["operation_id"], request["operation_id"]);
        let recovery = &body["version_recovery"];
        assert_eq!(recovery["reason"], request["reason"]);
        assert_eq!(recovery["admitted_task"]["version"], json!(admitted));
        assert!(recovery["superseded_operation_id"].is_string());
        match &first {
            Some(prior) => assert_eq!(prior, &body, "a replay answers the same receipt"),
            None => first = Some(body),
        }
    }
    // One new write at the current version completed the task and released the claim.
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 2);
    let operation = c.env.bodies.lock().unwrap()[1]["operations"][0].clone();
    assert_eq!(operation["expected_version"], json!(admitted + 1));
    assert_eq!(operation["patch"], json!({"task_state":"completed"}));
    assert!(!c.env.holds_task().await, "the receipt releases the claim");
    assert_eq!(
        settlement_row(&c.env.f, c.env.report.report_id).await.0,
        "confirmed"
    );
    let decision: String =
        sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
            .bind(c.env.report.report_id)
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(decision, "completed");
    let stored: Value = sqlx::query_scalar(
        "SELECT receipt FROM delivery_verified_settlements WHERE operation_id=$1",
    )
    .bind(Uuid::parse_str(request["operation_id"].as_str().unwrap()).unwrap())
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(Some(stored), first);
    assert_eq!(complete(&c.env).await, Settled::Completed);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn f7c06f8f_a_dependency_edit_keeps_the_version_conflict_hold() {
    let c = held_on_version_conflict(narrow).await;
    {
        let mut graph = c.env.recovery.context.lock().unwrap();
        let mut prerequisite = graph["node"].clone();
        prerequisite["id"] = json!(Uuid::new_v4());
        graph["edges"] = json!([{"id":Uuid::new_v4(),"workspace_id":prerequisite["workspace_id"],
            "source":prerequisite["id"],"target":graph["node"]["id"],"edge_type":"blocks",
            "description":null,"source_revision":null,"target_revision":null,"version":1,
            "deleted":false,"created_at":"2026-11-01T00:00:00Z"}]);
        prerequisite["task_state"] = json!("completed");
        graph["nodes"] = json!([prerequisite]);
    }
    let detail = refused_with_conflict(&c, &request("Exact merge")).await;
    assert!(detail.contains("dependencies_changed"), "{detail}");
    check_version_conflict(&c.env).await;
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn f7c06f8f_a_workspace_needs_edit_keeps_the_version_conflict_hold() {
    let c = held_on_version_conflict(narrow).await;
    sqlx::query(
        "INSERT INTO task_workspace_services(home_project_id,task_id,service) VALUES($1,$2,'postgres')",
    )
    .bind(c.id.project_id)
    .bind(c.id.task_id)
    .execute(&c.pool)
    .await
    .unwrap();
    let detail = refused_with_conflict(&c, &request("Exact merge")).await;
    assert!(detail.contains("workspace_changed"), "{detail}");
    check_version_conflict(&c.env).await;
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn f7c06f8f_a_role_edit_keeps_the_version_conflict_hold() {
    let c = held_on_version_conflict(|node| {
        narrow(node);
        node["metadata"]["aq:role"] = json!("reviewer");
    })
    .await;
    let detail = refused_with_conflict(&c, &request("Exact merge")).await;
    assert!(detail.contains("role_changed"), "{detail}");
    check_version_conflict(&c.env).await;
    assert!(c.env.holds_task().await);
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
}

/// Plan R9 (live 2026-12-23, task 0dcba25b): pull request #1084 merged, the
/// owner had added a criterion since the attempt started, and the task stayed
/// held `not_mergeable` without a word about the merge. The hold says so and
/// names the choice left; nothing completes the task by itself.
#[tokio::test]
async fn a_not_mergeable_hold_on_a_merged_pull_request_names_the_choice_left() {
    let c = held_on_version_conflict(narrow).await;
    let evidence = || async {
        let mut db = c.pool.acquire().await.unwrap();
        aq_playbook_domain::delivery_store::held_pr_evidence(&mut db, c.id.report_id)
            .await
            .unwrap()
    };
    // Only a hold that says the merge is impossible needs correcting.
    let before = evidence().await.unwrap_or_default();
    assert!(!before.contains("already merged"), "{before}");
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms) VALUES($1,$2,'held','not_mergeable',$3)")
        .bind(c.id.report_id).bind(c.id.task_id).bind(NOW as i64)
        .execute(&c.pool).await.unwrap();
    let said = evidence().await.unwrap();
    for part in [
        "Pull request #1 has already merged",
        MERGE_SHA,
        "graph_version_conflict",
        "attempt.settle_external",
        "what is still owed",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    let port = aq_server::playbooks::host_adapters::ServerSettlement(c.env.f.state.clone());
    let decided = aq_playbook_domain::delivery_decisions::settle_recorded_merge(
        &port,
        &c.pool,
        NOW as i64,
        (c.id.task_id, c.id.report_id),
    );
    assert_eq!(decided.await.unwrap().as_deref(), Some("held"));
    assert!(
        c.env.holds_task().await,
        "the merge alone completes nothing"
    );
    assert_eq!(c.env.writes.load(Ordering::SeqCst), 1);
}
