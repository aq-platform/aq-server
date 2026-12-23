//! `task.retry` of a task whose held attempt sits on a node with no fresh slot report
//! (task ad715e8f): the retry releases a proven-stopped, settled attempt instead of only
//! rerunning delivery, refuses one whose stop is not proven, and names a delivery re-hold.
use super::*;

/// A no-change result delivery holds for `reason`, whose attempt's node never reported its
/// slots and whose worker's heartbeat is offline.
async fn offline_held(reason: &str) -> RetryHistory {
    let env = Box::pin(held_env(
        aq_admission::transport::ProcessOutcome::Success,
        ReportSource::Pushed { changed: false },
    ))
    .await;
    let h = RetryHistory::of(env).await;
    let project = h.env.f.selection.lineage.project_id;
    super::super::super::replacement::seed_native_offer_clock(&h.pool, h.attempt).await;
    h.seed_pinned_export(project).await;
    sqlx::query("INSERT INTO delivery_decisions(result_id,task_id,decision,reason,decided_at_ms,facts_digest) VALUES($1,$2,'held',$3,$4,'held-under')")
        .bind(h.result).bind(h.task).bind(reason).bind(NOW as i64).execute(&h.pool).await.unwrap();
    let reports: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM node_machine_reports r JOIN execution_attempts a USING(node_id)
         WHERE a.attempt_id=$1",
    )
    .bind(h.attempt)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(reports, 0, "the holder's node has no slot report");
    // Its worker's last heartbeat is long past `workers.offline_after_secs`.
    sqlx::query("UPDATE nodes SET last_seen_at=to_timestamp(1) WHERE id=(SELECT node_id FROM execution_attempts WHERE attempt_id=$1)")
        .bind(h.attempt).execute(&h.pool).await.unwrap();
    h
}

impl RetryHistory {
    async fn hot_facts(&self) -> (String, String) {
        sqlx::query_as(
            "SELECT state#>>'{retention,kind}',state#>>'{effects,kind}' FROM profiled_authority_hot WHERE attempt_id=$1",
        )
        .bind(self.attempt)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
    async fn offline_retry(&self) -> Value {
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let operation = Uuid::new_v4();
        let project = self.env.f.selection.lineage.project_id;
        let version = self.env.expected_version.to_string();
        let action = json!({"operation_id":operation,"kind":"task.retry",
            "subject":{"type":"task","id":self.task,"revision":version},"expected_versions":{"task":version},
            "payload":{"operation_id":operation,"project_id":project,"expected_version":version}});
        let response = aq_server::build_admin_router(self.env.f.state.clone())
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
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }
    async fn task_attempts(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM execution_attempts WHERE task_id=$1")
            .bind(self.task)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn receipt(body: &Value, kind: &str) -> Option<String> {
    body["data"]["receipt_refs"]
        .as_array()?
        .iter()
        .find(|r| r["type"] == kind)
        .and_then(|r| r["id"].as_str().map(str::to_owned))
}

/// A proven-stopped attempt on an offline node with reconciled effects, a retained aq-git task
/// ref and an unpublished no-change result delivery holds: the retry releases it for
/// replacement and reruns no delivery. The retained result and source stay readable.
#[tokio::test]
async fn retry_releases_a_proven_stopped_offline_holder_of_a_held_no_change_result() {
    let h = offline_held("policy").await;
    settlement::recover_held_for_retry(&h.env.f.state, h.task)
        .await
        .unwrap();
    assert_eq!(h.hot_facts().await, ("retained".into(), "quiescent".into()));
    assert!(h.env.holds_task().await);
    let before = h.task_attempts().await;
    let body = h.offline_retry().await;
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert_eq!(
        receipt(&body, "replacement_release").as_deref(),
        Some(h.attempt.to_string().as_str()),
        "{body}"
    );
    assert_eq!(receipt(&body, "delivery_rerun"), None, "{body}");
    assert!(!h.env.holds_task().await, "replacement.released");
    let digest: Option<String> =
        sqlx::query_scalar("SELECT facts_digest FROM delivery_decisions WHERE result_id=$1")
            .bind(h.result)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(digest.as_deref(), Some("held-under"), "no delivery rerun");
    // Admissible: the next assessment replaces the released predecessor.
    let now = u64::try_from((h.env.f.state.clock)().timestamp_millis()).unwrap();
    let next = aq_server::profiled_execution::replacement::assess_task(&h.env.f.state, h.task, now)
        .await
        .unwrap();
    let r = next.replacement().unwrap_or_else(|| panic!("{next:?}"));
    assert_eq!(r.predecessor, h.attempt);
    assert!(!r.needs_release);
    assert_eq!(
        h.task_attempts().await,
        before,
        "the retry itself starts no agent"
    );
    // The retained source and result stay readable for the successor.
    assert_eq!(h.hot_facts().await, ("retained".into(), "quiescent".into()));
    let pushed = aq_delivery::git_grant::pushed_of(&h.pool, h.result)
        .await
        .unwrap()
        .expect("retained result source");
    assert_eq!(pushed.head, h.env.f.profiled.source.base.hex, "no change");
    let head: Uuid =
        sqlx::query_scalar("SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1")
            .bind(h.attempt)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(head, h.result);
}

/// The same held result, but the offline attempt's stop is not proven: the retry refuses
/// with the code naming the offline node and the missing stop, and confirms no rerun.
#[tokio::test]
async fn retry_refuses_an_offline_holder_whose_stop_is_not_proven() {
    let h = offline_held("policy").await;
    settlement::recover_held_for_retry(&h.env.f.state, h.task)
        .await
        .unwrap();
    // An attempt whose Stopped receipt never arrived (the guard forbids undoing a stop).
    let mut tx = h.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{stop}','{\"kind\":\"running\"}') WHERE attempt_id=$1")
        .bind(h.attempt).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let body = h.offline_retry().await;
    assert_eq!(body["data"]["disposition"], "rejected", "{body}");
    assert_eq!(
        body["data"]["reason"], "retry_holder_node_offline_stop_not_proven",
        "{body}"
    );
    assert_eq!(receipt(&body, "delivery_rerun"), None, "{body}");
    let digest: Option<String> =
        sqlx::query_scalar("SELECT facts_digest FROM delivery_decisions WHERE result_id=$1")
            .bind(h.result)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(digest.as_deref(), Some("held-under"), "delivery not rerun");
    assert!(h.env.holds_task().await);
}

/// A retry that reruns delivery (the offline holder's effects are not settled yet) names the
/// hold code; once delivery holds the result again for that code, the next retry's receipt
/// reports the re-hold so a supervisor sees the loop.
#[tokio::test]
async fn a_rerun_that_delivery_holds_again_reports_the_rehold() {
    let h = offline_held("needs_input").await;
    let body = h.offline_retry().await;
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert_eq!(
        receipt(&body, "delivery_rerun").as_deref(),
        Some(h.result.to_string().as_str()),
        "{body}"
    );
    assert_eq!(
        receipt(&body, "delivery_hold").as_deref(),
        Some("needs_input")
    );
    assert_eq!(receipt(&body, "delivery_rerun_rehold"), None, "{body}");
    // A retry before delivery decided again is no re-hold.
    let body = h.offline_retry().await;
    assert_eq!(receipt(&body, "delivery_rerun_rehold"), None, "{body}");
    // Delivery decides again and holds the same result for the same reason.
    sqlx::query("UPDATE delivery_decisions SET facts_digest='held-again' WHERE result_id=$1")
        .bind(h.result)
        .execute(&h.pool)
        .await
        .unwrap();
    let body = h.offline_retry().await;
    assert_eq!(body["data"]["disposition"], "confirmed", "{body}");
    assert_eq!(
        receipt(&body, "delivery_rerun_rehold").as_deref(),
        Some("needs_input"),
        "{body}"
    );
    assert!(h.env.holds_task().await);
    // Held again for another reason: no re-hold of the earlier one.
    sqlx::query(
        "UPDATE delivery_decisions SET reason='policy',facts_digest='other' WHERE result_id=$1",
    )
    .bind(h.result)
    .execute(&h.pool)
    .await
    .unwrap();
    let body = h.offline_retry().await;
    assert_eq!(receipt(&body, "delivery_rerun_rehold"), None, "{body}");
}
