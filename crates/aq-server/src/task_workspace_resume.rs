//! Workspace expansion is checkpointed by the existing per-attempt handoff.
//! A fresh admission re-evaluates the reviewed scope and worker capability.
use crate::error::{AppError, db};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub(crate) const HEADER: &str = "aq-workspace-expansion";
pub(crate) const VERSION: &str = "1";
pub(crate) const SERVER_UNSUPPORTED: &str = "workspace_expansion_server_unsupported";
pub(crate) const CHANGED: &str = "workspace_expansion_offer_scope_changed";
pub(crate) const REQUESTED: &str = "workspace_expansion_requested";
pub(crate) const CHECKPOINT: &str = "workspace_expansion_checkpoint_pending";
pub(crate) use aq_playbook_domain::workspace_scope::UNSUPPORTED;
#[cfg(feature = "project_environments")]
pub(crate) use aq_playbook_domain::workspace_scope::hosted_environment;
#[derive(Clone)]
pub(crate) struct Scope {
    base: aq_playbook_domain::workspace_scope::Scope,
    pub history: aq_delivery::git_grant::history::History,
    pub extensions: crate::profiled_execution::git_grant::workspaces::extensions::Plan,
}
impl std::ops::Deref for Scope {
    type Target = aq_playbook_domain::workspace_scope::Scope;
    fn deref(&self) -> &Self::Target {
        &self.base
    }
}
impl std::ops::DerefMut for Scope {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.base
    }
}
impl Scope {
    pub(crate) fn blocker(&self, capable: bool) -> Option<&'static str> {
        self.base
            .blocker(capable)
            .or_else(|| (self.extensions.has_resources() && !capable).then_some(UNSUPPORTED))
    }
    pub(crate) fn requires_workspace(&self) -> bool {
        self.extensions.has_resources() || self.base.requires_workspace()
    }
}
#[cfg(feature = "project_environments")]
pub(crate) async fn hosted_definition_conflict(
    state: &crate::AppState,
    environment: &str,
) -> Result<bool, AppError> {
    aq_environments::hosted::hosted_definition_conflict(&state.store.pool, environment)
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
    aq_environments::hosted::hosted_template_ready(executor, node, boot, project, definition)
        .await
        .map_err(db)
}

async fn supported(connection: &mut PgConnection) -> Result<bool, AppError> {
    aq_playbook_domain::workspace_scope::supported(connection)
        .await
        .map_err(db)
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
            "AQ automatically rechecks same-repository read pins. A changed repository, lost read sharing, or stale write pin needs a new task.workspace.request. Restore read sharing before requesting it again.",
            "workspace_binding_current",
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
    let mut connection = state.store.pool.acquire().await.map_err(db)?;
    // Standing child sources never outlive their mapping, binding or share:
    // revocation and rebinding apply before resume or the next assignment.
    crate::profiled_execution::git_grant::workspaces::submodules::prune(
        &mut connection,
        project,
        task,
    )
    .await
    .map_err(db)?;
    #[cfg_attr(feature = "project_environments", allow(unused_mut))]
    let mut scope = scope(&mut connection, project, task).await?;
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
    let base = aq_playbook_domain::workspace_scope::scope(connection, project, task)
        .await
        .map_err(db)?;
    Ok(Scope {
        base,
        history: Default::default(),
        extensions: Default::default(),
    })
}

pub(crate) async fn freeze(
    connection: &mut PgConnection,
    attempt: Uuid,
    mut scope: Scope,
) -> Result<(), AppError> {
    if scope.requires_workspace || scope.extensions.needs_fence() {
        if scope.read_only_git {
            scope.evidence["read_only_git"] = Value::Bool(true);
            scope.evidence["home_history"] =
                serde_json::to_value(&scope.history).map_err(|_| AppError::Internal)?;
        }
        if scope.hosted_postgres {
            use aq_project_policy::workspace::{Requirement, Service};
            scope.evidence["task_needs"] = serde_json::json!([Requirement::Service {
                service: Service::Postgres,
            }]);
        }
        scope.evidence["available_services"] = serde_json::json!(scope.services);
        if scope.extensions.needs_fence() {
            scope.evidence["source_extensions"] =
                serde_json::to_value(&scope.extensions).map_err(|_| AppError::Internal)?;
        }
        sqlx::query("INSERT INTO task_workspace_offer_fences(attempt_id,scope) VALUES($1,$2)")
            .bind(attempt)
            .bind(&scope.evidence)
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
    supports_history: bool,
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
        if let Some(history) = frozen.remove("home_history")
            && !supports_history
            && (!frozen.contains_key("task_needs")
                || history["branches"]
                    .as_object()
                    .is_some_and(|pins| !pins.is_empty()))
        {
            return Ok(Some("git_history_unsupported"));
        }
        frozen.remove("task_needs");
        if let Some(plan) = frozen.remove("source_extensions") {
            current.extensions = serde_json::from_value(plan).map_err(|_| AppError::Internal)?;
        }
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
    match still_current(connection, project, task, attempt, true, true).await? {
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
