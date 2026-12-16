//! Workspace expansion is checkpointed by the existing per-attempt handoff.
//! A fresh admission re-evaluates the reviewed scope and worker capability.
use crate::error::{AppError, db};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

pub(crate) const HEADER: &str = "aq-workspace-expansion";
pub(crate) const VERSION: &str = "1";
pub(crate) const SERVER_UNSUPPORTED: &str = "workspace_expansion_server_unsupported";
pub(crate) const UNSUPPORTED: &str = "workspace_expansion_worker_unsupported";
pub(crate) const CHANGED: &str = "workspace_expansion_offer_scope_changed";
pub(crate) const REQUESTED: &str = "workspace_expansion_requested";
pub(crate) const CHECKPOINT: &str = "workspace_expansion_checkpoint_pending";
#[cfg(feature = "project_environments")]
pub(crate) fn hosted_environment(allowed: &[String]) -> &'static str {
    // Existing bindings keep their pinned version. The owner explicitly
    // replaces @2 with @3 to use the repaired identity.
    const ORIGINAL: &str = "postgres17-canary@2";
    const REPAIRED: &str = "postgres17-canary@3";
    if allowed.iter().any(|e| e == REPAIRED) && !allowed.iter().any(|e| e == ORIGINAL) {
        REPAIRED
    } else {
        ORIGINAL
    }
}
/// This conflict applies to every worker. Check before a node-specific refusal
/// can mask it, and before asking Git for a source export. The immutable
/// retention check under the quota lock remains authoritative.
#[cfg(feature = "project_environments")]
pub(crate) async fn hosted_definition_conflict(
    state: &crate::AppState,
    environment: &str,
) -> Result<bool, AppError> {
    let (id, version) = environment.split_once('@').ok_or(AppError::Internal)?;
    let pool = &state.store.pool;
    let Some((digest, body)) = aq_environments::admitted_definition(pool, id, version)
        .await
        .map_err(db)?
    else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT FROM admission_artifacts
            WHERE body IS NOT NULL AND descriptor->>'kind'='definition'
              AND descriptor#>>'{artifact,id}'=$1 AND descriptor#>>'{artifact,version}'=$2
              AND (content_digest IS DISTINCT FROM $3 OR body IS DISTINCT FROM $4)
         )",
    )
    .bind(id)
    .bind(version)
    .bind(digest.as_str())
    .bind(body.as_bytes())
    .fetch_one(pool)
    .await
    .map_err(db)
}
#[cfg(feature = "project_environments")]
pub(crate) async fn hosted_template_ready<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    node: Uuid,
    boot: Uuid,
    project: Uuid,
    definition: &aq_admission::ArtifactRef,
) -> Result<bool, AppError> {
    sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM environment_ready r JOIN environment_versions v
                ON r.digests ? v.template_digest
            WHERE r.node_id=$1 AND r.boot_id=$2
                AND v.environment_id=$3 AND v.version=$4 AND v.provides ? 'postgres'
                AND v.project_id=$6 AND (v.version='2' OR (v.version='3' AND EXISTS (
                    SELECT FROM environment_versions original
                    WHERE original.environment_id=v.environment_id AND original.version='2'
                      AND to_jsonb(original)-'version'=to_jsonb(v)-'version'
                )))
                AND NOT EXISTS (
                    SELECT FROM admission_artifacts a
                    WHERE a.body IS NOT NULL AND a.descriptor->>'kind'='definition'
                      AND a.descriptor#>>'{artifact,id}'=$3
                      AND a.descriptor#>>'{artifact,version}'=$4
                      AND a.content_digest IS DISTINCT FROM $5
                )
        )",
    )
    .bind(node)
    .bind(boot)
    .bind(definition.id.as_str())
    .bind(definition.version.as_str())
    .bind(definition.digest.as_str())
    .bind(project)
    .fetch_one(executor)
    .await
    .map_err(db)
}

async fn supported(connection: &mut PgConnection) -> Result<bool, AppError> {
    sqlx::query_scalar("SELECT to_regclass('task_workspace_offer_fences') IS NOT NULL")
        .fetch_one(connection)
        .await
        .map_err(db)
}

#[derive(Clone)]
pub(crate) struct Scope {
    /// Durable requests, independent of worker availability.
    pub evidence: Value,
    blocker: Option<&'static str>,
    requires_workspace: bool,
    supported: bool,
    pub(crate) read_only_git: bool,
    /// Services the offer is sealed with (with project environments, every
    /// requested one); frozen until the attempt ends.
    services: Vec<String>,
}

impl Scope {
    pub(crate) fn apply_project_defaults(
        &mut self,
        config: &aq_project_policy::ProjectConfig,
        project: Uuid,
        metadata: &Value,
    ) {
        if config.hosted_git_postgres_projects.contains(&project)
            && metadata[aq_project_policy::USE_WORKSPACE_DEFAULTS].as_bool() != Some(false)
        {
            self.read_only_git = true;
            self.requires_workspace = true;
            if !self.services.iter().any(|service| service == "postgres") {
                self.services.push("postgres".into());
            }
        }
    }
    pub(crate) fn blocker(&self, capable: bool) -> Option<&'static str> {
        self.blocker.or_else(|| {
            if self.requires_workspace() && !capable {
                Some(UNSUPPORTED)
            } else {
                None
            }
        })
    }

    pub(crate) fn requires_workspace(&self) -> bool {
        self.requires_workspace
            && (self.blocker.is_some()
                || self.read_only_git
                || self.evidence["sources"]
                    .as_array()
                    .is_some_and(|s| !s.is_empty())
                || !self.services.is_empty())
    }

    #[cfg(feature = "project_environments")]
    pub(crate) fn service_needs(&self) -> &[String] {
        &self.services
    }
}

/// Index-only membership prefilter for one bounded Graph ready page.
pub(crate) async fn tasks_with_requirements(
    pool: &PgPool,
    project: Uuid,
    tasks: &[Uuid],
) -> Result<std::collections::BTreeSet<Uuid>, AppError> {
    if tasks.is_empty() {
        return Ok(Default::default());
    }
    let mut connection = pool.acquire().await.map_err(db)?;
    if !supported(&mut connection).await? {
        return Ok(Default::default());
    }
    let rows = sqlx::query_scalar::<_, Uuid>(
        "SELECT task_id FROM task_workspace_sources WHERE home_project_id=$1 AND task_id=ANY($2)
         UNION
         SELECT task_id FROM task_workspace_services WHERE home_project_id=$1 AND task_id=ANY($2)
         UNION
         SELECT task_id FROM task_workspace_creations WHERE home_project_id=$1 AND task_id=ANY($2)",
    )
    .bind(project)
    .bind(tasks)
    .fetch_all(&mut *connection)
    .await
    .map_err(db)?;
    Ok(rows.into_iter().collect())
}

pub(crate) async fn work_reason(
    pool: &PgPool,
    project: Uuid,
    task: Uuid,
    running_attempt: Option<Uuid>,
) -> Result<Option<Value>, AppError> {
    let mut connection = pool.acquire().await.map_err(db)?;
    let scope = scope(&mut connection, project, task).await?;
    let code = match scope.blocker(true) {
        Some(code) => code,
        None => match running_attempt {
            Some(attempt)
                if scope.supported && checkpoint_required(&mut connection, attempt).await? =>
            {
                CHECKPOINT
            }
            _ => return Ok(None),
        },
    };
    let (message, wake_condition) = match code {
        "workspace_creation_pending" => (
            "AQ is waiting for Graph to confirm creation before applying the task’s workspace requirements.",
            "graph_creation_confirmed",
        ),
        "workspace_expansion_approval_pending" => (
            "An owner of the requested project must approve the workspace request. AQ will recheck it automatically.",
            "workspace_request_approved",
        ),
        "workspace_expansion_approval_denied" => (
            "A requested project denied workspace access. Review the request with its project owner.",
            "workspace_request_revised",
        ),
        "workspace_expansion_binding_stale" => (
            "A requested repository binding changed. Ask its project owner to approve a current pin.",
            "workspace_binding_reapproved",
        ),
        SERVER_UNSUPPORTED => (
            "Workspace requirements need an AQ server built with workspace Git routes.",
            "workspace_server_support_enabled",
        ),
        CHECKPOINT => (
            "AQ is waiting for the current attempt to save its work and stop before resuming with the expanded workspace.",
            "workspace_checkpoint_retained",
        ),
        _ => (
            "Workspace services require an AQ server with project environments enabled.",
            "workspace_service_capability_enabled",
        ),
    };
    Ok(Some(
        serde_json::json!({"code":code,"message":message,"wake_condition":wake_condition}),
    ))
}

/// The scope an offer is sealed with. With project environments a requested
/// service stays in it whether or not a node provides it now: placement then
/// waits for a node that lists a providing environment
/// (`no_node_has_environment`) instead of offering the task without it.
pub(crate) async fn scope_at_poll(
    state: &crate::AppState,
    project: Uuid,
    task: Uuid,
) -> Result<Scope, AppError> {
    #[cfg_attr(feature = "project_environments", allow(unused_mut))]
    let mut scope = scope(
        &mut *state.store.pool.acquire().await.map_err(db)?,
        project,
        task,
    )
    .await?;
    // Without project environments no node can provide a service.
    #[cfg(not(feature = "project_environments"))]
    scope.services.clear();
    Ok(scope)
}

/// Only unexpired worker inventories are evidence that a service can run.
#[cfg(feature = "project_environments")]
pub(crate) async fn available_services(
    state: &crate::AppState,
    binding: &aq_project_policy::ProjectBinding,
) -> Result<std::collections::BTreeSet<String>, AppError> {
    let catalog = crate::profiled_execution::definitions::catalog(state, &state.store.pool).await?;
    aq_environments::live_services(
        &state.store.pool,
        &catalog,
        aq_environments::WorkerScope {
            binding,
            projects: &state.config.projects,
            offline_after_secs: state.config.workers.offline_after_secs,
            harnesses: None,
        },
        (state.clock)().timestamp_millis(),
    )
    .await
    .map_err(db)
}

#[cfg(not(feature = "project_environments"))]
pub(crate) async fn available_services(
    _state: &crate::AppState,
    _binding: &aq_project_policy::ProjectBinding,
) -> Result<std::collections::BTreeSet<String>, AppError> {
    Ok(Default::default())
}

pub(crate) async fn service_status(
    state: &crate::AppState,
    project: Uuid,
    task: Uuid,
) -> Result<Value, AppError> {
    let scope = scope_at_poll(state, project, task).await?;
    let mut live = std::collections::BTreeSet::new();
    if !scope.services.is_empty() {
        let binding = crate::project_bindings::current(state, project).await?;
        live = available_services(state, &binding.binding).await?;
    }
    let requested = &scope.evidence["services"];
    let (available, unavailable): (Vec<_>, Vec<_>) = requested
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .partition(|s| scope.services.iter().any(|a| a == s) && live.contains(*s));
    Ok(
        serde_json::json!({"requested":requested,"available":available,
        "unavailable":unavailable,"message": if unavailable.is_empty() { None } else {
            Some("Requested workspace services are unavailable: no live worker lists an allowed environment providing them. AQ offers the task once a node runs an environment that provides them.")
        }}),
    )
}

pub(crate) async fn scope(
    connection: &mut PgConnection,
    project: Uuid,
    task: Uuid,
) -> Result<Scope, AppError> {
    if !supported(connection).await? {
        return Ok(Scope {
            evidence: serde_json::json!({"sources":[],"services":[]}),
            blocker: None,
            requires_workspace: false,
            supported: false,
            read_only_git: false,
            services: vec![],
        });
    }
    let row = sqlx::query(
        "WITH sources AS (
             SELECT s.*, p.project_id IS NOT NULL
                 AND p.binding->>'enabled'='true'
                 AND p.revision=s.project_revision
                 AND p.binding->>'repository_id'=s.repository_id::text
                 AND p.binding->>'repository_binding_generation'=s.binding_generation::text
                 AS current_binding
             FROM task_workspace_sources s
             LEFT JOIN project_execution_bindings p ON p.project_id=s.target_project_id
             WHERE s.home_project_id=$1 AND s.task_id=$2
         ), services AS (
             SELECT service FROM task_workspace_services WHERE home_project_id=$1 AND task_id=$2
         )
         SELECT
             jsonb_build_object('sources',COALESCE((
                 SELECT jsonb_agg(to_jsonb(s)-'current_binding' ORDER BY s.target_project_id)
                 FROM sources s WHERE s.state='approved'
             ),'[]'::jsonb),'services',COALESCE((
                 SELECT jsonb_agg(service ORDER BY service) FROM services
             ),'[]'::jsonb)) AS evidence,
             EXISTS(SELECT 1 FROM task_workspace_creations
                    WHERE home_project_id=$1 AND task_id=$2) AS creation_pending,
             EXISTS(SELECT 1 FROM sources WHERE state='denied') AS denied,
             EXISTS(SELECT 1 FROM sources WHERE state='pending') AS pending,
             EXISTS(SELECT 1 FROM sources WHERE state='approved' AND current_binding IS NOT TRUE) AS stale,
             EXISTS(SELECT 1 FROM sources) OR EXISTS(SELECT 1 FROM services) AS required",
    )
    .bind(project)
    .bind(task)
    .fetch_one(connection)
    .await
    .map_err(db)?;
    let evidence: Value = row.get("evidence");
    let services = evidence["services"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    Ok(Scope {
        evidence,
        services,
        blocker: match (
            row.get("creation_pending"),
            row.get("denied"),
            row.get("pending"),
            row.get("stale"),
        ) {
            (true, _, _, _) => Some("workspace_creation_pending"),
            (_, true, _, _) => Some("workspace_expansion_approval_denied"),
            (_, _, true, _) => Some("workspace_expansion_approval_pending"),
            (_, _, _, true) => Some("workspace_expansion_binding_stale"),
            _ => None,
        },
        requires_workspace: row.get("required"),
        supported: true,
        read_only_git: false,
    })
}

pub(crate) async fn freeze(
    connection: &mut PgConnection,
    attempt: Uuid,
    mut scope: Scope,
) -> Result<(), AppError> {
    if scope.requires_workspace {
        if scope.read_only_git {
            use aq_project_policy::workspace::{Requirement, Service};
            scope.evidence["read_only_git"] = Value::Bool(true);
            scope.evidence["task_needs"] = serde_json::json!([Requirement::Service {
                service: Service::Postgres,
            }]);
        }
        scope.evidence["available_services"] = serde_json::json!(scope.services);
        sqlx::query("INSERT INTO task_workspace_offer_fences(attempt_id,scope) VALUES($1,$2)")
            .bind(attempt)
            .bind(scope.evidence)
            .execute(connection)
            .await
            .map_err(db)?;
    }
    Ok(())
}

pub(crate) async fn still_current(
    connection: &mut PgConnection,
    project: Uuid,
    task: Uuid,
    attempt: Uuid,
    capable: bool,
) -> Result<Option<&'static str>, AppError> {
    let mut current = scope(connection, project, task).await?;
    if !current.supported {
        return Ok(None);
    }
    let mut offered: Option<Value> =
        sqlx::query_scalar("SELECT scope FROM task_workspace_offer_fences WHERE attempt_id=$1")
            .bind(attempt)
            .fetch_optional(connection)
            .await
            .map_err(db)?;
    // Inventory changes affect the next offer, not an attempt already offered.
    if let Some(frozen) = offered.as_mut().and_then(Value::as_object_mut) {
        if let Some(available) = frozen.remove("available_services") {
            current.services = serde_json::from_value(available).map_err(|_| AppError::Internal)?;
        }
        current.read_only_git = frozen.remove("read_only_git") == Some(Value::Bool(true));
        current.requires_workspace |= current.read_only_git;
        frozen.remove("task_needs");
    }
    if let Some(blocker) = current.blocker(capable) {
        return Ok(Some(blocker));
    }
    let matches = offered
        .as_ref()
        .map_or(!current.requires_workspace, |offered| {
            offered == &current.evidence
        });
    Ok((!matches).then_some(CHANGED))
}

pub(crate) async fn fence_start(
    connection: &mut PgConnection,
    project: Uuid,
    task: Uuid,
    attempt: Uuid,
) -> Result<(), AppError> {
    match still_current(connection, project, task, attempt, true).await? {
        Some(reason) => Err(AppError::Conflict(reason.into())),
        None => Ok(()),
    }
}

pub(crate) async fn checkpoint_required(
    connection: &mut PgConnection,
    attempt: Uuid,
) -> Result<bool, AppError> {
    if !supported(connection).await? {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM attempt_handoffs
                       WHERE attempt_id=$1 AND reason='workspace_expansion')
             OR EXISTS(SELECT 1 FROM task_workspace_sources WHERE requested_attempt_id=$1)
             OR EXISTS(SELECT 1 FROM task_workspace_services WHERE requested_attempt_id=$1)",
    )
    .bind(attempt)
    .fetch_one(connection)
    .await
    .map_err(db)
}

pub(crate) async fn fence_completion(
    connection: &mut PgConnection,
    attempt: Uuid,
) -> Result<(), AppError> {
    if checkpoint_required(connection, attempt).await? {
        return Err(AppError::Conflict(REQUESTED.into()));
    }
    Ok(())
}
