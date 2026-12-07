use super::*;
use aq_role_settings::refusals::{self, DeliveryAncestryWait as Wait, OfferRefusal, RefusedTask};

async fn record(x: &Fixture, task: Uuid, wait: Wait) {
    refusals::record(
        &x.pool().await,
        RefusedTask {
            task,
            project: x.f.selection.lineage.project_id,
        },
        &OfferRefusal::DeliveryAncestry { wait },
        1796645155022,
    )
    .await;
}

async fn pushed_result(x: &Fixture, prerequisite: Uuid) {
    let pool = x.pool().await;
    let attempt = Uuid::new_v4();
    sqlx::query("INSERT INTO execution_attempts(attempt_id,task_id,node_id,offer_id,session_id,holds_task,state) VALUES($1,$2,$3,$4,$5,false,'{}')")
        .bind(attempt).bind(prerequisite).bind(x.f.node.node_id)
        .bind(Uuid::new_v4()).bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    let task_ref = format!("refs/heads/aq/{prerequisite}");
    sqlx::query("INSERT INTO delivery_git_grants(attempt_id,repository_id,base,task_ref) VALUES($1,$2,$3,$4)")
        .bind(attempt).bind(x.f.profiled.source.repository_id).bind("a".repeat(40)).bind(&task_ref)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head) VALUES($1,$2,$3,$4)")
        .bind(Uuid::new_v4()).bind(attempt).bind(task_ref).bind("b".repeat(40))
        .execute(&pool).await.unwrap();
}

async fn waiting(task_id: Uuid) -> (Fixture, Value, Value) {
    let x = setup().await;
    let prerequisite = task(Uuid::new_v4(), x.w(), "A", "completed");
    let dependent = task(task_id, x.w(), "B", "active");
    x.put_context(task_id, blocked_by(&dependent, &prerequisite));
    record(
        &x,
        task_id,
        Wait::MergeMissingFromBase {
            prerequisite: prerequisite["id"].as_str().unwrap().parse().unwrap(),
            merge_sha: "d".repeat(40),
            base: "a".repeat(40),
        },
    )
    .await;
    assert_eq!(x.work(task_id).await["readiness"]["state"], "held");
    (x, dependent, prerequisite)
}

#[tokio::test]
async fn removed_prerequisite_edge_releases_delivery_wait_without_other_events() {
    let id = Uuid::new_v4();
    let (x, dependent, prerequisite) = waiting(id).await;
    // The reported incident's wait is specifically prerequisite_not_delivered.
    pushed_result(&x, prerequisite["id"].as_str().unwrap().parse().unwrap()).await;
    record(
        &x,
        id,
        Wait::PrerequisiteNotDelivered {
            prerequisite: prerequisite["id"].as_str().unwrap().parse().unwrap(),
        },
    )
    .await;
    assert_eq!(x.work(id).await["readiness"]["state"], "held");
    x.put_context(id, alone(&dependent));
    assert_eq!(x.work(id).await["readiness"]["state"], "ready");
    assert!(refusals::shown(&x.pool().await, id).await.is_none());
}

#[tokio::test]
async fn canceled_prerequisite_retiring_its_edge_releases_delivery_wait() {
    let id = Uuid::new_v4();
    let (x, dependent, mut prerequisite) = waiting(id).await;
    prerequisite["task_state"] = json!("canceled");
    let mut raw = blocked_by(&dependent, &prerequisite);
    raw["edges"][0]["deleted"] = json!(true);
    x.put_context(id, raw);
    assert_eq!(x.work(id).await["readiness"]["state"], "ready");
    assert!(refusals::shown(&x.pool().await, id).await.is_none());
}

#[tokio::test]
async fn startup_sweep_releases_predeploy_stale_wait_with_satisfied_remaining_edge() {
    let id = Uuid::parse_str("434b237d-0a29-4715-8176-34c8b063399b").unwrap();
    let (x, dependent, _) = waiting(id).await;
    let satisfied = task(
        Uuid::new_v4(),
        x.w(),
        "Satisfied remaining prerequisite",
        "completed",
    );
    x.put_context(id, blocked_by(&dependent, &satisfied));
    // Reconstruct the old persisted observation, with no subsequent offer/read.
    record(
        &x,
        id,
        Wait::PrerequisiteNotDelivered {
            prerequisite: Uuid::parse_str("1cf7d448-6c0d-4826-9bd0-152327a654a7").unwrap(),
        },
    )
    .await;
    let mut sweep = human::offer_waits::Sweep::default();
    sweep.tick(&x.f.state).await.unwrap();
    assert!(refusals::shown(&x.pool().await, id).await.is_none());
    assert_eq!(x.work(id).await["readiness"]["state"], "ready");
}

#[tokio::test]
async fn incomplete_context_does_not_clear_an_unseen_prerequisite_wait() {
    let id = Uuid::new_v4();
    let (x, dependent, _) = waiting(id).await;
    let mut raw = alone(&dependent);
    raw["truncated"] = json!(true);
    raw["omitted_relationships"] = json!({"blocks":1});
    x.put_context(id, raw);
    // The fixture has no relationship paging endpoint: reconciliation must defer.
    let mut sweep = human::offer_waits::Sweep::default();
    sweep.tick(&x.f.state).await.unwrap();
    assert!(refusals::shown(&x.pool().await, id).await.is_some());
}

#[tokio::test]
async fn completed_prerequisite_releases_its_incomplete_wait() {
    let x = setup().await;
    let id = Uuid::new_v4();
    let dependent = task(id, x.w(), "B", "active");
    let mut prerequisite = task(Uuid::new_v4(), x.w(), "A", "active");
    x.put_context(id, blocked_by(&dependent, &prerequisite));
    record(
        &x,
        id,
        Wait::PrerequisiteIncomplete {
            prerequisite: prerequisite["id"].as_str().unwrap().parse().unwrap(),
        },
    )
    .await;
    assert_eq!(x.work(id).await["readiness"]["state"], "held");
    prerequisite["task_state"] = json!("completed");
    x.put_context(id, blocked_by(&dependent, &prerequisite));
    assert_eq!(x.work(id).await["readiness"]["state"], "ready");
}

#[tokio::test]
async fn recorded_delivery_releases_its_prerequisite_wait_without_a_graph_edit() {
    let id = Uuid::new_v4();
    let (x, _, prerequisite) = waiting(id).await;
    let prerequisite = prerequisite["id"].as_str().unwrap().parse().unwrap();
    pushed_result(&x, prerequisite).await;
    record(&x, id, Wait::PrerequisiteNotDelivered { prerequisite }).await;
    assert_eq!(x.work(id).await["readiness"]["state"], "held");
    let repository = x.f.profiled.source.repository_id;
    sqlx::query("INSERT INTO delivery_merge_evidence(operation_id,project_id,task_id,pull_request,target,target_ref,expected_head_sha,merge_sha,observed_at_ms) VALUES($1,$2,$3,1,$4,'refs/heads/main',$5,$6,1)")
        .bind(Uuid::new_v4()).bind(x.f.selection.lineage.project_id).bind(prerequisite)
        .bind(json!({"git":{"repository_id":repository,"binding_generation":1},"github":{"owner":"owner","name":"repo"},"default_branch":"main"}))
        .bind("b".repeat(40)).bind("d".repeat(40)).execute(&x.pool().await).await.unwrap();
    let mut sweep = human::offer_waits::Sweep::default();
    sweep.tick(&x.f.state).await.unwrap();
    assert!(refusals::shown(&x.pool().await, id).await.is_none());
    assert_eq!(x.work(id).await["readiness"]["state"], "ready");
}

#[tokio::test]
async fn removed_edge_replaces_wait_with_another_undelivered_prerequisite() {
    let id = Uuid::new_v4();
    let (x, dependent, _) = waiting(id).await;
    let remaining = Uuid::new_v4();
    pushed_result(&x, remaining).await;
    x.put_context(
        id,
        blocked_by(
            &dependent,
            &task(remaining, x.w(), "Still undelivered", "completed"),
        ),
    );
    let work = x.work(id).await;
    assert_eq!(work["readiness"]["state"], "held");
    let shown = refusals::shown(&x.pool().await, id).await.unwrap();
    assert_eq!(shown["wait"]["reason"], "prerequisite_not_delivered");
    assert_eq!(shown["wait"]["prerequisite"], json!(remaining));
}

#[tokio::test]
async fn recurring_sweep_retries_transient_source_waits_without_graph_changes() {
    let x = setup().await;
    let id = Uuid::new_v4();
    x.put_context(id, alone(&task(id, x.w(), "Retry source", "active")));
    for wait in [
        Wait::GraphContextIncomplete,
        Wait::MergeEvidenceUnavailable,
        Wait::SourceBaseChanged,
    ] {
        record(&x, id, wait).await;
        assert!(refusals::shown(&x.pool().await, id).await.is_some());
        let mut sweep = human::offer_waits::Sweep::default();
        sweep.tick(&x.f.state).await.unwrap();
        assert!(refusals::shown(&x.pool().await, id).await.is_none());
        assert_eq!(x.work(id).await["readiness"]["state"], "ready");
    }
}

#[tokio::test]
async fn transient_wait_rechecks_delivery_before_allowing_a_retry() {
    let id = Uuid::new_v4();
    let (x, _, prerequisite) = waiting(id).await;
    let prerequisite = prerequisite["id"].as_str().unwrap().parse().unwrap();
    pushed_result(&x, prerequisite).await;
    record(&x, id, Wait::MergeEvidenceUnavailable).await;
    let mut sweep = human::offer_waits::Sweep::default();
    sweep.tick(&x.f.state).await.unwrap();
    let shown = refusals::shown(&x.pool().await, id).await.unwrap();
    assert_eq!(shown["wait"]["reason"], "prerequisite_not_delivered");
    assert_eq!(shown["wait"]["prerequisite"], json!(prerequisite));
    assert_eq!(x.work(id).await["readiness"]["state"], "held");
}
