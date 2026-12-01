//! Actual SQL/nominal refresh owners; synthetic installation, no physical stop claim.
use crate::common;
// This shared fixture also builds Started/Stopped requests for terminal tests.
use crate::common_phase_refresh_terminal as terminal;
use aq_server::profiled_execution::no_grant;
use sqlx::Row;
use std::sync::Arc;
fn expire(f: &mut terminal::Prepared) {
    let at = chrono::DateTime::from_timestamp_millis(f.a.lease.expires_at_ms as i64).unwrap();
    f.c.env.env.state.clock = Arc::new(move || at);
}
#[tokio::test]
async fn actual_refresh_accepted_without_grant_expires_and_replays_fixed_absence_proof() {
    use aq_admission::{
        Digest,
        control::{CurrentPhase, ReconcileEntry},
        transport::{JournalEvidence, Reconcile, ReconcileAttempt},
    };
    use aq_server::profiled_execution::reconciliation::reconcile;

    let mut f = Box::pin(terminal::prepared_terminal()).await;
    let attempt = f.prepared.original.binding.attempt_id;
    let node = f.q.original.identity.node_id;
    common::roles::pin_active(&f.c.env.env.pool, attempt).await;
    assert!(
        no_grant::close_expired(&f.c.env.env.state, node, attempt)
            .await
            .unwrap()
            .is_none()
    );
    let prepare = &f.prepared.original;
    let request = Reconcile {
        schema_version: 1,
        operation_id: uuid::Uuid::new_v4(),
        identity: prepare.identity.clone(),
        after_attempt: None,
        limit: 1,
        attempts: vec![ReconcileAttempt {
            binding: prepare.binding.clone(),
            guardian_id: prepare.guardian_id,
            launch_id: prepare.launch_id,
            last_grant_id: None,
            journal: JournalEvidence::Recorded {
                revision: prepare.journal_revision,
                digest: prepare.journal_digest.clone(),
            },
        }],
    };
    let auth = terminal::auth(&f).await;
    let read = async |f: &terminal::Prepared| {
        reconcile(&f.c.env.env.state, &auth, &request, uuid::Uuid::new_v4())
            .await
            .unwrap()
    };
    assert!(matches!(
        read(&f).await.attempts.as_slice(),
        [ReconcileEntry::Refused { .. }]
    ));
    expire(&mut f);
    let first = no_grant::close_expired(&f.c.env.env.state, node, attempt)
        .await
        .unwrap()
        .unwrap();
    assert!(first.changed);
    assert_eq!(first.proof.reason, "preparation_expired");
    assert_eq!(first.proof.applicable_deadline_ms, f.a.lease.expires_at_ms);
    assert_eq!(first.proof.binding, f.prepared.original.binding);
    let page = read(&f).await;
    let [ReconcileEntry::Current { authority }] = page.attempts.as_slice() else {
        panic!("the worker could not recover its retained closure: {page:?}");
    };
    assert_eq!(authority.binding, f.prepared.original.binding);
    assert_eq!(authority.versions.grant_revision, 0);
    assert!(
        matches!(&authority.phase, CurrentPhase::NeverGranted { closure }
        if closure.digest == Digest::of(&first.bytes))
    );
    let replay = no_grant::close_expired(&f.c.env.env.state, node, attempt)
        .await
        .unwrap()
        .unwrap();
    assert!(!replay.changed);
    assert_eq!(first.bytes, replay.bytes);
    let row=sqlx::query("SELECT a.holds_task,h.state->>'status' AS status,profiled_never_granted_valid(a.attempt_id) AS valid,(SELECT count(*) FROM profiled_phase_execution_grants WHERE attempt_id=a.attempt_id) AS grants FROM execution_attempts a JOIN profiled_authority_hot h USING(attempt_id) WHERE a.attempt_id=$1").bind(attempt).fetch_one(&f.c.env.env.pool).await.unwrap();
    assert!(!row.get::<bool, _>("holds_task"));
    // Spec 0014 §7.1: the snapshot pin is released with the attempt's hold on its task.
    assert!(!common::roles::pinned(&f.c.env.env.pool, attempt).await);
    assert_eq!(row.get::<String, _>("status"), "never_granted");
    assert!(row.get::<bool, _>("valid"));
    assert_eq!(row.get::<i64, _>("grants"), 0);
    let counts = no_grant::attempt_counts(&f.c.env.env.pool, f.c.env.lineage.task_id)
        .await
        .unwrap();
    assert_eq!(counts.started, 0);
    assert_eq!(counts.never_granted, 1);
}

#[tokio::test]
async fn settings_revision_change_does_not_keep_expired_preparation_or_slot_held() {
    use aq_admission::control::{ControlReply, decode_reply};
    use aq_server::profiled_execution::expiry::Sweep;
    use uuid::Uuid;

    let mut f = Box::pin(terminal::prepared_terminal()).await;
    let attempt = f.p.original.offered.offer.binding.attempt_id;
    let pool = &f.c.env.env.pool;
    let actor: Uuid =
        sqlx::query_scalar("SELECT id FROM users WHERE role='owner' ORDER BY id LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap();
    let (original, mut revision) =
        aq_role_settings::source_retention_limits(&mut pool.acquire().await.unwrap())
            .await
            .unwrap();
    let mut raised = original;
    raised.max_staging_bytes += 4 * 1024 * 1024 * 1024;
    for limits in [raised, original] {
        let receipt = aq_role_settings::http::write(
            aq_role_settings::Writer::new(pool, actor, (f.c.env.env.state.clock)().timestamp_millis()),
            "/api/settings/source-retention-limits",
            serde_json::json!({"limits":limits,"expected_revision":revision.to_string(),"operation_id":Uuid::new_v4()}),
        ).await.unwrap();
        revision = receipt["revision"].as_str().unwrap().parse().unwrap();
    }
    let stored: serde_json::Value =
        sqlx::query_scalar("SELECT proposal FROM profiled_v2_proposals WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(pool)
            .await
            .unwrap();
    expire(&mut f);
    let progress = Sweep::default().tick(&f.c.env.env.state).await.unwrap();
    assert_eq!((progress.closed, progress.refused), (1, 0));
    let (held, valid): (bool, bool) = sqlx::query_as(
        "SELECT holds_task,profiled_never_granted_valid(attempt_id) FROM execution_attempts WHERE attempt_id=$1",
    ).bind(attempt).fetch_one(&f.c.env.env.pool).await.unwrap();
    assert!(!held);
    assert!(valid);
    let retained: serde_json::Value =
        sqlx::query_scalar("SELECT proposal FROM profiled_v2_proposals WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_one(&f.c.env.env.pool)
            .await
            .unwrap();
    assert_eq!(
        retained, stored,
        "expiry never rewrites immutable provenance"
    );
    // The 10s preparation outlives the fixture's 5s availability freshness.
    // Renew health through its owner before asking for a new eligible offer.
    let mut observation = f.c.env.manual.clone();
    observation["operation_id"] = serde_json::json!(Uuid::new_v4());
    observation["sequence"] = serde_json::json!(3);
    observation["expected_revision"] = serde_json::json!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM intelligence_registry WHERE singleton")
            .fetch_one(&f.c.env.env.pool)
            .await
            .unwrap()
    );
    let (status, body) = common::selection::call(
        &aq_server::build_admin_router(f.c.env.env.state.clone()),
        "/api/intelligence/observations",
        Some(observation),
        "owner@localhost",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = common::native_offer::poll_offered(&f.c).await;
    assert_eq!(status, 200, "{body}");
    let ControlReply::Poll(page) = decode_reply(&serde_json::to_vec(&body).unwrap()).unwrap()
    else {
        panic!("expected a fresh offer: {body}");
    };
    assert_eq!(page.offers.len(), 1);
    assert_ne!(page.offers[0].offered.offer.binding.attempt_id, attempt);
}
#[tokio::test]
async fn actual_refresh_issued_phase_grant_never_uses_absence_release() {
    let mut f = Box::pin(terminal::prepared_terminal()).await;
    let issued = terminal::issue(&f).await;
    expire(&mut f);
    let attempt = issued.grant.binding.attempt_id;
    assert!(
        no_grant::close_expired(&f.c.env.env.state, f.q.original.identity.node_id, attempt)
            .await
            .is_err()
    );
    let row=sqlx::query("SELECT holds_task,(SELECT count(*) FROM profiled_never_granted_closures WHERE attempt_id=a.attempt_id) AS closures FROM execution_attempts a WHERE attempt_id=$1").bind(attempt).fetch_one(&f.c.env.env.pool).await.unwrap();
    assert!(row.get::<bool, _>("holds_task"));
    assert_eq!(row.get::<i64, _>("closures"), 0);
}

#[tokio::test]
async fn actual_refresh_cancellation_before_grant_uses_typed_absence_owner() {
    let f = Box::pin(terminal::prepared_terminal()).await;
    let attempt = f.prepared.original.binding.attempt_id;
    let (status, receipt) = common::native_cancellation::cancel(
        &f.c.env.env.state,
        attempt,
        uuid::Uuid::new_v4(),
        "cancel accepted refresh",
    )
    .await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["disposition"], "never_granted");
    let (held,valid,reason,stop):(bool,bool,String,String)=sqlx::query_as("SELECT a.holds_task,profiled_never_granted_valid(a.attempt_id),c.reason,h.state#>>'{stop,kind}' FROM execution_attempts a JOIN profiled_never_granted_closures c USING(attempt_id) JOIN profiled_authority_hot h USING(attempt_id) WHERE attempt_id=$1").bind(attempt).fetch_one(&f.c.env.env.pool).await.unwrap();
    assert!(!held && valid);
    assert_eq!(reason, "cancelled");
    assert_eq!(stop, "unknown");
}
