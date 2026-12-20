//! Spec 0007 phase 1: the successor of a handed-off attempt (an
//! `attempt_handoffs` row) starts from the predecessor's saved work. The saved
//! checkpoint becomes an aq-git candidate on the predecessor's admitted base;
//! the successor gets a fresh export of that commit, never the predecessor's
//! export. The handoff note goes on the task thread once. Until that candidate
<<<<<<< HEAD
//! is ready the task is held with a recorded reason, which names who clears it
//! and the event that does; the successor never falls back to the original base.
//! A predecessor that can never produce the candidate (it ended without its saved
//! work, or the candidate's outcome is final) moves the task to the owner hold
//! [`aq_machine_control::fresh::HANDOFF_HOLD`], which an owner fresh retry releases.
=======
//! is ready the task is held with a recorded reason; the successor never falls
//! back to the original base. A predecessor proven never started has no saved
//! work; its successor inherits an earlier retained result ([`nonstart`]).
mod nonstart;
>>>>>>> refs/remotes/central/main
use super::{replacement::Replacement, results::RecordedResult};
use crate::{
    AppState,
    delivery::{
        CandidateRequest, CandidateState, CommitMetadata, DeliveryService, OperationContext,
    },
    error::AppError,
};
use aq_machine_control::HandoffRow;
use aq_role_settings::refusals::OfferRefusal;
use aq_task_comments::{Author, Thread};
use aq_worker_protocol::{ObjectAlgorithm, ObjectId};
pub use nonstart::{SETTLEMENT as NONSTART_SETTLEMENT, settle as settle_nonstart, settled_by};
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

pub struct HandoffBase {
    pub oid: String,
    /// The candidate's central retention handle (its operation id).
    pub retention_handle: Uuid,
    pub predecessor: Uuid,
}
fn internal<E>(_: E) -> AppError {
    AppError::Internal
}
pub use aq_machine_control::handoff_candidate_operation as candidate_operation;

/// `None` keeps the replacement's old behaviour (the predecessor's export).
/// A handoff whose candidate is not ready is held: the task is refused with a
/// recorded [`OfferRefusal::HandoffCandidateNotReady`] (the offer path's
/// `offer_refused` conflict), so no attempt starts from the original base. A
/// later poll rebuilds the same candidate operation and starts the successor
/// from it once it is ready.
pub async fn successor_base(
    state: &AppState,
    task: Uuid,
    replacement: &Replacement,
) -> Result<Option<HandoffBase>, AppError> {
    let predecessor = replacement.predecessor;
    let Some(row) = predecessor_handoff(state, predecessor).await? else {
        return Ok(None);
    };
    let Some(delivery) = state.delivery() else {
        warn_missing_delivery(predecessor);
        return Ok(None);
    };
    let saved = match saved_source(state, task, predecessor).await? {
        Ok(saved) => saved,
        Err(Unsaved::Held(why, project)) => {
            return Err(hold(state, (task, project), predecessor, why).await);
        }
        // An owner settled the never-started predecessor: its export stands.
        Err(Unsaved::OwnerSettled) => {
            release_hold(state, task).await;
            return Ok(None);
        }
    };
    let operation = candidate_operation(predecessor);
    let request = saved
        .candidate_request(&delivery, predecessor, operation)
        .await?;
    let oid = match ready_candidate(&delivery, request, predecessor).await {
        Ok(oid) => oid,
        Err(why) => {
            let project = Some(saved.record.spec.source.project_id);
            return Err(hold(state, (task, project), predecessor, why).await);
        }
    };
    nonstart::record_inherited(state, (task, predecessor), &saved, operation).await?;
    let note = handoff_note(state, &saved, predecessor, row).await;
    let mut conn = state.store.pool.acquire().await.map_err(internal)?;
    aq_machine_control::set_handoff_candidate(
        &mut conn,
        predecessor,
        aq_machine_control::HandoffCandidate {
            operation,
            oid: &oid,
            note_comment: note,
        },
    )
    .await?;
    drop(conn);
    release_hold(state, task).await;
    Ok(Some(HandoffBase {
        oid,
        retention_handle: operation,
        predecessor,
    }))
}

/// Why a handoff candidate is not ready: a server reason code, who acts on
/// it and what happens next. Never worker text.
#[derive(Debug)]
struct NotReady {
    reason: &'static str,
    service: &'static str,
    action: String,
}
impl NotReady {
    fn new(reason: &'static str, service: &'static str, action: impl Into<String>) -> Self {
        Self {
            reason,
            service,
            action: action.into(),
        }
    }
}
const START_OVER: &str = "If the saved work cannot be recovered, cancel this task and create a new one to start from the current source.";
/// A hold that clears by itself names what happens if it never does.
const IF_NEVER: &str =
    "If the predecessor ends without it, AQ holds the task for an owner's fresh retry instead.";
/// The exit from a hold that can never clear by itself.
const FRESH: &str = "Retry the task with fresh=true to start a new attempt from the project's current source; the saved work is not recovered.";
const OWNER: &str = "project owner";

/// The predecessor holds no result and never will: it never started, only its launch export is
/// retained (a lost or closed launch, whose worker cannot report any more), or an owner disposed
/// of it, and no checkpoint upload of it is in flight.
const ENDED_WITHOUT_RESULT: &str = "SELECT NOT EXISTS(SELECT 1 FROM profiled_result_heads r WHERE r.attempt_id=e.attempt_id)
  AND NOT EXISTS(SELECT 1 FROM source_transfers t WHERE t.attempt_id=e.attempt_id AND t.state IN ('uploading','import_pending'))
  AND (s.state->'stop'->>'kind'='not_started'
    OR s.state#>>'{retention,receipt,id}' LIKE 'aq.source-export/%'
    OR EXISTS(SELECT 1 FROM profiled_stopped_dispositions d WHERE d.attempt_id=e.attempt_id))
  FROM execution_attempts e LEFT JOIN profiled_authority_hot h USING(attempt_id)
  CROSS JOIN LATERAL (SELECT COALESCE(h.state,e.state) AS state) s WHERE e.attempt_id=$1";
/// The predecessor's recorded result has no checkpoint upload that could still be confirmed:
/// every transfer of it was rejected, or there is none.
const SOURCE_REJECTED: &str = "SELECT EXISTS(SELECT 1 FROM profiled_result_heads WHERE attempt_id=$1)
  AND NOT EXISTS(SELECT 1 FROM source_transfers WHERE attempt_id=$1 AND state IN ('uploading','import_pending','retained'))";

async fn holds_true(
    conn: &mut sqlx::PgConnection,
    sql: &'static str,
    predecessor: Uuid,
) -> Result<bool, AppError> {
    // A missing stop or retention field makes the predicate NULL: not proven.
    let found: Option<Option<bool>> = sqlx::query_scalar(sql)
        .bind(predecessor)
        .fetch_optional(conn)
        .await
        .map_err(internal)?;
    Ok(found.flatten() == Some(true))
}

/// Whether the handoff successor of `predecessor` can never get its candidate: the last
/// recorded hold of `task` names a terminal reason
/// ([`aq_role_settings::refusals::HANDOFF_TERMINAL_REASONS`]) that the predecessor's current
/// facts still confirm. The replacement assessment then holds the task as
/// [`aq_machine_control::fresh::HANDOFF_HOLD`]. A new checkpoint upload or result reopens the
/// ordinary hold, which the next poll rechecks.
pub async fn saved_work_unavailable(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
    predecessor: Uuid,
) -> Result<bool, AppError> {
    // task_offer_refusals arrived with migration 0134, after attempt_handoffs.
    let version: String =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='state_format_version'")
            .fetch_one(&mut *conn)
            .await
            .map_err(internal)?;
    if version.parse::<u32>().map_err(internal)? < 134 {
        return Ok(false);
    }
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT f.refusal->>'reason' FROM attempt_handoffs h JOIN task_offer_refusals f
           ON f.task_id=$1 AND f.refusal->>'code'='handoff_candidate_not_ready'
          AND f.refusal->>'predecessor'=h.attempt_id::text
         WHERE h.attempt_id=$2 AND h.candidate_oid IS NULL",
    )
    .bind(task)
    .bind(predecessor)
    .fetch_optional(&mut *conn)
    .await
    .map_err(internal)?;
    match reason.as_deref() {
        Some("predecessor_ended_without_result") => {
            holds_true(conn, ENDED_WITHOUT_RESULT, predecessor).await
        }
        Some("saved_source_rejected") => holds_true(conn, SOURCE_REJECTED, predecessor).await,
        // A candidate operation's stored outcome replays unchanged.
        Some(r) => Ok(aq_role_settings::refusals::HANDOFF_TERMINAL_REASONS.contains(&r)),
        None => Ok(false),
    }
}

/// An owner's fresh start ends the handoff: its hold no longer applies.
pub(crate) async fn clear_hold_in(
    conn: &mut sqlx::PgConnection,
    task: Uuid,
) -> Result<(), AppError> {
    sqlx::query(
        "DELETE FROM task_offer_refusals WHERE task_id=$1 AND refusal->>'code'='handoff_candidate_not_ready'",
    )
    .bind(task)
    .execute(conn)
    .await
    .map_err(internal)?;
    Ok(())
}

/// Record the hold for the task's work read and refuse this offer of it. The
/// project is the recorded result's, else the predecessor's offer's.
async fn hold(
    state: &AppState,
    (task, project): (Uuid, Option<Uuid>),
    predecessor: Uuid,
    why: NotReady,
) -> AppError {
    tracing::warn!(%task, %predecessor, reason = why.reason, "handoff candidate not ready; the successor is held");
    let refusal = OfferRefusal::HandoffCandidateNotReady {
        predecessor,
        reason: why.reason.into(),
        service: why.service.into(),
        action: why.action,
    };
    let project = match project {
        Some(project) => Some(project),
        None => sqlx::query_scalar(
            "SELECT (state#>>'{offer,manifest,bindings,project_id}')::UUID FROM execution_attempts
             WHERE attempt_id=$1 AND task_id=$2",
        )
        .bind(predecessor)
        .bind(task)
        .fetch_optional(&state.store.pool)
        .await
        .ok()
        .flatten(),
    };
    match project {
        Some(project) => crate::role_settings::offer_refused(state, task, project, &refusal).await,
        None => AppError::Conflict(refusal.refusal()),
    }
}

/// The candidate is ready: the task's handoff hold no longer applies. A
/// failure only logs; publication of the successor's offer clears it too.
async fn release_hold(state: &AppState, task: Uuid) {
    if !crate::role_settings::tables(state) {
        return;
    }
    let cleared = sqlx::query(
        "DELETE FROM task_offer_refusals WHERE task_id=$1 AND refusal->>'code'='handoff_candidate_not_ready'",
    )
    .bind(task)
    .execute(&state.store.pool)
    .await;
    if let Err(error) = cleared {
        tracing::warn!(%task, %error, "handoff hold not cleared");
    }
}

async fn predecessor_handoff(
    state: &AppState,
    predecessor: Uuid,
) -> Result<Option<HandoffRow>, AppError> {
    let mut conn = state.store.pool.acquire().await.map_err(internal)?;
    if !aq_machine_control::has_format(&mut conn).await? {
        return Ok(None);
    }
    // A grant-backed handoff leaves its saved work on the task branch.
    if super::has_delivery_grant(&mut *conn, predecessor).await? {
        return Ok(None);
    }
    Ok(aq_machine_control::handoff_of(&mut conn, predecessor).await?)
}

fn warn_missing_delivery(predecessor: Uuid) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(%predecessor, "handoff successor needs aq-git delivery; using the original base");
    }
}

struct SavedSource {
    record: RecordedResult,
    source: Uuid,
    /// The earlier attempt whose result a never-started predecessor's
    /// successor inherits; `None` for the predecessor's own result.
    inherited_from: Option<Uuid>,
}

enum Unsaved {
    /// Held with a reason, in the project when known.
    Held(NotReady, Option<Uuid>),
    /// An owner retry settled a never-started predecessor with nothing to inherit.
    OwnerSettled,
}

async fn saved_source(
    state: &AppState,
    task: Uuid,
    predecessor: Uuid,
) -> Result<Result<SavedSource, Unsaved>, AppError> {
    let pool = &state.store.pool;
    let report: Option<Uuid> =
        sqlx::query_scalar("SELECT report_id FROM profiled_result_heads WHERE attempt_id=$1")
            .bind(predecessor)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
    let Some(report) = report else {
<<<<<<< HEAD
        let mut conn = pool.acquire().await.map_err(internal)?;
        let why = if holds_true(&mut conn, ENDED_WITHOUT_RESULT, predecessor).await? {
            NotReady::new(
                "predecessor_ended_without_result",
                OWNER,
                format!(
                    "The predecessor ended without recording a result, so its saved work cannot be recovered. {FRESH}"
                ),
            )
        } else {
            NotReady::new(
                "predecessor_result_missing",
                "aq-worker",
                format!(
                    "The predecessor's worker records its result with the saved checkpoint. {IF_NEVER}"
                ),
            )
        };
        return Ok(Err((why, None)));
=======
        use nonstart::Nonstart;
        let why = match nonstart::resolve(state, task, predecessor).await? {
            Nonstart::Inherit(saved) => return Ok(Ok(*saved)),
            Nonstart::Settled => return Ok(Err(Unsaved::OwnerSettled)),
            Nonstart::NothingEarlier => NotReady::new(
                nonstart::NOT_STARTED,
                "project owner",
                format!(
                    "Attempt {predecessor} never started and no earlier attempt of this task retained a result. Run task.retry on this task: AQ records that settlement and starts the successor from that attempt's retained source, which it never changed."
                ),
            ),
            Nonstart::Started => NotReady::new(
                "predecessor_result_missing",
                "aq-worker",
                format!(
                    "The predecessor's worker records its result with the saved checkpoint. {START_OVER}"
                ),
            ),
        };
        return Ok(Err(Unsaved::Held(why, None)));
>>>>>>> refs/remotes/central/main
    };
    let mut tx = pool.begin().await.map_err(internal)?;
    let record = super::results::load_locked(state, &mut tx, report).await?;
    let source = crate::source_retention::first_confirmed_locked(&mut tx, &record)
        .await?
        .map(|(operation, _)| operation);
    tx.rollback().await.map_err(internal)?;
    let project = Some(record.spec.source.project_id);
    if record.spec.task.task_id != task {
        let why = NotReady::new(
            "saved_source_task_mismatch",
            "aq-server",
            format!(
                "The predecessor's recorded result names another task; ask the AQ operator to check it. {START_OVER}"
            ),
        );
        // Not that task's project: the predecessor's offer names the task's.
        return Ok(Err(Unsaved::Held(why, None)));
    }
    let Some(source) = source else {
<<<<<<< HEAD
        let mut conn = pool.acquire().await.map_err(internal)?;
        let why = if holds_true(&mut conn, SOURCE_REJECTED, predecessor).await? {
            NotReady::new(
                "saved_source_rejected",
                OWNER,
                format!(
                    "No checkpoint upload of the predecessor's recorded result can still be retained. {FRESH}"
                ),
            )
        } else {
            NotReady::new(
                "saved_source_unconfirmed",
                "aq-worker checkpoint upload and aq-git source retention",
                format!(
                    "The worker uploads the saved checkpoint and AQ confirms its central retention. {IF_NEVER}"
                ),
            )
        };
        return Ok(Err((why, project)));
=======
        let why = NotReady::new(
            "saved_source_unconfirmed",
            "aq-worker checkpoint upload and aq-git source retention",
            format!(
                "The worker uploads the saved checkpoint and AQ confirms its central retention. {START_OVER}"
            ),
        );
        return Ok(Err(Unsaved::Held(why, project)));
>>>>>>> refs/remotes/central/main
    };
    Ok(Ok(SavedSource {
        record,
        source,
        inherited_from: None,
    }))
}

impl SavedSource {
    fn commit_message(&self, task: Uuid, predecessor: Uuid) -> String {
        let note = self.record.report.conclusion.as_str();
        let message = aq_machine_control::handoff_commit_message(task, predecessor, note);
        match self.inherited_from {
            None => message,
            Some(attempt) => message.replacen(
                "\n\n",
                &format!(
                    "\n\nAttempt {predecessor} never started; this inherits result {} of attempt {attempt}.\n\n",
                    self.record.report.report_id
                ),
                1,
            ),
        }
    }

    async fn candidate_request(
        &self,
        delivery: &DeliveryService,
        predecessor: Uuid,
        operation: Uuid,
    ) -> Result<CandidateRequest, AppError> {
        let admitted = &self.record.spec.source;
        let task = self.record.spec.task.task_id;
        // A retried poll replays the exact inputs frozen with the first intent.
        let (base, sources, commit) = match delivery.frozen_inputs(operation).await.ok().flatten() {
            Some(inputs) => (
                serde_json::from_value(inputs["base"].clone()).map_err(internal)?,
                serde_json::from_value(inputs["source_receipts"].clone()).map_err(internal)?,
                serde_json::from_value(inputs["commit"].clone()).map_err(internal)?,
            ),
            None => (
                ObjectId {
                    algorithm: ObjectAlgorithm::Sha1,
                    hex: admitted.resolved_object.hex.clone(),
                },
                vec![self.source],
                CommitMetadata {
                    name: "AQ".into(),
                    email: "aq@aq.invalid".into(),
                    message: self.commit_message(task, predecessor),
                },
            ),
        };
        Ok(CandidateRequest {
            context: OperationContext {
                operation_id: operation,
                repository_id: admitted.repository_id,
                binding_generation: admitted.repository_binding_generation,
            },
            base,
            source_receipts: sources,
            commit,
            pin_update: None,
        })
    }
}

async fn ready_candidate(
    delivery: &DeliveryService,
    request: CandidateRequest,
    predecessor: Uuid,
) -> Result<String, NotReady> {
    let operation = request.context.operation_id;
    let outcome = delivery.create_candidate(request).await.map(|r| r.outcome);
    let ready = match &outcome {
        Ok(Ok(c)) if c.state == CandidateState::Ready && c.retention_handle == operation => {
            c.candidate.as_ref().map(|o| o.hex.clone())
        }
        _ => None,
    };
    if let Some(oid) = ready {
        return Ok(oid);
    }
    let shown = outcome
        .as_ref()
        .map(|o| o.as_ref().map(|c| (&c.state, c.conflict_step)));
    tracing::warn!(%predecessor, outcome = ?shown, "handoff candidate not ready");
    Err(match outcome {
        Err(_) => NotReady::new(
            "candidate_service_unavailable",
            "aq-git",
            format!(
                "Restore the central aq-git service; AQ then replays candidate operation {operation}."
            ),
        ),
        Ok(Err(_)) => NotReady::new(
            "candidate_refused",
            OWNER,
            format!(
                "aq-git refused candidate operation {operation}, whose outcome is final. {FRESH}"
            ),
        ),
        Ok(Ok(c)) if c.state == CandidateState::Conflicted => NotReady::new(
            "candidate_conflicted",
            OWNER,
            format!(
                "The saved work conflicts with its admitted base{} in candidate operation {operation}. {FRESH}",
                c.conflict_step
                    .map(|step| format!(" at step {step}"))
                    .unwrap_or_default()
            ),
        ),
        Ok(Ok(_)) => NotReady::new(
            "candidate_receipt_invalid",
            "aq-git",
            format!(
                "Ask the AQ operator to check the receipt of candidate operation {operation}. {START_OVER}"
            ),
        ),
    })
}

async fn handoff_note(
    state: &AppState,
    saved: &SavedSource,
    predecessor: Uuid,
    row: HandoffRow,
) -> Option<Uuid> {
    let record = &saved.record;
    // The conclusion is the worker's text, so the predecessor agent authors it.
    use aq_session_protocol::SessionIdentity::Remote;
    let (None, Remote { session_id, .. }) = (row.note_comment_id, &record.report.binding.session)
    else {
        return row.note_comment_id;
    };
    let id = aq_machine_control::handoff_note_operation(predecessor);
    let mut body = aq_machine_control::handoff_note(
        predecessor,
        row.reason,
        record.report.conclusion.as_str(),
    );
    // The inherited result's own attempt authors the worker text it quotes.
    let author_attempt = saved.inherited_from.unwrap_or(predecessor);
    if let Some(attempt) = saved.inherited_from {
        body = format!(
            "Attempt {predecessor} never started; its successor inherits result {} of attempt {attempt}. {body}",
            record.report.report_id
        );
    }
    let thread = Thread {
        project_id: record.spec.source.project_id,
        task_id: record.spec.task.task_id,
    };
    let author = Author::Agent {
        session_id: *session_id,
        attempt_id: author_attempt,
    };
    let pool = &state.store.pool;
    match aq_task_comments::add(pool, id, thread, &author, &body, (state.clock)()).await {
        Ok(_) => Some(id),
        Err(e) => {
            tracing::warn!(%predecessor, error = ?e, "handoff note not posted");
            None
        }
    }
}

/// Publication fence: the export is the fresh export of this predecessor's
/// recorded handoff candidate (not the predecessor's shared export).
pub async fn export_is_handoff(
    conn: &mut sqlx::PgConnection,
    predecessor: Uuid,
    export: &super::source_exports::Request,
) -> Result<bool, AppError> {
    if !aq_machine_control::has_format(conn).await? {
        return Ok(false);
    }
    let row = aq_machine_control::handoff_of(conn, predecessor).await?;
    Ok(row.is_some_and(|row| {
        aq_machine_control::is_handoff_export(
            &row,
            &export.base.hex,
            export.source_retention_handle,
        )
    }))
}
