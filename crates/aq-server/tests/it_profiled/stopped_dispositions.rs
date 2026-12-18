//! Synthetic host proof, real PostgreSQL owners and authenticated HTTP routes.
use crate::common;
use aq_server::profiled_execution::{disposition, replacement, started, stopped};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use common::{
    native_started::{context, setup, state, stop_request},
    profiled::Fixture,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

fn request() -> disposition::Request {
    disposition::Request {
        operation_id: Uuid::new_v4(),
        reason: "owner retires failed run".into(),
    }
}
async fn call(
    f: &Fixture,
    attempt: Uuid,
    method: &str,
    body: Value,
    email: &str,
) -> (StatusCode, Value) {
    let response = aq_server::build_admin_router(f.state.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri(format!("/api/execution/attempts/{attempt}/disposition"))
                .header("content-type", "application/json")
                .header("x-aq-dev-email", email)
                .header("X-AQ-Request", "1")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}
async fn held(f: &Fixture, attempt: Uuid) -> bool {
    sqlx::query_scalar("SELECT holds_task FROM execution_attempts WHERE attempt_id=$1")
        .bind(attempt)
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap()
}

async fn stopped_attempt() -> (Fixture, aq_admission::started::Request) {
    let (f, start) = setup(true).await;
    let auth = context(&f).await;
    started::record(&f.state, &auth, &start).await.unwrap();
    stopped::record(&f.state, &auth, &stop_request(&start))
        .await
        .unwrap();
    (f, start)
}

#[cfg(feature = "supervisor_full_access")]
#[tokio::test]
async fn project_supervisor_abandons_only_an_attempt_launched_in_its_own_project() {
    let (f, start) = stopped_attempt().await;
    let pool = f.db.pool().await;
    let project = f.selection.lineage.project_id;
    let token = common::supervisor::supervisor_token(&f.state, &pool, Some(project)).await;
    let path = format!(
        "/api/execution/attempts/{}/disposition",
        start.binding.attempt_id
    );
    let owner = aq_server::build_admin_router(f.state.clone());
    let machine = aq_server::build_worker_router_with_owner_app(f.state.clone(), owner);
    let (status, receipt) = common::supervisor::supervised(&machine, &token, "attempt.abandon", json!({
        "attempt_id":start.binding.attempt_id,"operation_id":Uuid::new_v4(),"reason":"Retire stopped run"
    })).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert!(!held(&f, start.binding.attempt_id).await);
    // A differently scoped bearer must be refused even when it names a real attempt.
    let other = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO project_execution_bindings(project_id,revision,binding,validated_at_ms,binding_observation)
        SELECT $1,1,jsonb_set(binding,'{project_id}',to_jsonb($1::text)),validated_at_ms,binding_observation
        FROM project_execution_bindings WHERE project_id=$2")
        .bind(other).bind(project).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let token = common::supervisor::supervisor_token(&f.state, &pool, Some(other)).await;
    let response = machine
        .oneshot(
            Request::post(format!("/v1/supervisor/owner{path}"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(json!(request()).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn successive_abandons_release_the_same_task_and_keep_current_reads() {
    let (mut f, mut start) = stopped_attempt().await;
    let task = f.selection.lineage.task_id;
    let pool = f.db.pool().await;
    let mut receipts = Vec::new();
    for generation in 1..=2 {
        let attempt = start.binding.attempt_id;
        // Task-based supervisor reads must see this attempt even after its
        // predecessor was abandoned. The clock never advances in this test.
        for view in ["supervisor_hold_waits_recorded", "supervisor_hold_waits"] {
            let current: Uuid =
                sqlx::query_scalar(&format!("SELECT attempt_id FROM {view} WHERE task_id=$1"))
                    .bind(task)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(current, attempt);
        }
        let request = request();
        let (status, receipt) = call(&f, attempt, "POST", json!(request), "owner@localhost").await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert_eq!(receipt["attempt_id"], json!(attempt));
        assert_eq!(receipt["task_id"], json!(task));
        assert!(!held(&f, attempt).await);
        assert_eq!(
            replacement::assess_task(&f.state, task, common::profiled::NOW)
                .await
                .unwrap(),
            replacement::Assessment::Fresh
        );
        let waits: i64 =
            sqlx::query_scalar("SELECT count(*) FROM supervisor_hold_waits WHERE task_id=$1")
                .bind(task)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(waits, 0);
        receipts.push((attempt, request, receipt));

        // Admit the task's next attempt using the existing synthetic native
        // fixture, preserving its task, node and project and increasing generation.
        let attempt = Uuid::new_v4();
        let session = aq_session_protocol::SessionIdentity::Remote {
            node_id: f.node.node_id,
            boot_id: f.node.boot_id,
            attempt_id: attempt,
            assignment_generation: generation + 1,
            session_id: Uuid::new_v4(),
        };
        let offer = &mut f.profiled.offer;
        offer.binding.session = session.clone();
        offer.binding.attempt_id = attempt;
        offer.binding.offer_id = Uuid::new_v4();
        offer.binding.assignment_generation = generation + 1;
        offer.manifest.bindings.session = session;
        offer.manifest.bindings.attempt_id = attempt;
        offer.manifest.bindings.assignment_generation = generation + 1;
        offer.binding.launch_manifest_digest =
            aq_session_protocol::canonical_digest(&offer.manifest).unwrap();
        f.decision = Uuid::new_v4();
        (f, start) = common::native_started::setup_fixture(f, true, true, None).await;
        start.operation_id = Uuid::new_v4();
        assert!(held(&f, attempt).await, "the task has a new attempt");
        let auth = context(&f).await;
        started::record(&f.state, &auth, &start).await.unwrap();
        let mut stop = stop_request(&start);
        stop.evidence.stop_operation_id = Uuid::new_v4();
        stopped::record(&f.state, &auth, &stop).await.unwrap();
    }
    let current: Uuid =
        sqlx::query_scalar("SELECT attempt_id FROM supervisor_hold_waits WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(current, start.binding.attempt_id);
    // Both dispositions survive; old operation replays and attempt reads stay exact.
    for (attempt, request, receipt) in receipts {
        assert_eq!(
            call(&f, attempt, "GET", Value::Null, "owner@localhost").await,
            (StatusCode::OK, receipt.clone())
        );
        assert_eq!(
            call(&f, attempt, "POST", json!(request), "owner@localhost").await,
            (StatusCode::OK, receipt)
        );
    }
}

#[tokio::test]
async fn owner_disposes_stopped_unsettled_attempt_and_preserves_unresolved_evidence() {
    let (mut f, start) = setup(true).await;
    let auth = context(&f).await;
    started::record(&f.state, &auth, &start).await.unwrap();
    let attempt = start.binding.attempt_id;
    let request = request();
    assert_eq!(
        call(&f, attempt, "POST", json!(request), "owner@localhost")
            .await
            .0,
        409
    );
    assert!(held(&f, attempt).await, "running attempt must stay held");
    let stop = stop_request(&start);
    let stopped_receipt = stopped::record(&f.state, &auth, &stop).await.unwrap();
    let before = state(&f, &start).await;
    assert!(held(&f, attempt).await);
    // New-launch configuration and current node availability are not needed to
    // retire historical stopped work.
    let mut config = (*f.state.config).clone();
    config.profiled_execution = None;
    f.state.config = std::sync::Arc::new(config);
    let pins = f.db.pool().await;
    common::roles::pin_active(&pins, attempt).await;
    let (status, receipt) = call(&f, attempt, "POST", json!(request), "owner@localhost").await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["disposition"], "abandoned");
    // Spec 0014 §7.1: the snapshot pin is released with the attempt's hold on its task.
    assert!(!common::roles::pinned(&pins, attempt).await);
    assert_eq!(receipt["actor_id"], json!(f.actor));
    assert_eq!(receipt["task_id"], json!(f.selection.lineage.task_id));
    assert_eq!(
        receipt["stop_receipt_digest"],
        json!(stopped_receipt.artifact().unwrap().digest)
    );
    assert!(!held(&f, attempt).await);
    assert_eq!(
        state(&f, &start).await,
        before,
        "source, effects and stop evidence remain owned"
    );
    let task: Uuid = serde_json::from_value(receipt["task_id"].clone()).unwrap();
    assert_eq!(
        replacement::assess_task(&f.state, task, common::profiled::NOW)
            .await
            .unwrap(),
        replacement::Assessment::Fresh,
        "the disposition ends the attempt's lineage: the next attempt is a first attempt"
    );
    assert_eq!(
        json!(stopped::record(&f.state, &auth, &stop).await.unwrap()),
        json!(stopped_receipt)
    );
    assert_eq!(
        call(&f, attempt, "GET", Value::Null, "owner@localhost").await,
        (StatusCode::OK, receipt.clone())
    );
    // Reconnect the store as a server restart would; replay is durable.
    f.state.store = aq_server::store::Store::connect_with(f.db.options())
        .await
        .unwrap();
    assert_eq!(
        call(&f, attempt, "POST", json!(request), "owner@localhost").await,
        (StatusCode::OK, receipt)
    );
}

#[tokio::test]
async fn disposition_is_owner_only_and_exactly_idempotent_under_concurrent_requests() {
    let (f, start) = stopped_attempt().await;
    let attempt = start.binding.attempt_id;
    let request = request();
    assert_eq!(
        call(&f, attempt, "POST", json!(request), "viewer@localhost")
            .await
            .0,
        403
    );
    assert_eq!(
        call(&f, attempt, "GET", Value::Null, "viewer@localhost")
            .await
            .0,
        403
    );
    let (a, b) = tokio::join!(
        call(&f, attempt, "POST", json!(request), "owner@localhost"),
        call(&f, attempt, "POST", json!(request), "owner@localhost"),
    );
    assert_eq!(a.0, 200, "{a:?}");
    assert_eq!(a, b);
    let mut changed = request.clone();
    changed.reason = "different".into();
    assert_eq!(
        call(&f, attempt, "POST", json!(changed), "owner@localhost")
            .await
            .0,
        409
    );
    changed = request.clone();
    changed.operation_id = Uuid::new_v4();
    assert_eq!(
        call(&f, attempt, "POST", json!(changed), "owner@localhost")
            .await
            .0,
        409
    );
    changed.operation_id = Uuid::nil();
    assert_eq!(
        call(&f, attempt, "POST", json!(changed), "owner@localhost")
            .await
            .0,
        400
    );
}

#[tokio::test]
async fn disposition_and_claim_release_roll_back_together_and_sql_rejects_bypass() {
    let (f, start) = stopped_attempt().await;
    let pool = f.db.pool().await;
    let attempt = start.binding.attempt_id;
    assert!(
        sqlx::query("UPDATE execution_attempts SET holds_task=false WHERE attempt_id=$1")
            .bind(attempt)
            .execute(&pool)
            .await
            .is_err()
    );
    let stop_digest: String = sqlx::query_scalar("SELECT encode(sha256(receipt_bytes),'hex') FROM profiled_stopped_receipts WHERE attempt_id=$1")
        .bind(attempt).fetch_one(&pool).await.unwrap();
    let receipt = json!({"attempt_id":attempt,"task_id":f.selection.lineage.task_id,
        "operation_id":Uuid::new_v4(),"actor_id":f.actor,"disposition":"abandoned",
        "reason":"incomplete transaction","stop_receipt_digest":stop_digest,"recorded_at_ms":1});
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('aq.stopped_disposition_owner','1',true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_stopped_dispositions(attempt_id,task_id,operation_id,actor_id,receipt) VALUES($1,$2,$3,$4,$5)")
        .bind(attempt).bind(f.selection.lineage.task_id)
        .bind(receipt["operation_id"].as_str().unwrap().parse::<Uuid>().unwrap())
        .bind(f.actor).bind(receipt).execute(&mut *tx).await.unwrap();
    assert!(
        tx.commit().await.is_err(),
        "a receipt without claim release cannot commit"
    );
    sqlx::raw_sql("CREATE FUNCTION fail_disposition_release() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF OLD.holds_task AND NOT NEW.holds_task THEN RAISE EXCEPTION 'synthetic release failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER fail_disposition_release BEFORE UPDATE ON execution_attempts FOR EACH ROW EXECUTE FUNCTION fail_disposition_release();")
        .execute(&pool).await.unwrap();
    let request = request();
    assert_eq!(
        call(&f, attempt, "POST", json!(request), "owner@localhost")
            .await
            .0,
        409
    );
    assert!(held(&f, attempt).await);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM profiled_stopped_dispositions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    sqlx::query("DROP TRIGGER fail_disposition_release ON execution_attempts")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        call(&f, attempt, "POST", json!(request), "owner@localhost")
            .await
            .0,
        200
    );
    for query in [
        "DELETE FROM profiled_stopped_dispositions WHERE attempt_id=$1",
        "UPDATE profiled_stopped_dispositions SET receipt=receipt WHERE attempt_id=$1",
        "UPDATE execution_attempts SET holds_task=true WHERE attempt_id=$1",
    ] {
        assert!(
            sqlx::query(query)
                .bind(attempt)
                .execute(&pool)
                .await
                .is_err(),
            "{query}"
        );
    }
}

#[tokio::test]
async fn admitted_automatic_completion_cannot_be_terminally_disposed() {
    let (f, start) = stopped_attempt().await;
    let attempt = start.binding.attempt_id;
    let pool = f.db.pool().await;
    let report = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('aq.settlement_owner','aq.settlement-owner.auto.1',true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    // Synthetic admitted completion state exercises the competing-owner fence;
    // this test does not qualify a Graph completion receipt.
    sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,evidence,operation_id,workspace_id,task_id,expected_version,expected_content_revision,payload_bytes,created_at_ms,updated_at_ms) VALUES($1,$2,'aq.settlement.default-policy@1','prepared','{}',$3,$4,$5,1,1,$6,1,1)")
        .bind(report).bind(attempt).bind(Uuid::new_v4()).bind(f.selection.lineage.workspace_id)
        .bind(f.selection.lineage.task_id).bind(b"{}".as_slice()).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    for phase in ["prepared", "possible", "confirmed"] {
        if phase != "prepared" {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query(
                "SELECT set_config('aq.settlement_owner','aq.settlement-owner.auto.1',true)",
            )
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "UPDATE profiled_auto_settlements SET disposition=$2,receipt=$3 WHERE report_id=$1",
            )
            .bind(report)
            .bind(phase)
            .bind((phase == "confirmed").then(|| json!({"synthetic":true})))
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        assert_eq!(
            call(&f, attempt, "POST", json!(request()), "owner@localhost")
                .await
                .0,
            409,
            "{phase}"
        );
        assert!(held(&f, attempt).await);
    }
}

#[tokio::test]
async fn hold_expiry_waits_for_retention_effects_and_publication_evidence() {
    let (f, start) = stopped_attempt().await;
    let attempt = start.binding.attempt_id;
    let pool = f.db.pool().await;
    let stopped_at: i64 = sqlx::query_scalar("SELECT (convert_from(receipt_bytes,'UTF8')::jsonb->>'recorded_at_ms')::bigint FROM profiled_stopped_receipts WHERE attempt_id=$1")
        .bind(attempt).fetch_one(&pool).await.unwrap();
    let set_facts = async |retention, effects| {
        sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(jsonb_set(state,'{retention}',$2),'{effects}',$3) WHERE attempt_id=$1")
            .bind(attempt).bind(retention).bind(effects).execute(&pool).await.unwrap();
    };
    let quiescent = json!({"kind":"quiescent","receipt":{
        "id":"effects","version":"1","digest":aq_admission::Digest::of(b"settled effects")
    }});
    let retained = json!({"kind":"retained","receipt":{
        "id":"source","version":"1","digest":aq_admission::Digest::of(b"retained source")
    }});
    for (retention, effects) in [
        (json!({"kind":"pending"}), quiescent.clone()),
        (retained.clone(), json!({"kind":"pending","count":1})),
        (retained.clone(), json!({"kind":"unknown"})),
    ] {
        set_facts(retention, effects).await;
        assert!(
            disposition::expire(&f.state, f.actor, stopped_at)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(held(&f, attempt).await);
    }
    set_facts(retained, quiescent).await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('aq.settlement_owner','aq.settlement-owner.auto.1',true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO profiled_delivery_evidence(attempt_id,source_operation_id,state,evidence,recorded_at_ms) VALUES($1,$2,'indeterminate','{}',$3)")
        .bind(attempt).bind(Uuid::new_v4()).bind(stopped_at).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        call(&f, attempt, "POST", json!(request()), "owner@localhost")
            .await
            .0,
        409,
        "the owner's command refuses an unknown publication"
    );
    assert!(
        disposition::expire(&f.state, f.actor, stopped_at)
            .await
            .unwrap()
            .is_empty(),
        "automatic expiry preserves the hold while publication is unknown"
    );
    assert!(held(&f, attempt).await);
    sqlx::query("UPDATE profiled_delivery_evidence SET state='unpublished' WHERE attempt_id=$1")
        .bind(attempt)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        disposition::expire(&f.state, f.actor, stopped_at - 1)
            .await
            .unwrap()
            .is_empty(),
        "not yet expired"
    );
    assert!(held(&f, attempt).await);
    assert_eq!(
        disposition::expire(&f.state, f.actor, stopped_at)
            .await
            .unwrap(),
        [f.selection.lineage.task_id]
    );
    assert!(!held(&f, attempt).await);
    assert_eq!(
        replacement::assess_task(&f.state, f.selection.lineage.task_id, common::profiled::NOW)
            .await
            .unwrap(),
        replacement::Assessment::Fresh,
        "expiry permits the task to retry as a new lineage"
    );
    let reason: String = sqlx::query_scalar(
        "SELECT receipt->>'reason' FROM profiled_stopped_dispositions WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reason, disposition::HOLD_EXPIRED);
    assert!(
        disposition::expire(&f.state, f.actor, stopped_at)
            .await
            .unwrap()
            .is_empty(),
        "a released attempt is not looked at again"
    );
}

/// R6, W83: an operator release of the task's claim (here the owner's disposition of its
/// stopped attempt) clears the task's hold in the task view and the swarm read alike.
#[tokio::test]
async fn an_owner_disposition_clears_the_tasks_hold_in_both_reads() {
    use aq_machine_control::holds;
    let (mut f, start) = stopped_attempt().await;
    let attempt = start.binding.attempt_id;
    let pool = f.db.pool().await;
    let (project, task) = (f.selection.lineage.project_id, f.selection.lineage.task_id);
    let seen = holds::attempts(&pool, task).await.unwrap();
    let d = holds::Decision {
        project,
        task,
        reason: "lineage_retry_budget_exhausted",
        seen,
        attempt: Some(attempt),
    };
    let at = (f.state.clock)();
    holds::hold(&pool, Some(d), at).await;
    let both = || async {
        let view = holds::current(&pool, project, task).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let swarm = holds::counts(&mut conn, &[project]).await.unwrap();
        (
            view.map(|h| h.reason),
            swarm.iter().map(|(_, _, n)| n).sum::<i64>(),
        )
    };
    assert_eq!(
        both().await,
        (Some("lineage_retry_budget_exhausted".to_owned()), 1)
    );
    // A refused disposition releases nothing and clears nothing.
    let refused = call(
        &f,
        attempt,
        "POST",
        json!({"operation_id":Uuid::new_v4(),"reason":""}),
        "owner@localhost",
    )
    .await;
    assert_ne!(refused.0, 200, "{refused:?}");
    assert_eq!(both().await.1, 1);
    let mut config = (*f.state.config).clone();
    config.profiled_execution = None;
    f.state.config = std::sync::Arc::new(config);
    let (status, receipt) = call(&f, attempt, "POST", json!(request()), "owner@localhost").await;
    assert_eq!(status, 200, "{receipt}");
    assert!(!held(&f, attempt).await);
    assert_eq!(
        both().await,
        (None, 0),
        "the release clears the hold in both reads"
    );
    let by: Option<String> =
        sqlx::query_scalar("SELECT cleared_by FROM task_holds WHERE task_id=$1")
            .bind(task)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(by.as_deref(), Some("claim_released"));
}

// These are synthetic expiry-policy fixtures, not settlement/Graph proofs.
async fn expiry_ready(f: &Fixture, attempt: Uuid) {
    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(jsonb_set(state,'{retention}',$2),'{effects}',$3) WHERE attempt_id=$1")
        .bind(attempt).bind(json!({"kind":"retained","receipt":{"id":"source","version":"1",
            "digest":aq_admission::Digest::of(b"retained source")}}))
        .bind(json!({"kind":"quiescent","receipt":{"id":"effects","version":"1",
            "digest":aq_admission::Digest::of(b"settled effects")}}))
        .execute(&f.db.pool().await).await.unwrap();
    assert!(
        aq_playbook_domain::delivery_decisions::stopped_hold_expires(
            expiry_facts(f, attempt).await
        ),
        "the baseline must be expirable before adding the protective fact"
    );
}

async fn expiry_facts(f: &Fixture, attempt: Uuid) -> Value {
    let facts = include_str!("../../src/profiled_execution/disposition_expiry_facts.sql");
    sqlx::query_scalar(&format!(
        "SELECT {facts} FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1"
    ))
    .bind(attempt)
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap()
}

async fn assert_expiry_preserves(f: &Fixture, attempt: Uuid) {
    // Arbitrarily far past the fixed fixture clock, without sleeping.
    for cutoff in [
        common::profiled::NOW,
        common::profiled::NOW + 100 * 365 * 86_400_000,
    ] {
        assert!(
            disposition::expire(&f.state, f.actor, cutoff as i64)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(held(f, attempt).await);
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM profiled_stopped_dispositions WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_one(&f.db.pool().await)
    .await
    .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn hold_expiry_preserves_recorded_results_with_held_or_no_auto_settlement() {
    // D6/D7: delivery_indeterminate; H7: delivery_evidence_missing.
    // Also protect results that have never reached auto-settlement.
    for reason in [
        Some("delivery_indeterminate"),
        Some("delivery_evidence_missing"),
        None,
    ] {
        let (f, start) = stopped_attempt().await;
        let attempt = start.binding.attempt_id;
        expiry_ready(&f, attempt).await;
        let pool = f.db.pool().await;
        let report = Uuid::new_v4();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role=replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO profiled_result_reports(report_id,attempt_id,node_id,operation_id,report_bytes,report_digest,receipt_bytes,outcome_artifact_id) VALUES($1,$2,$3,$4,$5,encode(sha256($5),'hex'),'{}'::bytea,$4)")
            .bind(report).bind(attempt).bind(f.node.node_id).bind(Uuid::new_v4())
            .bind(br#"{"outcome":"success"}"#.as_slice()).execute(&mut *tx).await.unwrap();
        if let Some(reason) = reason {
            sqlx::query("INSERT INTO profiled_auto_settlements(report_id,attempt_id,policy_actor,disposition,reason,evidence,created_at_ms,updated_at_ms) VALUES($1,$2,'aq.settlement.default-policy@1','held',$3,'{}',1,1)")
                .bind(report).bind(attempt).bind(reason).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
        assert_eq!(expiry_facts(&f, attempt).await["has_result"], true);
        assert_expiry_preserves(&f, attempt).await;
    }
}

#[tokio::test]
async fn hold_expiry_preserves_pending_retention_with_node_reported_held_slot() {
    // H9/c7510b4a: no result; the node still owns work waiting for transfer.
    let (f, start) = stopped_attempt().await;
    let attempt = start.binding.attempt_id;
    expiry_ready(&f, attempt).await;
    let pool = f.db.pool().await;
    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{retention}',$2) WHERE attempt_id=$1")
        .bind(attempt).bind(json!({"kind":"pending"})).execute(&pool).await.unwrap();
    // The synthetic Started fixture predates slot allocation; seed the mapping
    // that real admission records before the node can report this slot held.
    let slot: i32 = sqlx::query_scalar(
        "INSERT INTO execution_attempt_slots(attempt_id,node_id,slot) VALUES($1,$2,1) RETURNING slot",
    )
    .bind(attempt)
    .bind(f.node.node_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO node_machine_reports(node_id,report,received_at_ms) VALUES($1,$2,$3) ON CONFLICT(node_id) DO UPDATE SET report=excluded.report,received_at_ms=excluded.received_at_ms")
        .bind(f.node.node_id).bind(json!({"slot_availability":{
            "node_id":f.node.node_id,"boot_id":f.node.boot_id,
            "observed_at_ms":common::profiled::NOW,"unavailable":[{
                "slot":slot,"code":"local_recovery","since_ms":common::profiled::NOW}]}}))
        .bind(common::profiled::NOW as i64).execute(&pool).await.unwrap();
    let facts = expiry_facts(&f, attempt).await;
    assert_eq!(facts["retention"], "pending");
    assert_eq!(facts["node_slot_held"], true);
    assert_expiry_preserves(&f, attempt).await;
}

#[tokio::test]
async fn hold_expiry_preserves_an_open_owner_hold_without_a_result() {
    let (f, start) = stopped_attempt().await;
    let attempt = start.binding.attempt_id;
    expiry_ready(&f, attempt).await;
    let pool = f.db.pool().await;
    let task = f.selection.lineage.task_id;
    // Record an explicit hold, rather than using the offer-path helper, which
    // ignores reasons outside its scheduling refusal allowlist.
    let mut conn = pool.acquire().await.unwrap();
    aq_machine_control::holds::note(
        &mut conn,
        &aq_machine_control::holds::Decision {
            project: f.selection.lineage.project_id,
            task,
            reason: "owner_review_pending",
            seen: aq_machine_control::holds::attempts(&pool, task)
                .await
                .unwrap(),
            attempt: Some(attempt),
        },
        None,
        (f.state.clock)(),
    )
    .await
    .unwrap()
    .expect("the owner hold was recorded");
    drop(conn);
    assert_eq!(expiry_facts(&f, attempt).await["owner_hold"], true);
    assert_expiry_preserves(&f, attempt).await;
}

#[tokio::test]
async fn hold_expiry_preserves_a_pending_owner_decision_without_a_result() {
    let (f, start) = stopped_attempt().await;
    let attempt = start.binding.attempt_id;
    expiry_ready(&f, attempt).await;
    let pool = f.db.pool().await;
    crate::common::supervisor::pending_chat(
        &pool,
        f.selection.lineage.project_id,
        f.selection.lineage.task_id,
    )
    .await;
    assert_eq!(expiry_facts(&f, attempt).await["owner_decision"], false);
    sqlx::query("INSERT INTO question_decisions(decision_id,attempt_id,operation_id,node_id,project_id,workspace_id,task_id,session,attempt_generation,question,question_digest,subject_revision,decision_revision,state,expires_at_ms,wait_id,created_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,'{}',1,'Keep this work?','fixture','1',1,'pending',$8,$9,1)")
        .bind(Uuid::new_v4()).bind(attempt).bind(Uuid::new_v4()).bind(f.node.node_id)
        .bind(f.selection.lineage.project_id).bind(f.selection.lineage.workspace_id)
        .bind(f.selection.lineage.task_id).bind((common::profiled::NOW + 86_400_000) as i64)
        .bind(Uuid::new_v4()).execute(&pool).await.unwrap();
    assert_eq!(expiry_facts(&f, attempt).await["owner_decision"], true);
    assert_expiry_preserves(&f, attempt).await;
}

/// Task 0890c907: hold expiry after a restart abandoned held tasks' stopped attempts, so
/// their next attempt began a new lineage whose budgets started again. An owner-gated task
/// hold keeps the attempt's claim through every expiry pass until an explicit command ends it.
#[tokio::test]
async fn hold_expiry_never_releases_a_task_under_an_owner_gated_hold() {
    use aq_machine_control::holds;
    let (f, start) = stopped_attempt().await;
    let attempt = start.binding.attempt_id;
    let pool = f.db.pool().await;
    let (project, task) = (f.selection.lineage.project_id, f.selection.lineage.task_id);
    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(jsonb_set(state,'{retention}',$2),'{effects}',$3) WHERE attempt_id=$1")
        .bind(attempt)
        .bind(json!({"kind":"retained","receipt":{
            "id":"source","version":"1","digest":aq_admission::Digest::of(b"retained source")}}))
        .bind(json!({"kind":"quiescent","receipt":{
            "id":"effects","version":"1","digest":aq_admission::Digest::of(b"settled effects")}}))
        .execute(&pool)
        .await
        .unwrap();
    let seen = holds::attempts(&pool, task).await.unwrap();
    let d = holds::Decision {
        project,
        task,
        reason: "lineage_retry_budget_exhausted",
        seen,
        attempt: Some(attempt),
    };
    holds::hold(&pool, Some(d), (f.state.clock)()).await;
    let original = holds::current(&pool, project, task).await.unwrap().unwrap();
    // Every pass after a restart, however late its cutoff, leaves the held task alone.
    for cutoff in [0, 1, 7] {
        let cutoff = (f.state.clock)().timestamp_millis() + cutoff * 86_400_000;
        let released = disposition::expire(&f.state, f.actor, cutoff)
            .await
            .unwrap();
        assert!(released.is_empty(), "an owner-gated hold expired");
        assert!(held(&f, attempt).await);
        holds::hold(
            &pool,
            Some(d),
            chrono::DateTime::from_timestamp_millis(cutoff).unwrap(),
        )
        .await;
        assert_eq!(
            holds::current(&pool, project, task).await.unwrap().unwrap(),
            original,
            "reobserving the task must preserve its hold and held_at"
        );
    }
    // Once the hold is ended explicitly (here as an owner override ends it), expiry applies.
    sqlx::query("UPDATE task_holds SET cleared_at=$2,cleared_by='owner_override' WHERE task_id=$1")
        .bind(task)
        .bind((f.state.clock)())
        .execute(&pool)
        .await
        .unwrap();
    let cutoff = (f.state.clock)().timestamp_millis() + 86_400_000;
    assert_eq!(
        disposition::expire(&f.state, f.actor, cutoff)
            .await
            .unwrap(),
        [task]
    );
    assert!(!held(&f, attempt).await);
}

#[test]
fn every_limit_hold_an_owner_retry_overrides_is_owner_gated() {
    use aq_machine_control::holds;
    for code in disposition::OWNER_GATED_TASK_HOLDS {
        assert!(holds::valid_code(code), "{code}");
    }
    for code in [
        "lineage_retry_budget_exhausted",
        "lineage_cost_budget_exhausted",
        "never_granted_retry_bound_exhausted",
        "replacement_policy_retry_budget_exhausted",
        "replacement_policy_time_budget_exhausted",
        "returns_exhausted",
        "delivery_policy_held",
    ] {
        assert!(holds::is_budget_hold(code), "{code}");
        assert!(
            disposition::OWNER_GATED_TASK_HOLDS.contains(&code),
            "{code}"
        );
    }
}

#[tokio::test]
async fn hold_expiry_respects_the_extension_on_a_stop_without_a_result() {
    let (f, start) = stopped_attempt().await;
    let attempt = start.binding.attempt_id;
    expiry_ready(&f, attempt).await;
    let now = (f.state.clock)().timestamp_millis();
    let deadline = now + 60000;
    sqlx::query("INSERT INTO task_hold_extensions
        (attempt_id,operation_id,project_id,task_id,actor,reason,next_action,recorded_at_ms,expires_at_ms)
        VALUES ($1,$2,$3,$4,'{}','Investigating','Inspect worker',$5,$6)")
        .bind(attempt).bind(Uuid::new_v4()).bind(f.selection.lineage.project_id)
        .bind(f.selection.lineage.task_id).bind(now).bind(deadline)
        .execute(&f.db.pool().await).await.unwrap();
    f.time
        .store(deadline - 1, std::sync::atomic::Ordering::SeqCst);
    assert!(
        disposition::expire(&f.state, f.actor, now)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(held(&f, attempt).await);
    f.time.store(deadline, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        disposition::expire(&f.state, f.actor, now).await.unwrap(),
        [f.selection.lineage.task_id]
    );
    assert!(!held(&f, attempt).await);
}
