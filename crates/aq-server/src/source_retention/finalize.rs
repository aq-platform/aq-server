use super::*;
use crate::{
    authz::RequireOwner,
    execution::authority::{AuthorityView, Kind},
    profiled_execution::settlement::actor::ActorPin,
};

async fn hash_file(path: &Path) -> Result<String> {
    aq_delivery::artifact_files::digest(path)
        .await
        .map(|(hash, _)| hash)
        .map_err(internal)
}
async fn socket_import(rt: &Runtime, t: &Transfer) -> Result<Value> {
    let request_id = format!("source-import-{}", t.op);
    let request = json!({"protocol_version":1,"request_id":request_id,"operation":"artifact.import","repository_id":t.manifest.source.repository_id,"operation_id":t.op,"expected_binding_generation":t.manifest.source.binding_generation,"params":{"artifact_handle":t.manifest.artifact_id},"deadline_ms":rt.config.git_deadline_ms});
    let exchange = artifact_exchange(rt, &request);
    tokio::time::timeout(rt.git_wait(), exchange)
        .await
        .map_err(|_| AppError::UpdatesUnavailable("import pending; retry same transfer".into()))?
        .map_err(|e| {
            tracing::warn!(error=%e,operation_id=%t.op,"import outcome remains pending");
            AppError::UpdatesUnavailable("import pending; retry same transfer".into())
        })
}
pub(super) async fn finalize(
    State(s): State<AppState>,
    headers: HeaderMap,
    claim: Option<axum::Extension<crate::admission::uploads::UploadClaim>>,
    ApiJson(r): ApiJson<TransferStatusRequest>,
) -> Result<axum::response::Response> {
    crate::admission::uploads::claim(claim, Some(r.identity.node_id), None);
    r.validate()
        .map_err(|_| bad("invalid source status request"))?;
    let n = authenticate_upload(&s, &headers).await?;
    if n.id() != r.identity.node_id {
        return Err(AppError::Forbidden("node identity mismatch".into()));
    }
    let rt = runtime(&s)?;
    let _bulk = rt.admit_bulk()?;
    let _gate = rt.finalize_gate.lock().await;
    let import = Import {
        state: &s,
        principal: Principal::Worker(&n),
        runtime: &rt,
        id: r.transfer_id,
    };
    let status = import.worker_finalize().await?;
    crate::delegated_permits::receipts::source(&s, &n, status).await
}

pub(super) async fn observe(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    RoutePath((project, id)): RoutePath<(Uuid, Uuid)>,
) -> Result<Json<Value>> {
    owner_pass(&state, &user, project, id, false).await
}

pub(super) async fn reconcile(
    State(state): State<AppState>,
    RequireOwner(user): RequireOwner,
    RoutePath((project, id)): RoutePath<(Uuid, Uuid)>,
) -> Result<Json<Value>> {
    owner_pass(&state, &user, project, id, true).await
}

async fn owner_pass(
    state: &AppState,
    user: &crate::store::User,
    project: Uuid,
    id: Uuid,
    reconcile: bool,
) -> Result<Json<Value>> {
    let rt = runtime(state)?;
    let actor = ActorPin::observe(state, user).await?;
    // Worker reports pin the import operation, which is also the receipt ID.
    // Resolve either ID within the project, then use the canonical transfer ID
    // for every authority check, lock and staging path.
    let id = sqlx::query_scalar(
        "SELECT t.transfer_id FROM source_transfers t
         JOIN execution_attempts a USING(attempt_id)
         LEFT JOIN profiled_launches l USING(attempt_id)
         WHERE (t.transfer_id=$1 OR t.import_operation_id=$1)
           AND COALESCE(l.launch_manifest#>>'{bindings,project_id}',a.state#>>'{offer,spec,project_id}')=$2::text
         ORDER BY (t.transfer_id=$1) DESC LIMIT 1",
    )
    .bind(id)
    .bind(project.to_string())
    .fetch_optional(&state.store.pool)
    .await
    .map_err(internal)?
    .ok_or_else(|| AppError::NotFound("source transfer or import operation not found".into()))?;
    let import = Import {
        state,
        principal: Principal::Owner(&actor, project),
        runtime: &rt,
        id,
    };
    let mut tx = import.transaction().await?;
    let (a, t) = import.load(&mut tx).await?;
    let (a, t) = if reconcile && t.receipt.is_none() {
        t.require_dispatch()?;
        import.check_recovery_authority(&mut tx, &a, &t).await?;
        tx.commit().await.map_err(internal)?;
        let _bulk = rt.admit_bulk()?;
        import.recover(&a, &t).await?
    } else {
        tx.commit().await.map_err(internal)?;
        (a, t)
    };
    let mut body = json!({
        "attempt_id": a.attempt.attempt_id,
        "task_id": a.task_id,
        "holds_task": a.holds_task,
        "state": t.state,
        "dispatch_intent": t.dispatch_intent,
        "import_operation_id": t.op,
        "artifact_id": t.manifest.artifact_id,
        "repository_id": t.manifest.source.repository_id,
        "binding_generation": t.manifest.source.binding_generation,
        "source": t.manifest.checkpoint,
        "transfer": response(id, &t),
    });
    if t.receipt.is_some() {
        let children = checkpoint_children(state, &a, &t.manifest, false).await?;
        if !children.is_empty() {
            body["child_source_receipts"] = json!(children);
        }
    }
    Ok(Json(body))
}

async fn checkpoint_children(
    state: &AppState,
    authority: &AuthorityView,
    manifest: &TransferManifest,
    retain: bool,
) -> Result<Vec<Value>> {
    use super::profiled_base::workspace::children::Parent;
    use crate::profiled_execution::git_grant::workspaces::extensions::checkpoint_children;
    checkpoint_children(
        state,
        Parent {
            project: authority.project_id,
            task: authority.task_id,
            commit: &manifest.checkpoint.hex,
            repository: aq_delivery::source_checks::Repository {
                id: manifest.source.repository_id,
                generation: manifest.source.binding_generation,
            },
        },
        retain,
    )
    .await
}

impl Transfer {
    fn require_complete(&self) -> Result<()> {
        if self.staging_released
            || self.manifest_offset != self.manifest.manifest_bytes
            || self.bundle_offset != self.manifest.bundle_bytes
        {
            return Err(conflict(
                "source upload is incomplete or staging was released",
            ));
        }
        Ok(())
    }

    fn require_dispatch(&self) -> Result<()> {
        if self.state != "import_pending" || !self.dispatch_intent {
            return Err(conflict("no pending source import dispatch to reconcile"));
        }
        self.require_complete()
    }

    fn require_same_dispatch(&self, previous: &Self) -> Result<()> {
        if self.op != previous.op
            || self.manifest != previous.manifest
            || self.checkpoint_sequence != previous.checkpoint_sequence
            || self.manifest_offset != previous.manifest_offset
            || self.bundle_offset != previous.bundle_offset
        {
            return Err(conflict("source transfer changed during import"));
        }
        Ok(())
    }
}

enum Principal<'a> {
    Worker(&'a AuthenticatedNode),
    Owner(&'a ActorPin, Uuid),
}

struct Import<'a> {
    state: &'a AppState,
    principal: Principal<'a>,
    runtime: &'a Runtime,
    id: Uuid,
}

impl Import<'_> {
    async fn transaction(&self) -> Result<Transaction<'static, Postgres>> {
        let mut tx = self.state.store.pool.begin().await.map_err(internal)?;
        sqlx::query("SET LOCAL lock_timeout='5s'")
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
        Ok(tx)
    }

    async fn load(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(AuthorityView, Transfer)> {
        // Discover custody without changing the Node -> Attempt -> Transfer lock order.
        let a = match self.principal {
            Principal::Worker(node) => {
                let attempt = transfer_attempt(tx, node.id(), self.id).await?;
                machine_authority(tx, node, attempt).await?
            }
            Principal::Owner(actor, project) => {
                let (node, attempt) = sqlx::query_as(
                    "SELECT t.node_id,t.attempt_id FROM source_transfers t
                     JOIN execution_attempts a USING(attempt_id)
                     LEFT JOIN profiled_launches l USING(attempt_id)
                     WHERE t.transfer_id=$1 AND
                     COALESCE(l.launch_manifest#>>'{bindings,project_id}',a.state#>>'{offer,spec,project_id}')=$2::text",
                )
                .bind(self.id)
                .bind(project.to_string())
                .fetch_optional(&mut **tx)
                .await
                .map_err(internal)?
                .ok_or_else(|| AppError::NotFound("source transfer not found".into()))?;
                let a = authority(tx, node, attempt).await?;
                if a.project_id != project {
                    return Err(AppError::NotFound(
                        "source transfer not found in project".into(),
                    ));
                }
                #[cfg(feature = "supervisor_full_access")]
                if aq_supervisor_control::owner::fence(
                    tx,
                    (self.state.clock)().timestamp_millis().max(0) as u64,
                )
                .await
                .map_err(|e| match e.0 {
                    axum::http::StatusCode::UNAUTHORIZED => AppError::InvalidCredential(
                        "supervisor owner lease expired or was revoked".into(),
                    ),
                    axum::http::StatusCode::FORBIDDEN => {
                        AppError::Forbidden("supervisor owner authorization changed".into())
                    }
                    _ => internal(e.1),
                })?
                .is_some_and(|owner| owner.id != actor.id())
                {
                    return Err(AppError::Forbidden(
                        "supervisor owner authorization changed".into(),
                    ));
                }
                actor.fence(tx).await?;
                a
            }
        };
        let t = transfer(tx, a.identity.node_id, self.id).await?;
        check_manifest(&a, &t.manifest)?;
        Ok((a, t))
    }

    async fn check_recovery_authority(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        a: &AuthorityView,
        t: &Transfer,
    ) -> Result<()> {
        if a.revoked {
            return Err(conflict("source import attempt authority was revoked"));
        }
        if a.kind == Kind::ProfiledV1 {
            let b = &t.manifest.source;
            let current: Option<Uuid> = sqlx::query_scalar(
                "SELECT project_id FROM project_execution_bindings
                 WHERE project_id=$1 AND binding->>'repository_id'=$2
                 AND binding->>'repository_binding_generation'=$3 FOR SHARE",
            )
            .bind(a.project_id)
            .bind(b.repository_id.to_string())
            .bind(b.binding_generation.to_string())
            .fetch_optional(&mut **tx)
            .await
            .map_err(internal)?;
            if current.is_none() {
                return Err(conflict("current project source binding changed"));
            }
        }
        Ok(())
    }

    async fn worker_finalize(&self) -> Result<TransferStatus> {
        let mut tx = self.transaction().await?;
        let (a, t) = self.load(&mut tx).await?;
        if t.receipt.is_some() {
            tx.commit().await.map_err(internal)?;
            checkpoint_children(self.state, &a, &t.manifest, false).await?;
            return Ok(response(self.id, &t));
        }
        if t.state == "rejected" {
            return Err(conflict("source upload expired"));
        }
        t.require_complete()?;
        if t.checkpoint_sequence.is_some() {
            live_checkpoint_authority(self.state, &mut tx, &a).await?;
        }
        if t.dispatch_intent {
            self.check_recovery_authority(&mut tx, &a, &t).await?;
            tx.commit().await.map_err(internal)?;
            if t.checkpoint_sequence.is_some() {
                // The worker may retry the same immutable aq-git operation if
                // AQ stopped after recording intent and before sending it.
                return self.dispatch(&t).await;
            }
            let (_, t) = self.recover(&a, &t).await?;
            return Ok(response(self.id, &t));
        }
        if t.state == "uploading" {
            // Keep complete staging out of expiry cleanup while validating it.
            sqlx::query("UPDATE source_transfers SET state='import_pending',updated_at=now() WHERE transfer_id=$1")
                .bind(self.id)
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
        }
        tx.commit().await.map_err(internal)?;
        self.dispatch(&t).await
    }

    async fn dispatch(&self, t: &Transfer) -> Result<TransferStatus> {
        let paths = TransportPaths::new(self.runtime, self.id, t.manifest.artifact_id);
        let validated = paths.validate(t).await;

        // Recheck the HTTP principal after filesystem I/O before admitting import.
        let mut tx = self.transaction().await?;
        let (a, latest) = self.load(&mut tx).await?;
        latest.require_same_dispatch(t)?;
        if latest.receipt.is_some() {
            tx.commit().await.map_err(internal)?;
            return Ok(response(self.id, &latest));
        }
        if latest.checkpoint_sequence.is_some() {
            live_checkpoint_authority(self.state, &mut tx, &a).await?;
            self.check_recovery_authority(&mut tx, &a, &latest).await?;
        } else if latest.dispatch_intent {
            self.check_recovery_authority(&mut tx, &a, &latest).await?;
            tx.commit().await.map_err(internal)?;
            let (_, t) = self.recover(&a, &latest).await?;
            return Ok(response(self.id, &t));
        }
        if latest.state != "import_pending" {
            return Err(conflict("source transfer is no longer pending"));
        }
        let digest = match validated {
            Ok(digest) => digest,
            Err(error) => {
                if matches!(
                    error,
                    AppError::BadRequest(_) | AppError::Forbidden(_) | AppError::Conflict(_)
                ) {
                    self.reject(tx, t.manifest.artifact_id).await?;
                }
                return Err(error);
            }
        };
        sqlx::query("UPDATE source_transfers SET dispatch_intent=TRUE WHERE transfer_id=$1")
            .bind(self.id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
        tx.commit().await.map_err(internal)?;

        paths.publish().await?;
        let imported = socket_import(self.runtime, t).await;
        let evidence = imported.map(|raw| (projection(t, digest), raw));
        let (_, retained) = self.confirm(&a, t, evidence, None).await?;
        Ok(response(self.id, &retained))
    }

    async fn recover(&self, a: &AuthorityView, t: &Transfer) -> Result<(AuthorityView, Transfer)> {
        t.require_dispatch()?;
        let paths = TransportPaths::new(self.runtime, self.id, t.manifest.artifact_id);
        let observation = async {
            // The journal and current retention own bundle durability. Only the
            // bounded manifest is needed to match the original canonical digest.
            let receipt = projection(t, paths.canonical_digest(t).await?);
            let raw = reconciliation::observe_import(self.runtime, t, &receipt).await?;
            Ok((receipt, raw))
        };
        let start = std::time::Instant::now();
        let evidence = observation.await;
        self.confirm(a, t, evidence, Some(start)).await
    }

    async fn reject(&self, mut import_tx: Transaction<'_, Postgres>, artifact: Uuid) -> Result<()> {
        // Never discard bytes for an uncertain already-dispatched import.
        let changed=sqlx::query("UPDATE source_transfers SET state='rejected' WHERE transfer_id=$1 AND state='import_pending' AND NOT dispatch_intent AND receipt IS NULL").bind(self.id).execute(&mut *import_tx).await.map_err(internal)?.rows_affected();
        import_tx.commit().await.map_err(internal)?;
        if changed == 1 {
            discard_transport(self.runtime, self.id, artifact).await?;
            sqlx::query("UPDATE source_transfers SET staging_released=TRUE WHERE transfer_id=$1 AND state='rejected' AND NOT dispatch_intent").bind(self.id).execute(&self.state.store.pool).await.map_err(internal)?;
        }
        Ok(())
    }
    async fn confirm(
        &self,
        previous: &AuthorityView,
        t: &Transfer,
        evidence: Result<(CentralRetentionReceipt, Value)>,
        observed: Option<std::time::Instant>,
    ) -> Result<(AuthorityView, Transfer)> {
        let mut tx = self.transaction().await?;
        let (current, latest) = self.confirm_scope(&mut tx, previous, t, observed).await?;
        tx.commit().await.map_err(internal)?;
        if latest.receipt.is_some() {
            checkpoint_children(self.state, &current, &latest.manifest, false).await?;
            return Ok((current, latest));
        }
        let (receipt, raw) = evidence?;
        reconciliation::verify_receipt(&raw, &receipt)?;
        if latest.checkpoint_sequence.is_some() {
            reconciliation::verify_live_checkpoint(self.runtime, &latest).await?;
            use crate::profiled_execution::git_grant::workspaces::extensions::registered;
            registered::prepare_checkpoint(
                self.state,
                registered::Custody {
                    repo: aq_delivery::source_checks::Repository {
                        id: receipt.repository_id,
                        generation: receipt.binding_generation,
                    },
                    head: &receipt.source.hex,
                    handle: receipt.retention_handle,
                    operation: receipt.receipt_id,
                    upstream: registered::Upstream::Local,
                },
            )
            .await?;
        }
        checkpoint_children(self.state, &current, &latest.manifest, true).await?;

        // Child retention uses its own service operations. Refresh authority
        // after that I/O before acknowledging the parent checkpoint.
        let mut tx = self.transaction().await?;
        let (current, mut latest) = self.confirm_scope(&mut tx, previous, t, observed).await?;
        if latest.receipt.is_some() {
            tx.commit().await.map_err(internal)?;
            return Ok((current, latest));
        }
        let updated = sqlx::query("UPDATE source_transfers SET state='retained',receipt=$2,central_receipt=$3,updated_at=now() WHERE transfer_id=$1 AND receipt IS NULL AND central_receipt IS NULL")
            .bind(self.id)
            .bind(serde_json::to_value(&receipt).map_err(internal)?)
            .bind(raw)
            .execute(&mut *tx)
            .await
            .map_err(internal)?
            .rows_affected();
        if updated != 1 {
            return Err(conflict("stored import acknowledgement is inconsistent"));
        }
        tx.commit().await.map_err(internal)?;
        latest.receipt = Some(receipt);
        latest.state = "retained".into();
        self.release_staging(t.manifest.artifact_id).await?;
        Ok((current, latest))
    }

    async fn confirm_scope(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        previous: &AuthorityView,
        t: &Transfer,
        observed: Option<std::time::Instant>,
    ) -> Result<(AuthorityView, Transfer)> {
        let (current, latest) = self.load(tx).await?;
        latest.require_same_dispatch(t)?;
        if current.session != previous.session || current.grant_id != previous.grant_id {
            return Err(conflict("source import authority changed"));
        }
        if latest.receipt.is_none() {
            latest.require_dispatch()?;
            if latest.checkpoint_sequence.is_some() {
                live_checkpoint_authority(self.state, tx, &current).await?;
                self.check_recovery_authority(tx, &current, &latest).await?;
            }
            if let Some(start) = observed {
                if latest.checkpoint_sequence.is_none() {
                    self.check_recovery_authority(tx, &current, &latest).await?;
                }
                if start.elapsed() >= Duration::from_secs(30) {
                    return Err(AppError::UpdatesUnavailable(
                        "source import observation expired".into(),
                    ));
                }
            }
        }
        Ok((current, latest))
    }
    async fn release_staging(&self, artifact: Uuid) -> Result<()> {
        // Delete transport only after the raw receipt and its projection commit.
        if let Err(e) = discard_transport(self.runtime, self.id, artifact).await {
            tracing::warn!(error=?e, "retained incoming staging cleanup deferred");
            return Ok(());
        }
        sqlx::query("UPDATE source_transfers SET staging_released=TRUE WHERE transfer_id=$1 AND receipt IS NOT NULL")
            .bind(self.id)
            .execute(&self.state.store.pool)
            .await
            .map_err(internal)?;
        Ok(())
    }
}

fn projection(t: &Transfer, manifest_digest: String) -> CentralRetentionReceipt {
    CentralRetentionReceipt {
        receipt_id: t.op,
        transfer_id: t.manifest.transfer_id,
        repository_id: t.manifest.source.repository_id,
        binding_generation: t.manifest.source.binding_generation,
        source: t.manifest.checkpoint.clone(),
        retention_handle: t.manifest.artifact_id,
        manifest_digest,
    }
}

struct TransportPaths {
    incoming: PathBuf,
    staging: PathBuf,
}
impl TransportPaths {
    fn new(rt: &Runtime, id: Uuid, artifact: Uuid) -> Self {
        Self {
            incoming: rt
                .config
                .git_root
                .join("artifacts/incoming")
                .join(artifact.to_string()),
            staging: rt.path(id),
        }
    }
    async fn transport_dir(&self) -> Result<&Path> {
        if tokio::fs::try_exists(&self.incoming)
            .await
            .map_err(internal)?
        {
            Ok(&self.incoming)
        } else {
            Ok(&self.staging)
        }
    }

    async fn validate(&self, t: &Transfer) -> Result<String> {
        let digest = self.canonical_digest(t).await?;
        if let Some(expected) = &t.manifest.bundle_digest
            && hash_file(&self.transport_dir().await?.join("objects.bundle")).await? != *expected
        {
            return Err(conflict("bundle transport digest mismatch"));
        }
        Ok(digest)
    }

    async fn canonical_digest(&self, t: &Transfer) -> Result<String> {
        let file = tokio::fs::File::open(self.transport_dir().await?.join("manifest.json"))
            .await
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    conflict("staged source manifest is missing")
                } else {
                    internal(e)
                }
            })?;
        let mut bytes = Vec::new();
        file.take(t.manifest.manifest_bytes + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(internal)?;
        if bytes.len() as u64 != t.manifest.manifest_bytes
            || digest(&bytes) != t.manifest.manifest_digest
        {
            return Err(conflict("manifest transport digest mismatch"));
        }
        let m: GitManifest =
            serde_json::from_slice(&bytes).map_err(|_| bad("invalid aq-git manifest"))?;
        verify_transport(&m, &t.manifest)?;
        Ok(digest(&serde_json::to_vec(&m).map_err(internal)?))
    }

    async fn publish(&self) -> Result<()> {
        if !tokio::fs::try_exists(&self.incoming)
            .await
            .map_err(internal)?
        {
            // Atomic rename only: deployments must place private staging on git_root's filesystem.

            tokio::fs::create_dir_all(self.incoming.parent().unwrap())
                .await
                .map_err(internal)?;
            tokio::fs::rename(&self.staging, &self.incoming)
                .await
                .map_err(internal)?;
            let dir = tokio::fs::File::open(self.incoming.parent().unwrap())
                .await
                .map_err(internal)?;
            dir.sync_all().await.map_err(internal)?;
        }
        Ok(())
    }
}

fn verify_transport(git: &GitManifest, manifest: &TransferManifest) -> Result<()> {
    if !git.matches_transfer(manifest) {
        return Err(AppError::Forbidden(
            "artifact does not match frozen source binding".into(),
        ));
    }
    if git.source != manifest.checkpoint
        || manifest.role != aq_worker_protocol::SourceRole::Checkpoint
    {
        return Err(AppError::Forbidden(
            "artifact role or checkpoint mismatch".into(),
        ));
    }
    git.source.validate().map_err(|_| bad("invalid source oid"))
}
