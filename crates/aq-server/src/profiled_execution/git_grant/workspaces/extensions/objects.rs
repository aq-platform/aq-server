use super::*;
use crate::{execution::profiled::Status, worker_api::AuthenticatedNode};
use axum::{body::Body, extract::Query};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::io;
use tokio::io::{AsyncReadExt, BufReader};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceBytes {
    pub cache: u64,
    pub checkout: u64,
}

fn identity(descriptor: &Lfs) -> Repository {
    Repository {
        id: descriptor.repository_id,
        generation: descriptor.binding_generation,
    }
}

fn problem(descriptor: &Lfs, entry: &Entry, cause: &str) -> String {
    format!(
        "Repository {} revision {}, path {:?}, LFS SHA-256 {}: {cause}. Restore access or verified content for this exact revision and recheck.",
        descriptor.repository_id, descriptor.checkout_head, entry.path, entry.sha256
    )
}

impl Plan {
    pub(crate) async fn verify_objects(&self, state: &AppState) -> Result<SourceBytes, AppError> {
        let mut bytes = SourceBytes::default();
        for descriptor in self.manifests() {
            let (_, m) = self.manifest(state, descriptor).await?;
            self.verify_inventory_objects(state, descriptor, &m).await?;
            // Each source has its own cache authority. Multiple copies of an
            // object in one checkout share cached bytes but each uses disk.
            let mut seen = BTreeSet::new();
            for entry in &m.entries {
                bytes.checkout = bytes.checkout.saturating_add(entry.size);
                if seen.insert(&entry.sha256) {
                    bytes.cache = bytes.cache.saturating_add(entry.size);
                }
            }
        }
        Ok(bytes)
    }

<<<<<<< HEAD
=======
    async fn verify_inventory_objects(
        &self,
        state: &AppState,
        descriptor: &Lfs,
        manifest: &Manifest,
    ) -> Result<(), AppError> {
        if let Some(scope) = self.asset_scopes.get(&descriptor.repository_id) {
            let mut objects = BTreeSet::new();
            for entry in &manifest.entries {
                if objects.insert(&entry.sha256) {
                    // aq-git verifies the durable file before emitting a raw stream header.
                    registered::open_object(state, descriptor, scope, None, entry)
                        .await
                        .map_err(|_| {
                            AppError::WorkspaceSource(problem(
                                descriptor,
                                entry,
                                "aq-git could not verify the retained object",
                            ))
                        })?;
                }
            }
        } else {
            // A registered aq-git always yields an asset scope; its absence
            // there is a stale plan, never a reason to ask a legacy command.
            if registered::available(state).await {
                return Err(stale());
            }
            let request = serde_json::to_value(descriptor).map_err(|_| AppError::Internal)?;
            let failure = lfs::check(command_socket(state)?, identity(descriptor), request)
                .await
                .map_err(|_| {
                    AppError::WorkspaceSource(problem(
                        descriptor,
                        &manifest.entries[0],
                        "central LFS verification unavailable",
                    ))
                })?;
            if let Some(failure) = failure {
                let entry = manifest
                    .entries
                    .iter()
                    .find(|e| e.sha256 == failure.sha256 && e.size == failure.size)
                    .ok_or_else(stale)?;
                return Err(AppError::WorkspaceSource(problem(
                    descriptor,
                    entry,
                    failure.cause.message(),
                )));
            }
        }
        Ok(())
    }

>>>>>>> refs/remotes/central/main
    /// Before a parent is acknowledged, confirm that central storage holds
    /// every object of each admitted inventory (base, read-only siblings and
    /// pinned children) and record one custody receipt per exact manifest.
    /// Verified bytes are reused; each source keeps its own receipt.
    pub(crate) async fn retain_inventories(
        &self,
        state: &AppState,
        attempt: Uuid,
    ) -> Result<(), AppError> {
        use crate::source_retention::lfs as custody;
        for descriptor in self.manifests() {
            let fence = custody::fence(&state.store.pool).await?;
<<<<<<< HEAD
            let (_, m) = manifest(state, descriptor).await?;
            let request = serde_json::to_value(descriptor).map_err(|_| AppError::Internal)?;
            let failure = lfs::check(command_socket(state)?, identity(descriptor), request)
                .await
                .map_err(|_| {
                    AppError::WorkspaceSource(problem(
                        descriptor,
                        &m.entries[0],
                        "central LFS verification unavailable",
                    ))
                })?;
            if let Some(failure) = failure {
                let entry = m
                    .entries
                    .iter()
                    .find(|e| e.sha256 == failure.sha256 && e.size == failure.size)
                    .ok_or_else(stale)?;
                return Err(AppError::WorkspaceSource(problem(
                    descriptor,
                    entry,
                    failure.cause.message(),
                )));
            }
=======
            let (_, m) = self.manifest(state, descriptor).await?;
            self.verify_inventory_objects(state, descriptor, &m).await?;
>>>>>>> refs/remotes/central/main
            let objects: Vec<lfs::ObjectId> = m
                .entries
                .iter()
                .map(|e| lfs::ObjectId {
                    sha256: e.sha256.clone(),
                    size: e.size,
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let now = u64::try_from((state.clock)().timestamp_millis()).map_err(|_| stale())?;
            custody::Receipt {
                attempt_id: attempt,
                repository_id: descriptor.repository_id,
                binding_generation: descriptor.binding_generation,
                head: &descriptor.checkout_head,
                source: custody::Source::Inventory {
                    manifest_sha256: &descriptor.manifest_sha256,
<<<<<<< HEAD
=======
                    manifest_size: descriptor.manifest_size,
>>>>>>> refs/remotes/central/main
                },
                objects: &objects,
            }
            .record(&state.store.pool, fence, now)
            .await?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct ObjectQuery {
    binding_generation: u64,
    checkout_head: String,
    size: u64,
}

pub(super) async fn current(
    state: &AppState,
    node: &AuthenticatedNode,
    attempt: Uuid,
) -> Result<Plan, AppError> {
    let plan = current_authority(state, node, attempt).await?;
    if let Some(returned) = &plan.returned {
        returned.verify(state).await?;
    }
    Ok(plan)
}

async fn current_authority(
    state: &AppState,
    node: &AuthenticatedNode,
    attempt: Uuid,
) -> Result<Plan, AppError> {
    let mut tx = state.store.pool.begin().await.map_err(crate::error::db)?;
    crate::worker_api::lock_current_node(&mut tx, node).await?;
    let plan = fence_locked(state, &mut tx, attempt, node.id()).await?;
    if !plan.has_resources() {
        return Err(unauthorized());
    }
    let (hot, binding, expiry): (Value, Value, i64) = sqlx::query_as(
        "SELECT h.state,l.launch_binding,l.offer_expires_at_ms
         FROM profiled_authority_hot h JOIN profiled_launches l USING (attempt_id)
         WHERE h.attempt_id=$1 FOR SHARE OF h,l",
    )
    .bind(attempt)
    .fetch_one(&mut *tx)
    .await
    .map_err(crate::error::db)?;
    let binding = serde_json::from_value(binding).map_err(|_| stale())?;
    let hot: aq_profiled_state::hot::HotState = serde_json::from_value(hot).map_err(|_| stale())?;
    hot.validate_against(&binding).map_err(|_| stale())?;
    let (start, deadline) = match hot.status {
        Status::Offered => (0, u64::try_from(expiry).map_err(|_| stale())?),
        Status::Preparing => {
            crate::profiled_execution::accepted_preparation::load_preparing_locked(
                state, &mut tx, node, &binding, &hot,
            )
            .await?
            .window()
        }
        Status::Granted => (0, hot.grant.ok_or_else(stale)?.expires_at_ms),
        _ => return Err(unauthorized()),
    };
    let now = u64::try_from((state.clock)().timestamp_millis()).map_err(|_| stale())?;
    if !(start..deadline).contains(&now) {
        return Err(unauthorized());
    }
    tx.commit().await.map_err(crate::error::db)?;
    Ok(plan)
}

pub(in super::super) async fn transfer(
    State(state): State<AppState>,
    Path((attempt, repository, sha256)): Path<(Uuid, Uuid, String)>,
    Query(request): Query<ObjectQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let node = crate::worker_api::authenticate_context(&state, &headers).await?;
    let plan = current(&state, &node, attempt).await?;
    let descriptor = plan
        .manifests()
        .find(|d| {
            d.repository_id == repository
                && d.binding_generation == request.binding_generation
                && d.checkout_head == request.checkout_head
        })
        .ok_or_else(unauthorized)?;
    if !digest(&sha256) {
        return Err(unauthorized());
    }
    let (_, m) = plan.manifest(&state, descriptor).await?;
    let entry = m
        .entries
        .iter()
        .find(|e| e.sha256 == sha256 && e.size == request.size);
    // An object outside the checkout's manifest is served only when a
    // retained checkpoint receipt of this task names it for a range ending
    // at (or before) this checkout: a reverted intermediate revision of the
    // retained history, read from central custody alone. That range read is
    // a legacy peer exchange; a registered aq-git serves only the exact
    // revision its handle retains.
    let scope = plan.asset_scopes.get(&repository);
    let retained = match (entry, scope) {
        (Some(_), _) => None,
        (None, Some(_)) => return Err(unauthorized()),
        (None, None) => Some(
            retained_range(&state, attempt, descriptor, &sha256, request.size)
                .await?
                .ok_or_else(unauthorized)?,
        ),
    };
    let problem = |cause: &str| match (entry, &retained) {
        (Some(entry), _) => problem(descriptor, entry, cause),
        (None, Some(range)) => retained_problem(descriptor, range, &sha256, cause),
        (None, None) => cause.to_owned(),
    };
    if current(&state, &node, attempt).await? != plan {
        return Err(stale());
    }
    let registered = match (entry, scope) {
        (Some(entry), Some(scope)) => Some(
            registered::open_object(&state, descriptor, scope, Some(attempt), entry)
                .await
                .map_err(|_| {
                    AppError::WorkspaceSource(problem(
                        "aq-git could not verify the retained object",
                    ))
                })?,
        ),
        _ => None,
    };
    let reader = if let Some(reader) = registered {
        reader
    } else {
        let peer = match &retained {
            None => {
                lfs::open(
                    command_socket(&state)?,
                    identity(descriptor),
                    serde_json::to_value(descriptor).map_err(|_| AppError::Internal)?,
                    &sha256,
                    request.size,
                )
                .await
            }
            Some(range) => {
                lfs::open_retained(
                    command_socket(&state)?,
                    identity(descriptor),
                    range,
                    &sha256,
                    request.size,
                )
                .await
            }
        }
        .map_err(|_| AppError::WorkspaceSource(problem("central LFS stream unavailable")))?;
        if current(&state, &node, attempt).await? != plan {
            return Err(stale());
        }
        match peer {
            lfs::Object::Bytes(reader) => reader,
            lfs::Object::Refused(cause) => {
                return Err(AppError::WorkspaceSource(problem(cause.message())));
            }
        }
    };
    let stream = VerifiedStream {
        reader,
        remaining: request.size,
        hasher: Sha256::new(),
        sha256: sha256.clone(),
        incomplete: problem("LFS stream interrupted or incomplete"),
        corrupt: problem(lfs::Cause::Corrupt.message()),
    };
    let body = Body::from_stream(futures_util::stream::try_unfold(
        Some(stream),
        move |stream| {
            let (state, node, plan) = (state.clone(), node.clone(), plan.clone());
            async move {
                let Some(mut stream) = stream else {
                    return Ok(None);
                };
                let bytes = stream.read().await?;
                // Before releasing the verified final chunk, recheck the Git
                // pins as well as database authority.
                let authority = if stream.remaining == 0 {
                    current(&state, &node, attempt).await
                } else {
                    current_authority(&state, &node, attempt).await
                };
                if authority.ok().as_ref() != Some(&plan) {
                    return Err(io::Error::other("workspace source authority changed"));
                }
                let next = (stream.remaining > 0).then_some(stream);
                Ok(Some((bytes, next)))
            }
        },
    ));
    Ok((
        [
            ("content-type", "application/octet-stream".into()),
            ("cache-control", "no-store".into()),
            ("aq-source-sha256", sha256),
            ("aq-source-size", request.size.to_string()),
        ],
        body,
    )
        .into_response())
}

fn retained_problem(
    descriptor: &Lfs,
    range: &lfs::Checkpoint,
    sha256: &str,
    cause: &str,
) -> String {
    format!(
        "Repository {} binding generation {} retained checkpoint {}..{} (operation {}), LFS SHA-256 {sha256}: {cause}. Restore verified central content for this exact range and recheck.",
        descriptor.repository_id,
        descriptor.binding_generation,
        range.base,
        range.head,
        range.operation_id
    )
}

/// The retained checkpoint range of this attempt's task that names the
/// object, for the same repository and binding generation, ending at this
/// checkout or at one of its ancestors. Only an unreleased receipt counts.
async fn retained_range(
    state: &AppState,
    attempt: Uuid,
    descriptor: &Lfs,
    sha256: &str,
    size: u64,
) -> Result<Option<lfs::Checkpoint>, AppError> {
    let rows: Vec<(Uuid, Uuid, String, String, String)> = sqlx::query_as(
        "SELECT r.attempt_id,r.operation_id,r.task_ref,r.base,r.head
         FROM lfs_source_receipts r JOIN lfs_source_objects o USING(receipt_id)
         WHERE r.kind='checkpoint' AND r.released_at_ms IS NULL
           AND r.task_id=(SELECT task_id FROM execution_attempts WHERE attempt_id=$1)
           AND r.repository_id=$2 AND r.binding_generation=$3 AND o.sha256=$4 AND o.size=$5
         ORDER BY r.recorded_at_ms,r.receipt_id LIMIT 8",
    )
    .bind(attempt)
    .bind(descriptor.repository_id)
    .bind(i64::try_from(descriptor.binding_generation).map_err(|_| stale())?)
    .bind(sha256)
    .bind(i64::try_from(size).map_err(|_| unauthorized())?)
    .fetch_all(&state.store.pool)
    .await
    .map_err(crate::error::db)?;
    let target = aq_delivery::commands::GitTarget {
        repository_id: descriptor.repository_id,
        binding_generation: descriptor.binding_generation,
    };
    for (attempt_id, operation_id, task_ref, base, head) in rows {
        let reaches = head == descriptor.checkout_head
            || aq_delivery::main_sync::commit_contains(
                command_socket(state)?,
                &target,
                &head,
                &descriptor.checkout_head,
            )
            .await
            .map_err(|_| unavailable())?;
        if reaches {
            return Ok(Some(lfs::Checkpoint {
                attempt_id,
                operation_id,
                task_ref,
                base,
                head,
            }));
        }
    }
    Ok(None)
}

struct VerifiedStream {
    reader: BufReader<tokio::net::UnixStream>,
    remaining: u64,
    hasher: Sha256,
    sha256: String,
    incomplete: String,
    corrupt: String,
}

impl VerifiedStream {
    async fn read(&mut self) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; self.remaining.min(131_072) as usize];
        tokio::time::timeout(lfs::OBJECT_IDLE, self.reader.read_exact(&mut bytes))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| io::Error::other(self.incomplete.clone()))?;
        self.hasher.update(&bytes);
        self.remaining -= bytes.len() as u64;
        if self.remaining == 0 {
            // Keep the final chunk until both the hash and the stream length
            // are known. Consumers must discard a response without clean EOF.
            let trailing = tokio::time::timeout(lfs::OBJECT_IDLE, self.reader.read_u8())
                .await
                .map_err(|_| io::Error::other(self.incomplete.clone()))?;
            if !trailing.is_err_and(|e| e.kind() == io::ErrorKind::UnexpectedEof)
                || format!("{:x}", std::mem::take(&mut self.hasher).finalize()) != self.sha256
            {
                return Err(io::Error::other(self.corrupt.clone()));
            }
        }
        Ok(bytes)
    }
}
