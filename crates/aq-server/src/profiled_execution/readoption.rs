//! WS2: a restarted slot service asks, for each session host it found still
//! running, whether the attempt is current (`Rebound`: carry on) or closed
//! (`Refused`: stop the host). It sends the delegated `ReadoptionRequest` with
//! `previous` = the boot that launched the agent and one `LiveSandbox` per host
//! (`permit_id` = grant id, `grant_generation` = assignment generation,
//! `sandbox_id` = launch id). The answer is a query: the worker repeats it each
//! renewal turn with a fresh operation id and a current attempt stays `Rebound`.
//! A current answer records that the node's current boot re-adopted the host
//! (`slot_readoptions`) and carries the terminal's stored `last_output_sequence`.
//! While the record holds, the attempt's launch-boot session stays current for
//! graph and terminal operations, its agent channel reopens under the current
//! boot, its host relays terminal output as its launch boot, and a lost-attempt
//! release is refused.
use crate::{
    AppState,
    error::{AppError, db},
    execution::authority::{self, AuthorityError, AuthorityView, Policy},
    worker_api::AuthenticatedNode,
};
use aq_admission::LaunchBinding;
use aq_admission_sandbox::sandbox::{
    DelegatedPermit, LiveSandbox, PermitScope, ReadoptionRefusal, ReadoptionRequest,
    ReadoptionResponse, ReadoptionResult, RunnerChannelIdentity,
};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

/// Answers a slot service's readoption under the caller's node locks.
pub async fn readopt(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    auth: &AuthenticatedNode,
    q: &ReadoptionRequest,
) -> Result<ReadoptionResponse, AppError> {
    let mut ids: Vec<Uuid> = q.sandboxes.iter().map(|s| s.attempt_id).collect();
    ids.sort();
    // Attempts before the registration row, as registration orders them.
    sqlx::query(
        "SELECT 1 FROM execution_attempts WHERE attempt_id=ANY($1) ORDER BY attempt_id FOR UPDATE",
    )
    .bind(&ids)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    let current: Option<Value> = sqlx::query_scalar(
        "SELECT state->'identity' FROM execution_nodes WHERE node_id=$1 FOR SHARE",
    )
    .bind(auth.id())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    if current != Some(json!(q.current)) {
        return Err(AppError::Conflict(
            "execution boot must be registered".into(),
        ));
    }
    let now = u64::try_from((state.clock)().timestamp_millis()).map_err(|_| AppError::Internal)?;
    let mut results = Vec::with_capacity(q.sandboxes.len());
    for sandbox in &q.sandboxes {
        let result = match current_view(state, tx, auth.id(), q, sandbox, now).await? {
            Ok(view) => {
                aq_machine_control::readoption::record(
                    tx,
                    sandbox.attempt_id,
                    auth.id(),
                    q.current.boot_id,
                    now,
                )
                .await
                .map_err(db)?;
                // Terminal output the server already stored; the relay continues above it.
                let sequence: Option<i64> = sqlx::query_scalar(
                    "SELECT last_output_sequence FROM terminal_sessions WHERE attempt_id=$1",
                )
                .bind(sandbox.attempt_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db)?;
                ReadoptionResult::Rebound {
                    permit: permit(q, sandbox, &view, now)?,
                    last_output_sequence: Some(sequence.map_or(0, |s| s as u64)),
                }
            }
            Err(code) => ReadoptionResult::Refused {
                sandbox_id: sandbox.sandbox_id,
                code,
            },
        };
        results.push(result);
    }
    let reply = ReadoptionResponse {
        schema_version: 1,
        operation_id: q.operation_id,
        previous: q.previous.clone(),
        current: q.current.clone(),
        results,
    };
    reply.validate().map_err(|_| AppError::Internal)?;
    Ok(reply)
}

/// The attempt's live authority, or why the host must stop.
async fn current_view(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    node: Uuid,
    q: &ReadoptionRequest,
    sandbox: &LiveSandbox,
    now: u64,
) -> Result<Result<AuthorityView, ReadoptionRefusal>, AppError> {
    let unknown = Ok(Err(ReadoptionRefusal::UnknownSandbox));
    let row: Option<(Uuid, String, Option<Value>, Option<String>)> = sqlx::query_as(
        "SELECT a.node_id,a.kind,a.state->'offer'->'binding',h.state#>>'{owner,launch_id}' \
         FROM execution_attempts a LEFT JOIN profiled_authority_hot h USING(attempt_id) \
         WHERE a.attempt_id=$1",
    )
    .bind(sandbox.attempt_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some((owner, kind, Some(binding), launch)) = row else {
        return unknown;
    };
    let Ok(binding) = serde_json::from_value::<LaunchBinding>(binding) else {
        return unknown;
    };
    let aq_session_protocol::SessionIdentity::Remote { boot_id, .. } = binding.session else {
        return unknown;
    };
    if owner != node
        || kind != "profiled_v1"
        || boot_id != q.previous.boot_id
        || binding.assignment_generation != sandbox.grant_generation
        || launch != Some(sandbox.sandbox_id.to_string())
    {
        return unknown;
    }
    let view = match authority::load_locked(state, tx, &binding.session, Policy::IdentityOnly).await
    {
        Ok(view) => view,
        Err(AuthorityError::Revoked) => return Ok(Err(ReadoptionRefusal::Revoked)),
        Err(AuthorityError::Expired) => return Ok(Err(ReadoptionRefusal::Expired)),
        Err(_) => return unknown,
    };
    if view.grant_id != Some(sandbox.permit_id) {
        return unknown;
    }
    let reported: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM profiled_result_reports WHERE attempt_id=$1) \
         OR EXISTS(SELECT 1 FROM profiled_stopped_receipts WHERE attempt_id=$1)",
    )
    .bind(sandbox.attempt_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if reported {
        return Ok(Err(ReadoptionRefusal::NoCurrentGrant));
    }
    Ok(match view.active_at(now) {
        Ok(()) => Ok(view),
        Err(AuthorityError::Expired) => Err(ReadoptionRefusal::Expired),
        Err(_) => Err(ReadoptionRefusal::Revoked),
    })
}

/// The `Rebound` answer. A slot service authenticates with its node credential,
/// so the permit is a description of the grant, not an authority: its
/// credential is the grant id, which no delegated permit record matches.
fn permit(
    q: &ReadoptionRequest,
    sandbox: &LiveSandbox,
    view: &AuthorityView,
    now: u64,
) -> Result<DelegatedPermit, AppError> {
    let permit = DelegatedPermit {
        schema_version: 1,
        permit_id: sandbox.permit_id,
        credential: serde_json::from_value(json!(sandbox.permit_id.simple().to_string()))
            .map_err(|_| AppError::Internal)?,
        binding: RunnerChannelIdentity {
            attempt_id: sandbox.attempt_id,
            grant_generation: sandbox.grant_generation,
            sandbox_id: sandbox.sandbox_id,
            node: q.current.clone(),
            channel_id: view.attempt.session_id,
        },
        scope: PermitScope::Execution,
        issued_at_ms: now,
        expires_at_ms: view.grant_expires_at_ms,
        hard_deadline_ms: view
            .execution_deadline_ms
            .unwrap_or(view.grant_expires_at_ms),
    };
    permit.validate().map_err(|_| AppError::Internal)?;
    Ok(permit)
}
