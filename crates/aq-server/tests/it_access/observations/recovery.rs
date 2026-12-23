use super::*;
use aq_observation_admission::{CursorGap, Operation, RetainedRange, VERSION};
use axum::{body::to_bytes, response::Response};

const COMMAND: &str = "/api/v1/commands/observation.transport.recover";
const TRANSPORT: &str = "/v1/worker/observations/transport";
const CURSOR_GAP: &str = "/v1/worker/observations/transport/cursor-gap";
const BATCH: &str = "/v1/worker/observations/batch";

async fn post(router: &axum::Router, route: &str, body: Value, bearer: Option<&str>) -> Response {
    let mut request = Request::builder()
        .method("POST")
        .uri(route)
        .header("content-type", "application/json")
        .header("x-aq-request", "1");
    if let Some(credential) = bearer {
        request = request.header("authorization", format!("Bearer {credential}"));
    }
    router
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

async fn json_body(response: Response, expected: StatusCode) -> Value {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 16384).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, expected, "{body}");
    body
}

#[tokio::test]
async fn owner_recovers_lost_acknowledgments_and_worker_replays_boot_then_drains() {
    recover_and_drain(false).await;
}

#[tokio::test]
async fn recovery_after_another_restart_requires_committed_boot_and_current_worker_report() {
    recover_and_drain(true).await;
}

async fn recover_and_drain(restarted: bool) {
    let (f, source) = setup().await;
    let admin = aq_server::build_admin_router(f.state.clone());
    let worker = aq_server::build_worker_router(f.state.clone());
    let credential = Some(f.credential.as_str());
    let pool = f.db.pool().await;
    let transport_active = async || {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM observation_active_transports WHERE node_id=$1)",
        )
        .bind(f.node.node_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let first = packet(&f, vec![event(&source, 1, 10)]);
    json_body(
        post(&worker, BATCH, json!(first), credential).await,
        StatusCode::OK,
    )
    .await;
    let old = observations::transport::status(&f.state, f.node.node_id)
        .await
        .unwrap()
        .owner
        .unwrap();

    // Server restored at 1. The worker already pruned through 4 and can only
    // retry this packet, which was sealed before the reboot.
    let retained = packet(&f, vec![event(&source, 5, 50), event(&source, 6, 60)]);
    let new_boot = Uuid::new_v4();
    sqlx::query("UPDATE execution_nodes SET state=jsonb_set(state,'{identity,boot_id}',$2) WHERE node_id=$1")
        .bind(f.node.node_id).bind(json!(new_boot)).execute(&pool).await.unwrap();
    let advance = aq_observation_admission::Request {
        version: VERSION,
        operation_id: Uuid::new_v4(),
        node_id: f.node.node_id,
        operation: Operation::AdvanceBoot {
            marker: old.marker.clone(),
            expected_boot_id: old.current_boot_id,
            expected_revision: old.revision,
            new_boot_id: new_boot,
            next_sequence: 7,
        },
    };
    let boot_reply = async || {
        let response = post(&worker, TRANSPORT, json!(advance), credential).await;
        let body = json_body(response, StatusCode::OK).await;
        aq_observation_admission::decode_reply(&serde_json::to_vec(&body).unwrap(), &advance)
            .unwrap()
    };
    let stranded = boot_reply().await;
    assert_eq!(stranded.accepted_through, 1);
    assert_eq!(stranded.current_owner.revision, old.revision + 1);
    assert_eq!(
        post(&worker, BATCH, json!(retained), credential)
            .await
            .status(),
        StatusCode::CONFLICT
    );

    let mut gap = CursorGap {
        node_id: f.node.node_id,
        owner_id: old.marker.owner_id,
        store_id: old.marker.store_id,
        admitted_boot_id: new_boot,
        server_owner_revision: stranded.current_owner.revision,
        worker_owner_revision: old.revision,
        server_through: stranded.accepted_through,
        worker_acknowledged_through: 4,
        retained: Some(RetainedRange { first: 5, last: 6 }),
    };
    if restarted {
        // The server committed the boot but the client could not accept
        // the cursor. A previous registration's report cannot authorize it.
        assert_eq!(
            post(&worker, CURSOR_GAP, json!(gap), credential)
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        let next_boot = Uuid::new_v4();
        sqlx::query("UPDATE execution_nodes SET state=jsonb_set(state,'{identity,boot_id}',$2) WHERE node_id=$1")
            .bind(f.node.node_id).bind(json!(next_boot)).execute(&pool).await.unwrap();
        assert_eq!(
            post(&worker, CURSOR_GAP, json!(gap), credential)
                .await
                .status(),
            StatusCode::CONFLICT
        );
        gap.admitted_boot_id = next_boot;
    }
    let request = json!({"operation_id": Uuid::new_v4(), "reason": "Restore lost acknowledgments", "gap": gap});
    let invoke = async |params: &Value| {
        let mut params = params.clone();
        let operation_id = params
            .as_object_mut()
            .unwrap()
            .remove("operation_id")
            .unwrap();
        post(
            &admin,
            COMMAND,
            json!({"operation_id": operation_id, "params": params}),
            None,
        )
        .await
    };
    let mut consistent = request.clone();
    consistent["operation_id"] = json!(Uuid::new_v4());
    consistent["gap"]["worker_acknowledged_through"] = json!(1);
    consistent["gap"]["retained"] = Value::Null;
    assert_eq!(invoke(&consistent).await.status(), StatusCode::CONFLICT);
    let mut wrong_owner = request.clone();
    wrong_owner["gap"]["owner_id"] = json!(Uuid::new_v4());
    assert_eq!(invoke(&wrong_owner).await.status(), StatusCode::CONFLICT);
    let mut unbacked_range = request.clone();
    unbacked_range["gap"]["retained"]["first"] = json!(6);
    assert_eq!(
        invoke(&unbacked_range).await.status(),
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        post(&worker, CURSOR_GAP, json!(gap), None).await.status(),
        StatusCode::UNAUTHORIZED
    );
    if restarted {
        assert_eq!(invoke(&request).await.status(), StatusCode::CONFLICT);
        let mut other_spool = request.clone();
        other_spool["gap"]["retained"]["last"] = json!(7);
        assert_eq!(
            post(&worker, CURSOR_GAP, other_spool["gap"].clone(), credential)
                .await
                .status(),
            StatusCode::CONFLICT
        );
    }
    assert_eq!(
        post(&worker, CURSOR_GAP, json!(gap), credential)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(counts(&f).await, (1, 1));

    if restarted {
        let mut unreported = request.clone();
        unreported["gap"]["worker_acknowledged_through"] = json!(5);
        unreported["gap"]["retained"]["first"] = json!(6);
        assert_eq!(invoke(&unreported).await.status(), StatusCode::CONFLICT);
        let mut mismatched = request.clone();
        mismatched["gap"]["retained"]["last"] = json!(5);
        assert_eq!(invoke(&mismatched).await.status(), StatusCode::CONFLICT);
        assert_eq!(counts(&f).await, (1, 1));
    }
    let receipt = json_body(invoke(&request).await, StatusCode::OK).await;
    assert_eq!(receipt["first_missing_sequence"], 2);
    assert_eq!(receipt["last_missing_sequence"], 4);
    assert_eq!(receipt["request"], request);
    assert_eq!(receipt["actor_id"], json!(f.actor));
    let facts: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT actor_id,request FROM observation_cursor_recoveries WHERE node_id=$1",
    )
    .bind(f.node.node_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(facts, [(f.actor, request.clone())]);
    assert_eq!(counts(&f).await, (4, 1));
    assert!(!transport_active().await);
    let resumed = boot_reply().await;
    assert_eq!(resumed.receipt, stranded.receipt);
    assert_eq!(resumed.current_owner, stranded.current_owner);
    assert_eq!(resumed.accepted_through + 1, gap.retained.unwrap().first);
    if restarted {
        let next = aq_observation_admission::Request {
            version: VERSION,
            operation_id: Uuid::new_v4(),
            node_id: f.node.node_id,
            operation: Operation::AdvanceBoot {
                marker: old.marker.clone(),
                expected_boot_id: new_boot,
                expected_revision: resumed.current_owner.revision,
                new_boot_id: gap.admitted_boot_id,
                next_sequence: 7,
            },
        };
        let response = post(&worker, TRANSPORT, json!(next), credential).await;
        let body = json_body(response, StatusCode::OK).await;
        assert_eq!(
            body["current_owner"]["current_boot_id"],
            json!(gap.admitted_boot_id)
        );
    }

    let response = post(&worker, BATCH, json!(retained), credential).await;
    let admitted = json_body(response, StatusCode::OK).await;
    let admitted: aq_observation_admission::BatchReply = serde_json::from_value(admitted).unwrap();
    admitted.validate_against(&retained).unwrap();
    assert!(admitted.refused_sources.is_empty());
    assert_eq!(admitted.receipt.through_sequence, Some(6));
    assert_eq!(counts(&f).await, (6, 3));
    assert!(transport_active().await);
    assert_eq!(
        json_body(invoke(&request).await, StatusCode::OK).await,
        receipt
    );
    assert_eq!(counts(&f).await, (6, 3));
    let mut changed = request.clone();
    changed["reason"] = json!("Different request with the same ID");
    assert_eq!(invoke(&changed).await.status(), StatusCode::CONFLICT);
    let audit_count: i64 = sqlx::query_scalar("SELECT count(*) FROM observation_cursor_recoveries")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(audit_count, 1);
    assert!(
        sqlx::query("DELETE FROM observation_cursor_recoveries WHERE node_id=$1")
            .bind(f.node.node_id)
            .execute(&pool)
            .await
            .is_err()
    );

    #[cfg(feature = "supervisor_full_access")]
    {
        let delegated = common::supervisor::supervisor_token(&f.state, &pool, None).await;
        let bridge = aq_server::build_worker_router_with_owner_app(f.state.clone(), admin.clone());
        assert_eq!(
            post(
                &bridge,
                "/v1/supervisor/owner/api/observations/transport/recover",
                request.clone(),
                Some(&delegated)
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
    }

    sqlx::query("UPDATE users SET role='viewer' WHERE id=$1")
        .bind(f.actor)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        post(&admin, "/api/observations/transport/recover", request, None)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
}
