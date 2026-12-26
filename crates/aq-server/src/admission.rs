//! Independent, bounded request budgets. Control requests also use a separate
//! PostgreSQL pool, so held general/bulk work cannot consume their connections.
pub(crate) mod telemetry;
pub mod uploads;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use aq_worker_protocol::{ErrorCode, ProtocolError};
use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::Instant,
};
use uuid::Uuid;

use aq_machine_control::limits::LaunchLimits;
pub const CONTROL_LIMIT: usize = LaunchLimits::DEFAULT.control_requests;
pub const GENERAL_LIMIT: usize = LaunchLimits::DEFAULT.general_requests;
pub const BULK_LIMIT: usize = LaunchLimits::DEFAULT.bulk_transfers;
pub(crate) const TERMINAL_UPLOAD_LIMIT: u32 = 4;
// Leave time to send the response before the pinned worker's four-second timeout.
const TERMINAL_UPLOAD_DEADLINE: Duration = Duration::from_millis(3750);
// Four slots at <= 500 ms each drain 16 waiters in the queue wait; a deeper
// queue would only time out (boot burst, task baa7f2ad). A running upload may
// wait up to the upload pool's 1.5 s lock timeout for its attempt row (an
// observation batch holds it, task e7a3c915); the deadline bounds the total.
const TERMINAL_UPLOAD_QUEUE: usize = 16;
const TERMINAL_UPLOAD_QUEUE_WAIT: Duration = Duration::from_millis(2000);
// Other lanes: a burst over a lane's size (a worker booting with a backlog)
// waits in arrival order instead of being refused at once. At most
// max(lane, 8) requests wait, each for at most a quarter of its class
// deadline (capped at 1 s); the deadline counts from arrival, so no request is
// held longer than before. Bodies of waiting requests are not read.
const MIN_QUEUE: usize = 8;
const MAX_QUEUE_WAIT: Duration = Duration::from_secs(1);

/// When the admission gate stops waiting for this request's handler and
/// answers 503 "request deadline exceeded". The gate inserts it as a request
/// extension, so a long-poll handler can return a normal answer before it.
/// Nested gates (a command forwarded to its route) keep the earlier deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestDeadline(pub Instant);

/// A request lane: `slots` run at once and `in_system` bounds running plus waiting.
struct Lane {
    slots: Semaphore,
    in_system: Semaphore,
}
impl Lane {
    fn new(slots: usize, queue: usize) -> Self {
        Self {
            slots: Semaphore::new(slots),
            in_system: Semaphore::new(slots + queue),
        }
    }
    fn queued(slots: usize) -> Self {
        Self::new(slots, slots.max(MIN_QUEUE))
    }
    /// Arrival-ordered admission; neither queue nor handler can strand a permit.
    async fn admit(
        &self,
        wait: Duration,
    ) -> Result<(SemaphorePermit<'_>, SemaphorePermit<'_>), &'static str> {
        let in_system = self.in_system.try_acquire().map_err(|_| "queue_full")?;
        match tokio::time::timeout(wait, self.slots.acquire()).await {
            Ok(Ok(slot)) => Ok((in_system, slot)),
            _ => Err("queue_timeout"),
        }
    }
}

#[derive(Default)]
struct TelemetryRefusals {
    last: Option<Instant>,
    terminal_uploads: BTreeMap<&'static str, u64>,
    observation_quota: BTreeMap<Uuid, Instant>,
    attempts: BTreeMap<Uuid, telemetry::Refusal>,
}

pub struct Admission {
    control: Lane,
    worker_report: Lane,
    renewal: Lane,
    material_presence: Lane,
    material_inventory: Lane,
    general: Lane,
    bulk: Lane,
    notification: Lane,
    observation: Lane,
    observation_read: Lane,
    terminal_poll: Lane,
    terminal_output: Lane,
    telemetry_refusals: Mutex<TelemetryRefusals>,
    terminal_interactive: Lane,
    terminal_read: Lane,
    agent_command: Lane,
    uploads: uploads::UploadRefusals,
}
impl Admission {
    pub fn new(limits: &LaunchLimits) -> Self {
        Self {
            control: Lane::queued(limits.control_requests),
            worker_report: Lane::queued(4),
            renewal: Lane::queued(limits.renewal_requests),
            material_presence: Lane::queued(limits.presence_requests),
            material_inventory: Lane::queued(limits.inventory_requests),
            general: Lane::queued(limits.general_requests),
            bulk: Lane::queued(limits.bulk_transfers),
            notification: Lane::queued(4),
            observation: Lane::queued(limits.observation_requests),
            observation_read: Lane::queued(limits.observation_read_requests),
            // Long polls hold their slot for the whole poll; waiting for one is pointless.
            terminal_poll: Lane::new(32, 0),
            terminal_output: Lane::new(TERMINAL_UPLOAD_LIMIT as usize, TERMINAL_UPLOAD_QUEUE),
            telemetry_refusals: Mutex::new(TelemetryRefusals::default()),
            terminal_interactive: Lane::queued(8),
            terminal_read: Lane::queued(4),
            agent_command: Lane::queued(32),
            uploads: uploads::UploadRefusals::default(),
        }
    }

    fn refused(&self, class: Class, reason: &'static str) {
        if matches!(class, Class::TerminalOutput | Class::Observation) {
            let mut refusals = self.telemetry_refusals.lock().unwrap();
            refusals.last = Some(Instant::now());
            if class == Class::TerminalOutput {
                let count = refusals.terminal_uploads.entry(reason).or_default();
                *count = count.saturating_add(1);
            }
        }
    }

    // Admission happens before authentication, so refusal cannot be attributed
    // to a particular attempt. Use a short server-wide signal with ledger evidence.
    pub(crate) fn telemetry_degraded(&self, grace_ms: u64) -> bool {
        self.telemetry_refusals
            .lock()
            .unwrap()
            .last
            .is_some_and(|at| at.elapsed() <= Duration::from_millis(grace_ms))
    }

    pub(crate) fn observation_quota_refused(&self, node: Uuid) {
        let mut refusals = self.telemetry_refusals.lock().unwrap();
        let nodes = &mut refusals.observation_quota;
        nodes.insert(node, Instant::now());
        // One entry per authenticated node, bounded by the most recent refusals.
        if nodes.len() > 256
            && let Some(oldest) = nodes.iter().min_by_key(|(_, at)| **at).map(|(id, _)| *id)
        {
            nodes.remove(&oldest);
        }
    }

    pub(crate) fn quota_refused_on(&self, node: Uuid, grace_ms: u64) -> bool {
        self.telemetry_refusals
            .lock()
            .unwrap()
            .observation_quota
            .get(&node)
            .is_some_and(|at| at.elapsed() <= Duration::from_millis(grace_ms))
    }

    pub(crate) fn quota_refused_nodes(&self, grace_ms: u64) -> BTreeSet<Uuid> {
        self.telemetry_refusals
            .lock()
            .unwrap()
            .observation_quota
            .iter()
            .filter_map(|(&node, at)| {
                (at.elapsed() <= Duration::from_millis(grace_ms)).then_some(node)
            })
            .collect()
    }

    /// Terminal upload refusals by claimed node, upload kind and reason.
    pub fn upload_refusals(&self) -> &uploads::UploadRefusals {
        &self.uploads
    }

    pub fn terminal_upload_refusals(&self) -> BTreeMap<&'static str, u64> {
        self.telemetry_refusals
            .lock()
            .unwrap()
            .terminal_uploads
            .clone()
    }

    #[cfg(feature = "test-support")]
    pub fn hold_general_for_testing(&self) -> tokio::sync::SemaphorePermit<'_> {
        let slots = &self.general.slots;
        slots
            .try_acquire_many(slots.available_permits() as u32)
            .unwrap()
    }
}
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Class {
    Control,
    /// Machine control and environment reports must progress even during polling.
    WorkerReport,
    Renewal,
    MaterialPresence,
    MaterialInventory,
    General,
    Bulk,
    Notification,
    Observation,
    ObservationRead,
    TerminalPoll,
    TerminalOutput,
    TerminalInteractive,
    TerminalRead,
    /// `/api/v1/commands`: the command surface; per-attempt budgets apply inside.
    AgentCommand,
    /// `/v1/git/…` (spec 0016 §5.2): the bulk slots, but the transfer's own
    /// deadline is Settings `git_transfer_timeout_ms`, not this gate's.
    GitTransfer,
}
pub(crate) fn execution_cancel_path(path: &str) -> bool {
    path.strip_prefix("/api/execution/attempts/")
        .and_then(|rest| rest.strip_suffix("/cancel"))
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
}
pub(crate) fn agent_revoke_path(path: &str) -> bool {
    path.strip_prefix("/api/agent-access/")
        .and_then(|rest| rest.strip_suffix("/revoke"))
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
}
pub fn classify(path: &str) -> Class {
    if matches!(
        path,
        "/v1/worker/control"
            | "/v1/worker/kept-pushes"
            | "/v1/worker/environments"
            | "/v1/worker/environments/ready"
            | "/v1/worker/environments/claim"
            | "/v1/worker/environments/complete"
    ) {
        return Class::WorkerReport;
    }
    if path == "/v1/worker/host-terminals" || path.starts_with("/v1/worker/host-terminals/") {
        return Class::TerminalInteractive;
    }
    if path == "/v1/worker/manual-agents" {
        return Class::Control;
    }
    if path.starts_with("/api/manual-agents/") && path.contains("/terminal")
        || path.starts_with("/v1/worker/manual-agents/")
    {
        return Class::TerminalInteractive;
    }
    if path == "/api/v1/commands"
        || path.starts_with("/api/v1/commands/")
        || path.starts_with("/v1/supervisor/owner/")
    {
        return Class::AgentCommand;
    }
    if path.starts_with("/v1/git/") || path.starts_with("/v1/supervisor/git/") {
        return Class::GitTransfer;
    }
    if let Some(class) = profiled_class(path) {
        return class;
    }
    if path.starts_with("/api/observations/") {
        return Class::ObservationRead;
    }
    if matches!(
        path,
        "/v1/worker/observations/batch"
            | "/v1/worker/observations/transport"
            | "/v1/worker/observations/transport/cursor-gap"
            | "/v1/worker/observations/vm-time"
    ) {
        return Class::Observation;
    }
    if path == "/api/notifications" || path.starts_with("/api/notifications/") {
        return Class::Notification;
    }
    if matches!(
        path,
        "/v1/terminal-relay/poll" | "/v1/terminal-relay/output-poll"
    ) {
        return Class::TerminalPoll;
    }
    if path == "/v1/terminal-relay/upload" {
        return Class::TerminalOutput;
    }
    if path.starts_with("/api/v1/terminals/")
        && !path.ends_with("/mutations")
        && !path.ends_with("/access")
    {
        return Class::TerminalRead;
    }
    if path.starts_with("/v1/terminal-relay/")
        || path == "/api/v1/terminals"
        || path.starts_with("/api/v1/terminals/")
    {
        return Class::TerminalInteractive;
    }
    if path == "/v1/execution/sources/status" {
        return Class::Control;
    }
    if matches!(
        path,
        "/v2/worker/artifact-handoff" | "/api/execution/test-bulk" | "/api/source-bases/provision"
    ) || path.starts_with("/v1/execution/sources/")
        || path.starts_with("/api/source-retention/lfs-backups")
    {
        Class::Bulk
    } else if matches!(
        path,
        "/healthz"
            | "/readyz"
            | "/v1/worker/heartbeat"
            | "/v1/worker/probe"
            | "/v2/worker/poll"
            | "/v2/worker/decline"
            | "/v2/worker/launch-failure"
            | "/v2/worker/renew"
            | "/v2/worker/observe"
            | "/v2/worker/directive-ack"
            | "/v2/worker/result"
            | "/v2/worker/reconcile"
            | "/v1/worker/profiled/reconcile"
            | "/v2/worker/agent-session"
            | "/api/execution/replace-incarnation"
            | "/api/execution/test-control"
    ) || execution_cancel_path(path)
        || agent_revoke_path(path)
        || crate::playbooks::api::cancellation_path(path)
    {
        Class::Control
    } else {
        Class::General
    }
}

async fn terminal_upload(admission: &Admission, request: Request, next: Next) -> Response {
    let class = Class::TerminalOutput;
    let arrival = Instant::now();
    let deadline = arrival + TERMINAL_UPLOAD_DEADLINE;
    let path = request.uri().path();
    let _permits = match admission
        .terminal_output
        .admit(TERMINAL_UPLOAD_QUEUE_WAIT)
        .await
    {
        Ok(permits) => permits,
        Err(reason) => {
            admission.refused(class, reason);
            let message = if reason == "queue_full" {
                "terminal upload queue full"
            } else {
                "terminal upload queue wait exceeded"
            };
            return refused_by_gate(busy(class, path, message, arrival.elapsed()), reason);
        }
    };
    match tokio::time::timeout_at(deadline, next.run(request)).await {
        Ok(mut response) => {
            let status = response.status();
            if status.is_server_error() {
                // The relay endpoint names its refusal (`terminal::api::refusal`).
                let reason = response
                    .extensions()
                    .get::<telemetry::AdmissionReason>()
                    .map_or(
                        if status == StatusCode::SERVICE_UNAVAILABLE {
                            "unavailable"
                        } else {
                            "handler_error"
                        },
                        |r| r.0,
                    );
                admission.refused(class, reason);
                tracing::warn!(
                    route = "/v1/terminal-relay/upload",
                    status = status.as_u16(),
                    reason,
                    elapsed_ms = arrival.elapsed().as_millis(),
                    "terminal upload refused by its handler"
                );
            }
            if status == StatusCode::SERVICE_UNAVAILABLE {
                terminal_backpressure(&mut response);
            }
            response
        }
        Err(_) => {
            admission.refused(class, "deadline");
            let response = busy(
                class,
                "/v1/terminal-relay/upload",
                "terminal upload deadline exceeded",
                arrival.elapsed(),
            );
            refused_by_gate(response, "deadline")
        }
    }
}

fn refused_by_gate(mut response: Response, reason: &'static str) -> Response {
    response
        .extensions_mut()
        .insert(uploads::GateRefusal(reason));
    response
}

fn terminal_backpressure(response: &mut Response) {
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}
fn profiled_class(path: &str) -> Option<Class> {
    if path == "/v1/worker/profiled/material-presence" {
        return Some(Class::MaterialPresence);
    }
    if path == "/v1/worker/profiled/inventory-v2" {
        return Some(Class::MaterialInventory);
    }

    if path == "/v1/worker/profiled/renew" {
        return Some(Class::Renewal);
    }
    if path.starts_with("/v1/worker/profiled/source/")
        || matches!(
            path,
            "/v1/worker/profiled/material"
                | "/v1/worker/profiled/material/refresh"
                | "/v1/worker/profiled/artifact"
        )
    {
        return Some(Class::Bulk);
    }
    if matches!(
        path,
        "/v1/worker/profiled/register"
            | "/v1/worker/profiled/accept"
            | "/v1/worker/profiled/prepare"
            | "/v1/worker/profiled/launch-closure"
            | "/v1/worker/profiled/poll"
            | "/v1/worker/profiled/started"
            | "/v1/worker/profiled/stopped"
    ) {
        return Some(Class::Control);
    }
    None
}

fn busy(class: Class, path: &str, message: &'static str, elapsed: Duration) -> Response {
    if path == "/v1/worker/observations/batch" {
        tracing::warn!(route = %path, status = 503, code = "overloaded", gate = "request_admission", worker = "unauthenticated", reason = message, "observation batch refused");
    }
    tracing::warn!(%path, lane = ?class, elapsed_ms = elapsed.as_millis(),
        "request refused with 503: {message}");
    let mut response = if matches!(
        path,
        "/v1/worker/profiled/renew" | "/v1/worker/profiled/reconcile"
    ) {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [("Cache-Control", "no-store")],
            Json(aq_admission::control::ControlReply::Failure(
                aq_admission::control::Failure {
                    schema_version: 1,
                    code: aq_admission::control::FailureCode::Capacity,
                    operation_id: None,
                },
            )),
        )
            .into_response()
    } else if path.starts_with("/v1/agent/") {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                ("X-AQ-Agent-API-Version", "1"),
                ("Cache-Control", "no-store"),
            ],
            Json(serde_json::json!({
                "api_version": 1, "request_id": uuid::Uuid::new_v4(),
                "operation_id": null, "code": "overloaded", "message": message,
                "effect": "unknown", "retryable": true, "recovery": null
            })),
        )
            .into_response()
    } else if path.starts_with("/v2/worker/") {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ProtocolError {
                code: ErrorCode::Overloaded,
                message: message.into(),
                retryable: true,
                operation_id: None,
            }),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(aq_protocol::ApiError {
                error: "overloaded".into(),
                message: message.into(),
            }),
        )
            .into_response()
    };
    response
        .extensions_mut()
        .insert(telemetry::AdmissionReason(message));
    if matches!(
        path,
        "/v1/worker/profiled/material-presence" | "/v1/worker/profiled/inventory-v2"
    ) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    if path == "/v1/terminal-relay/upload" {
        terminal_backpressure(&mut response);
    }
    response
}
// A scoped switch can still commit after this listener stops waiting.
// In particular, retrying a rollback can select a different predecessor.
fn playbook_switch(path: &str) -> bool {
    let path = path.strip_prefix("/v1/supervisor/owner").unwrap_or(path);
    if let Some(name) = path.strip_prefix("/api/v1/commands/") {
        return matches!(
            name,
            "playbook.source.restore" | "playbook.source.rollback" | "playbook.library.restore"
        );
    }
    let Some(path) = path.strip_prefix("/api/playbooks/") else {
        return false;
    };
    matches!(
        path.split('/').collect::<Vec<_>>().as_slice(),
        ["sources", _, "restore" | "rollback"]
            | [_, "compiles", _, "restore"]
            | ["library", _, "compiles", _, "restore"]
    )
}

async fn gate_inner(
    State(admission): State<Arc<Admission>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let class = classify(&path);
    let arrival = Instant::now();
    let (lane, timeout) = match class {
        Class::TerminalOutput => return terminal_upload(&admission, request, next).await,
        Class::Control => (&admission.control, Duration::from_secs(5)),
        Class::WorkerReport => (&admission.worker_report, Duration::from_secs(5)),
        Class::Renewal => (&admission.renewal, Duration::from_secs(8)),
        Class::MaterialPresence => (&admission.material_presence, Duration::from_secs(4)),
        Class::MaterialInventory => (&admission.material_inventory, Duration::from_secs(4)),
        Class::General => (&admission.general, Duration::from_secs(15)),
        Class::Bulk => (&admission.bulk, Duration::from_secs(30)),
        Class::Notification => (&admission.notification, Duration::from_secs(10)),
        Class::Observation => (&admission.observation, Duration::from_secs(8)),
        Class::ObservationRead => (&admission.observation_read, Duration::from_secs(8)),
        Class::TerminalPoll => (&admission.terminal_poll, Duration::from_secs(23)),
        Class::TerminalInteractive => (&admission.terminal_interactive, Duration::from_secs(5)),
        Class::TerminalRead => (&admission.terminal_read, Duration::from_secs(5)),
        Class::AgentCommand => (&admission.agent_command, Duration::from_secs(20)),
        Class::GitTransfer => (&admission.bulk, Duration::MAX),
    };
    let _permits = match lane.admit((timeout / 4).min(MAX_QUEUE_WAIT)).await {
        Ok(permits) => permits,
        Err(reason) => {
            admission.refused(class, "capacity");
            let response = busy(
                class,
                &path,
                "request capacity exhausted; retry the same operation",
                arrival.elapsed(),
            );
            return refused_by_gate(response, reason);
        }
    };
    let post = request.method() == axum::http::Method::POST;
    let read = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    );
    let deadline = arrival.checked_add(timeout);
    if let Some(deadline) = deadline {
        let earlier = request
            .extensions()
            .get::<RequestDeadline>()
            .map_or(deadline, |outer| outer.0.min(deadline));
        request.extensions_mut().insert(RequestDeadline(earlier));
    }
    let handled = next.run(request);
    let outcome = match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, handled).await,
        None => Ok(handled.await),
    };
    match outcome {
        Ok(response) => {
            if response.status() == StatusCode::SERVICE_UNAVAILABLE {
                admission.refused(class, "unavailable");
            }
            response
        }
        Err(_) => {
            admission.refused(class, "deadline");
            if cfg!(feature = "scoped_playbooks") && post && playbook_switch(&path) {
                let mut response = busy(
                    class,
                    &path,
                    "Request deadline exceeded. The playbook switch may still complete. Check the active run and project bindings before retrying. Each rollback goes back one more version.",
                    arrival.elapsed(),
                );
                response.headers_mut().remove(header::RETRY_AFTER);
                return refused_by_gate(response, "deadline");
            }
            // A read changed nothing: there is no operation to reconcile.
            let message = if read {
                "request deadline exceeded on a read; nothing changed, retry the read"
            } else {
                "request deadline exceeded; reconcile or retry the same operation"
            };
            let response = busy(class, &path, message, arrival.elapsed());
            refused_by_gate(response, "deadline")
        }
    }
}

pub async fn gate(
    State(admission): State<Arc<Admission>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let telemetry = matches!(classify(&path), Class::Observation | Class::TerminalOutput);
    let identity = telemetry::Identity::default();
    if telemetry {
        request.extensions_mut().insert(identity.clone());
    }
    let upload = uploads::UploadKind::of(&path);
    let claim = uploads::UploadClaim::default();
    if upload.is_some() {
        request.extensions_mut().insert(claim.clone());
    }
    let (request, injected) = match upload {
        Some(kind) => injected(&admission, kind, &path, &claim, request).await,
        None => (request, None),
    };
    let response = match injected {
        Some(response) => response,
        None => gate_inner(State(admission.clone()), request, next).await,
    };
    if telemetry && (response.status().is_client_error() || response.status().is_server_error()) {
        identity.refused(&admission, &path, &response);
    }
    if let Some(kind) = upload
        && let Some(reason) = uploads::reason(&response)
    {
        // Terminal telemetry claims its node through the telemetry identity.
        claim.claim(identity.node(), None);
        let status = response.status().as_u16();
        admission.uploads.record(kind, reason, status, &claim);
    }
    response
}

/// A test-injected upload refusal, shaped as the gate or a handler returns it.
/// Except for a queue refusal, which comes before the body is read, the body's
/// claimed node and attempt are recorded as a handler would.
#[cfg(feature = "test-support")]
async fn injected(
    admission: &Admission,
    kind: uploads::UploadKind,
    path: &str,
    claim: &uploads::UploadClaim,
    request: Request,
) -> (Request, Option<Response>) {
    let Some(reason) = admission.uploads.injected(kind) else {
        return (request, None);
    };
    if !reason.starts_with("queue_") {
        let body = axum::body::to_bytes(request.into_body(), 1 << 20).await;
        let body: serde_json::Value = body
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let id = |pointer: &str| body.pointer(pointer)?.as_str()?.parse().ok();
        claim.claim(id("/identity/node_id"), id("/binding/attempt_id"));
    }
    let response = if reason == "handler_error" {
        crate::error::AppError::Internal.into_response()
    } else {
        busy(
            classify(path),
            path,
            "injected test refusal",
            Duration::ZERO,
        )
    };
    let request = Request::new(axum::body::Body::empty());
    (request, Some(refused_by_gate(response, reason)))
}
#[cfg(not(feature = "test-support"))]
async fn injected(
    _: &Admission,
    _: uploads::UploadKind,
    _: &str,
    _: &uploads::UploadClaim,
    request: Request,
) -> (Request, Option<Response>) {
    (request, None)
}

#[cfg(test)]
mod output_poll_tests {
    use super::*;
    #[test]
    fn explicit_output_poll_shares_only_the_terminal_poll_admission_lane() {
        assert!(matches!(
            classify("/v1/terminal-relay/output-poll"),
            Class::TerminalPoll
        ));
        assert!(matches!(
            classify("/v1/terminal-relay/poll"),
            Class::TerminalPoll
        ));
        assert!(matches!(
            classify("/v1/terminal-relay/control-upload"),
            Class::TerminalInteractive
        ));
        assert!(matches!(
            classify("/v1/terminal-relay/upload"),
            Class::TerminalOutput
        ));
        assert_eq!(classify("/v1/supervisor/owner/a"), Class::AgentCommand);
    }
    #[test]
    fn git_transfers_take_their_own_lane_outside_the_bulk_deadline() {
        assert_eq!(classify("/v1/git/r/git-receive-pack"), Class::GitTransfer);
        assert_eq!(classify("/v1/supervisor/git/r/x"), Class::GitTransfer);
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use axum::{Router, body::Body, middleware::from_fn_with_state, routing::get};
    use tower::ServiceExt;

    /// A read past its deadline changed nothing, so its refusal does not ask
    /// the caller to reconcile an operation; a write's still does.
    #[tokio::test(start_paused = true)]
    async fn a_read_past_its_deadline_is_not_told_to_reconcile() {
        let admission = Arc::new(Admission::new(&Default::default()));
        let hang = || async { std::future::pending::<StatusCode>().await };
        let router = Router::new()
            .route("/api/server/logs", get(hang).post(hang))
            .layer(from_fn_with_state(admission, gate));
        let mut messages = Vec::new();
        for method in ["GET", "POST"] {
            let request = Request::builder()
                .method(method)
                .uri("/api/server/logs")
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            messages.push(body["message"].as_str().unwrap().to_owned());
        }
        assert_eq!(
            messages,
            [
                "request deadline exceeded on a read; nothing changed, retry the read",
                "request deadline exceeded; reconcile or retry the same operation",
            ]
        );
    }
}
