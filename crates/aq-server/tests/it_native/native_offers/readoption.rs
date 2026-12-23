//! WS2: a restarted worker re-adopts the slot attempt whose session host
//! survived it. `/v2/worker/readopt` answers `rebound` (current) or `refused`
//! (closed); a current answer keeps the attempt's old-boot session current
//! for graph operations and refuses a lost-attempt release, until a later boot
//! starts without it.
use crate::common::{
    native_cancellation,
    native_offer::{self, Case},
};
use aq_server::{
    execution::authority::{self, Policy},
    profiled_execution::lost,
    worker_api::{self, AuthenticatedNode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use uuid::Uuid;

async fn auth(c: &Case) -> AuthenticatedNode {
    let mut headers = axum::http::HeaderMap::new();
    let bearer = format!("Bearer {}", c.env.env.credential);
    headers.insert("authorization", bearer.parse().unwrap());
    worker_api::authenticate_context(&c.env.env.state, &headers)
        .await
        .unwrap()
}
/// A running attempt's host, as the restarted worker names it.
struct Host {
    attempt: Uuid,
    grant: Uuid,
    launch: Uuid,
    generation: u64,
    session: aq_session_protocol::SessionIdentity,
}
async fn running(c: &mut Case, offer: &aq_admission::startup::NativeOffer) -> Host {
    let started = super::lost::running_started(c, offer).await;
    Host {
        attempt: started.binding.attempt_id,
        grant: started.grant_id,
        launch: started.launch_id,
        generation: started.binding.assignment_generation,
        session: started.binding.session.clone(),
    }
}
/// The delegated `ReadoptionRequest` a slot service sends: `previous` is the
/// boot that launched the hosts, `current` the node's registered boot.
async fn readopt(c: &Case, previous: Uuid, current: Uuid, hosts: &[&Host]) -> (u16, Value) {
    let node = c.env.env.node;
    let sandboxes: Vec<Value> = (hosts.iter())
        .map(|h| {
            json!({"permit_id": h.grant, "attempt_id": h.attempt,
            "grant_generation": h.generation, "sandbox_id": h.launch})
        })
        .collect();
    let body = json!({"kind": "readoption_request", "body": {"schema_version": 1,
        "operation_id": Uuid::new_v4(),
        "previous": {"node_id": node, "boot_id": previous},
        "current": {"node_id": node, "boot_id": current},
        "sandboxes": sandboxes}});
    let response = native_offer::post(
        &c.env.env.state,
        &c.env.env.credential,
        "/v2/worker/readopt",
        serde_json::to_vec(&body).unwrap(),
    )
    .await;
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
/// The worker reopens the agent's channel under `boot`.
async fn agent_session(c: &Case, host: &Host, boot: Uuid) -> (u16, Value) {
    let aq_session_protocol::SessionIdentity::Remote { session_id, .. } = host.session else {
        panic!("remote session")
    };
    let body = json!({"identity": {"node_id": c.env.env.node, "boot_id": boot},
        "attempt": {"attempt_id": host.attempt, "session_id": session_id,
            "generation": host.generation},
        "expected_credential_version": 0});
    let response = native_offer::post(
        &c.env.env.state,
        &c.env.env.credential,
        "/v2/worker/agent-session",
        serde_json::to_vec(&body).unwrap(),
    )
    .await;
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
fn results(body: &Value) -> Vec<Value> {
    assert_eq!(body["kind"], "readoption_response", "{body}");
    body["body"]["results"].as_array().unwrap().clone()
}
/// The attempt's session passes the graph fence (its boot is current or re-adopted).
async fn graph_active(
    c: &Case,
    session: &aq_session_protocol::SessionIdentity,
) -> Result<(), String> {
    let state = &c.env.env.state;
    let mut tx = c.env.env.pool.begin().await.unwrap();
    let view = authority::load_locked(state, &mut tx, session, Policy::GraphActive).await;
    view.map(drop).map_err(|e| format!("{e:?}"))
}

#[tokio::test]
async fn a_restarted_node_readopts_its_running_attempt_until_a_later_boot_does_not() {
    let (mut c, offer) = native_offer::published().await;
    let host = running(&mut c, &offer).await;
    let old = c.request.identity.boot_id;
    let new = Uuid::new_v4();
    // The launching service issued the channel's credential before it stopped. Without a
    // re-adoption, asking from version 0 again is a conflict.
    let (status, first) = agent_session(&c, &host, old).await;
    assert_eq!(status, 200, "{first}");
    let (_, conflict) = agent_session(&c, &host, old).await;
    assert!(conflict.to_string().contains("id_conflict"), "{conflict}");
    super::node_slots::register(&c, 1, Some(new)).await;
    assert_eq!(
        graph_active(&c, &host.session).await,
        Err("StaleBoot".into())
    );
    let (_, refused) = agent_session(&c, &host, new).await;
    assert!(
        refused.to_string().contains("stale_generation"),
        "{refused}"
    );
    // Only the node's registered boot re-adopts.
    assert_eq!(readopt(&c, new, old, &[&host]).await.0, 409);
    // A query: each renewal turn asks again with a fresh operation id.
    for _ in 0..2 {
        let (status, body) = readopt(&c, old, new, &[&host]).await;
        assert_eq!(status, 200, "{body}");
        let results = results(&body);
        assert_eq!(results.len(), 1, "{body}");
        assert_eq!(results[0]["kind"], "rebound", "{body}");
        let binding = &results[0]["permit"]["binding"];
        assert_eq!(binding["node"]["boot_id"], new.to_string());
        assert_eq!(binding["sandbox_id"], host.launch.to_string());
        assert_eq!(results[0]["permit"]["permit_id"], host.grant.to_string());
        // No terminal output stored yet: the relay continues above 0.
        assert_eq!(results[0]["last_output_sequence"], 0, "{body}");
        graph_active(&c, &host.session).await.unwrap();
    }
    // The agent's channel reopens under the boot that re-adopted it. That service never held
    // the earlier credential, so it asks from version 0, and the earlier one stops working.
    let (status, issued) = agent_session(&c, &host, new).await;
    assert_eq!(status, 200, "{issued}");
    assert_eq!(issued["context"]["credential"]["version"], "1", "{issued}");
    let verifier: String = sqlx::query_scalar(
        "SELECT credential_verifier FROM agent_launch_bindings WHERE attempt_id=$1",
    )
    .bind(host.attempt)
    .fetch_one(&c.env.env.pool)
    .await
    .unwrap();
    let token = |body: &Value| aq_server::tokens::verifier(body["token"].as_str().unwrap());
    assert_eq!(verifier, token(&issued));
    assert_ne!(verifier, token(&first));
    let (_, stale) = agent_session(&c, &host, old).await;
    assert!(stale.to_string().contains("stale_generation"), "{stale}");
    // The node reported the host alive: no stop proof releases it.
    let auth = auth(&c).await;
    let crash = super::lost::crash_request(host.attempt);
    let refused = lost::release(&c.env.env.state, &auth, &crash)
        .await
        .unwrap_err();
    assert!(
        format!("{refused:?}").contains("lost_attempt_host_alive"),
        "{refused:?}"
    );
    // The next boot starts without the host: the record no longer holds.
    super::node_slots::register(&c, 1, Some(Uuid::new_v4())).await;
    assert_eq!(
        graph_active(&c, &host.session).await,
        Err("StaleBoot".into())
    );
    let released = lost::release(&c.env.env.state, &auth, &crash)
        .await
        .unwrap();
    assert!(released.released, "{released:?}");
}

#[tokio::test]
async fn a_cancelled_or_unknown_attempt_is_refused_and_not_recorded() {
    let (mut c, offer) = native_offer::published().await;
    let host = running(&mut c, &offer).await;
    let state = &c.env.env.state;
    let cancel = native_cancellation::cancel(state, host.attempt, Uuid::new_v4(), "ended");
    let (status, body) = cancel.await;
    assert_eq!(status, 200, "{body}");
    let old = c.request.identity.boot_id;
    let new = Uuid::new_v4();
    super::node_slots::register(&c, 1, Some(new)).await;
    let other = Host {
        attempt: Uuid::new_v4(),
        grant: Uuid::new_v4(),
        launch: Uuid::new_v4(),
        generation: host.generation,
        session: host.session.clone(),
    };
    let (status, body) = readopt(&c, old, new, &[&host, &other]).await;
    assert_eq!(status, 200, "{body}");
    let refused =
        |h: &Host, code: &str| json!({"kind": "refused", "sandbox_id": h.launch, "code": code});
    assert_eq!(
        results(&body),
        [
            refused(&host, "revoked"),
            refused(&other, "unknown_sandbox")
        ]
    );
    let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM slot_readoptions")
        .fetch_one(&c.env.env.pool)
        .await
        .unwrap();
    assert_eq!(recorded, 0);
}
