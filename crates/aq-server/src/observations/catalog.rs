//! Trusted accounting catalog: derives an attempt's observation source from the
//! owner-configured intelligence registry. Policy, account scope, call namespace
//! and parser priority come from here, never from the worker.
use super::*;
use crate::intelligence::config::LoadedRegistry;
use aq_accounting::pricing::RateCardBook;
use aq_admission::observation_source;

/// The owner's selected source carried in a new offer.
pub fn offer_module(
    state: &AppState,
    choice: &aq_selection::ConcreteChoice,
) -> aq_admission::Result<Option<(ArtifactRef, Vec<u8>)>> {
    state
        .intelligence()
        .as_deref()
        .and_then(|r| {
            r.config
                .accounting
                .source(&choice.provider, &choice.harness)
        })
        .map(|entry| observation_source::module(&entry.reference))
        .transpose()
}

/// Production offers consult the persistent overlay before assembly.
pub async fn effective_offer_module(
    state: &AppState,
    choice: &aq_selection::ConcreteChoice,
) -> aq_admission::Result<Option<(ArtifactRef, Vec<u8>)>> {
    if state.intelligence().is_none() {
        return Ok(None);
    }
    let catalog = crate::intelligence::parser_authorization::effective_catalog(state)
        .await
        .map_err(|_| aq_admission::Invalid("accounting catalog unavailable"))?;
    catalog
        .source(&choice.provider, &choice.harness)
        .map(|entry| observation_source::module(&entry.reference))
        .transpose()
}

/// The configured rate-card book; empty when no registry is configured.
pub fn rate_book(state: &AppState) -> RateCardBook {
    #[cfg(feature = "provider_records")]
    if let Some(snapshot) = state.config.provider_records.get() {
        return RateCardBook::new(snapshot.rate_cards.clone()).unwrap_or_default();
    }
    state
        .intelligence()
        .and_then(|r| r.config.accounting.book().ok())
        .unwrap_or_default()
}

fn scoped(tag: &str, provider: &str, account: &str) -> Result<Digest> {
    Ok(Digest::of(
        &serde_json::to_vec(&json!([tag, provider, account])).map_err(|_| Error::Invalid)?,
    ))
}

/// Pure derivation at `generation`. `None` when the catalog does not cover the
/// selected (provider, harness) or the credential is unknown.
pub fn owner_source(
    registry: &LoadedRegistry,
    binding: Binding,
    selection: &aq_selection::ResolvedSelection,
    generation: u64,
) -> Result<Option<OwnerSource>> {
    let choice = &selection.choice;
    let Some(entry) = registry
        .config
        .accounting
        .source(&choice.provider, &choice.harness)
    else {
        return Ok(None);
    };
    let Some(credential) = registry
        .config
        .credentials
        .iter()
        .find(|c| c.credential.profile == choice.credential_profile)
    else {
        return Ok(None);
    };
    let billing = match credential.kind {
        aq_selection::CredentialKind::ApiKey => EstimateBasis::TokenRates,
        aq_selection::CredentialKind::SubscriptionLogin => EstimateBasis::SubscriptionAllocation,
    };
    let text = |s: &str| Text::new(s).map_err(|_| Error::Invalid);
    let attempt = binding.attempt_id;
    let source = OwnerSource {
        // Shared with the worker, which derives both from the delivered entry.
        source_id: observation_source::source_id(attempt, generation, &entry.reference)
            .map_err(|_| Error::Invalid)?,
        generation,
        native_session_key: observation_source::session_key(attempt, generation)
            .map_err(|_| Error::Invalid)?,
        account_claim: text(&choice.account_reference)?,
        policy: Policy {
            reference: entry.reference.clone(),
            // Stable across retries and wakes of the same account so replayed
            // history deduplicates by call key instead of recounting.
            account_scope: scoped(
                "aq.account-scope/v1",
                &choice.provider,
                &choice.account_reference,
            )?,
            call_namespace: scoped(
                "aq.call-namespace/v1",
                &choice.provider,
                &choice.account_reference,
            )?,
            provider: text(&choice.provider)?,
            layout: entry.layout.clone(),
            parsers: entry.parsers.clone(),
        },
        binding,
        billing: Some(billing),
    };
    source.validate()?;
    Ok(Some(source))
}

/// Loads the attempt's offer and resolved selection and derives the source the
/// catalog owns for it. Enrolled parser policy is retained after catalog
/// authorization or rollback. A credential change or node move still derives
/// the next immutable generation, which `register_source` enrolls while
/// revoking its predecessor.
pub async fn source_for_attempt(state: &AppState, attempt: Uuid) -> Result<Option<OwnerSource>> {
    let Some(base_registry) = state.intelligence() else {
        return Ok(None);
    };
    let Some(row) = sqlx::query(
        "SELECT a.state,s.selection FROM execution_attempts a JOIN intelligence_attempt_selections s USING(attempt_id) WHERE a.attempt_id=$1 AND a.kind='profiled_v1'",
    )
    .bind(attempt)
    .fetch_optional(&state.store.observation_pool)
    .await?
    else {
        return Ok(None);
    };
    let profiled: crate::execution::profiled::ProfiledState = parse(row.get("state"))?;
    let selection: aq_selection::ResolvedSelection = parse(row.get("selection"))?;
    let binding =
        aq_admission::transport::lifecycle_binding(&profiled.offer).map_err(|_| Error::Invalid)?;
    let mut registry = (*base_registry).clone();
    // Keep a generation's parser authority after authorize/rollback. Only a
    // new attempt without a source reads today's overlay. Rebinding still
    // derives a new immutable generation through the existing path below.
    let retained: Option<Value> = sqlx::query_scalar("SELECT authority FROM observation_sources WHERE attempt_id=$1 ORDER BY generation DESC LIMIT 1")
        .bind(attempt).fetch_optional(&state.store.observation_pool).await?;
    if let Some(retained) = retained {
        let retained: OwnerSource = parse(retained)?;
        let provider = selection.choice.provider.clone();
        let harness = selection.choice.harness.clone();
        let entry = crate::intelligence::config::SourcePolicy {
            provider: provider.clone(),
            harness: harness.clone(),
            reference: retained.policy.reference,
            layout: retained.policy.layout,
            parsers: retained.policy.parsers,
        };
        registry
            .config
            .accounting
            .sources
            .retain(|s| s.provider != provider || s.harness != harness);
        registry.config.accounting.sources.push(entry);
    } else {
        registry.config.accounting =
            crate::intelligence::parser_authorization::effective_catalog(state)
                .await
                .map_err(|_| Error::Invalid)?;
    }
    let pool = &state.store.observation_pool;
    let Some((generation, digest)) = sources::current(pool, attempt).await? else {
        return owner_source(&registry, binding, &selection, 1);
    };
    let generation = u64::try_from(generation).map_err(|_| Error::Invalid)?;
    let Some(same) = owner_source(&registry, binding.clone(), &selection, generation)? else {
        return Ok(None);
    };
    if same.digest()?.as_str() == digest {
        return Ok(Some(same));
    }
    let next = generation.checked_add(1).ok_or(Error::Capacity)?;
    owner_source(&registry, binding, &selection, next)
}

/// Production attempt path: registers the catalog-derived source. Idempotent;
/// `Ok(false)` when the catalog does not cover the attempt. `node`, when given,
/// must own the attempt's session.
pub async fn register_attempt(state: &AppState, attempt: Uuid, node: Option<Uuid>) -> Result<bool> {
    let Some(source) = source_for_attempt(state, attempt).await? else {
        return Ok(false);
    };
    if node.is_some_and(|n| node_of(&source.binding).ok() != Some(n)) {
        return Err(Error::Refused);
    }
    register_source(state, &source).await?;
    Ok(true)
}

/// The launch-time source of a never-enrolled attempt. The retained offer
/// pins the source entry, and only the initial generation is issued by the
/// offer. A later generation needs retained enrollment authority.
pub async fn derive_at(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    generation: u64,
) -> Result<Option<OwnerSource>> {
    if generation != 1 {
        return Ok(None);
    }
    let Some(registry) = state.intelligence() else {
        return Ok(None);
    };
    let Some(row) = sqlx::query(
        "SELECT a.state,s.selection FROM execution_attempts a JOIN intelligence_attempt_selections s USING(attempt_id) WHERE a.attempt_id=$1 AND a.kind='profiled_v1'",
    )
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };
    let profiled = parse::<crate::execution::profiled::ProfiledState>(row.get("state"));
    let selection = parse::<aq_selection::ResolvedSelection>(row.get("selection"));
    let (Ok(profiled), Ok(selection)) = (profiled, selection) else {
        return Ok(None);
    };
    let Ok(binding) = aq_admission::transport::lifecycle_binding(&profiled.offer) else {
        return Ok(None);
    };
    let Ok(Some(pinned)) = observation_source::entry(&profiled.offer.manifest.modules) else {
        return Ok(None);
    };
    match owner_source(&registry, binding, &selection, generation) {
        Ok(Some(source)) if source.policy.reference != pinned => Ok(None),
        Err(Error::Invalid) => Ok(None),
        derived => derived,
    }
}
