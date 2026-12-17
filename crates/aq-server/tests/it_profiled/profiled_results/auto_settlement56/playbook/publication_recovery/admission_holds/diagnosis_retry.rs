//! Task 0890c907 (incident e259, 2026-12-10): a task was retried to diagnose
//! only, and its successful result went straight back into the merge queue.
//! A publish hold recorded before the retry's result arrives must retain that
//! result until an attributed release names it.
use super::*;
use crate::common::profiled::{fixture, fixture_on};
use aq_server::profiled_execution::closure::settlement::{ClosureSettlement, settle_and_release};

/// The retry's successor attempt, after the predecessor released the task.
/// The predecessor has no current result, so no recorded result is current
/// for the task when the hold is installed.
async fn retried() -> (Fixture, ResultReport) {
    let (mut first, _, mut before) = Box::pin(crate::profiled_results::prepare_before_start(
        fixture().await,
        true,
        None,
        false,
        None,
        true,
        None,
    ))
    .await;
    let original = crate::profiled_results::pushed_ref::task_ref(&mut first, &mut before).await;
    let export = crate::profiled_results::auto_settlement56::blocked_unchanged::link_base(
        &first, &before, &original,
    )
    .await;
    first.time.store((NOW + 2_000) as i64, Ordering::SeqCst);
    assert_eq!(
        settle_and_release(&first.state, before.binding.attempt_id, None)
            .await
            .unwrap(),
        ClosureSettlement::Released
    );
    let mut next = Box::pin(fixture_on(
        first.db.clone(),
        Some((first.actor, first.selection.lineage.clone())),
    ))
    .await;
    next.profiled.source = first.profiled.source.clone();
    let offer = &mut next.profiled.offer;
    offer.binding.assignment_generation = 2;
    offer.manifest.bindings.assignment_generation = 2;
    for session in [
        &mut offer.binding.session,
        &mut offer.manifest.bindings.session,
    ] {
        let aq_session_protocol::SessionIdentity::Remote {
            assignment_generation,
            ..
        } = session
        else {
            unreachable!()
        };
        *assignment_generation = 2;
    }
    let (f, _, report) = Box::pin(crate::profiled_results::prepare_on(
        next,
        true,
        true,
        None,
        false,
        Some(default_policy("required")),
        true,
    ))
    .await;
    assert_ne!(report.binding.attempt_id, before.binding.attempt_id);
    sqlx::query(
        "INSERT INTO profiled_launch_source_exports(attempt_id,operation_id) VALUES($1,$2)",
    )
    .bind(report.binding.attempt_id)
    .bind(export)
    .execute(&f.db.pool().await)
    .await
    .unwrap();
    (f, report)
}

async fn apply_on(state: &AppState, name: &str, params: Value) -> Value {
    let (status, evidence) = command(state, name, params).await;
    assert_eq!(status, StatusCode::OK, "{name}: {evidence}");
    evidence
}

async fn merge_operations(c: &Case) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM playbook_host_operations
         WHERE command_name='pull_request.merge' AND subject_id=$1",
    )
    .bind(c.id.task_id.to_string())
    .fetch_one(&c.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_diagnosis_only_retry_result_is_retained_until_an_attributed_release() {
    let (mut f, report) = Box::pin(retried()).await;
    let lineage = &f.selection.lineage;
    let diagnosis = hold(
        lineage.project_id,
        lineage.task_id,
        "publish",
        "owner reviewed the diagnosis and asked to deliver it",
    );
    let context = settlement_owner39::graph_context(&f);
    let graph = GraphPeer::install(
        &mut f,
        context["node"]["version"].as_u64().unwrap(),
        StatusCode::OK,
    )
    .await;
    let recorded = apply_on(&f.state, "task.delivery.hold", diagnosis.clone()).await;
    assert_eq!(recorded["mode"], "publish");
    assert_eq!(recorded["activation"]["result_id"], Value::Null);
    assert_eq!(recorded["owner"], json!({"kind":"owner","id":f.actor}));
    assert_eq!(
        apply_on(&f.state, "task.delivery.hold", diagnosis.clone()).await,
        recorded,
        "a replayed hold returns the saved hold"
    );
    drop(graph);

    // The retry succeeds and reports a pushed, changed result through the
    // normal result entry point. Its forge checks would pass.
    let env = Box::pin(finish_auto_env(
        f,
        report,
        StatusCode::OK,
        ReportSource::Pushed { changed: true },
    ))
    .await;
    let c = Box::pin(Case::of(env)).await;
    c.forge.green_queue.store(true, Ordering::SeqCst);
    let host = Host::new(&c).await;
    let run = host.announce(c.id.report_id).await;
    let publish = host.intent(&c, &run, "branch.publish", json!({}));
    let handle = host.accept(&publish).await;
    for _ in 0..2 {
        assert_eq!(host.pass().await, 0);
        poll_again(&c);
    }
    // No duplicate result event after a further collection.
    assert_eq!(
        host.service
            .collect_result_ready(&host.runtime, 8)
            .await
            .unwrap(),
        0
    );
    assert!(c.pushes().is_empty(), "no branch before the release");
    assert!(c.forge.opened.lock().unwrap().is_empty());
    assert_eq!(merge_operations(&c).await, 0, "no merge operation");
    assert_no_enqueue(&c).await;
    assert!(c.env.holds_task().await);

    // The operator notice names the mode and the exact retained result.
    let scope = json!({"project_id":c.id.project_id,"task_id":c.id.task_id});
    let work = apply(&c, "task.work", scope.clone()).await;
    let schema: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/human-graph/v1/schema.json"
    )))
    .unwrap();
    assert!(
        aq_agent_api::check(&schema, &schema, &work),
        "schema: {work}"
    );
    let notice = work["data"]["readiness"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["code"] == "delivery_admission_held")
        .unwrap_or_else(|| panic!("no hold notice: {work}"));
    assert_eq!(notice["hold_id"], diagnosis["operation_id"]);
    assert_eq!(notice["mode"], "publish");
    assert_eq!(notice["result_id"], json!(c.id.report_id));
    assert_eq!(notice["wake_condition"], diagnosis["release_condition"]);
    let show = apply(&c, "task.delivery.show", scope.clone()).await;
    assert_eq!(show["holds"], work["data"]["delivery_holds"]);
    let held = &show["holds"][0];
    assert_eq!(
        (held["mode"].clone(), held["active"].clone()),
        (json!("publish"), json!(true))
    );
    assert_eq!(held["current_revision"]["result_id"], json!(c.id.report_id));
    assert_eq!(held["release"], Value::Null);

    // A stale release that names another result is refused, as is a
    // release of a hold this task does not have. Neither publishes.
    let stale = release(&c, &diagnosis, Uuid::new_v4(), None);
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", stale)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let mut wrong_hold = release(&c, &diagnosis, c.id.report_id, None);
    wrong_hold["hold_id"] = json!(Uuid::new_v4());
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", wrong_hold)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(host.pass().await, 0);
    assert!(c.pushes().is_empty());

    // One authorized release of the exact result publishes it once.
    let approval = release(&c, &diagnosis, c.id.report_id, None);
    let saved = apply(&c, "task.delivery.release", approval.clone()).await;
    assert_eq!(saved["actor"], json!({"kind":"owner","id":c.env.f.actor}));
    assert_eq!(saved["result_id"], json!(c.id.report_id));
    assert_eq!(saved["evidence"], approval["evidence"]);
    assert_eq!(
        apply(&c, "task.delivery.release", approval.clone()).await,
        saved,
        "a replayed release returns the saved audit"
    );
    let mut changed = approval;
    changed["evidence"] = json!("A different attestation");
    assert_eq!(
        command(&c.env.f.state, "task.delivery.release", changed)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let show = apply(&c, "task.delivery.show", scope).await;
    assert_eq!(show["holds"][0]["active"], false);
    assert_eq!(show["holds"][0]["release"]["actor"], saved["actor"]);

    c.journal.push_allowed.store(true, Ordering::SeqCst);
    *c.forge.branch.lock().unwrap() = Some(None);
    assert_eq!(host.pass().await, 1);
    let pushes = c.pushes();
    assert_eq!(pushes.len(), 1);
    assert_eq!(pushes[0].2.as_deref(), Some(c.id.head.as_str()));
    // Replaying the same publish intent after the release cannot push again.
    assert_eq!(host.accept(&publish).await, handle);
    poll_again(&c);
    assert_eq!(host.pass().await, 0);
    assert_eq!(c.pushes().len(), 1);
    assert_eq!(merge_operations(&c).await, 0);
    assert_no_enqueue(&c).await;
}
