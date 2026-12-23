//! Assemble selection inputs from independently owned node, placement and budget facts.
use super::{Result, *};
use aq_project_policy::FrozenProjectBinding;
pub(super) async fn collect(
    state: &AppState,
    mut request: ResolveRequest,
    role_digest: &str,
) -> Result<(FrozenProjectBinding, SelectionInputs)> {
    let node_id = request.project.node_id;
    let evidence = evidence::NodeEvidence::load(state, node_id).await?;
    let time = evidence.time;
    let count = budget::attempts(state, &request.lineage).await?;
    let replacement = request.take_replacement(count.started).map_err(bad)?;
    let placement = crate::profiled_execution::placement::facts(
        state,
        node_id,
        request.lineage.project_id,
        &request.project.environment,
        time,
    )
    .await?;
    let accounting = budget::accounting(state, &request).await?;
    let inventory = crate::provider_accounts::project(state.intelligence().as_deref(), time);
    let (usage, _) = aq_provider_quota::shared()
        .collect(inventory.accounts, &state.config.provider_quota, time)
        .await;
    let providers = evidence
        .credentials
        .iter()
        .flat_map(|credential| {
            let account = usage.iter().find(|u| {
                u.provider_id == credential.provider
                    && u.account_ref == credential.account_reference
            });
            let prepaid_credits = account
                .and_then(|u| u.prepaid_credits.as_ref())
                .and_then(aq_provider_quota::prepaid_measurement);
            let usage = account
                .and_then(|u| {
                    u.windows
                        .iter()
                        .find(|w| Some(&w.id) == u.preferred_window_id.as_ref())
                })
                .and_then(|w| {
                    Some(UsageMeasurement {
                        window_id: w.id.clone(),
                        used_percent: w.used_percent?,
                        observed_at_ms: chrono::DateTime::parse_from_rfc3339(
                            &w.observation.observed_at.0,
                        )
                        .ok()?
                        .timestamp_millis()
                        .try_into()
                        .ok()?,
                        resets_at_ms: chrono::DateTime::parse_from_rfc3339(
                            &w.resets_at.as_ref()?.0,
                        )
                        .ok()?
                        .timestamp_millis()
                        .try_into()
                        .ok()?,
                    })
                });
            // Antigravity accounts measure each quota pool under its limit provider.
            let pools = account
                .map(aq_provider_quota::antigravity_pool_usage)
                .unwrap_or_default();
            let measured = if pools.is_empty() {
                vec![(credential.provider.as_str(), usage)]
            } else {
                pools
            };
            measured
                .into_iter()
                .map(|(provider, usage)| ProviderMeasurement {
                    provider: provider.into(),
                    account_reference: credential.account_reference.clone(),
                    usage,
                    prepaid_credits: prepaid_credits.clone(),
                    ..Default::default()
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let project = request
        .project_snapshot(role_digest, &evidence.node.target)
        .map_err(|error| match error {
            aq_project_policy::decision::SnapshotError::Digest => AppError::Internal,
            aq_project_policy::decision::SnapshotError::Operation => bad("project operation"),
            aq_project_policy::decision::SnapshotError::Scope => bad("project scope"),
        })?;
    let result_quality =
        crate::routing::result_reviews::scores(state, &project.intelligence_profile, time).await?;
    let input = SelectionInputs {
        balancing: Some(BalancingSnapshot {
            policy: Default::default(),
            providers,
            result_quality,
        }),
        project,
        node: evidence.node,
        credentials: evidence.credentials,
        observations: evidence.observations,
        registry_revision: evidence.registry_revision,
        // Legacy attempts are counted conservatively. No latest stop/retention/
        // reconciliation or provider ledger authority is invented for them.
        budget: accounting
            .snapshot(
                aq_project_policy::decision::RetryHistory {
                    started: count.started,
                    revision: count.budget_revision(),
                    replacement: replacement.as_ref(),
                },
                request.lineage,
                time,
            )
            .ok_or(AppError::Internal)?,
        replacement: replacement.map(|r| r.evidence),
        estimates: vec![],
        now_ms: time,
        placement,
        route: request.route,
        launches: request.launches,
    };
    Ok((request.project, input))
}
