use super::*;
use crate::{execution::profiled::Status, worker_api::AuthenticatedNode};
use axum::{
    body::Body,
    extract::Query,
    routing::{post, put},
};
use futures_util::StreamExt;
use sha2::{Digest as _, Sha256};

pub(in super::super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/git/grants/{attempt}/workspaces/lfs/{repository}/checkpoint",
            post(negotiate),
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
        let descriptor = plan
            .manifests()
            .find(|l| {
                l.repository_id == repository
                    && l.binding_generation == request.binding_generation
                    && l.checkout_head == request.base
            })
            .ok_or_else(unauthorized)?;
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
        let reference = if plan.primary_lfs_v1.as_ref() == Some(descriptor) {
            aq_delivery::git_grant::live(&mut **tx, attempt, node.id())
                .await
                .map_err(crate::error::db)?
                .filter(|g| g.repository_id == repository)
                .ok_or_else(unauthorized)?
                .task_ref
        } else {
            let (&project, _) = plan
                .siblings
                .iter()
                .find(|(_, e)| e.lfs_v1.as_ref() == Some(descriptor))
                .ok_or_else(stale)?;
            let grant = live_grant_locked(tx, attempt, node.id(), project)
                .await
                .map_err(crate::error::db)?
                .ok_or_else(unauthorized)?;
            if grant.access != "write" || grant.checkout_head != descriptor.checkout_head {
                return Err(unauthorized());
            }
            grant.grant.task_ref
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
        })
    }

    async fn observe(
        state: &AppState,
        node: &AuthenticatedNode,
        attempt: Uuid,
        repository: Uuid,
        range: &Range,
    ) -> Result<Self, AppError> {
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
        if head.as_deref() != Some(&range.head)
            || !aq_delivery::main_sync::commit_contains(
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
        Ok(authority)
    }

    async fn missing(&self, state: &AppState) -> Result<Vec<lfs::ObjectId>, AppError> {
        lfs::missing(command_socket(state)?, self.repo, &self.checkpoint)
            .await
            .map_err(|_| unavailable())
    }
}

async fn require_no_missing(state: &AppState, authority: &Authority) -> Result<(), AppError> {
    if let Some(object) = authority.missing(state).await?.first() {
        return Err(AppError::WorkspaceSource(format!(
            "Repository {} checkpoint {}..{} is missing LFS SHA-256 {} ({} bytes). Complete the authenticated transfer for operation {} and retry.",
            authority.repo.id,
            authority.checkpoint.base,
            authority.checkpoint.head,
            object.sha256,
            object.size,
            authority.checkpoint.operation_id
        )));
    }
    Ok(())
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
    require_no_missing(state, &authority).await
}

async fn negotiate(
    State(state): State<AppState>,
    Path((attempt, repository)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(range): Json<Range>,
) -> Result<Json<Value>, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
    let authority = Authority::observe(&state, &node, attempt, repository, &range).await?;
    let missing = authority.missing(&state).await?;
    if Authority::observe(&state, &node, attempt, repository, &range).await? != authority {
        return Err(stale());
    }
    Ok(Json(json!({"missing":missing})))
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
    let authority = Authority::observe(&state, &node, attempt, repository, range).await?;
    let object = authority
        .missing(&state)
        .await?
        .into_iter()
        .find(|object| object.sha256 == sha256 && object.size == request.size)
        .ok_or_else(unauthorized)?;
    let mut peer = lfs::Upload::begin(
        command_socket(&state)?,
        authority.repo,
        &authority.checkpoint,
        object,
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
    if left != 0 || format!("{:x}", hasher.finalize()) != sha256 {
        return Err(invalid());
    }
    if Authority::observe(&state, &node, attempt, repository, range).await? != authority {
        return Err(stale());
    }
    let verified = peer.finish().await.map_err(|_| unavailable())?;
    if Authority::observe(&state, &node, attempt, repository, range).await? != authority {
        return Err(stale());
    }
    Ok(Json(verified))
}

/// The normal result writer retains its existing receipt identity and can
/// only cover a range once the trusted peer verifies its LFS content.
pub(crate) async fn require_complete(
    state: &AppState,
    node: &AuthenticatedNode,
    report: &aq_admission::transport::ResultReport,
    headers: &HeaderMap,
) -> Result<(), AppError> {
    use aq_delivery::git_grant::{Lookup, Pushed};
    let Some(Pushed::At(pushed)) = Pushed::from_headers(headers)
        .map_err(|_| AppError::BadRequest("invalid pushed ref headers".into()))?
    else {
        return Ok(());
    };
    let attempt = report.binding.attempt_id;
    let pool = &state.store.pool;
    let mut tx = pool.begin().await.map_err(crate::error::db)?;
    let plan = stored(&mut tx, attempt).await?;
    let Some(descriptor) = plan.primary_lfs_v1 else {
        return Ok(());
    };
    let recorded: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM profiled_result_reports WHERE attempt_id=$1 AND report_id=$2 AND operation_id=$3 AND node_id=$4)")
        .bind(attempt).bind(report.report_id).bind(report.operation_id).bind(node.id())
        .fetch_one(&mut *tx).await.map_err(crate::error::db)?;
    tx.commit().await.map_err(crate::error::db)?;
    if recorded {
        return Ok(());
    }
    let lookup = aq_delivery::git_grant::lookup(pool, attempt, node.id())
        .await
        .map_err(crate::error::db)?;
    if matches!(lookup, Lookup::Granted(grant) if grant.task_ref == pushed.reference) {
        let range = Range {
            operation_id: report.operation_id,
            binding_generation: descriptor.binding_generation,
            base: descriptor.checkout_head,
            head: pushed.head,
        };
        let authority =
            Authority::observe(state, node, attempt, descriptor.repository_id, &range).await?;
        require_no_missing(state, &authority).await?;
        if Authority::observe(state, node, attempt, descriptor.repository_id, &range).await?
            != authority
        {
            return Err(stale());
        }
    }
    Ok(())
}
