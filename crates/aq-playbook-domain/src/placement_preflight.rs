//! First-placement observations. No worker poll, reservation, claim or grant.
//! The offer still recomposes against its authoritative task revision.
use crate::workspace_scope::{hosted_environment, scope};
use aq_environments::{Catalog, WorkerScope};
use aq_project_policy::{ProjectConfig, ProjectRecord};
use aq_role_settings::refusals::OfferRefusal;
use aq_routing::Placement;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// A preference is not a requirement. Intersect the required route
/// harnesses with the execution profile for both selection and dispatch.
pub struct Requirements {
    pub harnesses: Vec<String>,
    pub services: Vec<String>,
    pub needs: Vec<String>,
    pub postgres17: bool,
}

pub fn requirements(
    workspace: &crate::workspace_scope::Scope,
    metadata: &Value,
    route: Option<&aq_routing::CompactRoute>,
    permitted: &[String],
) -> Requirements {
    let mut postgres17 = false;
    let mut harnesses = permitted.to_vec();
    let mut services = workspace.service_needs().to_vec();
    if let Some(policy) = route.and_then(|r| r.limits().balancing) {
        if !policy.required_harnesses.is_empty() {
            harnesses.retain(|h| policy.required_harnesses.contains(h));
        }
        postgres17 = policy
            .qualification
            .as_ref()
            .is_some_and(|q| q.capabilities.iter().any(|s| s == "postgres_17"));
        if policy
            .qualification
            .is_some_and(|q| q.capabilities.iter().any(|s| s == "browser"))
            && !services.iter().any(|s| s == "browser")
        {
            services.push("browser".into());
        }
    }
    let mut needs = aq_project_policy::environments::needs(metadata);
    needs.extend(services.iter().cloned());
    needs.sort();
    needs.dedup();
    Requirements {
        harnesses,
        services,
        needs,
        postgres17,
    }
}

pub struct Check<'a> {
    pub record: &'a ProjectRecord,
    pub projects: &'a ProjectConfig,
    pub offline_after_secs: u64,
    pub now: i64,
    pub hosted_git_enabled: bool,
}

pub struct Observation {
    pub missing_harnesses: Vec<String>,
    pub refusal: Option<OfferRefusal>,
    previous: Option<(Value, i64)>,
    task: Uuid,
}

impl Observation {
    // Dispatch owns tool refusals. Preflight may only replace an older
    // capacity observation and show the current tool requirement in Work.
    fn persistable(&self) -> sqlx::Result<Option<Value>> {
        self.refusal
            .as_ref()
            .filter(|r| !matches!(r, OfferRefusal::RouteToolUnavailable { .. }))
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| sqlx::Error::Encode(e.into()))
    }

    pub fn changed(&self) -> sqlx::Result<bool> {
        Ok(self.previous.as_ref().map(|x| &x.0) != self.persistable()?.as_ref())
    }

    pub fn shown(&self, now: i64) -> Option<Value> {
        let at = if self.changed().ok()? {
            now
        } else {
            self.previous.as_ref().map_or(now, |row| row.1)
        };
        Some(self.refusal.as_ref()?.shown(at))
    }
}

/// Only environmental observations are replaceable. Owner decisions,
/// startup failures, source waits and existing attempts have different owners.
impl Check<'_> {
    pub async fn inspect(
        &self,
        pool: &PgPool,
        catalog: &Catalog<'_>,
        task: Uuid,
        metadata: &Value,
    ) -> sqlx::Result<Option<Observation>> {
        let binding = &self.record.binding;
        let project = binding.project_id;
        if !binding.enabled || binding.allowed_environments.is_empty() {
            return Ok(None);
        }
        let eligible: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT FROM execution_attempts WHERE task_id=$1)
             AND NOT EXISTS(SELECT FROM task_offer_refusals WHERE task_id=$1 AND
             (project_id<>$2 OR refusal->>'code' NOT IN ('no_node_has_environment','environment_missing_capability','hosted_workspace_capacity_unavailable','hosted_environment_identity_conflict')))"
        ).bind(task).bind(project).fetch_one(pool).await?;
        if !eligible {
            return Ok(None);
        }
        let previous: Option<(Value, i64)> = sqlx::query_as(
            "SELECT refusal,recorded_at_ms FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2
              AND refusal->>'code' IN ('no_node_has_environment','environment_missing_capability','hosted_workspace_capacity_unavailable','hosted_environment_identity_conflict')"
        ).bind(task).bind(project).fetch_optional(pool).await?;
        let mut conn = pool.acquire().await?;
        let mut workspace = scope(&mut conn, project, task).await?;
        drop(conn);
        // Optional home history is negotiated with each worker at poll time.
        workspace.apply_project_defaults(self.projects, project, metadata, false);
        if workspace.blocker(true).is_some() {
            return Ok(None);
        }
        let on: bool = sqlx::query_scalar("SELECT enabled FROM routing_state WHERE singleton")
            .fetch_one(pool)
            .await?;
        let route = match Placement::of(true, on, metadata, 0) {
            Placement::Unchanged => None,
            Placement::Routed(route) => Some(route),
            Placement::Reroute | Placement::Wait => {
                return Ok(Some(Observation {
                    missing_harnesses: Vec::new(),
                    task,
                    refusal: None,
                    previous,
                }));
            }
        };
        let role = aq_role_settings::tasks::effective_role(metadata, &binding.default_role);
        let level = route
            .as_ref()
            .map_or_else(|| binding.default_intelligence.clone(), |r| r.c.to_string());
        let Some(active) = aq_role_settings::active_snapshot(pool)
            .await
            .map_err(|_| sqlx::Error::Protocol("cannot read role snapshot".into()))?
        else {
            return Ok(None);
        };
        let Ok(launch) = active.snapshot.resolve(&role.id, &level) else {
            return Ok(None);
        };
        if !launch.role.enabled {
            return Ok(None);
        }
        let execution = launch.execution;
        let Requirements {
            harnesses,
            services,
            needs,
            postgres17,
        } = requirements(&workspace, metadata, route.as_ref(), &execution.harnesses);
        let workers = WorkerScope {
            binding,
            projects: self.projects,
            offline_after_secs: self.offline_after_secs,
            harnesses: Some(&harnesses),
        };
        let postgres = hosted_environment(&binding.allowed_environments, metadata);
        let hosted = workspace.hosted_postgres || postgres17;
        let pin = workspace
            .hosted_postgres
            .then_some(postgres)
            .or(execution.environment.as_deref());
        let routed = route.as_ref().and_then(|r| r.e.as_deref());
        let mut missing_harnesses = Vec::new();
        let refusal = match aq_environments::place(
            pool, catalog, workers, pin, routed, &needs, None, &services, self.now,
        )
        .await
        {
            Err(missing) => Some(missing),
            Ok((environment, _))
                if postgres17
                    && (environment != postgres || !services.iter().any(|s| s == "postgres")) =>
            {
                Some(OfferRefusal::RouteToolUnavailable {
                    tool: "postgres_17".into(),
                })
            }
            Ok(_)
                if hosted
                    && aq_environments::hosted::hosted_definition_conflict(pool, postgres)
                        .await? =>
            {
                Some(OfferRefusal::HostedEnvironmentIdentityConflict {
                    environment: postgres.into(),
                })
            }
            Ok((environment, _)) => {
                let served = async |scope: WorkerScope<'_>| {
                    if !hosted {
                        return aq_environments::served(
                            pool,
                            catalog,
                            scope,
                            &environment,
                            &needs,
                            self.now,
                        )
                        .await;
                    }
                    if environment != postgres
                        || (workspace.hosted_postgres && !self.hosted_git_enabled)
                        || !execution
                            .confinement
                            .execution_confinement()
                            .require_container
                    {
                        return Ok(false);
                    }
                    aq_environments::hosted::ready(
                        pool,
                        scope,
                        catalog,
                        postgres,
                        &needs,
                        workspace.hosted_postgres,
                        self.now,
                    )
                    .await
                };
                if served(workers).await? {
                    None
                } else if harnesses != execution.harnesses
                    && served(WorkerScope {
                        harnesses: Some(&execution.harnesses),
                        ..workers
                    })
                    .await?
                {
                    missing_harnesses = route
                        .as_ref()
                        .map_or_else(Vec::new, |r| r.required_harnesses());
                    missing_harnesses.sort();
                    missing_harnesses.dedup();
                    None
                } else if hosted {
                    Some(OfferRefusal::HostedWorkspaceCapacityUnavailable)
                } else if !binding.allowed_environments.contains(&environment) {
                    return Ok(None);
                } else {
                    Some(OfferRefusal::NoNodeHasEnvironment {
                        environment,
                        additional_needs: needs
                            .into_iter()
                            .filter(|n| !workspace.service_needs().contains(n))
                            .collect(),
                    })
                }
            }
        };
        Ok(Some(Observation {
            missing_harnesses,
            task,
            refusal,
            previous,
        }))
    }

    /// Compare-and-swap the observed row only. An intervening offer, new
    /// claim or project revision wins. Never evict another task for a scan.
    pub async fn reconcile(&self, pool: &PgPool, observation: Observation) -> sqlx::Result<()> {
        let next = observation.persistable()?;
        let Observation { task, previous, .. } = observation;
        if previous.as_ref().map(|x| &x.0) == next.as_ref() {
            return Ok(());
        }
        let project = self.record.binding.project_id;
        let kept = aq_role_settings::settings(pool)
            .await
            .map_err(|_| sqlx::Error::Protocol("cannot read refusal limit".into()))?
            .limits
            .refusals_kept;
        let mut tx = pool.begin().await?;
        let unchanged: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM project_execution_bindings WHERE project_id=$1 AND revision=$2
                AND deleted IS NULL AND binding->>'enabled'='true' FOR SHARE)
             AND NOT EXISTS(SELECT FROM execution_attempts WHERE task_id=$3)"
        ).bind(project).bind(self.record.revision as i64).bind(task).fetch_one(&mut *tx).await?;
        if !unchanged {
            return Ok(());
        }
        if let Some((old, at)) = previous {
            let changed = if let Some(value) = next {
                sqlx::query(
                    "UPDATE task_offer_refusals SET refusal=$5,recorded_at_ms=$6
                    WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4",
                )
                .bind(task)
                .bind(project)
                .bind(old)
                .bind(at)
                .bind(value)
                .bind(self.now)
                .execute(&mut *tx)
                .await?
            } else {
                sqlx::query("DELETE FROM task_offer_refusals WHERE task_id=$1 AND project_id=$2 AND refusal=$3 AND recorded_at_ms=$4")
                    .bind(task).bind(project).bind(old).bind(at).execute(&mut *tx).await?
            };
            if changed.rows_affected() == 0 {
                return Ok(());
            }
        } else if let Some(value) = next {
            sqlx::query(
                "INSERT INTO task_offer_refusals(task_id,project_id,refusal,recorded_at_ms)
                SELECT $1,$2,$3,$4 WHERE (SELECT count(*) FROM task_offer_refusals)<$5
                ON CONFLICT(task_id) DO NOTHING",
            )
            .bind(task)
            .bind(project)
            .bind(value)
            .bind(self.now)
            .bind(i64::from(kept))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }
}
