//! Git submodules M9b: the authorized transition A -> C reaches Git history
//! only through aq-git's trusted pin-update candidate.
//!
//! Ordinary Git HTTP, `artifact.import`, checkpoints and try refs never
//! accept a pin change, so the worker's transport source keeps A (with any
//! parent edits, or no edit at all). For one result of an attempt whose plan
//! sealed the transition, AQ issues `candidate.create` with the original
//! parent commit as base, that unchanged-pin source (none for a pin-only
//! update) and the one trusted `pin_update`. The `delivery_receipt_id` aq-git
//! checks is the child's completed `repo.retain_commit` operation for C (the
//! active `delivered` child pin of this parent commit); the protected
//! delivery evidence that authorized A -> C stays a separate proof.
//!
//! The candidate operation is deterministic for the authorization, parent
//! commit and source, so a lost answer, a restarted server or a parent retry
//! with the same source replays the same candidate instead of creating
//! another. Both identities are recorded: the transport source and the
//! checked candidate that protected publication, checks and settlement bind
//! to. The child repository is never written.
use super::super::super::extensions::links;
use super::{Blocked, Cause, Payload, Sealed, current_locked, judge, load, record_refusal};
use crate::source_retention::profiled_base::workspace::children as custody;
use crate::{AppState, error::AppError};
use aq_delivery::{
    PinUpdate,
    commands::{GitFailure, GitTarget, SocketGit},
    source_checks::{Repository, hex40},
};
use aq_worker_protocol::{ObjectAlgorithm, ObjectId};
use serde_json::{Value, json};
use sqlx::{FromRow, PgConnection, Row, postgres::PgRow};
use uuid::Uuid;

/// Whether this store has the M9b candidate table (historical fixtures do not).
pub(crate) fn tables(_state: &AppState) -> bool {
    #[cfg(feature = "test-support")]
    return _state
        .store
        .fixture_profile
        .is_none_or(|version| version >= 319);
    #[cfg(not(feature = "test-support"))]
    true
}

/// The candidate operation for one authorization, parent commit and
/// transport source.
pub(crate) fn operation(sealed: &Sealed, source: &str) -> Uuid {
    let name = format!(
        "aq.submodule-pin-candidate.v1:{}:{source}",
        sealed.payload.parent_commit
    );
    Uuid::new_v5(&sealed.operation_id, name.as_bytes())
}

/// The operation retaining a transport source that differs from the parent
/// commit; its ID is the retention handle the candidate merges from.
pub(crate) fn source_operation(sealed: &Sealed, source: &str) -> Uuid {
    let name = format!("aq.submodule-pin-source.v1:{source}");
    Uuid::new_v5(&sealed.operation_id, name.as_bytes())
}

/// One recorded candidate of a result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Record {
    pub report_id: Uuid,
    pub attempt_id: Uuid,
    pub parent_task_id: Uuid,
    pub pin_operation_id: Uuid,
    pub candidate_id: Uuid,
    pub source_retention_id: Option<Uuid>,
    pub parent_repository_id: Uuid,
    pub parent_binding_generation: i64,
    pub parent_commit: String,
    pub source_head: String,
    pub retention_receipt_id: Uuid,
    pub delivery_receipt_id: Uuid,
    pub pin_update: Value,
    pub candidate_head: Option<String>,
}

impl FromRow<'_, PgRow> for Record {
    fn from_row(row: &PgRow) -> sqlx::Result<Self> {
        Ok(Self {
            report_id: row.try_get("report_id")?,
            attempt_id: row.try_get("attempt_id")?,
            parent_task_id: row.try_get("parent_task_id")?,
            pin_operation_id: row.try_get("pin_operation_id")?,
            candidate_id: row.try_get("candidate_id")?,
            source_retention_id: row.try_get("source_retention_id")?,
            parent_repository_id: row.try_get("parent_repository_id")?,
            parent_binding_generation: row.try_get("parent_binding_generation")?,
            parent_commit: row.try_get("parent_commit")?,
            source_head: row.try_get("source_head")?,
            retention_receipt_id: row.try_get("retention_receipt_id")?,
            delivery_receipt_id: row.try_get("delivery_receipt_id")?,
            pin_update: row.try_get("pin_update")?,
            candidate_head: row.try_get("candidate_head")?,
        })
    }
}

/// The checked candidate of one result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Prepared {
    pub candidate_id: Uuid,
    /// The worker's transport source, which keeps the old pin.
    pub source_head: String,
    /// aq-git's trusted pin commit: what is published.
    pub head: String,
}

/// The transition sealed in the attempt's fenced plan, if any.
async fn sealed(db: &mut PgConnection, attempt: Uuid) -> Result<Option<Sealed>, AppError> {
    let value: Option<Value> = sqlx::query_scalar(
        "SELECT scope#>'{source_extensions,submodule_pin_update_v1}'
         FROM task_workspace_offer_fences WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(db)
    .await
    .map_err(crate::error::db)?
    .flatten();
    value
        .filter(|v| !v.is_null())
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| AppError::Conflict("the sealed pin update is unreadable".into()))
}

pub(crate) async fn recorded(db: &mut PgConnection, report: Uuid) -> sqlx::Result<Option<Record>> {
    sqlx::query_as("SELECT * FROM submodule_pin_candidates WHERE report_id=$1")
        .bind(report)
        .fetch_optional(db)
        .await
}

fn oid(hex: &str) -> ObjectId {
    ObjectId {
        algorithm: ObjectAlgorithm::Sha1,
        hex: hex.to_owned(),
    }
}

fn unavailable(why: &str) -> AppError {
    AppError::Maintenance(format!(
        "submodule pin candidate unavailable ({why}); retry the same result"
    ))
}

/// A recoverable refusal: recorded on the request and returned with its
/// action. The pushed work stays on the task branch.
async fn refuse(state: &AppState, task: Uuid, blocked: Box<Blocked>) -> AppError {
    record_refusal(state, task, &blocked).await;
    tracing::warn!(%task, code = blocked.code, path = %blocked.path, "submodule pin candidate refused");
    AppError::WorkspaceSource(blocked.action.clone())
}

/// What an aq-git refusal of the candidate means for the parent.
fn failure(r: &Sealed, source: String, error: &GitFailure) -> Result<Box<Blocked>, AppError> {
    if error.transient || matches!(error.code.as_str(), "transport" | "protocol") {
        return Err(unavailable(&error.code));
    }
    let p = &r.payload;
    let (cause, action) = match error.code.as_str() {
        "pin_conflict" => (
            Cause::PinConflict,
            format!(
                "aq-git reports that parent commit {} no longer records {} at `{}` ({}). Review the conflicting pin change, then withdraw and request the update for the current pin; the parent's work is kept.",
                p.parent_commit, p.old_oid, p.path, error.details
            ),
        ),
        "pin_update_denied" => (
            Cause::DeliveryUnverified,
            format!(
                "aq-git refused the pin update ({}): the child's retained delivered commit {} in repository {} generation {} is not a trusted, active receipt. Restore the child's protected delivery and its retention; AQ rechecks automatically.",
                error.details["reason"].as_str().unwrap_or("denied"),
                p.delivered_oid,
                p.child_repository_id,
                p.child_binding_generation
            ),
        ),
        "binding_conflict" => (
            Cause::Unauthorized,
            format!(
                "Child repository {} is no longer registered at generation {}; withdraw the pin update and request it for the current child binding.",
                p.child_repository_id, p.child_binding_generation
            ),
        ),
        "gitlink_protected" => (
            Cause::PinConflict,
            format!(
                "aq-git refused the parent source: it changes a protected submodule pin or .gitmodules ({}). Restore the recorded pin on the task branch; only AQ applies the authorized transition. The pushed work is kept.",
                error.details["reason"].as_str().unwrap_or("protected")
            ),
        ),
        "object_unavailable" => (
            Cause::RevisionUnavailable,
            format!(
                "Central AQ Git is missing a commit of the parent source {source}; re-upload the result's source and report it again."
            ),
        ),
        code => (
            Cause::PinConflict,
            format!(
                "aq-git refused pin update candidate {} ({code}); the parent's work is kept and nothing was published.",
                r.operation_id
            ),
        ),
    };
    Ok(Blocked::new(
        cause,
        &p.path,
        Some(&p.old_oid),
        source,
        action,
    ))
}

/// The transport source a result names.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Source<'a> {
    /// The confirmed pushed head or the retained source of the result.
    Head(&'a str),
    /// The worker changed nothing: the parent commit itself.
    Unchanged,
    /// The result names a source that is not retained (yet).
    Unretained,
}

/// Create (or replay) the trusted pin candidate for `report` of `attempt`
/// from its transport `source`. `None` when the attempt sealed no transition.
pub(crate) async fn prepare(
    state: &AppState,
    attempt: Uuid,
    report: Uuid,
    source: Source<'_>,
) -> Result<Option<Prepared>, AppError> {
    if !super::tables(state) || !tables(state) {
        return Ok(None);
    }
    let mut db = state.store.pool.acquire().await.map_err(crate::error::db)?;
    let Some(sealed) = sealed(&mut db, attempt).await? else {
        return Ok(None);
    };
    let task: Uuid =
        sqlx::query_scalar("SELECT task_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_optional(&mut *db)
            .await
            .map_err(crate::error::db)?
            .ok_or_else(|| AppError::Conflict("attempt unavailable".into()))?;
    let parent_commit = sealed.payload.parent_commit.clone();
    let source_head = match source {
        Source::Head(head) => head.to_owned(),
        Source::Unchanged => parent_commit.clone(),
        // Never a pin-only candidate in place of work that is not retained.
        Source::Unretained => {
            return Err(AppError::Conflict(
                "the result's source is not retained; report it again once its import is confirmed"
                    .into(),
            ));
        }
    };
    if !hex40(&source_head) {
        return Err(AppError::BadRequest("invalid parent source".into()));
    }
    if let Some(existing) = recorded(&mut db, report).await.map_err(crate::error::db)? {
        if existing.attempt_id != attempt
            || existing.source_head != source_head
            || existing.pin_operation_id != sealed.operation_id
            || existing.parent_commit != parent_commit
        {
            return Err(AppError::Conflict(
                "the result names another source than its recorded pin candidate".into(),
            ));
        }
        if let Some(head) = existing.candidate_head {
            return Ok(Some(Prepared {
                candidate_id: existing.candidate_id,
                source_head,
                head,
            }));
        }
    }
    let r = load(&mut db, task).await.map_err(crate::error::db)?;
    let repo = Repository {
        id: sealed.payload.parent_repository_id,
        generation: sealed.parent_binding_generation,
    };
    let parent_source = format!("repository:{}@{source_head}", repo.id);
    let payload = &sealed.payload;
    // Current authority: the request, its authorization, the protected
    // delivery proof, the mapping and the child's standing read share.
    let current = match &r {
        Some(r) => {
            current_locked(&mut db, task, &sealed, &parent_commit)
                .await
                .map_err(crate::error::db)?
                && super::rights_current(&mut db, r)
                    .await
                    .map_err(crate::error::db)?
        }
        None => false,
    };
    drop(db);
    if !current {
        let blocked = Blocked::new(
            Cause::Unauthorized,
            &payload.path,
            Some(&payload.old_oid),
            format!("project:{}", sealed.child_project_id),
            format!(
                "Pin update {} sealed for this attempt was withdrawn or changed, its delivery receipt no longer proves {}, or the child's mapping or read share changed. Nothing was published; the parent's work is kept on its task branch.",
                sealed.operation_id, payload.delivered_oid
            ),
        );
        return Err(refuse(state, task, blocked).await);
    }
    let r = r.ok_or(AppError::Internal)?;
    // The transport source keeps every pin and the reviewed metadata of the
    // parent commit: a raw source with a changed pin never becomes the
    // candidate's input.
    let read = |commit: String| async move { links(state, repo, &commit).await };
    let (Some(start), Some(at_source)) = (
        read(parent_commit.clone()).await?,
        read(source_head.clone()).await?,
    ) else {
        return Err(unavailable("aq-git inventory"));
    };
    if let Err(violation) = judge(&start, None, &at_source, None) {
        let blocked = Blocked::new(
            Cause::PinConflict,
            &violation.path,
            violation.to.as_deref(),
            parent_source,
            violation.describe(&source_head),
        );
        return Err(refuse(state, task, blocked).await);
    }
    let child = Repository {
        id: payload.child_repository_id,
        generation: payload.child_binding_generation,
    };
    let parent = custody::Parent {
        project: r.parent_project_id,
        task,
        repository: repo,
        commit: &parent_commit,
    };
    let receipt = match custody::delivered_receipt(
        state,
        parent,
        (&payload.path, &payload.modules_blob_oid),
        sealed.child_project_id,
        child,
        &payload.delivered_oid,
    )
    .await
    {
        Ok(receipt) => receipt,
        Err(AppError::Conflict(_)) => {
            let blocked = Blocked::new(
                Cause::DeliveryUnverified,
                &payload.path,
                Some(&payload.delivered_oid),
                format!("repository:{}", child.id),
                format!(
                    "The child's retained delivered commit {} (repository {} generation {}) for parent commit {} is released or no longer held; AQ prepares it again with the next parent attempt. Nothing was published.",
                    payload.delivered_oid, child.id, child.generation, parent_commit
                ),
            );
            return Err(refuse(state, task, blocked).await);
        }
        Err(error) => return Err(error),
    };
    let pin = PinUpdate {
        parent_repository_id: payload.parent_repository_id,
        parent_commit: oid(&parent_commit),
        modules_blob_oid: oid(&payload.modules_blob_oid),
        path: payload.path.clone(),
        old_oid: oid(&payload.old_oid),
        child_repository_id: payload.child_repository_id,
        child_binding_generation: payload.child_binding_generation,
        delivered_oid: oid(&payload.delivered_oid),
        delivery_receipt_id: receipt,
    };
    let candidate_id = operation(&sealed, &source_head);
    let source_retention =
        (source_head != parent_commit).then(|| source_operation(&sealed, &source_head));
    let now = (state.clock)().timestamp_millis();
    sqlx::query(
        "INSERT INTO submodule_pin_candidates(report_id,attempt_id,parent_task_id,pin_operation_id,
           candidate_id,source_retention_id,parent_repository_id,parent_binding_generation,
           parent_commit,source_head,retention_receipt_id,delivery_receipt_id,pin_update,created_at_ms)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14) ON CONFLICT(report_id) DO NOTHING",
    )
    .bind(report)
    .bind(attempt)
    .bind(task)
    .bind(sealed.operation_id)
    .bind(candidate_id)
    .bind(source_retention)
    .bind(repo.id)
    .bind(repo.generation as i64)
    .bind(&parent_commit)
    .bind(&source_head)
    .bind(receipt)
    .bind(payload.delivery_receipt_id)
    .bind(serde_json::to_value(&pin).map_err(|_| AppError::Internal)?)
    .bind(now)
    .execute(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    let mut db = state.store.pool.acquire().await.map_err(crate::error::db)?;
    let stored = recorded(&mut db, report)
        .await
        .map_err(crate::error::db)?
        .ok_or(AppError::Internal)?;
    drop(db);
    // An interrupted earlier creation keeps its original inputs.
    let pin: PinUpdate =
        serde_json::from_value(stored.pin_update.clone()).map_err(|_| AppError::Internal)?;
    if stored.candidate_id != candidate_id
        || stored.source_retention_id != source_retention
        || stored.source_head != source_head
        || stored.parent_commit != parent_commit
    {
        return Err(AppError::Conflict(
            "the result names another source than its recorded pin candidate".into(),
        ));
    }
    let rt = state
        .source_retention
        .as_ref()
        .ok_or_else(|| unavailable("aq-git"))?;
    let git = SocketGit::new(&rt.config.git_socket);
    let target = GitTarget {
        repository_id: repo.id,
        binding_generation: repo.generation,
    };
    if let Some(retention) = source_retention
        && let Err(error) = git.retain_source(&target, retention, &source_head).await
    {
        let blocked = failure(&sealed, parent_source.clone(), &error)?;
        return Err(refuse(state, task, blocked).await);
    }
    let message = format!(
        "AQ: submodule pin update {}\n\nAuthorized pin update {} moves `{}` from {} to {}.\nChild delivery {} retained by receipt {}.",
        payload.path,
        sealed.operation_id,
        payload.path,
        payload.old_oid,
        payload.delivered_oid,
        payload.delivery_receipt_id,
        pin.delivery_receipt_id
    );
    let created = git
        .create_pin_candidate(
            &target,
            candidate_id,
            (
                &parent_commit,
                source_retention.map(|handle| (source_head.as_str(), handle)),
            ),
            &pin,
            &message,
        )
        .await;
    let head = match created {
        Ok(head) => head,
        Err(error) => {
            let blocked = failure(&sealed, parent_source, &error)?;
            return Err(refuse(state, task, blocked).await);
        }
    };
    verify(state, repo, (&at_source, &source_head), &head, &sealed).await?;
    sqlx::query(
        "UPDATE submodule_pin_candidates SET candidate_head=$2, completed_at_ms=$3
         WHERE report_id=$1 AND candidate_head IS NULL",
    )
    .bind(report)
    .bind(&head)
    .bind((state.clock)().timestamp_millis())
    .execute(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    tracing::info!(%report, %attempt, candidate = %candidate_id, %head, source = %source_head, "submodule pin candidate ready");
    Ok(Some(Prepared {
        candidate_id,
        source_head,
        head,
    }))
}

/// The candidate records exactly C at the path, keeps the metadata and every
/// other pin of the source, and contains the source.
async fn verify(
    state: &AppState,
    repo: Repository,
    (at_source, source): (&super::Links, &str),
    head: &str,
    sealed: &Sealed,
) -> Result<(), AppError> {
    let at_candidate = links(state, repo, head)
        .await?
        .ok_or_else(|| unavailable("aq-git inventory"))?;
    let p: &Payload = &sealed.payload;
    let exact = judge(at_source, None, &at_candidate, Some(p)).is_ok()
        && at_candidate.gitlinks.get(&p.path) == Some(&p.delivered_oid)
        && at_candidate.modules.as_deref() == Some(p.modules_blob_oid.as_str());
    let rt = state
        .source_retention
        .as_ref()
        .ok_or_else(|| unavailable("aq-git"))?;
    let contained = aq_delivery::offer_source::read(
        &rt.config.git_socket,
        repo,
        "contains",
        json!({"ancestor":{"algorithm":"sha1","hex":source},"descendant":{"algorithm":"sha1","hex":head}}),
    )
    .await
    .map_err(|_| unavailable("aq-git contains"))?;
    if !exact || contained["contains"] != true {
        tracing::error!(%head, %source, "aq-git pin candidate is not the authorized transition");
        return Err(AppError::Conflict(
            "the pin candidate is not exactly the authorized transition".into(),
        ));
    }
    Ok(())
}

/// Bind the checked candidate as the result's head under the result lock.
/// A delivery result then publishes, checks and settles the candidate, not
/// the transport source; the source receipt stays recorded. A pin-only
/// result without a pushed or retained source still gets its row, so an
/// unchanged parent source never turns the authorized update into a no-op.
pub(crate) async fn bind_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    state: &AppState,
    report: Uuid,
) -> Result<(), AppError> {
    if !super::tables(state) || !tables(state) {
        return Ok(());
    }
    let Some(record) = recorded(tx, report).await.map_err(crate::error::db)? else {
        return Ok(());
    };
    let Some(head) = record.candidate_head else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO delivery_pushed_results(report_id,attempt_id,task_ref,head)
         SELECT $1,$2,g.task_ref,$3 FROM delivery_git_grants g WHERE g.attempt_id=$2
         ON CONFLICT(report_id) DO UPDATE SET head=EXCLUDED.head
         WHERE delivery_pushed_results.head=$4 AND delivery_pushed_results.attempt_id=$2",
    )
    .bind(report)
    .bind(record.attempt_id)
    .bind(&head)
    .bind(&record.source_head)
    .execute(&mut **tx)
    .await
    .map_err(crate::error::db)?;
    Ok(())
}

/// Git submodules M9b, central automatic candidate path: the authorized
/// transition for a candidate of `attempt`'s result built on `base` (the
/// lineage base, or the observed head after the target moved). Authority,
/// the protected delivery proof and the child's retention receipt are
/// rechecked. When `base` is not the sealed parent commit, the transition
/// is rebuilt for it only if it still records the expected old pin with the
/// reviewed metadata; `None` when it already records C or the attempt sealed
/// no transition. `Err` holds the result with recorded evidence.
pub(crate) async fn for_base(
    state: &AppState,
    attempt: Uuid,
    task: Uuid,
    base: &str,
) -> Result<Option<PinUpdate>, String> {
    if !super::tables(state) || !tables(state) {
        return Ok(None);
    }
    let held = |why: &str| format!("the pin candidate could not be prepared ({why}); held");
    let mut db = state
        .store
        .pool
        .acquire()
        .await
        .map_err(|_| held("database"))?;
    let Some(sealed) = sealed(&mut db, attempt).await.map_err(|_| held("plan"))? else {
        return Ok(None);
    };
    let payload = &sealed.payload;
    let r = load(&mut db, task).await.map_err(|_| held("database"))?;
    let current = match &r {
        Some(r) => {
            current_locked(&mut db, task, &sealed, &payload.parent_commit)
                .await
                .map_err(|_| held("database"))?
                && super::rights_current(&mut db, r)
                    .await
                    .map_err(|_| held("database"))?
        }
        None => false,
    };
    drop(db);
    let refuse_with = |cause, source: String, action: String| {
        let blocked = Blocked::new(
            cause,
            &payload.path,
            Some(&payload.old_oid),
            source,
            action.clone(),
        );
        async move {
            record_refusal(state, task, &blocked).await;
            action
        }
    };
    let Some(r) = r.filter(|_| current) else {
        return Err(refuse_with(
            Cause::Unauthorized,
            format!("project:{}", sealed.child_project_id),
            format!(
                "Pin update {} was withdrawn or changed, its delivery receipt no longer proves {}, or the child's mapping or read share changed; the result is held unpublished.",
                sealed.operation_id, payload.delivered_oid
            ),
        )
        .await);
    };
    let repo = Repository {
        id: payload.parent_repository_id,
        generation: sealed.parent_binding_generation,
    };
    if base != payload.parent_commit {
        let at_base = links(state, repo, base)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| held("aq-git inventory"))?;
        match at_base.gitlinks.get(&payload.path).map(String::as_str) {
            Some(pin) if pin == payload.delivered_oid => return Ok(None),
            Some(pin)
                if pin == payload.old_oid
                    && at_base.modules.as_deref() == Some(payload.modules_blob_oid.as_str()) => {}
            observed => {
                return Err(refuse_with(
                    Cause::PinConflict,
                    format!("repository:{}@{base}", repo.id),
                    format!(
                        "Protected main {base} records {} at `{}` (with .gitmodules {}), not the expected old pin {} with the reviewed metadata; review the conflicting main change. Both pins are kept and nothing was published.",
                        observed.unwrap_or("no pin"),
                        payload.path,
                        at_base.modules.as_deref().unwrap_or("absent"),
                        payload.old_oid
                    ),
                )
                .await);
            }
        }
    }
    let child = Repository {
        id: payload.child_repository_id,
        generation: payload.child_binding_generation,
    };
    let parent = custody::Parent {
        project: r.parent_project_id,
        task,
        repository: repo,
        commit: &payload.parent_commit,
    };
    let receipt = custody::delivered_receipt(
        state,
        parent,
        (&payload.path, &payload.modules_blob_oid),
        sealed.child_project_id,
        child,
        &payload.delivered_oid,
    )
    .await;
    let receipt = match receipt {
        Ok(receipt) => receipt,
        Err(AppError::Conflict(_)) => {
            return Err(refuse_with(
                Cause::DeliveryUnverified,
                format!("repository:{}", child.id),
                format!(
                    "The child's retained delivered commit {} is released or no longer held; the result is held unpublished.",
                    payload.delivered_oid
                ),
            )
            .await);
        }
        Err(_) => return Err(held("child retention")),
    };
    Ok(Some(PinUpdate {
        parent_repository_id: payload.parent_repository_id,
        parent_commit: oid(base),
        modules_blob_oid: oid(&payload.modules_blob_oid),
        path: payload.path.clone(),
        old_oid: oid(&payload.old_oid),
        child_repository_id: payload.child_repository_id,
        child_binding_generation: payload.child_binding_generation,
        delivered_oid: oid(&payload.delivered_oid),
        delivery_receipt_id: receipt,
    }))
}
