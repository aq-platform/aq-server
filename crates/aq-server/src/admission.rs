//! Independent, bounded request budgets. Control requests also use a separate
//! PostgreSQL pool, so held general/bulk work cannot consume their connections.
pub(crate) mod telemetry;
use std::{
    collections::BTreeMap,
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
use tokio::{sync::Semaphore, time::Instant};

use aq_machine_control::limits::LaunchLimits;
pub const CONTROL_LIMIT: usize = LaunchLimits::DEFAULT.control_requests;
pub const GENERAL_LIMIT: usize = LaunchLimits::DEFAULT.general_requests;
pub const BULK_LIMIT: usize = LaunchLimits::DEFAULT.bulk_transfers;
pub(crate) const TERMINAL_UPLOAD_LIMIT: u32 = 4;
const TERMINAL_UPLOAD_QUEUE: usize = 8;
const TERMINAL_UPLOAD_QUEUE_WAIT: Duration = Duration::from_millis(750);
// Leave time to send the response before the pinned worker's four-second timeout.
const TERMINAL_UPLOAD_DEADLINE: Duration = Duration::from_millis(3750);

#[derive(Default)]
struct TelemetryRefusals {
    last: Option<Instant>,
    terminal_uploads: BTreeMap<&'static str, u64>,
}

pub struct Admission {
    control: Semaphore,
    worker_report: Semaphore,
    renewal: Semaphore,
    material_presence: Semaphore,
    material_inventory: Semaphore,
    general: Semaphore,
    bulk: Semaphore,
    notification: Semaphore,
    observation: Semaphore,
    observation_read: Semaphore,
    terminal_poll: Semaphore,
    terminal_output: Semaphore,
    terminal_output_in_system: Semaphore,
    telemetry_refusals: Mutex<TelemetryRefusals>,
    terminal_interactive: Semaphore,
    terminal_read: Semaphore,
    agent_command: Semaphore,
}
impl Admission {
    pub fn new(limits: &LaunchLimits) -> Self {
        Self {
            control: Semaphore::new(limits.control_requests),
            worker_report: Semaphore::new(4),
            renewal: Semaphore::new(limits.renewal_requests),
            material_presence: Semaphore::new(limits.presence_requests),
            material_inventory: Semaphore::new(limits.inventory_requests),
            general: Semaphore::new(limits.general_requests),
            bulk: Semaphore::new(limits.bulk_transfers),
            notification: Semaphore::new(4),
            observation: Semaphore::new(limits.observation_requests),
            observation_read: Semaphore::new(limits.observation_read_requests),
            terminal_poll: Semaphore::new(32),
            terminal_output: Semaphore::new(TERMINAL_UPLOAD_LIMIT as usize),
            terminal_output_in_system: Semaphore::new(
                TERMINAL_UPLOAD_LIMIT as usize + TERMINAL_UPLOAD_QUEUE,
            ),
            telemetry_refusals: Mutex::new(TelemetryRefusals::default()),
            terminal_interactive: Semaphore::new(8),
            terminal_read: Semaphore::new(4),
            agent_command: Semaphore::new(32),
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

    pub fn terminal_upload_refusals(&self) -> BTreeMap<&'static str, u64> {
        self.telemetry_refusals
            .lock()
            .unwrap()
            .terminal_uploads
            .clone()
    }

    #[cfg(feature = "test-support")]
    pub fn hold_general_for_testing(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.general
            .try_acquire_many(self.general.available_permits() as u32)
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
    let deadline = Instant::now() + TERMINAL_UPLOAD_DEADLINE;
    let path = request.uri().path();
    let Ok(_in_system) = admission.terminal_output_in_system.try_acquire() else {
        admission.refused(class, "queue_full");
        return busy(path, "terminal upload queue full");
    };
    // Semaphore::acquire queues in arrival order. Waiting bodies have not been
    // read and neither queue wait nor handling can strand a permit on cancellation.
    let Ok(Ok(_worker)) = tokio::time::timeout(
        TERMINAL_UPLOAD_QUEUE_WAIT,
        admission.terminal_output.acquire(),
    )
    .await
    else {
        admission.refused(class, "queue_timeout");
        return busy(path, "terminal upload queue wait exceeded");
    };
    match tokio::time::timeout_at(deadline, next.run(request)).await {
        Ok(mut response) => {
            if response.status() == StatusCode::SERVICE_UNAVAILABLE {
                admission.refused(class, "unavailable");
                terminal_backpressure(&mut response);
            } else if response.status().is_server_error() {
                admission.refused(class, "handler_error");
            }
            response
        }
        Err(_) => {
            admission.refused(class, "deadline");
            busy(
                "/v1/terminal-relay/upload",
                "terminal upload deadline exceeded",
            )
        }
    }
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

fn busy(path: &str, message: &'static str) -> Response {
    if path == "/v1/worker/observations/batch" {
        tracing::warn!(route = %path, status = 503, code = "overloaded", gate = "request_admission", worker = "unauthenticated", reason = message, "observation batch refused");
    }
    tracing::warn!(%path, "request refused with 503: {message}");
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
async fn gate_inner(
    State(admission): State<Arc<Admission>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let class = classify(&path);
    let (slots, timeout) = match class {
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
    let Ok(_permit) = slots.try_acquire() else {
        admission.refused(class, "capacity");
        return busy(
            &path,
            "request capacity exhausted; retry the same operation",
        );
    };
    match tokio::time::timeout(timeout, next.run(request)).await {
        Ok(response) => {
            if response.status() == StatusCode::SERVICE_UNAVAILABLE {
                admission.refused(class, "unavailable");
            }
            response
        }
        Err(_) => {
            admission.refused(class, "deadline");
            busy(
                &path,
                "request deadline exceeded; reconcile or retry the same operation",
            )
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
    let response = gate_inner(State(admission), request, next).await;
    if telemetry && (response.status().is_client_error() || response.status().is_server_error()) {
        identity.refused(&path, &response);
    }
    response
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
