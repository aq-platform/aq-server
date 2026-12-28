//! The bound successor worker reads AQ's agent acknowledgment receipt through
//! `/v1/worker/lifecycle/continuation/acknowledgment`, then sends the exact
//! BootstrapAck on `/packets`. The agent acknowledges on the real
//! `/v1/agent/waits/ack` route with its issued per-attempt credential.
use super::*;
use aq_lifecycle_api::server::{AcknowledgmentQuery, ContinuationAcknowledgment};
use aq_wait_engine::wire;

const ROUTE: &str = "/v1/worker/lifecycle/continuation/acknowledgment";

/// One worker-router POST with an explicit bearer: (status, body bytes).
async fn post(c: &Case, token: &str, path: &str, body: Vec<u8>) -> (StatusCode, Vec<u8>) {
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            Request::post(path)
                .header("authorization", format!("Bearer {token}"))
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}

async fn read(c: &Case, token: &str, query: &AcknowledgmentQuery) -> (StatusCode, Vec<u8>) {
    post(c, token, ROUTE, serde_json::to_vec(query).unwrap()).await
}

/// The bound worker's successful read.
async fn receipt(c: &Case, query: &AcknowledgmentQuery) -> ContinuationAcknowledgment {
    let (status, body) = read(c, &c.env.env.credential, query).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

/// The handoff successor reads an explicit null before attachment exists.
pub(super) async fn before_attachment(c: &Case, successor: &NativeOffer, continuation: Uuid) {
    let query = AcknowledgmentQuery {
        continuation: suspension_ref(c, continuation).await,
        successor: successor.offered.lifecycle_binding.clone(),
    };
    let (status, body) = read(c, &c.env.env.credential, &query).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"acknowledgment_receipt": null})
    );
}

async fn suspension_ref(c: &Case, continuation: Uuid) -> lc::ContinuationRef {
    let intent: Value =
        sqlx::query_scalar("SELECT intent FROM hibernation_suspensions WHERE continuation_id=$1")
            .bind(continuation)
            .fetch_one(&c.env.env.pool)
            .await
            .unwrap();
    serde_json::from_value(intent["continuation"].clone()).unwrap()
}

/// The successor agent's per-attempt credential, issued through the route.
async fn agent_token(c: &Case, successor: &NativeOffer) -> String {
    let binding = &successor.offered.offer.binding;
    let aq_session_protocol::SessionIdentity::Remote { session_id, .. } = binding.session else {
        panic!("expected remote session")
    };
    let request = json!({"identity":c.request.identity,
        "attempt":{"attempt_id":binding.attempt_id,"session_id":session_id,
                   "generation":binding.assignment_generation},
        "expected_credential_version":0});
    let (status, body) = post(
        c,
        &c.env.env.credential,
        "/v2/worker/agent-session",
        request.to_string().into_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let issued: Value = serde_json::from_slice(&body).unwrap();
    issued["token"].as_str().unwrap().to_owned()
}

/// After attachment: null until the agent acknowledges on `/v1/agent/waits/ack`,
/// then the exact receipt, which the BootstrapAck on `/packets` must carry.
/// Foreign nodes, stale generations, unknown continuations and other bindings
/// are refused and never see the receipt.
pub(super) async fn verify(
    p: &Parked,
    successor: &NativeOffer,
    attachment: &lc::ContinuationAttachment,
) {
    let c = &p.c;
    let query = AcknowledgmentQuery {
        continuation: attachment.continuation.clone(),
        successor: attachment.successor.clone(),
    };
    assert_eq!(receipt(c, &query).await.acknowledgment_receipt, None);

    // The successor agent acknowledges the installed attachment.
    let digest = lc::canonical_digest(attachment).unwrap();
    let ack = wire::Request::seal(
        Uuid::new_v4(),
        wire::Command::ContinuationAck(wire::AckRequest {
            admission_id: attachment.admission_id,
            continuation: attachment.continuation.clone(),
            successor: attachment.successor.clone(),
            attachment_digest: digest.clone(),
            outcome: attachment.outcome.clone(),
        }),
    )
    .unwrap();
    let token = agent_token(c, successor).await;
    let (status, body) = post(
        c,
        &token,
        "/v1/agent/waits/ack",
        serde_json::to_vec(&ack).unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let acked: wire::Response = serde_json::from_slice(&body).unwrap();
    let wire::ResponseBody::ContinuationAcknowledged {
        acknowledgment_receipt,
        ..
    } = acked.body
    else {
        panic!("expected acknowledgment, got {:?}", acked.body);
    };

    // The bound worker reads exactly AQ's receipt; a replayed read is identical.
    let read_back = receipt(c, &query).await;
    assert_eq!(
        read_back.acknowledgment_receipt.as_ref(),
        Some(&acknowledgment_receipt)
    );
    assert_eq!(receipt(c, &query).await, read_back);

    refusals(p, &query).await;

    // The exact BootstrapAck with the read receipt is accepted.
    let receipt_ref = read_back.acknowledgment_receipt.unwrap();
    let recorded = p
        .packet(lc::Message::BootstrapAck(lc::BootstrapAck {
            admission_id: attachment.admission_id,
            continuation: attachment.continuation.clone(),
            successor: attachment.successor.clone(),
            attachment_digest: digest,
            outcome: attachment.outcome.clone(),
            acknowledgment_receipt: receipt_ref.clone(),
        }))
        .await;
    assert_eq!(
        recorded.disposition,
        lc::ReceiptDisposition::BootstrapAcknowledgmentRecorded
    );
    assert_eq!(p.release().await.phase, "acknowledged");
    // The receipt stays readable after the BootstrapAck.
    assert_eq!(
        receipt(c, &query).await.acknowledgment_receipt,
        Some(receipt_ref)
    );
}

/// Criterion 3: no receipt leaks to a foreign node, a stale generation, an
/// unknown continuation or another binding on the same node.
async fn refusals(p: &Parked, query: &AcknowledgmentQuery) {
    let c = &p.c;
    let node = &c.env.env.credential;
    let refused = |status: StatusCode, body: &[u8], expected: StatusCode| {
        let text = String::from_utf8_lossy(body);
        assert_eq!(status, expected, "{text}");
        assert!(!text.contains("acknowledgment_receipt"), "{text}");
    };

    // Another enrolled node cannot read the successor's receipt.
    let foreign = super::super::git_grant::other_node(c).await;
    let (status, body) = read(c, &foreign, query).await;
    refused(status, &body, StatusCode::FORBIDDEN);

    // A stale continuation generation.
    let mut stale = query.clone();
    stale.continuation.generation += 1;
    let (status, body) = read(c, node, &stale).await;
    refused(status, &body, StatusCode::CONFLICT);

    // A successor binding of another generation (well formed, not current).
    let mut stale = query.clone();
    stale.successor.attempt_generation += 1;
    if let lc::SessionIdentity::Remote {
        assignment_generation,
        ..
    } = &mut stale.successor.session
    {
        *assignment_generation += 1;
    }
    let (status, body) = read(c, node, &stale).await;
    refused(status, &body, StatusCode::FORBIDDEN);

    // An unknown continuation.
    let mut unknown = query.clone();
    unknown.continuation.continuation_id = Uuid::new_v4();
    let (status, body) = read(c, node, &unknown).await;
    refused(status, &body, StatusCode::NOT_FOUND);

    // The predecessor's binding on the same node is not the attached successor.
    let mut other = query.clone();
    other.successor = p.intent.binding.clone();
    let (status, body) = read(c, node, &other).await;
    refused(status, &body, StatusCode::FORBIDDEN);

    // No credential at all.
    let (status, _) = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(
            Request::post(ROUTE)
                .header("x-aq-request", "1")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(query).unwrap()))
                .unwrap(),
        )
        .await
        .map(|r| (r.status(), ()))
        .unwrap();
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
