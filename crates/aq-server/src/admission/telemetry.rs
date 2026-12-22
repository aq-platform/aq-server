//! Refusal metadata only: no credentials, packet contents or client error text.
use crate::{AppState, error::AppError};
use axum::{
    Json,
    extract::{FromRequest, Request},
    response::Response,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct AdmissionReason(pub(crate) &'static str);

#[derive(Clone, Default)]
pub(crate) struct Identity(Arc<Mutex<Metadata>>);

#[derive(Default)]
struct Metadata {
    node: Option<Uuid>,
    boot: Option<Uuid>,
    attempts: BTreeSet<Uuid>,
}

/// Recent process-local evidence only. Body UUIDs are claimed, not authority;
/// diagnostics never use these records to admit work or decide recovery.
#[derive(Clone, Serialize)]
pub(crate) struct Refusal {
    #[serde(skip)]
    at: tokio::time::Instant,
    route: String,
    reason: String,
    status: u16,
    refused_at_ms: i64,
    identity: &'static str,
}

impl super::Admission {
    pub(crate) fn attempt_refusal(&self, attempt: Uuid) -> Option<Refusal> {
        self.telemetry_refusals
            .lock()
            .unwrap()
            .attempts
            .get(&attempt)
            .cloned()
    }
}
impl Identity {
    pub(crate) fn capture(&self, value: &Value) {
        let id = |value: Option<&Value>| value.and_then(Value::as_str).and_then(|v| v.parse().ok());
        let body = value.pointer("/body/message/body").unwrap_or(value);
        let peer = body.get("peer").unwrap_or(body);
        let node = id(peer.get("node_id"));
        let boot = id(peer.get("boot_id"))
            .or_else(|| id(value.pointer("/operation/boot_id")))
            .or_else(|| id(value.pointer("/operation/new_boot_id")))
            .or_else(|| id(value.pointer("/operation/marker/initial_boot_id")));
        let mut attempts = BTreeSet::new();
        for key in [
            "frames",
            "snapshots",
            "gaps",
            "receipts",
            "epoch_receipts",
            "resize_receipts",
            "fence_acks",
            "events",
        ] {
            for entry in body
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let attempt = id(entry.pointer("/terminal/session/attempt_id"))
                    .or_else(|| id(entry.pointer("/receipt/terminal/session/attempt_id")))
                    .or_else(|| id(entry.pointer("/body/binding/attempt_id")));
                if let Some(attempt) = attempt {
                    attempts.insert(attempt);
                    if attempts.len() == 256 {
                        break;
                    }
                }
            }
            if attempts.len() == 256 {
                break;
            }
        }
        *self.0.lock().unwrap() = Metadata {
            node,
            boot,
            attempts,
        };
    }

    pub(crate) fn node(&self) -> Option<Uuid> {
        self.0.lock().unwrap().node
    }

    pub(crate) fn refused(&self, admission: &super::Admission, route: &str, response: &Response) {
        let metadata = self.0.lock().unwrap();
        let (node_id, boot_id) = (metadata.node, metadata.boot);
        let reason = response
            .extensions()
            .get::<AdmissionReason>()
            .map(|r| r.0)
            .or_else(|| {
                response
                    .extensions()
                    .get::<crate::error::RefusalContext>()
                    .map(|c| c.code.as_str())
            })
            .unwrap_or_else(|| response.status().canonical_reason().unwrap_or("refused"));
        let refusal = Refusal {
            at: tokio::time::Instant::now(),
            route: route.into(),
            reason: reason.into(),
            status: response.status().as_u16(),
            refused_at_ms: chrono::Utc::now().timestamp_millis(),
            identity: "claimed",
        };
        let mut refusals = admission.telemetry_refusals.lock().unwrap();
        for attempt in &metadata.attempts {
            refusals.attempts.insert(*attempt, refusal.clone());
            if refusals.attempts.len() > 256 {
                let oldest = refusals
                    .attempts
                    .iter()
                    .min_by_key(|(_, r)| r.at)
                    .map(|(id, _)| *id)
                    .unwrap();
                refusals.attempts.remove(&oldest);
            }
        }
        drop(refusals);
        // Before body extraction (capacity, malformed JSON), identity is unknown.
        // Claimed UUIDs are diagnostic context, never authentication evidence.
        tracing::warn!(
            route,
            status = response.status().as_u16(),
            reason,
            ?node_id,
            ?boot_id,
            identity = "claimed",
            "telemetry ingress refused"
        );
    }
}

pub(crate) struct TelemetryJson<T>(pub(crate) T);
impl<T: DeserializeOwned + Serialize> FromRequest<AppState> for TelemetryJson<T> {
    type Rejection = AppError;
    async fn from_request(req: Request, state: &AppState) -> Result<Self, AppError> {
        let identity = req.extensions().get::<Identity>().cloned();
        let Json(value) = Json::<T>::from_request(req, state).await.map_err(|e| {
            if e.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
                AppError::PayloadTooLarge("oversized telemetry JSON".into())
            } else {
                AppError::BadRequest("invalid telemetry JSON".into())
            }
        })?;
        if let Some(identity) = identity
            && let Ok(metadata) = serde_json::to_value(&value)
        {
            identity.capture(&metadata);
        }
        Ok(Self(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        admission::{Admission, gate},
        platform_diagnostics::{LogRing, ring_layer},
    };
    use axum::{
        Router,
        body::Body,
        extract::Extension,
        http::{Request, StatusCode},
        middleware::from_fn_with_state,
        routing::post,
    };
    use tower::ServiceExt;
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::SubscriberExt;

    #[tokio::test]
    async fn refusal_diagnostics_are_per_attempt_bounded_and_metadata_only() {
        let admission = Admission::new(&Default::default());
        let node = Uuid::new_v4();
        let boot = Uuid::new_v4();
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
        response
            .extensions_mut()
            .insert(AdmissionReason("database_busy"));
        let attempts: Vec<_> = (0..257).map(|_| Uuid::new_v4()).collect();
        for &attempt in &attempts {
            let identity = Identity::default();
            identity.capture(&serde_json::json!({
                "peer":{"node_id":node,"boot_id":boot},
                "frames":[{"terminal":{"session":{"attempt_id":attempt}},"bytes":"private terminal output"}]
            }));
            identity.refused(&admission, "/v1/terminal-relay/upload", &response);
        }
        assert_eq!(
            admission.telemetry_refusals.lock().unwrap().attempts.len(),
            256
        );
        assert!(admission.attempt_refusal(attempts[0]).is_none());
        assert!(admission.attempt_refusal(Uuid::new_v4()).is_none());
        let diagnostic =
            serde_json::to_value(admission.attempt_refusal(attempts[256]).unwrap()).unwrap();
        assert_eq!(diagnostic["reason"], "database_busy");
        assert_eq!(diagnostic["status"], 503);
        assert_eq!(diagnostic["identity"], "claimed");
        assert!(!diagnostic.to_string().contains("private terminal output"));

        // Observation envelopes carry attempt identity in event bindings.
        let identity = Identity::default();
        identity.capture(&serde_json::json!({"body":{"message":{"body":{
            "node_id":node,"boot_id":boot,"events":[{"body":{"binding":{"attempt_id":attempts[0]}}}]
        }}}}));
        identity.refused(&admission, "/v1/worker/observations/batch", &response);
        let diagnostic =
            serde_json::to_value(admission.attempt_refusal(attempts[0]).unwrap()).unwrap();
        assert_eq!(diagnostic["route"], "/v1/worker/observations/batch");
    }

    #[tokio::test]
    async fn handler_refusals_reach_platform_diagnostics_with_reason_node_and_boot() {
        let node = Uuid::new_v4();
        let boot = Uuid::new_v4();
        let subscriber = tracing_subscriber::registry().with(ring_layer());
        async {
            for status in [400, 401, 403, 409, 413, 500, 503] {
                let router = Router::new()
                    .route(
                        "/v1/worker/observations/batch",
                        post(move |Extension(identity): Extension<Identity>| async move {
                            identity.capture(&serde_json::json!({"body":{"message":{"body":{
                                "node_id":node, "boot_id":boot
                            }}}}));
                            let mut response = Response::new(Body::empty());
                            *response.status_mut() = StatusCode::from_u16(status).unwrap();
                            response
                                .extensions_mut()
                                .insert(crate::error::RefusalContext {
                                    status,
                                    code: format!("test_refusal_{status}"),
                                });
                            response
                        }),
                    )
                    .layer(from_fn_with_state(
                        Arc::new(Admission::new(&Default::default())),
                        gate,
                    ));
                let response = router
                    .oneshot(
                        Request::post("/v1/worker/observations/batch")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), status);
            }
        }
        .with_subscriber(subscriber)
        .await;
        let lines = LogRing::global().recent(10_000).0;
        for status in [400, 401, 403, 409, 413, 500, 503] {
            assert!(
                lines
                    .iter()
                    .any(|line| line.text.contains(&node.to_string())
                        && line.text.contains(&boot.to_string())
                        && line.text.contains(&format!("test_refusal_{status}")))
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn admission_refusals_are_diagnosed_even_before_identity_is_available() {
        let admission = Arc::new(Admission::new(&Default::default()));
        let subscriber = tracing_subscriber::registry().with(ring_layer());
        async {
            let router = Router::new()
                .route(
                    "/v1/worker/observations/batch",
                    post(|| async { std::future::pending::<StatusCode>().await }),
                )
                .layer(from_fn_with_state(admission.clone(), gate));
            let request = || {
                Request::post("/v1/worker/observations/batch")
                    .body(Body::empty())
                    .unwrap()
            };
            // Exhaust the configured lane, regardless of its default size.
            let slots = &admission.observation.slots;
            let held = slots
                .acquire_many(slots.available_permits() as u32)
                .await
                .unwrap();
            assert_eq!(
                router.clone().oneshot(request()).await.unwrap().status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
            drop(held);
            // Paused Tokio time reaches the admission deadline without a real sleep.
            assert_eq!(
                router.oneshot(request()).await.unwrap().status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        .with_subscriber(subscriber)
        .await;
        let lines = LogRing::global().recent(10_000).0;
        for reason in ["request capacity exhausted", "request deadline exceeded"] {
            assert!(
                lines
                    .iter()
                    .any(|line| line.text.contains("telemetry ingress refused")
                        && line.text.contains(reason)
                        && line.text.contains("node_id=None")
                        && line.text.contains("boot_id=None"))
            );
        }
    }
}
