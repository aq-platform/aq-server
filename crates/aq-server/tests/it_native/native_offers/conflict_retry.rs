//! Task f7b0408e: `task.retry` on a result delivery holds by policy because its pull
//! request conflicts with the protected branch (green CI, `pull_request.merge` conflict).
//! The hold notice says the result qualifies for repair through `task.retry`. The retry
//! must admit exactly one integration attempt from the retained task branch head, or name
//! why it cannot: a bare `delivery_rerun` followed by a silent re-hold is the defect.
//! When the route has no admission capacity the attempt waits visibly (task.work and
//! task.delivery.show) and starts on the next poll once capacity frees, with no new retry.
//! The real poll, publication, owner action and work routes run; the delivery facts of the
//! held result are synthetic, as in `holds::seed_failed_check`.
use super::holds::{holds_claim, owner_actions, retry, work};
use crate::common::native_offer::{self, Case, poll, poll_offered, setup};
use aq_admission::control::{ControlReply, decode_reply};
use aq_delivery::git_grant::{GitGrant, fake::FakeGitHttp};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

/// The held result: a success whose published head's pull request has passing checks but
/// conflicts with main, held by the delivery policy after `pull_request.merge` said so.
async fn seed_conflict_hold(c: &Case, attempt: Uuid, grant: &GitGrant) -> Uuid {
    let lineage = &c.env.lineage;
    let (report, namespace, operation) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut tx = c.env.env.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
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
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms,facts_digest) VALUES($1,$2,'held','policy',1000,'held-under')")
        .bind(report).bind(lineage.task_id).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO delivery_pull_requests(task_id,number,url,state,mergeable,checks_state,checks_failed,updated_at_ms) VALUES($1,357,'https://example.test/pr/357','open','conflicting','passed','[]',1000)")
        .bind(lineage.task_id).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO playbook_namespaces(namespace_id,generation,name,workspace_id,project_id,owner_user_id,catalog_digest,source_digest) VALUES($1,1,'conflict',$2,$3,$4,repeat('a',64),repeat('b',64))")
        .bind(namespace).bind(lineage.workspace_id).bind(lineage.project_id).bind(c.env.actor).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO playbook_host_operations(operation_id,namespace_id,generation,intent_id,command_name,subject_id,subject_revision,request,status,output,created_at_ms,completed_at_ms) VALUES($1,$2,1,$3,'pull_request.merge',$4,0,$5,'conflict','{}',1000,1000)")
        .bind(operation).bind(namespace).bind(operation.to_string()).bind(lineage.task_id.to_string())
        .bind(json!({"result_ready":{"result_id":report,"attempt_id":attempt},"expected_head_sha":grant.base,"pull_request":357}))
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    report
}

/// A case whose first attempt's result is held on a source conflict, with the swarm
/// limit of its provider and class set to `limit`.
async fn conflict_held(limit: Option<u32>) -> (Case, FakeGitHttp, Uuid, Uuid) {
    let mut c = setup().await;
    let repository = c.env.frozen.project.binding.repository_id;
    let git_root = (c.env.env.state.source_retention.as_ref())
        .unwrap()
        .config
        .git_root
        .clone();
    let git = FakeGitHttp::start(&git_root, repository, "refs/heads/main").await;
    let (previous, grant) = super::git_grant::granted_offer(&mut c, &git).await;
    let predecessor = previous.offered.lifecycle_binding.attempt_id;
    native_offer::fail(&c, predecessor).await;
    let result = seed_conflict_hold(&c, predecessor, &grant).await;
    if let Some(limit) = limit {
        set_limit(&c, limit).await;
    }
    owner_actions(&mut c).await;
    (c, git, predecessor, result)
}

async fn set_limit(c: &Case, limit: u32) {
    let class = c.env.frozen.intelligence_profile.as_str();
    let provider = c.env.input.credentials[0].provider.clone();
    sqlx::query("UPDATE swarm_settings SET normal=$1 WHERE singleton")
        .bind(json!([{"provider":provider,"intelligence_class":class,"limit":limit}]))
        .execute(&c.env.env.pool)
        .await
        .unwrap();
}

pub(super) async fn attempts(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}
pub(super) async fn releases(c: &Case) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM profiled_replacement_releases WHERE task_id=$1")
        .bind(c.env.lineage.task_id)
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap()
}
pub(super) fn offered(body: &Value) -> usize {
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(body).unwrap()).unwrap() else {
        panic!("{body}")
    };
    page.offers.len()
}
/// `task.delivery.show` (`GET /api/projects/{p}/tasks/{t}/delivery-holds`).
pub(super) async fn delivery_show(c: &Case) -> Value {
    let (project, task) = (c.env.lineage.project_id, c.env.lineage.task_id);
    let res = aq_server::build_admin_router(c.env.env.state.clone())
        .oneshot(
            axum::http::Request::get(format!(
                "/api/projects/{project}/tasks/{task}/delivery-holds"
            ))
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
    body
}
/// The receipt reference types of a `task.retry` response.
pub(super) fn receipts(body: &Value) -> Vec<String> {
    (body["data"]["receipt_refs"]
        .as_array()
        .into_iter()
        .flatten())
    .map(|r| r["type"].as_str().unwrap_or_default().to_owned())
    .collect()
}

/// The hold names the retry as its repair, and the retry starts exactly one integration
/// attempt from the retained head; a repeated retry starts no second one.
#[tokio::test]
async fn retry_of_a_conflict_hold_starts_one_integration_attempt() {
    let (mut c, _git, predecessor, result) = Box::pin(conflict_held(None)).await;
    let task = c.env.lineage.task_id;
    let held = work(&c, task).await;
    assert!(
        held.to_string()
            .contains("qualifies for repair through task.retry"),
        "{held}"
    );
    assert!(holds_claim(&c, predecessor).await);
    let before = attempts(&c).await;

    let (status, body) = retry(&c, Uuid::new_v4(), None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    let types = receipts(&body);
    assert!(types.contains(&"replacement_release".into()), "{body}");
    assert!(!types.contains(&"delivery_rerun".into()), "{body}");
    assert!(!holds_claim(&c, predecessor).await, "{body}");
    assert_eq!(releases(&c).await, 1);
    let rehold: String =
        sqlx::query_scalar("SELECT decision FROM delivery_decisions WHERE result_id=$1")
            .bind(result)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(rehold, "held", "the held result stays as recorded evidence");

    // A second retry before the poll observes the same release and starts nothing.
    let (status, again) = retry(&c, Uuid::new_v4(), None).await;
    assert_eq!(status, 200, "{again}");
    assert!(
        !receipts(&again).contains(&"replacement_release".into()),
        "{again}"
    );
    assert!(
        !receipts(&again).contains(&"delivery_rerun".into()),
        "{again}"
    );
    assert_eq!(releases(&c).await, 1);

    c.request.operation_id = Uuid::new_v4();
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(offered(&body), 1, "{body}");
    assert_eq!(
        attempts(&c).await,
        before + 1,
        "exactly one integration attempt"
    );

    // A retry while that attempt runs is no second integration attempt either.
    let (status, third) = retry(&c, Uuid::new_v4(), None).await;
    assert!(status == 200 || status == 202, "{status}: {third}");
    assert_ne!(third["data"]["disposition"], "confirmed", "{third}");
    c.request.operation_id = Uuid::new_v4();
    let (status, body) = poll(&c).await;
    assert_eq!(status, 200, "{body}");
    native_offer::assembled(&c).await;
    assert_eq!(
        attempts(&c).await,
        before + 1,
        "no duplicate attempt: {body}"
    );
}

/// With no admission capacity for the route, the retry still admits the integration
/// attempt and says that it waits for capacity. task.work and task.delivery.show name
/// the capacity wait, and the next poll after capacity frees starts the attempt without
/// another retry.
#[tokio::test]
async fn retry_of_a_conflict_hold_without_capacity_waits_visibly_and_starts_later() {
    use aq_swarm_settings::admission::CEILING;
    let (mut c, _git, predecessor, _) = Box::pin(conflict_held(Some(0))).await;
    let task = c.env.lineage.task_id;
    let before = attempts(&c).await;

    let (status, body) = retry(&c, Uuid::new_v4(), None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert!(
        receipts(&body).contains(&"replacement_release".into()),
        "{body}"
    );
    assert!(!holds_claim(&c, predecessor).await);

    for _ in 0..2 {
        c.request.operation_id = Uuid::new_v4();
        let (status, body) = poll(&c).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(offered(&body), 0, "{body}");
        native_offer::assembled(&c).await;
    }
    assert_eq!(attempts(&c).await, before, "the ceiling admits no attempt");
    let readiness = work(&c, task).await;
    assert_eq!(readiness["state"], "waiting", "{readiness}");
    assert_eq!(readiness["reasons"][0]["code"], CEILING, "{readiness}");
    let shown = delivery_show(&c).await;
    let blocker = &shown["integration_recovery"];
    assert_eq!(blocker["code"], "integration_admission_wait", "{shown}");
    assert_eq!(blocker["reason"]["code"], CEILING, "{shown}");
    assert_eq!(
        blocker["predecessor_attempt_id"],
        json!(predecessor),
        "{shown}"
    );

    // A repeated retry while it waits admits nothing new and names the same wait.
    let (status, again) = retry(&c, Uuid::new_v4(), None).await;
    assert_eq!(status, 200, "{again}");
    assert!(
        !receipts(&again).contains(&"replacement_release".into()),
        "{again}"
    );
    let waits: Vec<_> = (again["data"]["receipt_refs"]
        .as_array()
        .into_iter()
        .flatten())
    .filter(|r| r["type"] == "admission_wait")
    .map(|r| r["id"].clone())
    .collect();
    assert_eq!(waits, [json!(CEILING)], "{again}");
    assert_eq!(releases(&c).await, 1);

    set_limit(&c, 1).await;
    c.request.operation_id = Uuid::new_v4();
    let (status, body) = poll_offered(&c).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        offered(&body),
        1,
        "capacity starts the waiting attempt: {body}"
    );
    assert_eq!(attempts(&c).await, before + 1);
    let shown = delivery_show(&c).await;
    assert!(shown["integration_recovery"].is_null(), "{shown}");
}
