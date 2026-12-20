//! Git LFS L9: restart-safe LFS checkpoint acceptance.
//!
//! The native worker retains a candidate range's LFS objects before it pushes
//! the task ref, so a range is admissible when its head is the current task
//! ref or the exact checkpoint of a retained staged candidate transfer of the
//! same attempt, repository and binding generation. Inbound bytes stay
//! pending in the trusted peer until the full range, size and SHA-256 verify;
//! the custody receipt is recorded only once nothing in the range is missing.
//! One checkpoint operation has one receipt, whatever the terminal report ID.
<<<<<<< HEAD
=======
//!
//! With the registered aq-git (`git.lfs.source_exchange: "verified_range_v1"`)
//! the range is staged as a Git bundle first and verified by aq-git's
//! candidate exchange instead; see [`exchange`].
>>>>>>> refs/remotes/central/main
use super::*;
use crate::{
    execution::profiled::Status, source_retention::lfs as custody, worker_api::AuthenticatedNode,
};
use axum::{
    body::Body,
    extract::Query,
    routing::{post, put},
};
use futures_util::StreamExt;
use sha2::{Digest as _, Sha256};

pub(crate) mod exchange;

pub(in super::super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/git/grants/{attempt}/workspaces/lfs/{repository}/checkpoint",
            post(negotiate),
        )
        .route(
            "/v1/git/grants/{attempt}/workspaces/lfs/{repository}/checkpoint/bundle",
            put(exchange::stage),
        )
        .route(
            "/v1/git/grants/{attempt}/workspaces/lfs/{repository}/checkpoint/{digest}",
            put(upload),
        )
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    operation_id: Uuid,
    binding_generation: u64,
    base: String,
    head: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    operation_id: Uuid,
    binding_generation: u64,
    base: String,
    head: String,
    size: u64,
}

#[derive(Eq, PartialEq)]
struct Authority {
    repo: Repository,
    checkpoint: lfs::Checkpoint,
    /// The attempt's primary branch, whose push may also name its try ref.
    primary: bool,
}

/// The primary's frozen repository and binding generation.
async fn primary_source(db: &mut PgConnection, attempt: Uuid) -> Result<(Uuid, u64), AppError> {
    let source: Option<Value> = sqlx::query_scalar(
        "SELECT execution_spec->'source' FROM profiled_launches WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(db)
    .await
    .map_err(crate::error::db)?;
    let source = source.ok_or_else(unauthorized)?;
    let repository =
        serde_json::from_value(source["repository_id"].clone()).map_err(|_| stale())?;
    let generation = source["repository_binding_generation"]
        .as_u64()
        .ok_or_else(stale)?;
    Ok((repository, generation))
}

async fn primary_grant(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    attempt: Uuid,
    node: &AuthenticatedNode,
    repository: Uuid,
) -> Result<GitGrant, AppError> {
    aq_delivery::git_grant::live(&mut **tx, attempt, node.id())
        .await
        .map_err(crate::error::db)?
        .filter(|g| g.repository_id == repository)
        .ok_or_else(unauthorized)
}

/// The checkout a primary attempt started from: the prepared return, the
/// existing task branch, or the frozen base.
fn primary_start<'a>(plan: &'a Plan, grant: &'a GitGrant) -> &'a str {
    plan.returned
        .as_ref()
        .map(|r| r.checkout_head.as_str())
        .or(grant.lease.as_deref())
        .unwrap_or(&grant.base)
}

/// The primary's frozen repository and binding generation.
async fn primary_source(db: &mut PgConnection, attempt: Uuid) -> Result<(Uuid, u64), AppError> {
    let source: Option<Value> = sqlx::query_scalar(
        "SELECT execution_spec->'source' FROM profiled_launches WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(db)
    .await
    .map_err(crate::error::db)?;
    let source = source.ok_or_else(unauthorized)?;
    let repository =
        serde_json::from_value(source["repository_id"].clone()).map_err(|_| stale())?;
    let generation = source["repository_binding_generation"]
        .as_u64()
        .ok_or_else(stale)?;
    Ok((repository, generation))
}

async fn primary_grant(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    attempt: Uuid,
    node: &AuthenticatedNode,
    repository: Uuid,
) -> Result<GitGrant, AppError> {
    aq_delivery::git_grant::live(&mut **tx, attempt, node.id())
        .await
        .map_err(crate::error::db)?
        .filter(|g| g.repository_id == repository)
        .ok_or_else(unauthorized)
}

/// The checkout a primary attempt started from: the prepared return, the
/// existing task branch, or the frozen base.
fn primary_start<'a>(plan: &'a Plan, grant: &'a GitGrant) -> &'a str {
    plan.returned
        .as_ref()
        .map(|r| r.checkout_head.as_str())
        .or(grant.lease.as_deref())
        .unwrap_or(&grant.base)
}

impl Authority {
    async fn locked(
        state: &AppState,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        node: &AuthenticatedNode,
        attempt: Uuid,
        repository: Uuid,
        request: &Range,
    ) -> Result<Self, AppError> {
        crate::worker_api::lock_current_node(tx, node).await?;
        let plan = fence_locked(state, tx, attempt, node.id()).await?;
        let row: Value = sqlx::query_scalar(
            "SELECT state FROM profiled_authority_hot WHERE attempt_id=$1 FOR SHARE",
        )
        .bind(attempt)
        .fetch_one(&mut **tx)
        .await
        .map_err(crate::error::db)?;
        let hot: aq_profiled_state::hot::HotState =
            serde_json::from_value(row).map_err(|_| stale())?;
        let now = u64::try_from((state.clock)().timestamp_millis()).map_err(|_| stale())?;
        if hot.revoked
            || hot.cancellation_id.is_some()
            || !match hot.status {
                Status::Granted => hot
                    .grant
                    .as_ref()
                    .is_some_and(|grant| now < grant.expires_at_ms),
                Status::Finished => hot.stop.known_stopped(),
                _ => false,
            }
        {
            return Err(unauthorized());
        }
        let descriptor = plan.manifests().find(|l| {
            l.repository_id == repository
                && l.binding_generation == request.binding_generation
                && l.checkout_head == request.base
        });
<<<<<<< HEAD
        let reference = match descriptor {
            Some(d) if plan.primary_lfs_v1.as_ref() == Some(d) => {
                primary_grant(tx, attempt, node, repository).await?.task_ref
            }
            Some(descriptor) => {
                let (&project, _) = plan
                    .siblings
                    .iter()
                    .find(|(_, e)| e.lfs_v1.as_ref() == Some(descriptor))
                    .ok_or_else(stale)?;
                // A read-only source, including a pinned child, is never a
                // parent edit: only its own writable grant names a range.
                let grant = live_grant_locked(tx, attempt, node.id(), project)
                    .await
                    .map_err(crate::error::db)?
                    .ok_or_else(unauthorized)?;
                if grant.access != "write" || grant.checkout_head != descriptor.checkout_head {
                    return Err(unauthorized());
                }
                grant.grant.task_ref
            }
=======
        let (reference, primary) = match descriptor {
            Some(d) if plan.primary_lfs_v1.as_ref() == Some(d) => (
                primary_grant(tx, attempt, node, repository).await?.task_ref,
                true,
            ),
            Some(descriptor) => {
                let (&project, _) = plan
                    .siblings
                    .iter()
                    .find(|(_, e)| e.lfs_v1.as_ref() == Some(descriptor))
                    .ok_or_else(stale)?;
                // A read-only source, including a pinned child, is never a
                // parent edit: only its own writable grant names a range.
                let grant = live_grant_locked(tx, attempt, node.id(), project)
                    .await
                    .map_err(crate::error::db)?
                    .ok_or_else(unauthorized)?;
                if grant.access != "write" || grant.checkout_head != descriptor.checkout_head {
                    return Err(unauthorized());
                }
                (grant.grant.task_ref, false)
            }
>>>>>>> refs/remotes/central/main
            // A first LFS addition on a plain primary branch: the frozen
            // primary source and its live Git grant are the authority.
            None if plan.primary_lfs_v1.is_none() => {
                let grant = primary_grant(tx, attempt, node, repository).await?;
                let frozen = primary_source(tx, attempt).await?;
                if frozen != (repository, request.binding_generation)
                    || primary_start(&plan, &grant) != request.base
                {
                    return Err(unauthorized());
                }
<<<<<<< HEAD
                grant.task_ref
=======
                (grant.task_ref, true)
>>>>>>> refs/remotes/central/main
            }
            None => return Err(unauthorized()),
        };
        Ok(Self {
            repo: Repository {
                id: repository,
                generation: request.binding_generation,
            },
            checkpoint: lfs::Checkpoint {
                attempt_id: attempt,
                operation_id: request.operation_id,
                task_ref: reference,
                base: request.base.clone(),
                head: request.head.clone(),
            },
            primary,
        })
    }

    /// The current range authority and, when the task ref has not advanced
    /// yet, the retained staged candidate that carries `head` centrally.
    async fn observe(
        state: &AppState,
        node: &AuthenticatedNode,
        attempt: Uuid,
        repository: Uuid,
        range: &Range,
    ) -> Result<(Self, Option<Uuid>), AppError> {
        if range.operation_id.is_nil() || !hex40(&range.base) || !hex40(&range.head) {
            return Err(AppError::BadRequest("invalid LFS checkpoint range".into()));
        }
        let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
        let authority = Self::locked(state, &mut tx, node, attempt, repository, range).await?;
        tx.commit().await.map_err(crate::error::db)?;
        let target = GitTarget {
            repository_id: authority.repo.id,
            binding_generation: authority.repo.generation,
        };
        let head = git(state)?
            .show_ref(&target, &authority.checkpoint.task_ref)
            .await
            .map_err(|_| unavailable())?;
        let candidate = if head.as_deref() == Some(&range.head) {
            None
        } else {
            Some(staged(state, node, &authority).await?.ok_or_else(stale)?)
        };
        if !aq_delivery::main_sync::commit_contains(
            command_socket(state)?,
            &target,
            &range.base,
            &range.head,
        )
        .await
        .map_err(|_| unavailable())?
        {
            return Err(stale());
        }
        Ok((authority, candidate))
    }

    async fn coverage(&self, state: &AppState) -> Result<lfs::Coverage, AppError> {
<<<<<<< HEAD
        lfs::coverage(command_socket(state)?, self.repo, &self.checkpoint)
            .await
            .map_err(|_| unavailable())
=======
        match lfs::coverage(command_socket(state)?, self.repo, &self.checkpoint).await {
            Ok(coverage) => Ok(coverage),
            Err(lfs::CoverageError::GenerationChanged) => Err(generation_problem(self)),
            Err(_) => Err(unavailable()),
        }
    }

    fn receipt<'a>(
        &'a self,
        candidate: Option<Uuid>,
        objects: &'a [lfs::ObjectId],
    ) -> custody::Receipt<'a> {
        custody::Receipt {
            attempt_id: self.checkpoint.attempt_id,
            repository_id: self.repo.id,
            binding_generation: self.repo.generation,
            head: &self.checkpoint.head,
            source: custody::Source::Checkpoint {
                operation_id: self.checkpoint.operation_id,
                task_ref: &self.checkpoint.task_ref,
                base: &self.checkpoint.base,
                candidate,
            },
            objects,
        }
>>>>>>> refs/remotes/central/main
    }

    fn receipt<'a>(
        &'a self,
        candidate: Option<Uuid>,
        objects: &'a [lfs::ObjectId],
    ) -> custody::Receipt<'a> {
        custody::Receipt {
            attempt_id: self.checkpoint.attempt_id,
            repository_id: self.repo.id,
            binding_generation: self.repo.generation,
            head: &self.checkpoint.head,
            source: custody::Source::Checkpoint {
                operation_id: self.checkpoint.operation_id,
                task_ref: &self.checkpoint.task_ref,
                base: &self.checkpoint.base,
                candidate,
            },
            objects,
        }
    }
}

/// The retained source transfer of this attempt whose verified Git import
/// is exactly the candidate head: Git accepted the range before the ref.
async fn staged(
    state: &AppState,
    node: &AuthenticatedNode,
    authority: &Authority,
) -> Result<Option<Uuid>, AppError> {
    sqlx::query_scalar(
        "SELECT import_operation_id FROM source_transfers
         WHERE attempt_id=$1 AND node_id=$2 AND repository_id=$3 AND state='retained'
           AND receipt IS NOT NULL AND manifest#>>'{checkpoint,hex}'=$4
           AND manifest#>>'{source,binding_generation}'=$5
         ORDER BY created_at,transfer_id LIMIT 1",
    )
    .bind(authority.checkpoint.attempt_id)
    .bind(node.id())
    .bind(authority.repo.id)
    .bind(&authority.checkpoint.head)
    .bind(authority.repo.generation.to_string())
    .fetch_optional(&state.store.pool)
    .await
    .map_err(crate::error::db)
}

fn now(state: &AppState) -> Result<u64, AppError> {
    u64::try_from((state.clock)().timestamp_millis()).map_err(|_| stale())
}

<<<<<<< HEAD
fn missing_problem(authority: &Authority, object: &lfs::ObjectId) -> AppError {
    AppError::WorkspaceSource(format!(
        "Repository {} binding generation {} checkpoint {}..{} is missing LFS SHA-256 {} ({} bytes). Complete the authenticated transfer for operation {} and retry.",
=======
/// A range object central storage does not hold verified, with the peer's
/// cause, the exact source identity and the next action. The receipt and
/// the pushed work are kept.
fn missing_problem(authority: &Authority, object: &lfs::ObjectId, cause: lfs::Cause) -> AppError {
    let (what, next) = match cause {
        lfs::Cause::Missing => (
            "is missing from central storage",
            "Complete the authenticated transfer for this operation and retry",
        ),
        lfs::Cause::Corrupt => (
            "failed size or SHA-256 verification in central storage",
            "Upload verified bytes through the authenticated transfer for this operation and retry",
        ),
        lfs::Cause::Denied => (
            "is not readable with the repository's central credential profile",
            "Restore the repository's central LFS access, then retry",
        ),
    };
    AppError::WorkspaceSource(format!(
        "Repository {} binding generation {} checkpoint {}..{}: LFS SHA-256 {} ({} bytes) {what}. Checkpoint operation {} keeps its receipt and the pushed work. {next}.",
>>>>>>> refs/remotes/central/main
        authority.repo.id,
        authority.repo.generation,
        authority.checkpoint.base,
        authority.checkpoint.head,
        object.sha256,
        object.size,
        authority.checkpoint.operation_id
    ))
}

<<<<<<< HEAD
=======
/// The repository's central binding moved past the generation this range
/// was recorded under; no object of it is accepted or acknowledged.
fn generation_problem(authority: &Authority) -> AppError {
    AppError::WorkspaceSource(format!(
        "Repository {} binding generation {} is no longer the central binding for checkpoint {}..{}. Checkpoint operation {} keeps its receipt and the pushed work. Continue under the repository's current binding.",
        authority.repo.id,
        authority.repo.generation,
        authority.checkpoint.base,
        authority.checkpoint.head,
        authority.checkpoint.operation_id
    ))
}

>>>>>>> refs/remotes/central/main
/// Read the range coverage after `fence` and, when nothing is missing,
/// record the receipt. A missing object refuses with the exact identity.
async fn require_covered(
    state: &AppState,
    authority: &Authority,
    candidate: Option<Uuid>,
    tx: Option<&mut sqlx::Transaction<'_, sqlx::Postgres>>,
<<<<<<< HEAD
) -> Result<custody::Recorded, AppError> {
    let fence = custody::fence(&state.store.pool).await?;
    let coverage = authority.coverage(state).await?;
    if let Some(object) = coverage.missing.first() {
        return Err(missing_problem(authority, object));
    }
    let receipt = authority.receipt(candidate, &coverage.objects);
    match tx {
        Some(tx) => receipt.record_in(tx, fence, now(state)?).await,
        None => receipt.record(&state.store.pool, fence, now(state)?).await,
    }
=======
) -> Result<(), AppError> {
    if registered::source_exchange(state).await {
        return exchange::covered(state, authority, tx).await;
    }
    let fence = custody::fence(&state.store.pool).await?;
    let coverage = authority.coverage(state).await?;
    if let Some(object) = coverage.missing.first() {
        return Err(missing_problem(authority, object, coverage.cause(object)));
    }
    let receipt = authority.receipt(candidate, &coverage.objects);
    match tx {
        Some(tx) => receipt.record_in(tx, fence, now(state)?).await?,
        None => {
            receipt
                .record(&state.store.pool, fence, now(state)?)
                .await?
        }
    };
    Ok(())
>>>>>>> refs/remotes/central/main
}

/// A sibling result head is also a resume receipt. Gate it on the same
/// checkpoint exchange as a primary result before recording the head.
pub(crate) async fn require_workspace(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    node: &AuthenticatedNode,
    attempt: Uuid,
    workspace: &WorkspaceGrant,
    operation: Option<Uuid>,
    head: &str,
) -> Result<(), AppError> {
    let plan = stored(tx, attempt).await?;
    if plan
        .siblings
        .get(&workspace.project_id)
        .is_none_or(|ext| ext.lfs_v1.is_none())
    {
        return Ok(());
    }
    let operation_id = operation.filter(|id| !id.is_nil()).ok_or_else(|| {
        AppError::BadRequest("LFS workspace result requires its checkpoint operation".into())
    })?;
    let range = Range {
        operation_id,
        binding_generation: workspace.binding_generation,
        base: workspace.checkout_head.clone(),
        head: head.into(),
    };
    let authority = Authority::locked(
        state,
        tx,
        node,
        attempt,
        workspace.grant.repository_id,
        &range,
    )
    .await?;
    require_covered(state, &authority, None, Some(tx)).await?;
    Ok(())
}

async fn negotiate(
    State(state): State<AppState>,
    Path((attempt, repository)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(range): Json<Range>,
) -> Result<Json<Value>, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
<<<<<<< HEAD
=======
    if registered::source_exchange(&state).await {
        return exchange::negotiate(&state, &node, (attempt, repository), &range).await;
    }
>>>>>>> refs/remotes/central/main
    let (authority, candidate) =
        Authority::observe(&state, &node, attempt, repository, &range).await?;
    let fence = custody::fence(&state.store.pool).await?;
    let coverage = authority.coverage(&state).await?;
    if Authority::observe(&state, &node, attempt, repository, &range)
        .await?
        .0
        != authority
    {
        return Err(stale());
    }
    // A restart after the peer committed every object but before the receipt
    // was recorded converges here: nothing is missing, one receipt is written.
    if coverage.missing.is_empty() {
        authority
            .receipt(candidate, &coverage.objects)
            .record(&state.store.pool, fence, now(&state)?)
            .await?;
    }
    Ok(Json(json!({"missing":coverage.missing})))
}

async fn upload(
    State(state): State<AppState>,
    Path((attempt, repository, sha256)): Path<(Uuid, Uuid, String)>,
    Query(request): Query<Write>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<lfs::ObjectId>, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
    let range = &Range {
        operation_id: request.operation_id,
        binding_generation: request.binding_generation,
        base: request.base,
        head: request.head,
    };
<<<<<<< HEAD
=======
    if registered::source_exchange(&state).await {
        let object = (sha256, request.size);
        return exchange::upload(&state, &node, (attempt, repository), range, object, body).await;
    }
>>>>>>> refs/remotes/central/main
    let (authority, candidate) =
        Authority::observe(&state, &node, attempt, repository, range).await?;
    let wanted = lfs::ObjectId {
        sha256,
        size: request.size,
    };
    let coverage = authority.coverage(&state).await?;
    if !coverage.missing.contains(&wanted) {
        // Only an object of this exact range is accepted. One the peer
        // already holds verified is a replay after a lost response (or bytes
        // another consumer retained): nothing is read or committed again.
        if !coverage.objects.contains(&wanted) {
            return Err(unauthorized());
        }
        if Authority::observe(&state, &node, attempt, repository, range)
            .await?
            .0
            != authority
        {
            return Err(stale());
        }
        if coverage.missing.is_empty() {
            require_covered(&state, &authority, candidate, None).await?;
        }
        return Ok(Json(wanted));
    }
    let mut peer = lfs::Upload::begin(
        command_socket(&state)?,
        authority.repo,
        &authority.checkpoint,
        wanted.clone(),
    )
    .await
    .map_err(|_| unavailable())?;
    let mut body = body.into_data_stream();
    let mut left = request.size;
    let mut hasher = Sha256::new();
    let invalid = || AppError::BadRequest("LFS upload failed size or SHA-256 verification".into());
    while let Some(chunk) = tokio::time::timeout(lfs::OBJECT_IDLE, body.next())
        .await
        .map_err(|_| invalid())?
    {
        let chunk = chunk.map_err(|_| invalid())?;
        left = left.checked_sub(chunk.len() as u64).ok_or_else(invalid)?;
        hasher.update(&chunk);
        peer.chunk(&chunk).await.map_err(|_| unavailable())?;
    }
    if left != 0 || format!("{:x}", hasher.finalize()) != wanted.sha256 {
        return Err(invalid());
    }
    if Authority::observe(&state, &node, attempt, repository, range)
        .await?
        .0
        != authority
    {
        return Err(stale());
    }
    let verified = peer.finish().await.map_err(|_| unavailable())?;
    let (current, candidate) =
        Authority::observe(&state, &node, attempt, repository, range).await?;
    if current != authority {
        return Err(stale());
    }
    // The last missing object completes the range: record its receipt now.
    // Otherwise a later upload or missing-object request records it.
    match require_covered(&state, &authority, candidate, None).await {
        Ok(_) | Err(AppError::WorkspaceSource(_)) => Ok(Json(verified)),
        Err(error) => Err(error),
    }
}

/// The normal result writer retains its existing receipt identity and can
/// only cover a range once the trusted peer verifies its LFS content. The
/// checkpoint receipt is found by its exact range, so a staged candidate
/// bound to its original checkpoint operation is acknowledged whatever the
/// terminal report and operation IDs are. Before the parent is
/// acknowledged, every LFS inventory its plan admitted (read-only siblings
/// and pinned children included) is confirmed central and retained.
pub(crate) async fn require_complete(
    state: &AppState,
    node: &AuthenticatedNode,
    report: &aq_admission::transport::ResultReport,
    headers: &HeaderMap,
) -> Result<(), AppError> {
    require_pushed(
        state,
        node,
        (
            report.binding.attempt_id,
            report.report_id,
            report.operation_id,
        ),
        headers,
    )
    .await
}

<<<<<<< HEAD
/// [`require_complete`] for the attempt, report and operation IDs of a
/// result report.
pub(crate) async fn require_pushed(
    state: &AppState,
    node: &AuthenticatedNode,
=======
/// Judge the pushed head's gitlinks and `.gitmodules` against the start of
/// the attempt. Any pin edit, including the authorized one (which only
/// aq-git's pin candidate applies), refuses the result with precise
/// evidence; the pushed task branch is kept.
async fn require_pins(
    state: &AppState,
    attempt: Uuid,
    repo: Repository,
    (main, start): (&str, &str),
    head: &str,
) -> Result<(), AppError> {
    use super::super::submodules::pin_update;
    if head == start {
        return Ok(());
    }
    let Some(before) = links(state, repo, start).await? else {
        return Ok(());
    };
    let after = links(state, repo, head).await?.ok_or_else(stale)?;
    let main = if main != start {
        links(state, repo, main).await?
    } else {
        None
    };
    // Git submodules M9b: a pushed transport source never carries the pin
    // change, not even the sealed one. aq-git applies the authorized
    // transition in its trusted candidate built from this source.
    let Err(violation) = pin_update::judge(&before, main.as_ref(), &after, None) else {
        return Ok(());
    };
    let detail = violation.describe(head);
    let task: Option<Uuid> =
        sqlx::query_scalar("SELECT task_id FROM execution_attempts WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_optional(&state.store.pool)
            .await
            .map_err(crate::error::db)?;
    if let Some(task) = task
        && pin_update::tables(state)
    {
        let blocked = super::super::submodules::Blocked::new(
            super::super::submodules::Cause::PinConflict,
            &violation.path,
            violation.to.as_deref(),
            format!("repository:{}@{head}", repo.id),
            detail.clone(),
        );
        pin_update::record_refusal(state, task, &blocked).await;
    }
    tracing::warn!(%attempt, path = %violation.path, "parent result changes a submodule pin without authority");
    Err(AppError::WorkspaceSource(detail))
}

/// [`require_complete`] for the attempt, report and operation IDs of a
/// result report. A cancelled attempt gets the existing terminal
/// `execution cancelled` answer instead of an authority refusal, so its
/// worker stops retrying; the pushed work stays on the task ref.
pub(crate) async fn require_pushed(
    state: &AppState,
    node: &AuthenticatedNode,
    report: (Uuid, Uuid, Uuid),
    headers: &HeaderMap,
) -> Result<(), AppError> {
    match require_pushed_once(state, node, report, headers).await {
        Err(error) if cancelled(state, node, report.0).await? => {
            tracing::info!(attempt = %report.0, ?error, "LFS acknowledgement of a cancelled attempt");
            Err(AppError::ExecutionCancelled)
        }
        result => result,
    }
}

/// Whether the attempt was cancelled or released from its task.
async fn cancelled(
    state: &AppState,
    node: &AuthenticatedNode,
    attempt: Uuid,
) -> Result<bool, AppError> {
    let cancellation: Option<bool> = sqlx::query_scalar(
        "SELECT state->'cancellation_id' IS NOT NULL AND state->'cancellation_id'<>'null'::jsonb
         FROM profiled_authority_hot WHERE attempt_id=$1",
    )
    .bind(attempt)
    .fetch_optional(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    Ok(cancellation == Some(true)
        || aq_machine_control::attempt_released(&state.store.pool, attempt, node.id()).await)
}

async fn require_pushed_once(
    state: &AppState,
    node: &AuthenticatedNode,
>>>>>>> refs/remotes/central/main
    (attempt, report_id, report_operation): (Uuid, Uuid, Uuid),
    headers: &HeaderMap,
) -> Result<(), AppError> {
    use aq_delivery::git_grant::{Lookup, Pushed};
    let Some(Pushed::At(pushed)) = Pushed::from_headers(headers)
        .map_err(|_| AppError::BadRequest("invalid pushed ref headers".into()))?
    else {
        return Ok(());
    };
    let pool = &state.store.pool;
    let mut tx = pool.begin().await.map_err(crate::error::db)?;
    let plan = stored(&mut tx, attempt).await?;
    let recorded: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM profiled_result_reports WHERE attempt_id=$1 AND report_id=$2 AND operation_id=$3 AND node_id=$4)")
        .bind(attempt).bind(report_id).bind(report_operation).bind(node.id())
        .fetch_one(&mut *tx).await.map_err(crate::error::db)?;
    let frozen = if plan.primary_lfs_v1.is_none() {
        primary_source(&mut tx, attempt).await.ok()
    } else {
        None
    };
    tx.commit().await.map_err(crate::error::db)?;
    if recorded {
        return Ok(());
    }
    let lookup = aq_delivery::git_grant::lookup(pool, attempt, node.id())
        .await
        .map_err(crate::error::db)?;
    let Lookup::Granted(grant) = lookup else {
        return Ok(());
    };
    if grant.task_ref != pushed.reference {
        return Ok(());
    }
    let (repository, generation, base) = match (&plan.primary_lfs_v1, frozen) {
        (Some(d), _) => (
            d.repository_id,
            d.binding_generation,
            d.checkout_head.clone(),
        ),
        (None, Some((repository, generation))) if repository == grant.repository_id => (
            repository,
            generation,
            primary_start(&plan, &grant).to_owned(),
        ),
        (None, _) => return Ok(()),
    };
<<<<<<< HEAD
=======
    // Git submodules M9: a parent with children changes a gitlink only by
    // its authorized pin transition (or by adopting main's own value).
    if plan.pin_update.is_some() || plan.siblings.values().any(|s| s.submodule_v1.is_some()) {
        let start = primary_start(&plan, &grant).to_owned();
        let repo = Repository {
            id: repository,
            generation,
        };
        require_pins(state, attempt, repo, (&grant.base, &start), &pushed.head).await?;
    }
>>>>>>> refs/remotes/central/main
    let covered =
        custody::covering(pool, attempt, repository, generation, &base, &pushed.head).await?;
    // An ordinary primary without an LFS checkpoint keeps its legacy path.
    if plan.primary_lfs_v1.is_some() || covered.is_some() {
        let range = Range {
            operation_id: covered.unwrap_or(report_operation),
            binding_generation: generation,
            base,
            head: pushed.head,
        };
        let (authority, candidate) =
            Authority::observe(state, node, attempt, repository, &range).await?;
        require_covered(state, &authority, candidate, None).await?;
        if Authority::observe(state, node, attempt, repository, &range)
            .await?
            .0
            != authority
        {
            return Err(stale());
        }
    }
    if plan.manifests().next().is_some() {
        let mut tx = pool.begin().await.map_err(crate::error::db)?;
        crate::worker_api::lock_current_node(&mut tx, node).await?;
        let current = fence_locked(state, &mut tx, attempt, node.id()).await?;
        tx.commit().await.map_err(crate::error::db)?;
        if current != plan {
            return Err(stale());
        }
        plan.retain_inventories(state, attempt).await?;
    }
    Ok(())
}
