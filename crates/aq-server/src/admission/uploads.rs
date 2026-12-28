//! Refusals of terminal uploads (result report, source and effects receipts,
//! terminal telemetry), counted by claimed node, upload kind and reason, with
//! a bounded list of timestamped events naming the attempt (task f7c06f8f).
//! Node and attempt are what the request body claims: identity evidence for
//! diagnosis, never authentication. A refusal before the body is read (queue
//! wait) has neither.
use super::telemetry::AdmissionReason;
use crate::error::{RefusalCause, RefusalContext};
use axum::response::Response;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

/// Bounds keep a refusal storm from growing server memory.
const EVENTS: usize = 512;
const SERIES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadKind {
    ResultReport,
    SourceReceipt,
    EffectsReceipt,
    TerminalTelemetry,
}
impl UploadKind {
    pub fn of(path: &str) -> Option<Self> {
        match path {
            "/v1/worker/profiled/results" => Some(Self::ResultReport),
            "/v1/execution/sources/finalize" => Some(Self::SourceReceipt),
            "/v1/worker/lifecycle/effects" => Some(Self::EffectsReceipt),
            "/v1/terminal-relay/upload" => Some(Self::TerminalTelemetry),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ResultReport => "result_report",
            Self::SourceReceipt => "source_receipt",
            Self::EffectsReceipt => "effects_receipt",
            Self::TerminalTelemetry => "terminal_telemetry",
        }
    }
}

/// Request extension: the node and attempt an upload's body claims. The
/// handler fills it once its body parses; the admission gate reads it when it
/// counts a refusal, including one after the handler's deadline.
#[derive(Clone, Default)]
pub(crate) struct UploadClaim(Arc<Mutex<(Option<Uuid>, Option<Uuid>)>>);
impl UploadClaim {
    pub(crate) fn claim(&self, node: Option<Uuid>, attempt: Option<Uuid>) {
        let mut claimed = self.0.lock().unwrap();
        claimed.0 = node.or(claimed.0);
        claimed.1 = attempt.or(claimed.1);
    }
    pub(crate) fn get(&self) -> (Option<Uuid>, Option<Uuid>) {
        *self.0.lock().unwrap()
    }
}
/// Records a claim when the gate installed one (machine routes only).
pub(crate) fn claim(
    claim: Option<axum::Extension<UploadClaim>>,
    node: Option<Uuid>,
    attempt: Option<Uuid>,
) {
    if let Some(axum::Extension(claim)) = claim {
        claim.claim(node, attempt);
    }
}

/// Response extension set where the admission gate itself refuses, so the
/// refusal is counted under the gate's reason, not the response's text.
#[derive(Clone, Copy)]
pub(crate) struct GateRefusal(pub(crate) &'static str);

/// The reason a 5xx upload response is counted under; `None` for other statuses.
/// Reasons follow the terminal relay's classification (`terminal::api::refusal`).
pub(crate) fn reason(response: &Response) -> Option<&'static str> {
    let status = response.status();
    if !status.is_server_error() {
        return None;
    }
    let extensions = response.extensions();
    if let Some(GateRefusal(reason)) = extensions.get::<GateRefusal>() {
        return Some(reason);
    }
    if let Some(AdmissionReason(reason)) = extensions.get::<AdmissionReason>() {
        return Some(reason);
    }
    // A handler's typed refusal (`AppError::Unavailable`), such as aq-git
    // failing to confirm a result's pushed head: never a generic `unavailable`.
    if let Some(RefusalCause(cause)) = extensions.get::<RefusalCause>() {
        return Some(cause);
    }
    let unavailable = status == axum::http::StatusCode::SERVICE_UNAVAILABLE;
    Some(match extensions.get::<RefusalContext>() {
        // `AppError::Busy`: database contention or an exhausted pool.
        Some(context) if unavailable && context.code == "overloaded" => "database_busy",
        _ if unavailable => "unavailable",
        _ => "handler_error",
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct RefusalEvent {
    pub at_ms: i64,
    pub kind: UploadKind,
    pub reason: &'static str,
    pub status: u16,
    pub node_id: Option<Uuid>,
    pub attempt_id: Option<Uuid>,
}

#[derive(Default)]
struct Ledger {
    counts: BTreeMap<(Option<Uuid>, UploadKind, &'static str), u64>,
    events: VecDeque<RefusalEvent>,
}

#[derive(Default)]
pub struct UploadRefusals {
    ledger: Mutex<Ledger>,
    #[cfg(feature = "test-support")]
    injected: Mutex<VecDeque<(UploadKind, &'static str)>>,
}
impl UploadRefusals {
    pub(crate) fn record(
        &self,
        kind: UploadKind,
        reason: &'static str,
        status: u16,
        claim: &UploadClaim,
    ) {
        let (node_id, attempt_id) = claim.get();
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        tracing::warn!(
            upload = kind.as_str(),
            reason,
            status,
            ?node_id,
            ?attempt_id,
            identity = "claimed",
            "terminal upload refused"
        );
        let mut ledger = self.ledger.lock().unwrap();
        let mut key = (node_id, kind, reason);
        if ledger.counts.len() >= SERIES && !ledger.counts.contains_key(&key) {
            key.0 = None;
        }
        let count = ledger.counts.entry(key).or_default();
        *count = count.saturating_add(1);
        if ledger.events.len() >= EVENTS {
            ledger.events.pop_front();
        }
        ledger.events.push_back(RefusalEvent {
            at_ms,
            kind,
            reason,
            status,
            node_id,
            attempt_id,
        });
    }

    /// The refusal events an attempt's uploads met, oldest first.
    pub fn for_attempt(&self, attempt: Uuid) -> Vec<RefusalEvent> {
        let ledger = self.ledger.lock().unwrap();
        let events = ledger.events.iter();
        events
            .filter(|e| e.attempt_id == Some(attempt))
            .cloned()
            .collect()
    }

    /// `platform.diagnostics` view: counters by node, kind and reason, and the
    /// most recent events. A `null` node is a refusal with no claimed node.
    pub fn diagnostics(&self) -> Value {
        let ledger = self.ledger.lock().unwrap();
        let totals = ledger.counts.iter().map(|((node, kind, reason), count)| {
            json!({"node_id": node, "kind": kind, "reason": reason, "count": count})
        });
        json!({
            "labels": ["node_id", "kind", "reason"],
            "total": totals.collect::<Vec<_>>(),
            "events": ledger.events.iter().collect::<Vec<_>>(),
        })
    }

    /// Test fault: the next uploads of `kind` are refused with `reasons`, in
    /// order, before reaching their handler (a 500 for `handler_error`, else 503).
    #[cfg(feature = "test-support")]
    pub fn refuse_next_for_testing(&self, kind: UploadKind, reasons: &[&'static str]) {
        let mut injected = self.injected.lock().unwrap();
        injected.extend(reasons.iter().map(|reason| (kind, *reason)));
    }
    #[cfg(feature = "test-support")]
    pub(crate) fn injected(&self, kind: UploadKind) -> Option<&'static str> {
        let mut injected = self.injected.lock().unwrap();
        let at = injected.iter().position(|(k, _)| *k == kind)?;
        injected.remove(at).map(|(_, reason)| reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::StatusCode};

    fn response(status: StatusCode) -> Response {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = status;
        response
    }

    #[test]
    fn kinds_name_the_terminal_upload_routes() {
        for (path, kind) in [
            ("/v1/worker/profiled/results", "result_report"),
            ("/v1/execution/sources/finalize", "source_receipt"),
            ("/v1/worker/lifecycle/effects", "effects_receipt"),
            ("/v1/terminal-relay/upload", "terminal_telemetry"),
        ] {
            assert_eq!(UploadKind::of(path).unwrap().as_str(), kind);
        }
        assert_eq!(UploadKind::of("/v1/worker/profiled/stopped"), None);
    }

    #[test]
    fn handler_responses_are_classified_and_client_errors_are_not_refusals() {
        assert_eq!(reason(&response(StatusCode::CONFLICT)), None);
        let mut busy = response(StatusCode::SERVICE_UNAVAILABLE);
        busy.extensions_mut().insert(RefusalContext {
            status: 503,
            code: "overloaded".into(),
        });
        assert_eq!(reason(&busy), Some("database_busy"));
        let typed = crate::error::AppError::Unavailable {
            cause: "aq_git_refused",
            message: "aq-git refused".into(),
        };
        let typed = axum::response::IntoResponse::into_response(typed);
        assert_eq!(typed.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reason(&typed), Some("aq_git_refused"));
        assert_eq!(
            reason(&response(StatusCode::INTERNAL_SERVER_ERROR)),
            Some("handler_error")
        );
        let mut gate = response(StatusCode::SERVICE_UNAVAILABLE);
        gate.extensions_mut().insert(AdmissionReason("free text"));
        gate.extensions_mut().insert(GateRefusal("queue_timeout"));
        assert_eq!(reason(&gate), Some("queue_timeout"));
    }

    #[test]
    fn refusals_are_counted_by_node_kind_and_reason_with_attempt_events() {
        let refusals = UploadRefusals::default();
        let (node, attempt) = (Uuid::new_v4(), Uuid::new_v4());
        let claim = UploadClaim::default();
        claim.claim(Some(node), Some(attempt));
        for reason in ["database_busy", "database_busy", "deadline"] {
            refusals.record(UploadKind::ResultReport, reason, 503, &claim);
        }
        refusals.record(
            UploadKind::TerminalTelemetry,
            "queue_timeout",
            503,
            &UploadClaim::default(),
        );
        let diagnostics = refusals.diagnostics();
        let totals = diagnostics["total"].as_array().unwrap();
        assert!(
            totals.contains(&json!({"node_id": node, "kind": "result_report",
            "reason": "database_busy", "count": 2}))
        );
        assert!(
            totals.contains(&json!({"node_id": node, "kind": "result_report",
            "reason": "deadline", "count": 1}))
        );
        assert!(
            totals.contains(&json!({"node_id": null, "kind": "terminal_telemetry",
            "reason": "queue_timeout", "count": 1}))
        );
        let events = refusals.for_attempt(attempt);
        assert_eq!(events.len(), 3);
        assert!(
            events
                .iter()
                .all(|e| e.at_ms > 0 && e.node_id == Some(node))
        );
    }
}
