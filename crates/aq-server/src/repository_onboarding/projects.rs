//! Owner dashboard bridge to repository onboarding and live execution policy.
use super::*;
use crate::profiled_execution::{config::ProjectPolicy, policies, project_execution};
use aq_delivery::repository_onboarding::projects::{APP, Mode, Options, Registration};
use aq_supervisor_control::read::{DelegatedSupervisor, acting_supervisor};
use axum::Extension;

static REGISTER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn choices(state: &AppState, submission: Option<&Registration>) -> Result<Options> {
    let config = &state.config;
    let delivery = config.delivery.as_ref();
    let github = delivery.and_then(|d| d.github.as_ref());
    let onboarding = config.onboarding.as_ref();
    let app = github.is_some()
        && onboarding.is_some_and(|o| {
            o.github_app_token_dir.is_some() && !o.credential_profiles.contains_key(APP)
        });
    let mut profiles = Vec::new();
    if app {
        profiles.push(APP.to_owned());
    }
    profiles.extend(
        onboarding
            .into_iter()
            .flat_map(|o| o.credential_profiles.iter())
            .filter(|(key, p)| {
                key.as_str() != APP && p.kind == CredentialKind::HttpsFineGrainedToken
            })
            .map(|(name, _)| name.clone()),
    );
    let snapshot = crate::role_settings::active(&state.store.pool)
        .await?
        .ok_or_else(|| bad("Activate roles and intelligence levels before adding a project."))?;
    if let Some(request) = submission {
        let launch = snapshot
            .resolve(&request.default_role, &request.default_intelligence)
            .map_err(|_| bad("Choose a role and level with compatible execution settings."))?;
        if let Some(environment) = launch.execution.pinned_environments().first()
            && environment != &request.environment
        {
            return Err(AppError::BadRequest(format!(
                "This role requires environment {environment}."
            )));
        }
    }
    let mut environments: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT jsonb_array_elements_text(binding->'allowed_environments')
         FROM project_execution_bindings b
         WHERE to_jsonb(b)->>'deleted' IS NULL ORDER BY 1",
    )
    .fetch_all(&state.store.pool)
    .await
    .map_err(db)?;
    environments.extend(
        snapshot
            .execution_profiles()
            .flat_map(|p| p.pinned_environments().iter().cloned()),
    );
    environments.sort();
    environments.dedup();
    let unavailable = if state.agent_access.is_none()
        || state.source_retention.is_none()
        || onboarding.is_none()
    {
        Some("Configure Graph, source retention and repository onboarding before adding a project.")
    } else if config.profiled_execution.is_none() || config.terminals.is_none() {
        Some("Configure worker execution and terminal protection before adding a project.")
    } else if github.is_none() || delivery.is_none_or(|d| d.git_http_socket.is_none()) {
        Some("Configure GitHub App delivery and the Git service before adding a project.")
    } else if environments.is_empty() {
        Some("Configure a worker environment before adding a project.")
    } else {
        None
    };
    Ok(Options {
        unavailable,
        app_creation: app && config.host_control.is_some(),
        profiles,
        environments,
        owners: github
            .into_iter()
            .flat_map(|g| g.installations.iter().map(|i| i.owner.clone()))
            .collect(),
        roles: snapshot
            .roles()
            .filter(|r| r.enabled)
            .map(|r| r.id.clone())
            .collect(),
        levels: snapshot
            .intelligence_profiles()
            .map(|l| l.id.clone())
            .collect(),
    })
}

pub(super) async fn options(
    State(state): State<AppState>,
    RequireOwner(_): RequireOwner,
    supervisor: Option<Extension<DelegatedSupervisor>>,
) -> Result<Json<Options>> {
    require_dashboard_owner(supervisor)?;
    choices(&state, None).await.map(Json)
}

fn require_dashboard_owner(supervisor: Option<Extension<DelegatedSupervisor>>) -> Result<()> {
    if supervisor.is_some() || acting_supervisor().is_some() {
        return Err(AppError::Forbidden(
            "Only the dashboard owner can register projects.".into(),
        ));
    }
    Ok(())
}

pub(super) async fn register(
    State(state): State<AppState>,
    RequireOwner(owner): RequireOwner,
    supervisor: Option<Extension<DelegatedSupervisor>>,
    Json(request): Json<Registration>,
) -> Result<Json<Value>> {
    require_dashboard_owner(supervisor)?;
    let _guard = REGISTER.lock().await;
    let choices = choices(&state, Some(&request)).await?;
    request.validate(&choices).map_err(bad)?;
    if request.duplicate(&state.store.pool).await.map_err(db)? {
        return Err(AppError::Conflict(
            "The project name or repository is already registered.".into(),
        ));
    }
    let create_new = request.mode == Mode::Create;
    let workspace = request.workspace();
    let op = request.operation_id;
    let command = request.request();
    let mut source = command.onboarding().map_err(bad)?;
    if !create_new {
        source.default_branch = None;
    }
    validate(&state, &source)?;
    let config = state
        .config
        .profiled_execution
        .as_deref()
        .ok_or(AppError::Internal)?;
    // Reject exhausted capacity before touching Graph or creating a repository.
    // save() checks again in the transaction that installs the policy.
    let mut preflight = policies::begin_install(&state).await?;
    policies::fence_configuration_locked(&mut preflight, config).await?;
    project_execution::enforce_limit(&mut preflight, config, Some(source.project_id)).await?;
    preflight.commit().await.map_err(db)?;
    state
        .agent_access
        .as_ref()
        .ok_or(AppError::Internal)?
        .provision_workspace(workspace)
        .await?;
    let project = source.project_id;
    let receipt = if create_new {
        create(&state, owner.id, command).await?
    } else {
        onboard(&state, owner.id, source).await?
    };
    if receipt["disposition"] != "bound" {
        return Ok(Json(receipt));
    }
    let branch = receipt["default_branch"]
        .as_str()
        .ok_or(AppError::Internal)?;
    let policy = ProjectPolicy {
        project_id: project,
        enabled: true,
        priority: 0,
        retention_handle: wire::derived(op, "retention"),
        source: aq_admission::SourceSelection::NamedRef {
            reference: aq_admission::Label::new(format!("refs/heads/{branch}"))
                .map_err(|_| bad("Invalid default branch."))?,
        },
        placement: None,
        agent_grants: None,
    };
    let install = async {
        let tx = policies::begin_install(&state).await?;
        project_execution::save(&state, tx, policy, Some(op)).await
    };
    Ok(Json(match install.await {
        Ok(execution) => {
            json!({"operation_id":op,"disposition":"bound","project_id":project,"default_branch":branch,"execution":execution.enabled})
        }
        Err(error) => {
            let message = match error {
                AppError::Conflict(reason)
                | AppError::BadRequest(reason)
                | AppError::NotFound(reason) => reason,
                _ => "Retry the operation to finish worker setup.".into(),
            };
            json!({"operation_id":op, "project_id":project, "disposition":"incomplete",
                "error":{"code":"execution_incomplete", "message":format!("The repository was bound but worker setup is pending. {message}"), "retry":true}})
        }
    }))
}
