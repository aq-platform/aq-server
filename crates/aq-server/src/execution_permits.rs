//! AQ-issued `ExecutionPermit`s for successor launch (aq-session-host 0.1.7
//! `SessionHost::launch`) and the server side of `reconcile_effects` (H5
//! follow-up, crisp-ember-25).
//!
//! A permit binds the attempt's frozen `SessionIdentity` and the launch
//! manifest digest to a bounded window on the machine's boot clock. The server
//! never signs: the permit is trusted because it is delivered over the
//! authenticated worker channel and because `SessionHost::launch` re-validates
//! identity, digest and window locally. Sequences are monotonic per attempt and
//! the manifest digest is pinned by the attempt record, or by the first permit
//! when the record carries none.
use crate::{
    AppState,
    admin_api::ApiJson,
    error::AppError,
    execution::authority::{AuthorityView, Kind},
    lifecycle_artifacts::{Operation, authenticate, bad, conflict, internal, sha, view},
};
use aq_admission_sandbox::sandbox::RunnerOperation;
pub use aq_lifecycle_api::server::{EffectsRequest, EffectsResponse};
use aq_lifecycle_api::worker_lifecycle as lc;
use aq_session_host::{ExecutionPermit, MAX_PERMIT_MS};
use aq_session_protocol::{ArtifactRef, Digest, SessionIdentity, Text};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::HeaderMap,
    routing::post,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
type Result<T> = std::result::Result<T, AppError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermitRequest {
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
    pub manifest_digest: Digest,
    /// The machine boot the permit window is measured on. Must equal the
    /// attempt session's boot_id: a permit never outlives a reboot.
    pub machine_boot_id: Uuid,
    pub now_boot_ms: u64,
    pub span_ms: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermitIssued {
    pub permit_id: Uuid,
    pub permit: ExecutionPermit,
}
pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/v1/execution/permits", post(issue))
        .route("/v1/worker/lifecycle/effects", post(effects))
        .layer(DefaultBodyLimit::max(16384))
        .with_state(state)
}
impl PermitRequest {
    fn expires_at(&self) -> Result<u64> {
        if self.span_ms == 0 || self.span_ms > MAX_PERMIT_MS {
            return Err(bad("permit span out of range"));
        }
        self.now_boot_ms
            .checked_add(self.span_ms)
            .ok_or_else(|| bad("permit window overflow"))
    }
    fn matches_boot(&self, session: &SessionIdentity, node: Uuid) -> bool {
        matches!(session, SessionIdentity::Remote {node_id,boot_id,..} if *node_id == node && *boot_id == self.machine_boot_id)
    }
    fn authorize(&self, a: &AuthorityView, node: Uuid) -> Result<()> {
        if !self.matches_boot(&a.session, node) {
            return Err(AppError::Forbidden("permit session boot mismatch".into()));
        }
        let launch_blocked =
            a.revoked || a.stopped || a.cancellation_id.is_some() || a.retention_released;
        if launch_blocked {
            return Err(conflict("attempt is not launchable"));
        }
        if a.kind == Kind::ProfiledV1 && a.grant_id.is_none() {
            return Err(AppError::Forbidden(
                "permit requires an issued execution grant".into(),
            ));
        }
        Ok(())
    }
    fn validate_manifest(&self, a: &AuthorityView, now: u64) -> Result<()> {
        if a.execution_deadline_ms.is_some_and(|d| now >= d) {
            return Err(conflict("execution deadline passed"));
        }
        if a.launch_manifest_digest
            .as_ref()
            .is_some_and(|d| d != &self.manifest_digest)
        {
            return Err(AppError::Forbidden(
                "launch manifest digest mismatch".into(),
            ));
        }
        Ok(())
    }
    async fn next_sequence(&self, tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<u64> {
        // The attempt row is locked by `view`, so the sequence is serialized.
        let last: Option<(String, i64)> = sqlx::query_as(
        "SELECT manifest_digest,sequence FROM execution_permits WHERE attempt_id=$1 ORDER BY sequence DESC LIMIT 1",
    )
    .bind(self.attempt_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(internal)?;
        match &last {
            Some((digest, _)) if digest != self.manifest_digest.as_str() => {
                Err(conflict("permit manifest digest is pinned"))
            }
            Some((_, seq)) => Ok((*seq).max(0) as u64 + 1),
            None => Ok(1),
        }
    }
}
async fn issue(
    State(s): State<AppState>,
    headers: HeaderMap,
    ApiJson(r): ApiJson<PermitRequest>,
) -> Result<Json<PermitIssued>> {
    let expires = r.expires_at()?;
    let n = authenticate(&s, &headers, RunnerOperation::FetchExecutionMaterial).await?;
    let mut tx = s.store.pool.begin().await.map_err(internal)?;
    let a = view(&s, &mut tx, &n, r.attempt_id).await?;
    if a.kind == Kind::ProfiledV1 {
        crate::execution::authority::load_attempt_locked(
            &s,
            &mut tx,
            n.id(),
            r.attempt_id,
            crate::execution::authority::Policy::GraphActive,
        )
        .await?;
    }
    let operation = Operation::new(
        n.id(),
        r.operation_id,
        sha(&serde_json::to_vec(&r).map_err(internal)?),
    );
    if let Some(old) = operation.replay(&mut tx).await? {
        return Ok(Json(old));
    }
    r.authorize(&a, n.id())?;
    let now = crate::execution::api::now(&s);
    r.validate_manifest(&a, now)?;
    let sequence = r.next_sequence(&mut tx).await?;
    let permit = ExecutionPermit {
        session: a.session.clone(),
        manifest_digest: r.manifest_digest.clone(),
        sequence,
        issued_boot_ms: r.now_boot_ms,
        expires_boot_ms: expires,
    };
    permit
        .validate_at(&a.session, &r.manifest_digest, r.now_boot_ms)
        .map_err(internal)?;
    let permit_id = Uuid::new_v4();
    sqlx::query("INSERT INTO execution_permits(permit_id,attempt_id,node_id,sequence,manifest_digest,permit,issued_at_ms) VALUES($1,$2,$3,$4,$5,$6::jsonb,$7)")
        .bind(permit_id).bind(r.attempt_id).bind(n.id()).bind(sequence as i64)
        .bind(r.manifest_digest.as_str()).bind(serde_json::to_string(&permit).map_err(internal)?)
        .bind(now as i64)
        .execute(&mut *tx).await.map_err(internal)?;
    let out = PermitIssued { permit_id, permit };
    operation.record(&mut tx, &out).await?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(out))
}
/// Server side of `reconcile_effects`: which of the caller's operations have a
/// durable response in the server ledgers. All present gives `Reconciled` with
/// a deterministic receipt over the exact fence and sorted ids; otherwise
/// `Pending` names unresolved operations. Retries carry the entire frozen set.
async fn effects(
    State(s): State<AppState>,
    headers: HeaderMap,
    claim: Option<axum::Extension<crate::admission::uploads::UploadClaim>>,
    ApiJson(r): ApiJson<EffectsRequest>,
) -> Result<Json<EffectsResponse>> {
    let attempt = Some(r.fence.binding.attempt_id);
    crate::admission::uploads::claim(claim.clone(), None, attempt);
    let mut ids = r.operation_ids.clone();
    ids.sort();
    ids.dedup();
    if ids.len() > lc::MAX_REFS
        || ids.len() != r.operation_ids.len()
        || ids.iter().any(Uuid::is_nil)
    {
        return Err(bad("operation ids must be unique, non-nil and bounded"));
    }
    let n = authenticate(&s, &headers, RunnerOperation::Observe).await?;
    crate::admission::uploads::claim(claim, Some(n.id()), None);
    let mut tx = s.store.pool.begin().await.map_err(internal)?;
    let a = view(&s, &mut tx, &n, r.fence.binding.attempt_id).await?;
    if crate::lifecycle_artifacts::binding(&a)? != r.fence.binding {
        return Err(AppError::Forbidden("effects binding mismatch".into()));
    }
    let checkpoint = crate::hibernation::fenced_checkpoint(&mut tx, &r.fence).await?;
    r.validate_checkpoint(&checkpoint)
        .map_err(|_| conflict("input fence mismatch"))?;
    let present: Vec<Uuid> = sqlx::query_scalar(
        "SELECT o.operation_id FROM execution_operations o WHERE o.node_id=$1 AND o.operation_id=ANY($2) AND (o.response#>>'{permit,session,attempt_id}'=$3::uuid::text OR EXISTS(SELECT 1 FROM retained_artifacts t WHERE t.transfer_id::text=o.response->>'transfer_id' AND t.attempt_id=$3)) UNION SELECT o.operation_id FROM source_transfer_operations o JOIN source_transfers t ON t.transfer_id::text=o.response->>'transfer_id' WHERE o.node_id=$1 AND o.operation_id=ANY($2) AND t.attempt_id=$3 UNION SELECT operation_id FROM agent_graph_operations WHERE node_id=$1 AND operation_id=ANY($2) AND attempt_id=$3 AND phase IN ('confirmed','conflict','rejected')",
    )
    .bind(n.id())
    .bind(&ids)
    .bind(r.fence.binding.attempt_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    let missing: Vec<Uuid> = ids
        .iter()
        .copied()
        .filter(|id| !present.contains(id))
        .collect();
    if !missing.is_empty() {
        return Ok(Json(EffectsResponse {
            fence: r.fence,
            observation: lc::EffectsObservation::Pending {
                operation_ids: missing,
            },
        }));
    }
    let digest = lc::canonical_digest(&EffectsRequest {
        fence: r.fence.clone(),
        operation_ids: ids,
    })
    .map_err(internal)?;
    let receipt = ArtifactRef {
        id: Text::new("aq-effects-ledger").map_err(internal)?,
        version: Text::new("1").map_err(internal)?,
        digest,
    };
    Ok(Json(EffectsResponse {
        fence: r.fence,
        observation: lc::EffectsObservation::Reconciled { receipt },
    }))
}
