use super::*;

fn request(c: &Case) -> Value {
    json!({"project_id":c.id.project_id,"task_id":c.id.task_id,
        "attempt_id":c.id.attempt_id,"operation_id":Uuid::new_v4(),
        "reason":"Reproducing the failed check","next_action":"Replay the retained test"})
}

async fn hold_result(c: &Case, reason: &str, now: i64) {
    sqlx::query(
        "INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms)
       VALUES($1,$2,'held',$3,$4)",
    )
    .bind(c.id.report_id)
    .bind(c.id.task_id)
    .bind(reason)
    .bind(now)
    .execute(&c.pool)
    .await
    .unwrap();
}

const EXTEND: &str = "task.hold.extend";

#[tokio::test]
async fn one_extension_survives_replay_and_defers_only_expiry() {
    let c = Box::pin(Case::new()).await;
    let now = (c.env.f.state.clock)().timestamp_millis();
    let interval = aq_role_settings::delivery_limits(&c.pool)
        .await
        .unwrap()
        .0
        .hold_followup_interval_ms as i64;
    hold_result(&c, "checks_failed", now).await;
    let input = request(&c);
    let receipt = apply(&c, EXTEND, input.clone()).await;
    let deadline = now + 2 * interval;
    assert_eq!(receipt["expires_at_ms"], deadline);
    assert_eq!(receipt["result_id"], json!(c.id.report_id));
    let work = || {
        apply(
            &c,
            "task.work",
            json!({"project_id":c.id.project_id,"task_id":c.id.task_id}),
        )
    };
    let w = work().await;
    assert_eq!(
        w["data"]["hold_extension"]["next_action"],
        input["next_action"]
    );
    assert_eq!(w["data"]["hold_extension"]["active"], true);
    let schema: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocol/human-graph/v1/schema.json"
    )))
    .unwrap();
    assert!(aq_agent_api::check(&schema, &schema, &w), "{w}");
    c.env.f.time.store(deadline - 1, Ordering::SeqCst);
    assert_eq!(apply(&c, EXTEND, input.clone()).await, receipt);
    assert_eq!(
        command(&c.env.f.state, EXTEND, request(&c)).await.0,
        StatusCode::CONFLICT
    );
    let mut changed = input.clone();
    changed["reason"] = json!("different");
    assert_eq!(
        command(&c.env.f.state, EXTEND, changed).await.0,
        StatusCode::CONFLICT
    );
    // An expiry sweep may already have selected the report before the extension committed.
    let ret = aq_server::profiled_execution::settlement::return_by_playbook(
        &c.env.f.state,
        c.id.report_id,
        "hold_expired",
    )
    .await
    .unwrap();
    assert!(matches!(
        ret,
        aq_server::playbooks::domain::delivery_decisions::Settled::Stale
    ));
    assert!(c.env.holds_task().await);
    c.env.f.time.store(deadline, Ordering::SeqCst);
    assert_eq!(work().await["data"]["hold_extension"]["active"], false);
    assert_eq!(
        command(&c.env.f.state, EXTEND, request(&c)).await.0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn extension_requires_evidence_a_current_attempt_and_a_timed_hold() {
    let c = Box::pin(Case::new()).await;
    let state = &c.env.f.state;
    for field in ["reason", "next_action"] {
        let mut input = request(&c);
        input[field] = json!("  ");
        assert_eq!(
            command(state, EXTEND, input).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let mut stale = request(&c);
    stale["attempt_id"] = json!(Uuid::new_v4());
    assert_eq!(command(state, EXTEND, stale).await.0, StatusCode::CONFLICT);
    hold_result(&c, "policy", (state.clock)().timestamp_millis()).await;
    assert_eq!(
        command(state, EXTEND, request(&c)).await.0,
        StatusCode::CONFLICT
    );
    assert!(c.env.holds_task().await);
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn project_supervisor_can_extend_only_its_own_tasks() {
    use crate::common::supervisor::{supervised, supervisor_token};
    let c = Box::pin(Case::new()).await;
    let state = &c.env.f.state;
    hold_result(&c, "checks_failed", (state.clock)().timestamp_millis()).await;
    let machine = aq_server::build_worker_router_with_owner_app(
        state.clone(),
        aq_server::build_admin_router(state.clone()),
    );
    let token = supervisor_token(state, &c.pool, Some(c.id.project_id)).await;
    let mut wrong = request(&c);
    wrong["project_id"] = json!(Uuid::new_v4());
    let (status, body) = supervised(&machine, &token, EXTEND, wrong).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, receipt) = supervised(&machine, &token, EXTEND, request(&c)).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["actor"]["kind"], "supervisor");
}
