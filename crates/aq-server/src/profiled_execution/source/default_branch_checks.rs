//! P7: read every default-branch check on the existing main-sync cadence.
use super::*;
use crate::playbooks::host_adapters::ServerDelivery;
use aq_playbook_domain::delivery_runs::DeliveryOps;

pub(super) async fn follow(state: AppState, mut stop: tokio::sync::watch::Receiver<bool>) {
    let operations = ServerDelivery::new(state.clone());
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stop| *stop) => return,
            _ = pass(&state, &operations) => {}
        }
        let interval = aq_role_settings::delivery_limits(&state.store.pool)
            .await
            .map(|(limits, _)| limits.main_sync_interval_ms)
            .unwrap_or_else(|_| {
                aq_role_settings::delivery::DeliveryLimits::default().main_sync_interval_ms
            });
        tokio::select! {
            biased;
            _ = stop.wait_for(|stop| *stop) => return,
            _ = tokio::time::sleep(std::time::Duration::from_millis(interval)) => {}
        }
    }
}

async fn pass(state: &AppState, operations: &ServerDelivery) {
    if let (Some(runtime), Some(_), Some(delivery)) = (
        &state.source_retention,
        &state.config.profiled_execution,
        &state.config.delivery,
    ) && delivery.task_allowlist.is_none()
    {
        let projects =
            match crate::profiled_execution::config::effective::projects(state, &state.store.pool)
                .await
            {
                Ok(projects) => projects,
                Err(error) => {
                    tracing::warn!(%error, "main sync project policies deferred");
                    Vec::new()
                }
            };
        let dynamic = if crate::profiled_execution::config::effective::tables(state)
            && delivery.git_http_socket.is_some()
        {
            aq_delivery::project_execution::enrolled(&state.store.pool, None)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error,"dynamic project main sync deferred");
                    Default::default()
                })
        } else {
            Default::default()
        };
        let projects: Vec<_> = projects
            .into_iter()
            .filter(|p| {
                p.enabled
                    && (delivery.project_allowlist.contains(&p.project_id)
                        || dynamic.contains(&p.project_id))
            })
            .filter_map(|p| match p.source {
                SourceSelection::NamedRef { reference } => {
                    Some((p.project_id, reference.as_str().to_owned()))
                }
                SourceSelection::Immutable { .. } => None,
            })
            .collect();
        if let Err(error) = aq_delivery::main_sync::sync_bound(
            &state.store.pool,
            &runtime.config.git_socket,
            &projects,
            || u64::try_from((state.clock)().timestamp_millis()).unwrap_or(0),
        )
        .await
        {
            tracing::warn!(%error, "main sync pass deferred");
        }
    }
    crate::project_bindings::workspace::repin::recheck(state, None).await;
    // Checks also cover task-limited and immutable-source projects: neither
    // should hide an unhealthy default branch from its supervisor.
    let Some(commands) = operations.commands().await else {
        return;
    };
    let projects: Result<Vec<Uuid>, _> =
        sqlx::query_scalar("SELECT project_id FROM project_execution_bindings b WHERE to_jsonb(b)->>'deleted' IS NULL ORDER BY project_id")
            .fetch_all(&state.store.pool)
            .await;
    let projects = match projects {
        Ok(projects) => projects,
        Err(error) => {
            tracing::warn!(%error, "default branch check projects deferred");
            return;
        }
    };
    for project in projects {
        match operations.target(project).await {
            Ok(Some(target)) => {
                if let Err(error) = commands
                    .observe_default_branch(
                        &state.store.pool,
                        project,
                        &target,
                        (state.clock)().timestamp_millis(),
                    )
                    .await
                {
                    tracing::warn!(%project, forge_error_class = error.forge_class(), %error,
                        "default branch checks deferred");
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%project, ?error, "default branch check target deferred"),
        }
    }
}
