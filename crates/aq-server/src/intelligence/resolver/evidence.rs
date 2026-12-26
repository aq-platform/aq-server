//! Installed node, credential and availability evidence read before selection.
use super::{Result, *};
pub(super) struct NodeEvidence {
    pub node: CapabilitySnapshot,
    pub credentials: Vec<AuthorizedCredential>,
    pub observations: Vec<AvailabilityObservation>,
    pub registry_revision: u64,
    pub time: u64,
}
impl NodeEvidence {
    pub(super) async fn load(state: &AppState, node_id: Uuid) -> Result<Self> {
        #[cfg(feature = "provider_records")]
        {
            let mut conn = state.store.pool.acquire().await.map_err(db)?;
            crate::provider_records::refresh(state, &mut conn).await?;
        }
        let loaded = loaded(state)?;
        let node = node_snapshot(state, node_id).await?;
        let (credentials, time) = eligible_credentials(state, &loaded, node_id).await?;
        let observations: Vec<Value> = sqlx::query_scalar(
        "SELECT observation FROM intelligence_observations ORDER BY scope_source_digest LIMIT 1024",
    )
    .fetch_all(&state.store.pool)
    .await
    .map_err(db)?;
        let mut observations = observed(observations, &credentials, &loaded, node_id)?;
        let registry_revision = sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM intelligence_registry WHERE singleton=TRUE",
        )
        .fetch_optional(&state.store.pool)
        .await
        .map_err(db)?
        .ok_or_else(|| conflict("intelligence registry has not been installed"))?
            as u64;
        // Spec 0007 Q2: the switch's attestation (aq_machine_control::owner_attested).
        let mut conn = state.store.pool.acquire().await.map_err(db)?;
        let at = aq_machine_control::AttestationTime {
            revision: registry_revision,
            now_ms: time,
        };
        let owner = aq_machine_control::owner_attested(&mut conn, &credentials, &observations, at);
        observations.extend(owner.await?);
        drop(conn);
        Ok(Self {
            node,
            credentials,
            observations,
            registry_revision,
            time,
        })
    }
}
async fn node_snapshot(state: &AppState, node_id: Uuid) -> Result<CapabilitySnapshot> {
    let node: Value =
        sqlx::query_scalar("SELECT snapshot FROM intelligence_node_snapshots WHERE node_id=$1")
            .bind(node_id)
            .fetch_optional(&state.store.pool)
            .await
            .map_err(db)?
            .ok_or_else(|| conflict("installed harness/credential evidence unavailable"))?;
    let mut snapshot: CapabilitySnapshot =
        serde_json::from_value(node).map_err(|_| AppError::Internal)?;
    if let ExecutionTarget::Worker { node_id, boot_id } = snapshot.target {
        let mut conn = state.store.pool.acquire().await.map_err(db)?;
        crate::machine_api::harness_inventory::attach(
            &mut conn,
            node_id,
            boot_id,
            (state.clock)().timestamp_millis() as u64,
            &mut snapshot.harnesses,
        )
        .await?;
    }
    Ok(snapshot)
}
pub(super) fn observed(
    observations: Vec<Value>,
    credentials: &[AuthorizedCredential],
    registry: &config::LoadedRegistry,
    node_id: Uuid,
) -> Result<Vec<AvailabilityObservation>> {
    let observations = observations
        .into_iter()
        .map(serde_json::from_value)
        .collect::<std::result::Result<Vec<AvailabilityObservation>, _>>()
        .map_err(|_| AppError::Internal)?;
    let (quota, availability): (Vec<_>, Vec<_>) = observations
        .into_iter()
        .partition(|o| o.antigravity_quota.is_some());
    let mut observations = relevant(availability, credentials, node_id);
    observations.extend(quota.into_iter().filter(|o| {
        crate::intelligence::current_antigravity_quota(registry, o)
            && credentials.iter().any(|credential| {
                credential.provider == o.scope.provider
                    && credential.account_reference == o.scope.account_reference
            })
    }));
    Ok(observations)
}
async fn eligible_credentials(
    state: &AppState,
    loaded: &config::LoadedRegistry,
    node_id: Uuid,
) -> Result<(Vec<AuthorizedCredential>, u64)> {
    let mut credentials = aq_intelligence_config::node_credentials(loaded, node_id);
    let mut membership = state.store.pool.acquire().await.map_err(db)?;
    aq_swarm_settings::providers::mask(&mut membership, &mut credentials, None)
        .await
        .map_err(db)?;
    #[cfg(feature = "provider_records")]
    crate::provider_records::mask(&mut membership, &mut credentials, false).await?;
    let time = now(state)?;
    // An account a worker reported as limited is out of the pool until its reset.
    crate::profiled_execution::provider_limit::mask(state, &mut membership, &mut credentials, time)
        .await?;
    // A stored Codex login past the owner's age limit is a missing credential here.
    aq_login_store::mask_stale(
        &mut membership,
        loaded,
        &mut credentials,
        aq_login_store::LoginSelection::At(time as i64),
    )
    .await?;
    Ok((credentials, time))
}
