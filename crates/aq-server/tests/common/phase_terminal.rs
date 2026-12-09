//! Frozen nominal terminal fixture over actual old-profile owner records.
#[allow(dead_code)]
#[path = "phase_execution.rs"]
mod phase_fixture;
use aq_admission::preparation_v2::{self as phase, ExecutionReceipt};
use aq_phase_terminal_protocol as wire;
use aq_server::profiled_execution::{
    phase_execution as phase_owner, phase_terminal::qualification::TerminalQualification,
};
use tower::ServiceExt;
const QUALIFICATION_ID: &str = "aq.phase-terminal-qualification/test";
include!("phase_terminal_core.rs");

pub async fn prepared_terminal_over_http() -> Prepared {
    let (c, p, q) = Box::pin(phase_fixture::setup_with_inventory_and_config(
        true, install,
    ))
    .await;
    let a = Box::pin(accept_over_http(&c, &p, &q)).await;
    Box::pin(phase_fixture::prepare_from_accepted(c, p, q, a)).await
}

pub async fn prepare_offer_over_http(
    c: &crate::common::native_offer::Case,
    offer: &aq_admission::startup::NativeOffer,
) -> phase::PrepareRequest {
    let (p, q) = Box::pin(phase_fixture::acceptance_for_offer(c, offer)).await;
    let a = Box::pin(accept_over_http(c, &p, &q)).await;
    Box::pin(phase_fixture::prepare_wire(c, &p, &q, &a)).await
}

async fn accept_over_http(
    c: &crate::common::native_offer::Case,
    p: &phase::Proposal,
    q: &phase::AcceptRequest,
) -> phase::AcceptedReceipt {
    use aq_admission::preparation_v2::Document;
    use axum::{body::Body, http::Request};

    let nonce = Uuid::new_v4();
    let request = Request::post("/v1/worker/profiled-v2/accept")
        .header("authorization", format!("Bearer {}", c.env.env.credential))
        .header("content-type", "application/json")
        .header("aq-delivery-nonce", nonce.to_string())
        .body(Body::from(
            serde_json::to_vec(&Document::Accept(Box::new(q.clone()))).unwrap(),
        ))
        .unwrap();
    let response = aq_server::build_worker_router(c.env.env.state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), phase::MAX_BYTES)
        .await
        .unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let Document::AcceptedDelivery(delivery) = phase::decode(&body).unwrap() else {
        panic!("expected a phase acceptance");
    };
    delivery.validate_for(q, p, nonce).unwrap();
    delivery.receipt
}
