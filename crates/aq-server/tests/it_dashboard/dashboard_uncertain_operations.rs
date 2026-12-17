//! Uncertain dashboard operations settle by observation or by owner acknowledgement.
//!
//! An unknown `swarm.availability.set` settles without owner action once the
//! switch moved past the generation it expected: confirmed by its receipt,
//! a conflict without one. One nothing can settle is acknowledged by the
//! owner: it is no longer pending and keeps its disposition. Terminal receipts and
//! acknowledgements stay immutable. (`task.retry`: dashboard_task_knowledge.)
use crate::dashboard_worker_actions::{act, availability, with_registry};
use aq_server::dashboard_api::actions::settle::Sweep;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const OWNER: &str = "owner@localhost";

/// A `swarm.availability.set` whose change fails inside its transaction, so
/// its execution reports an unknown outcome and changes nothing.
async fn unknown_change(app: &Router, pool: &PgPool, on: bool, generation: &str) -> Uuid {
    sqlx::raw_sql(
        "CREATE FUNCTION fail_switch() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'switch write lost'; END $$;
         CREATE TRIGGER fail_switch BEFORE INSERT OR UPDATE ON owner_availability
         FOR EACH ROW EXECUTE FUNCTION fail_switch();",
    )
    .execute(pool)
    .await
    .unwrap();
    let (status, v) = act(app, OWNER, &availability(on, generation)).await;
    sqlx::raw_sql("DROP TRIGGER fail_switch ON owner_availability; DROP FUNCTION fail_switch();")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["data"]["disposition"], "unknown", "{v}");
    v["data"]["operation_id"].as_str().unwrap().parse().unwrap()
}

async fn confirmed_change(app: &Router, on: bool, generation: &str) -> Uuid {
    let (status, v) = act(app, OWNER, &availability(on, generation)).await;
    assert_eq!(
        (status, &v["data"]["disposition"]),
        (StatusCode::OK, &json!("confirmed")),
        "{v}"
    );
    v["data"]["operation_id"].as_str().unwrap().parse().unwrap()
}

/// Disposition, retained response, acknowledging principal and time.
async fn journal(pool: &PgPool, id: Uuid) -> (String, Value, Option<Uuid>, Option<String>) {
    sqlx::query_as("SELECT disposition,response,acknowledged_by,acknowledged_at::text FROM dashboard_operations WHERE operation_id=$1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn acknowledge(app: &Router, id: Uuid) -> (StatusCode, Value) {
    let request = Request::post(format!("/api/v1/operations/{id}/acknowledge"))
        .header("x-aq-dev-email", OWNER)
        .header("x-aq-request", "1")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    send(app, request).await
}

async fn lookup(app: &Router, id: Uuid) -> Value {
    let request = Request::get(format!("/api/v1/operations/{id}"))
        .header("x-aq-dev-email", OWNER)
        .body(Body::empty())
        .unwrap();
    let (status, v) = send(app, request).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    v
}

/// Whether the overview names the operation as pending. Since 2026-12-09 an
/// uncertain operation is never an attention entry (the operations read has it).
async fn pending(app: &Router, id: Uuid) -> bool {
    let request = Request::get("/api/v1/overview")
        .header("x-aq-dev-email", OWNER)
        .body(Body::empty())
        .unwrap();
    let (status, v) = send(app, request).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(
        !(v["data"]["attention"].as_array().unwrap().iter())
            .any(|item| item["subject"]["id"] == json!(id)),
        "{v}"
    );
    v["pending_operations"]
        .as_array()
        .unwrap()
        .contains(&json!(id))
}

async fn sweep(state: &aq_server::AppState) -> usize {
    Sweep::default().tick(state).await.unwrap()
}

#[tokio::test]
async fn unknown_availability_past_its_generation_settles_to_conflict() {
    let (f, pool, app) = with_registry().await;
    confirmed_change(&app, true, "1").await;
    let lost = unknown_change(&app, &pool, false, "2").await;
    // Still at the expected generation: the request could apply, so it stays.
    assert_eq!(sweep(&f.state).await, 0);
    assert_eq!(journal(&pool, lost).await.0, "unknown");
    // Another operation moves the switch out of generation 2.
    confirmed_change(&app, false, "2").await;
    assert_eq!(sweep(&f.state).await, 1);
    let (disposition, response, acknowledged, _) = journal(&pool, lost).await;
    assert_eq!(disposition, "conflict", "{response}");
    assert_eq!(
        response["current_versions"],
        json!({"owner_availability":"3"})
    );
    assert_eq!(response["recovery"], "refresh_and_review");
    assert_eq!(acknowledged, None);
    assert!(!pending(&app, lost).await);
    // The settled receipt is terminal: neither a sweep nor a lookup changes it.
    assert_eq!(sweep(&f.state).await, 0);
    assert_eq!(lookup(&app, lost).await["data"], response);
}

#[tokio::test]
async fn unknown_availability_with_its_receipt_settles_to_confirmed() {
    let (f, pool, app) = with_registry().await;
    confirmed_change(&app, true, "1").await;
    // The change commits, then its confirmation is lost.
    sqlx::raw_sql(
        "CREATE FUNCTION fail_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN IF NEW.kind='swarm.availability.set' AND NEW.disposition='confirmed' THEN
           RAISE EXCEPTION 'lost acknowledgement'; END IF; RETURN NEW; END $$;
         CREATE TRIGGER fail_receipt BEFORE UPDATE ON dashboard_operations
         FOR EACH ROW EXECUTE FUNCTION fail_receipt();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (status, v) = act(&app, OWNER, &availability(false, "2")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{v}");
    let applied: Uuid = v["data"]["operation_id"].as_str().unwrap().parse().unwrap();
    sqlx::raw_sql(
        "DROP TRIGGER fail_receipt ON dashboard_operations; DROP FUNCTION fail_receipt();",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE dashboard_operations SET disposition='unknown',response=jsonb_set(response,'{disposition}','\"unknown\"') WHERE operation_id=$1")
        .bind(applied)
        .execute(&pool)
        .await
        .unwrap();
    // A later change replaces the switch's latest operation; the receipt row stays.
    confirmed_change(&app, true, "3").await;
    assert_eq!(sweep(&f.state).await, 1);
    let (disposition, response, _, _) = journal(&pool, applied).await;
    assert_eq!(disposition, "confirmed", "{response}");
    assert_eq!(
        response["receipt_refs"],
        json!([{"type":"owner_availability","id":applied,"revision":"3"}])
    );
}

#[tokio::test]
async fn owner_acknowledgement_clears_pending_and_keeps_the_disposition_unknown() {
    let (f, pool, app) = with_registry().await;
    confirmed_change(&app, true, "1").await;
    let lost = unknown_change(&app, &pool, false, "2").await;
    assert_eq!(sweep(&f.state).await, 0);
    assert!(pending(&app, lost).await, "pending while uncertain");
    assert_eq!(lookup(&app, lost).await["data"]["disposition"], "unknown");

    let (status, ack) = acknowledge(&app, lost).await;
    assert_eq!(status, StatusCode::OK, "{ack}");
    let principal: Uuid =
        sqlx::query_scalar("SELECT principal_id FROM dashboard_operations WHERE operation_id=$1")
            .bind(lost)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(ack["operation_id"], json!(lost));
    assert_eq!(ack["disposition"], "unknown");
    assert_eq!(ack["acknowledged_by"], json!(principal));
    let (disposition, response, by, at) = journal(&pool, lost).await;
    assert_eq!((disposition.as_str(), by), ("unknown", Some(principal)));
    assert_eq!(response["disposition"], "unknown");
    assert!(at.is_some());
    assert!(!pending(&app, lost).await);
    assert_eq!(lookup(&app, lost).await["data"]["disposition"], "unknown");

    // A repeat returns the original acknowledgement.
    let (status, again) = acknowledge(&app, lost).await;
    assert_eq!((status, &again), (StatusCode::OK, &ack));
    // The acknowledgement itself is immutable.
    let rewrite = sqlx::query("UPDATE dashboard_operations SET acknowledged_at=acknowledged_at+interval '1 second' WHERE operation_id=$1")
        .bind(lost)
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(
        rewrite.to_string().contains("acknowledgement is immutable"),
        "{rewrite}"
    );
    // An unknown ID is not found.
    assert_eq!(
        acknowledge(&app, Uuid::new_v4()).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn terminal_receipts_stay_immutable_and_cannot_be_acknowledged() {
    let (f, pool, app) = with_registry().await;
    let done = confirmed_change(&app, true, "1").await;
    let lost = unknown_change(&app, &pool, false, "2").await;
    confirmed_change(&app, false, "2").await;
    assert_eq!(sweep(&f.state).await, 1);
    for terminal in [done, lost] {
        let (disposition, before, _, _) = journal(&pool, terminal).await;
        assert!(["confirmed", "conflict"].contains(&disposition.as_str()));
        let (status, v) = acknowledge(&app, terminal).await;
        assert_eq!(
            (status, &v["code"]),
            (StatusCode::CONFLICT, &json!("operation_settled")),
            "{v}"
        );
        let reopen = sqlx::query("UPDATE dashboard_operations SET disposition='unknown',response=jsonb_set(response,'{disposition}','\"unknown\"') WHERE operation_id=$1")
            .bind(terminal)
            .execute(&pool)
            .await
            .unwrap_err();
        assert!(
            reopen.to_string().contains("terminal receipt is immutable"),
            "{reopen}"
        );
        let acknowledge = sqlx::query("UPDATE dashboard_operations SET acknowledged_by=principal_id,acknowledged_at=updated_at WHERE operation_id=$1")
            .bind(terminal)
            .execute(&pool)
            .await
            .unwrap_err();
        assert!(
            acknowledge
                .to_string()
                .contains("only an uncertain operation"),
            "{acknowledge}"
        );
        assert_eq!(
            journal(&pool, terminal).await,
            (disposition, before, None, None)
        );
    }
    // Receipts of the switch's changes are append-only.
    let rewrite = sqlx::query("UPDATE owner_availability_changes SET available=NOT available")
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(
        rewrite.to_string().contains("receipts are immutable"),
        "{rewrite}"
    );
}

/// A change made before receipts were kept (here: its receipt rows removed)
/// is still provable from the journal: the confirmed request that expected the
/// same generation and reports the next one wrote it.
#[tokio::test]
async fn unknown_availability_from_before_receipts_settles_from_the_journal() {
    let (f, pool, app) = with_registry().await;
    confirmed_change(&app, true, "1").await;
    let lost = unknown_change(&app, &pool, false, "2").await;
    let lost_again = unknown_change(&app, &pool, false, "2").await;
    let writer = confirmed_change(&app, false, "2").await;
    confirmed_change(&app, true, "3").await;
    sqlx::raw_sql(
        "ALTER TABLE owner_availability_changes DISABLE TRIGGER owner_availability_change_guard;
         DELETE FROM owner_availability_changes WHERE generation<4;
         ALTER TABLE owner_availability_changes ENABLE TRIGGER owner_availability_change_guard;",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(sweep(&f.state).await, 2);
    for id in [lost, lost_again] {
        let (disposition, response, _, _) = journal(&pool, id).await;
        assert_eq!(disposition, "conflict", "{response}");
        assert_eq!(
            response["current_versions"],
            json!({"owner_availability":"4"})
        );
    }
    assert_eq!(journal(&pool, writer).await.0, "confirmed");
}
