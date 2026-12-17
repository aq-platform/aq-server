//! `attempt.terminal_retention.confirm` against real PostgreSQL owners and the worker route:
//! a confirmed stopped attempt replays exactly, refusals change nothing, and neither grants,
//! releases, publishes nor completes anything.
use crate::common;
use aq_admission::{ArtifactRef, Digest, Text};
use aq_profiled_state::terminal_retention::{
    Owner, RefusalCode, Reply, Request, RetentionIdentity,
};
use aq_server::profiled_execution::{started, stopped, terminal_retention};
use axum::{
    body::{Body, to_bytes},
    http::{Request as HttpRequest, StatusCode},
};
use common::{
    native_started::{context, setup, stop_request},
    profiled::Fixture,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const HEAD: &str = "5c36db931c8739f129ec7adccf91f558a68cd22d";

async fn started_attempt() -> (Fixture, aq_admission::started::Request) {
    let (f, start) = setup(true).await;
    started::record(&f.state, &context(&f).await, &start)
        .await
        .unwrap();
    (f, start)
}
async fn stopped_attempt() -> (Fixture, aq_admission::started::Request) {
    let (f, start) = started_attempt().await;
    stopped::record(&f.state, &context(&f).await, &stop_request(&start))
        .await
        .unwrap();
    (f, start)
}
fn retained() -> ArtifactRef {
    ArtifactRef {
        id: Text::new(format!("aq.source-retention/{}", Uuid::new_v4())).unwrap(),
        version: Text::new("1").unwrap(),
        digest: Digest::of(b"retained source"),
    }
}
/// The request a worker builds from its journal and reconcile `CurrentPhase::Stopped`.
async fn request(
    f: &Fixture,
    start: &aq_admission::started::Request,
    retention: RetentionIdentity,
) -> Request {
    let hot = snapshot(f, start).await;
    let stopped_receipt = serde_json::from_value(hot["hot"]["stop"]["receipt"].clone())
        .unwrap_or_else(|_| ArtifactRef {
            id: Text::new(format!("aq.native-stopped/{}", start.binding.attempt_id)).unwrap(),
            version: Text::new("1").unwrap(),
            digest: Digest::of(b"no stop yet"),
        });
    Request {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        binding: start.binding.clone(),
        owner: Owner {
            reservation_id: start.reservation_id,
            guardian_id: start.guardian_id,
            launch_id: start.launch_id,
        },
        grant_id: start.grant_id,
        stopped_receipt,
        retention,
    }
}
/// Everything the confirmation must leave alone.
async fn snapshot(f: &Fixture, start: &aq_admission::started::Request) -> Value {
    sqlx::query_scalar("SELECT jsonb_build_object('hot',(SELECT state FROM profiled_authority_hot WHERE attempt_id=$1),'revisions',(SELECT jsonb_build_array(record_revision,authority_revision,grant_revision) FROM profiled_authority_hot WHERE attempt_id=$1),'holds',(SELECT holds_task FROM execution_attempts WHERE attempt_id=$1),'results',(SELECT count(*) FROM profiled_result_heads WHERE attempt_id=$1),'completions',(SELECT count(*) FROM profiled_task_completions WHERE attempt_id=$1),'dispositions',(SELECT count(*) FROM profiled_stopped_dispositions WHERE attempt_id=$1))")
        .bind(start.binding.attempt_id).fetch_one(&f.db.pool().await).await.unwrap()
}
async fn confirmations(f: &Fixture) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM profiled_terminal_retention_confirmations")
        .fetch_one(&f.db.pool().await)
        .await
        .unwrap()
}
async fn post(f: &Fixture, body: &Value) -> (StatusCode, Value) {
    let response = aq_server::build_worker_router(f.state.clone())
        .oneshot(
            HttpRequest::post("/v1/worker/profiled/terminal-retention")
                .header("authorization", format!("Bearer {}", f.credential))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}
async fn refused(f: &Fixture, request: &Request) -> RefusalCode {
    let auth = context(f).await;
    let first = terminal_retention::confirm(&f.state, &auth, request)
        .await
        .unwrap();
    let again = terminal_retention::confirm(&f.state, &auth, request)
        .await
        .unwrap();
    assert_eq!(first, again, "an identical retry gets the same disposition");
    match first {
        Reply::Refused { refusal } => {
            assert_eq!(refusal.action, refusal.code.action());
            assert_eq!(refusal.operation_id, request.operation_id);
            refusal.code
        }
        Reply::Confirmed { receipt } => panic!("unexpected confirmation {receipt:?}"),
    }
}
async fn set_retention(f: &Fixture, attempt: Uuid, receipt: &ArtifactRef) {
    let pool = f.db.pool().await;
    let mut tx = pool.begin().await.unwrap();
    // Synthetic settlement projection, written with the storage guards bypassed.
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE profiled_authority_hot SET state=jsonb_set(state,'{retention}',$2) WHERE attempt_id=$1")
        .bind(attempt).bind(json!({"kind":"retained","receipt":receipt}))
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn a_stopped_attempts_retention_is_confirmed_once_and_replayed_exactly() {
    let (f, start) = stopped_attempt().await;
    let receipt = retained();
    set_retention(&f, start.binding.attempt_id, &receipt).await;
    let before = snapshot(&f, &start).await;
    let identity = RetentionIdentity::Retained {
        receipt: receipt.clone(),
    };
    let request = request(&f, &start, identity).await;
    let body = json!(request);
    let (status, first) = post(&f, &body).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["outcome"], "confirmed", "{first}");
    let confirmed = &first["receipt"];
    assert_eq!(confirmed["disposition"], "terminal_retention_confirmed");
    assert_eq!(confirmed["attempt_id"], json!(start.binding.attempt_id));
    assert_eq!(confirmed["task_id"], json!(f.selection.lineage.task_id));
    assert_eq!(confirmed["retention"], json!(receipt));
    assert_eq!(confirmed["stopped_receipt"], json!(request.stopped_receipt));
    assert_eq!(
        confirmed["request_digest"],
        json!(request.digest().unwrap())
    );
    // Two consecutive identical retries return the same recorded disposition.
    for _ in 0..2 {
        let (status, again) = post(&f, &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again, first);
    }
    assert_eq!(confirmations(&f).await, 1);
    // Nothing granted, released, published or completed.
    assert_eq!(snapshot(&f, &start).await, before);
    assert_eq!(before["holds"], json!(true));
    // Another operation for the confirmed attempt, or a changed request under the recorded
    // operation, is refused without a second record.
    let mut other = request.clone();
    other.operation_id = Uuid::new_v4();
    assert_eq!(refused(&f, &other).await, RefusalCode::OperationConflict);
    let mut changed = request.clone();
    changed.grant_id = Uuid::new_v4();
    assert_eq!(refused(&f, &changed).await, RefusalCode::OperationConflict);
    assert_eq!(confirmations(&f).await, 1);
    assert_eq!(snapshot(&f, &start).await, before);
}

#[tokio::test]
async fn unknown_mismatched_and_quarantined_identities_keep_custody() {
    let (f, start) = stopped_attempt().await;
    let before = snapshot(&f, &start).await;
    let export = RetentionIdentity::SourceExport {
        artifact_id: Uuid::new_v4(),
        manifest_digest: Digest::of(b"manifest"),
        checkpoint: HEAD.into(),
    };
    // No input export is linked and no retention is recorded for this attempt.
    let r = request(&f, &start, export.clone()).await;
    assert_eq!(refused(&f, &r).await, RefusalCode::RetentionUnknown);
    let r = request(
        &f,
        &start,
        RetentionIdentity::Retained {
            receipt: retained(),
        },
    )
    .await;
    assert_eq!(refused(&f, &r).await, RefusalCode::RetentionUnknown);
    let quarantined = RetentionIdentity::QuarantinedSandbox {
        checkpoint: "0123456789abcdef0123456789abcdef01234567".into(),
    };
    let r = request(&f, &start, quarantined).await;
    assert_eq!(refused(&f, &r).await, RefusalCode::RetentionQuarantined);
    let mut r = request(&f, &start, export.clone()).await;
    r.grant_id = Uuid::new_v4();
    assert_eq!(refused(&f, &r).await, RefusalCode::OwnerMismatch);
    let mut r = request(&f, &start, export.clone()).await;
    r.binding.offer_id = Uuid::new_v4();
    assert_eq!(refused(&f, &r).await, RefusalCode::BindingMismatch);
    let mut r = request(&f, &start, export.clone()).await;
    r.stopped_receipt.digest = Digest::of(b"another stop");
    assert_eq!(refused(&f, &r).await, RefusalCode::StoppedReceiptMismatch);
    // A retained receipt other than the server's is a mismatch, not a confirmation.
    set_retention(&f, start.binding.attempt_id, &retained()).await;
    let retained_before = snapshot(&f, &start).await;
    let r = request(
        &f,
        &start,
        RetentionIdentity::Retained {
            receipt: retained(),
        },
    )
    .await;
    assert_eq!(
        refused(&f, &r).await,
        RefusalCode::RetentionIdentityMismatch
    );
    assert_eq!(snapshot(&f, &start).await, retained_before);
    assert_eq!(confirmations(&f).await, 0);
    assert_eq!(before["holds"], retained_before["holds"]);
}

#[tokio::test]
async fn an_unknown_attempt_and_a_running_one_are_refused_without_a_record() {
    let (f, start) = started_attempt().await;
    let before = snapshot(&f, &start).await;
    let receipt = retained();
    let identity = RetentionIdentity::Retained {
        receipt: receipt.clone(),
    };
    let r = request(&f, &start, identity.clone()).await;
    assert_eq!(refused(&f, &r).await, RefusalCode::StopNotRecorded);
    // An attempt this node does not own is indistinguishable from none.
    let mut r = request(&f, &start, identity).await;
    let other = Uuid::new_v4();
    r.binding.attempt_id = other;
    if let aq_admission::SessionIdentity::Remote { attempt_id, .. } = &mut r.binding.session {
        *attempt_id = other;
    }
    assert_eq!(refused(&f, &r).await, RefusalCode::UnknownAttempt);
    assert_eq!(confirmations(&f).await, 0);
    assert_eq!(snapshot(&f, &start).await, before);
    // A malformed request is a transport error, not a disposition.
    let mut body = json!(request(&f, &start, RetentionIdentity::Retained { receipt }).await);
    body["schema_version"] = json!(2);
    let (status, _) = post(&f, &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
