//! Compose startup instructions and permissions from the active role snapshot and project binding.
use super::{now, refused, result_startup::ReportingInstruction};
use crate::{
    AppState,
    agent_access::scheduling::TaskContext,
    error::AppError,
    profiled_execution::{
        context_projection::{self, Projection},
        policy_retry,
    },
    project_bindings::domain::{EligibilityRequest, FrozenProjectBinding, ProjectRecord},
};
use aq_profiles::{
    GraphAccessPolicy, GraphAccessPolicyKind,
    roles::{self, Snapshot, StartupInput, StartupText},
};
use aq_role_settings::refusals;
use aq_selection::{CapabilitySnapshot, PreparedLaunch};
use aq_session_api::Permission;
use serde_json::Value;
use uuid::Uuid;

/// The launch rendered for one installed harness.
pub struct Prepared {
    pub launch: PreparedLaunch,
    pub startup: StartupText,
    pub policy: GraphAccessPolicy,
    pub reporting: Option<ReportingInstruction>,
}
pub struct Compiled {
    pub frozen: FrozenProjectBinding,
    pub projection: Projection,
    /// The active role snapshot the launch was resolved from.
    pub snapshot: Snapshot,
    pub role: String,
    pub level: String,
    pub prepared: Vec<Prepared>,
    /// What the role asks for, and what the project's ceilings leave of it.
    pub requested: Vec<Permission>,
    pub effective: Vec<Permission>,
    /// The identity of the task thread in the startup text, when it has one.
    pub thread_identity: Option<String>,
    pub work_kind: Option<String>,
    /// A routed task's harness and provider limits (spec 0011 §4).
    pub route: Option<aq_routing::RouteLimits>,
    pub workspace_alternative: bool,
    pub integration: Option<aq_delivery::local_integration::Plan>,
    pub policy_retry: Option<(policy_retry::Input, aq_admission::Digest)>,
}
impl Compiled {
    pub fn launch(&self) -> Result<roles::Launch<'_>, AppError> {
        self.snapshot
            .resolve(&self.role, &self.level)
            .map_err(|_| refused("role/intelligence snapshot resolution"))
    }
}
/// The level a task runs on: the class it was routed to (a level's id is the
/// router's class, spec 0014 §5.2), otherwise the project's default.
pub fn level(route: Option<&aq_routing::CompactRoute>, default_intelligence: &str) -> String {
    route.map_or_else(|| default_intelligence.to_string(), |r| r.c.to_string())
}
/// The operations the graph access policy speaks of. The other operations a
/// role lists are agent grants, sealed from the manifest's permission plan.
const GRAPH_OPERATIONS: [&str; 3] = ["task.read", "knowledge.read", roles::SOURCE_WRITE];

pub const INELIGIBLE: &str = "project binding does not admit this node now: ";
/// `predecessor` is the attempt a replacement continues (spec 0017 §5.4).
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(feature = "project_environments"), allow(unused_variables))]
pub async fn compile(
    state: &AppState,
    record: &ProjectRecord,
    node: Uuid,
    snapshot: &CapabilitySnapshot,
    context: &TaskContext,
    metadata: &Value,
    route: Option<&aq_routing::CompactRoute>,
    predecessor: Option<Uuid>,
    workspace: &crate::task_workspace_resume::Scope,
) -> Result<Compiled, AppError> {
    let binding = &record.binding;
    let active = crate::role_settings::active(&state.store.pool)
        .await?
        .ok_or_else(|| refused("active role snapshot missing"))?;
    let role = aq_role_settings::tasks::effective_role(metadata, &binding.default_role).id;
    let level = level(route, &binding.default_intelligence);
    let launch = active
        .resolve(&role, &level)
        .map_err(|_| refused("effective role/intelligence resolution"))?;
    if !launch.role.enabled {
        return Err(refused("role disabled"));
    }
    let execution = launch.execution;
    let qualification = route
        .and_then(|r| r.balancing.as_ref())
        .and_then(|p| p.qualification.as_ref());
    // A stored automatic route can predate a change to the level.
    if (!launch.intelligence.automatic_routing
        && route.is_some_and(|r| r.s == aq_routing::Source::Router))
        || qualification
            .is_some_and(|required| !aq_selection::has_approved_candidate(&launch, required))
    {
        let reason = refusals::OfferRefusal::RouteApprovalMissing;
        return Err(crate::role_settings::offer_refused(
            state,
            context.revision.task_id,
            binding.project_id,
            &reason,
        )
        .await);
    }
    let requirements = qualification.map_or(&[][..], |q| q.capabilities.as_slice());
    // A route cannot confer Git access or add a service to the reviewed
    // workspace. Verify the actual scope again when composing each offer.
    #[cfg(feature = "project_environments")]
    let requested_environment = aq_playbook_domain::placement_preflight::requirements(
        workspace,
        metadata,
        route,
        &execution.harnesses,
    );
    #[cfg(not(feature = "project_environments"))]
    let (environment, workspace_alternative) = (execution.environment.clone(), false);
    #[cfg(feature = "project_environments")]
    let workers = aq_environments::WorkerScope {
        binding,
        projects: &state.config.projects,
        offline_after_secs: state.config.workers.offline_after_secs,
        harnesses: Some(&requested_environment.harnesses),
    };
    #[cfg(feature = "project_environments")]
    let postgres =
        crate::task_workspace_resume::hosted_environment(&binding.allowed_environments, metadata);
    #[cfg(feature = "project_environments")]
    let (catalog, environment, workspace_alternative, needs) = {
        let catalog = super::super::definitions::catalog(state, &state.store.pool).await?;
        let (pool, pinned) = (&state.store.pool, execution.environment.as_deref());
        let hosted = workspace.hosted_postgres.then_some(postgres);
        let needs_pg17 = requirements.iter().any(|c| c == "postgres_17")
            && workspace.service_needs().iter().any(|s| s == "postgres");
        if hosted.is_some() || needs_pg17 {
            let listed = snapshot
                .harnesses
                .iter()
                .find(|h| catalog.is_admitted(postgres, &h.environment));
            let shortfall = if !execution
                .confinement
                .execution_confinement()
                .require_container
            {
                Some(HostedShortfall::Task(
                    "hosted_workspace_execution_not_container",
                ))
            } else if !binding.allowed_environments.iter().any(|e| e == postgres) {
                Some(HostedShortfall::Task(
                    "hosted_workspace_environment_not_allowed",
                ))
            } else {
                match (&snapshot.target, listed) {
                    (aq_selection::ExecutionTarget::Worker { boot_id, .. }, Some(h)) => {
                        (!crate::task_workspace_resume::hosted_template_ready(
                            pool,
                            node,
                            *boot_id,
                            binding.project_id,
                            &h.environment,
                        )
                        .await?)
                            .then_some(HostedShortfall::Node(
                                "hosted_workspace_template_not_ready_on_boot",
                            ))
                    }
                    _ => Some(HostedShortfall::Node(
                        "hosted_workspace_environment_not_listed",
                    )),
                }
            };
            if let Some(shortfall) = shortfall {
                return Err(hosted_unavailable(
                    state,
                    binding,
                    node,
                    context.revision.task_id,
                    metadata,
                    shortfall,
                )
                .await);
            }
        }
        let routed = route.and_then(|r| r.e.as_deref());
        let services = requested_environment.services.as_slice();
        let needs = requested_environment.needs;
        let placed = aq_environments::place(
            pool,
            &catalog,
            workers,
            hosted.or(pinned),
            routed,
            &needs,
            predecessor,
            services,
            (state.clock)().timestamp_millis(),
        );
        match placed.await {
            Ok((environment, alternative)) => {
                let alternative =
                    alternative || hosted.is_some() && pinned.is_some_and(|e| e != environment);
                (catalog, environment, alternative, needs)
            }
            Err(hold) => {
                let (task, project) = (context.revision.task_id, binding.project_id);
                return Err(crate::role_settings::offer_refused(state, task, project, &hold).await);
            }
        }
    };
    if !binding.allowed_environments.contains(&environment) {
        return Err(refused("environment not allowed by project"));
    }
    let eligibility = crate::project_bindings::check_workspace_eligibility(
        state,
        binding.project_id,
        &EligibilityRequest {
            expected_project_revision: record.revision,
            node_id: node,
            environment: environment.clone(),
            role: role.clone(),
            intelligence_profile: level.clone(),
            execution_profile: execution.id.clone(),
            snapshot_digest: active.digest().to_string(),
        },
        workspace_alternative,
    )
    .await?;
    let ineligible =
        || AppError::Conflict(format!("{INELIGIBLE}{}", eligibility.reasons.join(",")));
    let frozen = (eligibility.frozen_binding.clone())
        .filter(|_| eligibility.eligible)
        .ok_or_else(ineligible)?;
    // The scheduler holds the project's own ceilings (spec 0014 §6.2).
    let ceilings: Vec<Permission> = (binding.ceilings.permissions.iter())
        .map(|p| Permission {
            operation: p.operation.clone(),
            scope_reference: p.scope_reference.clone(),
        })
        .collect();
    let (project, repository) = (binding.project_id, binding.repository_id);
    let retry_check = {
        let workspace = binding.graph_workspace_id;
        let scope = (project, workspace, context.revision.task_id);
        let repo = (repository, binding.repository_binding_generation);
        aq_playbook_domain::retry_check::read(&state.store.pool, scope, repo, predecessor).await
    };
    let integration = {
        let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
        super::super::local_integration::active(&mut conn, context.revision.task_id).await?
    };
    let policy_retry = {
        let mut conn = state.store.pool.acquire().await.map_err(crate::error::db)?;
        // No predecessor means no retry input, even with retained blocker results.
        let retry = policy_retry::active(&mut conn, context.revision.task_id, predecessor).await?;
        if let Some(retry) = &retry {
            retry.check_scope(
                binding,
                record.revision,
                &context.revision,
                &context.context,
            )?;
        }
        retry.map(|retry| (retry.input, retry.pin))
    };
    if let Some(plan) = &integration {
        let raw = &context.context;
        let content = aq_profiled_state::task_content::of(
            &context.revision.task_id.to_string(),
            &raw["node"],
            raw["edges"]
                .as_array()
                .ok_or_else(|| refused("integration task edges unavailable"))?,
        );
        if context.truncated
            || plan.project != project
            || plan.repository != repository
            || plan.generation != binding.repository_binding_generation
            || plan.task.workspace_id != context.revision.workspace_id
            || content.as_ref() != Some(&plan.original_content)
        {
            return Err(refused("integration task or repository content changed"));
        }
    }
    let requested = roles::requested_permissions(launch.role, project, repository);
    let effective = requested.effective(&ceilings, &ceilings);
    let writable = effective.iter().any(|p| p.operation == roles::SOURCE_WRITE);
    let requested = requested.into_permissions();
    if !requirements.is_empty() {
        #[cfg(feature = "project_environments")]
        let tools = RouteTools {
            writable,
            git: workspace.read_only_git,
            // The admitted hosted template is the one qualified for v17.
            // A generic postgres service alone proves no specific version.
            pg17: workspace.service_needs().iter().any(|s| s == "postgres")
                && environment == postgres,
            // Placement checked the label. The digest check below filters
            // the selected worker's actual inventory, including on retries.
            browser: requested_environment
                .services
                .iter()
                .any(|s| s == "browser"),
        };
        #[cfg(not(feature = "project_environments"))]
        let tools = RouteTools {
            writable,
            git: workspace.read_only_git,
            ..Default::default()
        };
        if let Some(tool) = tools.missing(requirements) {
            let reason = refusals::OfferRefusal::RouteToolUnavailable { tool };
            return Err(crate::role_settings::offer_refused(
                state,
                context.revision.task_id,
                project,
                &reason,
            )
            .await);
        }
    }
    let projection = context_projection::project(
        context,
        project,
        repository,
        binding.graph_workspace_id,
        &effective,
        now(state)?,
    )
    .map_err(|_| refused("graph policy projection"))?;
    // Additional opaque project context references need an owned delivery policy.
    if !binding.context.is_empty() {
        return Err(refused("opaque project context unsupported"));
    }
    let mut harnesses = snapshot
        .harnesses
        .iter()
        .filter(|h| {
            execution.harnesses.contains(&h.harness)
                && (h.environment.id.as_str() == environment
                    || format!(
                        "{}@{}",
                        h.environment.id.as_str(),
                        h.environment.version.as_str()
                    ) == environment)
        })
        .collect::<Vec<_>>();
    // The catalog may have advanced since the last worker inventory.
    // Check the selected harness against the whole task on one exact digest.
    #[cfg(feature = "project_environments")]
    // Preserve candidates for the routing owner. Only that stage can
    // distinguish a missing required harness from a provider quota wait.
    harnesses.retain(|h| {
        catalog.allows(node, binding, &environment, &h.environment)
            && (needs.is_empty() || catalog.serves(&h.environment, &needs))
    });
    #[cfg(feature = "project_environments")]
    if workspace.hosted_postgres || requirements.iter().any(|s| s == "postgres_17") {
        harnesses.retain(|h| {
            h.capabilities.iter().any(|c| {
                c.version == 1
                    && c.id.as_str() == aq_selection::ConfinementMode::Container.capability()
            }) && catalog.is_admitted(postgres, &h.environment)
        });
        if harnesses.is_empty() {
            let shortfall = HostedShortfall::Node("hosted_workspace_harness_container_unavailable");
            return Err(hosted_unavailable(
                state,
                binding,
                node,
                context.revision.task_id,
                metadata,
                shortfall,
            )
            .await);
        }
    }
    harnesses.sort_by(|a, b| {
        a.harness
            .cmp(&b.harness)
            .then(a.cli_version.cmp(&b.cli_version))
    });
    harnesses.dedup_by(|a, b| a.harness == b.harness);
    #[cfg(feature = "project_environments")]
    if harnesses.is_empty() {
        let task = context.revision.task_id;
        let listed = (
            &catalog,
            environment.as_str(),
            needs.as_slice(),
            workspace.service_needs(),
        );
        return Err(unlisted(state, task, workers, listed).await);
    }
    if harnesses.is_empty() || harnesses.len() > 16 {
        return Err(refused("harness count outside 1..16"));
    }
    let task = String::from_utf8(projection.bytes.clone())
        .map_err(|_| refused("task projection UTF-8"))?;
    let work_kind =
        aq_agent_grants::store::ensured_work(&state.store.pool, &context.context["node"], project)
            .await
            .map_err(crate::error::db)?
            .and_then(|work| work.kind);
    let startup_limits = aq_role_settings::settings(&state.store.pool)
        .await
        .map_err(crate::role_settings::error)?
        .limits
        .startup;
    let capture_policy =
        crate::milestones::policy(&state.store.pool, project, context.revision.task_id).await?;
    let milestone = crate::milestones::startup(capture_policy.as_ref());
    let project_notes = binding.role_notes.get(&role).cloned();
    let project_notes = if milestone.is_empty() {
        project_notes
    } else {
        Some(format!("{}{milestone}", project_notes.unwrap_or_default()))
    };
    let thread = crate::agent_access::task_thread::startup_input(
        state,
        project,
        context.revision.task_id,
        work_kind.as_deref(),
        startup_limits,
    )
    .await;
    let thread_identity = thread.as_ref().map(|input| input.identity.clone());
    let thread = thread.map(|input| input.text);
    // The bound is the execution profile's, after the ceiling Setting (not the
    // project's or the harness's qualified `context_bytes`). An owner's retry
    // of a task held over the limit lifts both, up to what a renderer delivers.
    let overridden =
        crate::role_settings::startup_overridden(state, context.revision.task_id).await;
    let limit = if overridden {
        aq_role_settings::startup::CEILING_MAX
    } else {
        startup_limits.limit(execution.limits.startup_context_bytes)
    };
    let graph: Vec<Permission> = (effective.iter())
        .filter(|p| GRAPH_OPERATIONS.contains(&p.operation.as_str()))
        .cloned()
        .collect();
    let context_revision = format!(
        "{}:{}:{}",
        context.revision.task_id, context.revision.version, context.revision.content_revision
    );
    let platform = roles::platform_text(&environment);
    // An admitted version's own platform text wins over the shipped one.
    #[cfg(feature = "project_environments")]
    let platform = catalog.platform_text(&environment).unwrap_or(platform);
    // Node qualification (and so its check list) exists only with project environments.
    #[cfg(feature = "project_environments")]
    let sandbox_check = super::qualification::sandbox_check(&state.store.pool, project).await?;
    #[cfg(not(feature = "project_environments"))]
    let sandbox_check: Vec<String> = Vec::new();
    let mut prepared = Vec::new();
    for harness in harnesses {
        let reporting = super::result_startup::for_adapter(state, &harness.adapter)?;
        let gate = crate::owner_gates::StartupGate {
            task: &context.revision,
            project,
            project_revision: record.revision,
            predecessor,
            environment: &environment,
            harness: &harness.harness,
            execution_profile: &execution.id,
            profile_limit: execution.limits.startup_context_bytes,
            ceiling: startup_limits.ceiling_bytes,
        };
        let startup = crate::owner_gates::resolve_startup(
            state,
            gate,
            &StartupInput {
                platform,
                role: launch.role,
                project_notes: project_notes.as_deref(),
                // The platform text directs agents to the repository's notes.
                repository_notes: None,
                task: &task,
                task_thread: thread.as_deref(),
                reporting: reporting.as_ref().map(|r| r.text.as_str()),
            },
            execution,
            limit,
        )
        .await?;
        let admitted_startup_limit = limit.max(startup.rendered.len() as u64);
        let mut startup = if let Some((input, _)) = &policy_retry {
            let text = match input.startup(admitted_startup_limit, startup.rendered.len()) {
                Ok(text) => text,
                Err(error) => {
                    let refusal =
                        aq_role_settings::refusals::OfferRefusal::RetryPatchExceedsBudget {
                            predecessor: predecessor.ok_or(AppError::Internal)?,
                            bytes: input.startup_bytes(startup.rendered.len())?,
                            limit: admitted_startup_limit,
                        };
                    crate::role_settings::offer_refused(
                        state,
                        context.revision.task_id,
                        project,
                        &refusal,
                    )
                    .await;
                    return Err(error);
                }
            };
            startup.with_retry_evidence(|_| Some(text))
        } else if let Some(plan) = &integration {
            let text = plan
                .startup(limit, startup.rendered.len())
                .ok_or_else(|| refused("retained integration input exceeds startup budget"))?;
            startup.with_retry_evidence(|_| Some(text))
        } else {
            startup.with_retry_evidence(|used| retry_check.as_ref()?.startup(limit, used))
        };
        if writable {
            advise_handoff(
                &mut startup,
                admitted_startup_limit,
                binding.publication.as_ref().map(|p| p.target.as_str()),
                workspace.read_only_git,
                &sandbox_check,
            );
        }
        let policy = GraphAccessPolicy {
            schema_version: 1,
            kind: GraphAccessPolicyKind::PreselectionGraphAccessPolicyV1,
            project_binding_id: project,
            project_revision: record.revision,
            source_context_revision: context_revision.clone(),
            context_digest: digest(&projection.context)?,
            instructions_digest: digest(&startup.rendered)?,
            tool_policy_digest: digest(&(&requested, &effective))?,
            effective_permissions: graph.clone(),
            scope: projection.scope.clone(),
        };
        policy
            .validate_context(&projection.context)
            .map_err(|_| refused("project policy context"))?;
        let launch_digest = aq_selection::digest(&(
            active.digest(),
            (&role, &level, &execution.id),
            (&harness.harness, &environment),
            &startup.rendered,
            (&requested, &effective),
            &context_revision,
        ))
        .map_err(|_| AppError::Internal)?;
        prepared.push(Prepared {
            launch: PreparedLaunch {
                digest: launch_digest,
                harness: harness.harness.clone(),
                environment: environment.clone(),
                startup_bytes: startup.rendered.len() as u64,
                startup_limit_bytes: admitted_startup_limit,
            },
            startup,
            policy,
            reporting,
        });
    }
    Ok(Compiled {
        frozen,
        projection,
        role,
        level,
        prepared,
        requested,
        effective,
        thread_identity,
        work_kind,
        route: route.map(aq_routing::CompactRoute::limits),
        workspace_alternative,
        snapshot: active,
        integration,
        policy_retry,
    })
}
/// Apply to every writable launch, including custom roles and environments.
/// Required context and retained evidence have first claim on the byte budget.
fn advise_handoff(
    startup: &mut StartupText,
    limit: u64,
    target: Option<&str>,
    history: bool,
    sandbox_check: &[String],
) {
    let Some((roles::StartupPart::Platform, platform)) = startup.instructions.first_mut() else {
        return;
    };
    let mut note = String::from(
        "\n\nBefore handoff, follow the repository's AGENTS.md and .aq/PRIME.md when present. Finish the change, then integrate the latest target branch if authorized. In a managed checkout use AQ's supplied base and leave publication to AQ. Resolve in-scope conflicts before calculating versions or migration numbers with repository tools. Review the diff and rerun affected checks. Report unresolved paths and any sync still needed. Numbers are provisional until delivery.",
    );
    if let Some(target) = target {
        note.push_str(&format!(" Configured publication ref {target:?}."));
    }
    if history {
        note.push_str(
            " Mounted history is a frozen snapshot. Inspect AQ's checkout notes before using it.",
        );
    }
    // The project's `sandbox_check`, the commands every node qualified with.
    if !sandbox_check.is_empty() {
        let commands: Vec<String> = sandbox_check.iter().map(|c| format!("`{c}`")).collect();
        note.push_str(&format!(
            " Before handing back, run: {}.",
            commands.join("; ")
        ));
    }
    if (startup.rendered.len() + note.len()) as u64 <= limit {
        startup.rendered.insert_str(platform.len(), &note);
        platform.push_str(&note);
    }
}

#[test]
fn handoff_guidance_preserves_custom_context_and_its_limit() {
    use roles::StartupPart;
    let mut startup = StartupText {
        instructions: vec![
            (StartupPart::Platform, "Custom environment".into()),
            (StartupPart::Role, "Custom role".into()),
        ],
        rendered: "Custom environment\n\nCustom role".into(),
    }
    .with_retry_evidence(|_| Some("Retained patch".into()));
    let original = startup.clone();
    let target = Some("refs/heads/release/2");
    advise_handoff(&mut startup, u64::MAX, target, true, &[]);
    assert!(!startup.rendered.contains("Before handing back"));
    let mut checked = original.clone();
    let checks = ["cargo test -p aq-git".to_string(), "pg_isready".to_string()];
    advise_handoff(&mut checked, u64::MAX, target, true, &checks);
    assert!(
        checked
            .rendered
            .contains("Before handing back, run: `cargo test -p aq-git`; `pg_isready`."),
        "{}",
        checked.rendered
    );
    assert!(startup.rendered.contains("refs/heads/release/2"));
    assert!(startup.rendered.contains("frozen snapshot"));
    assert!(startup.rendered.ends_with("Custom role\n\nRetained patch"));
    assert_eq!(
        startup.rendered,
        startup
            .instructions
            .iter()
            .map(|(_, s)| s.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    );
    let mut tight = original.clone();
    advise_handoff(
        &mut tight,
        startup.rendered.len() as u64 - 1,
        target,
        true,
        &[],
    );
    assert_eq!(tight, original);
}

/// A poll declined a task's hosted Git and PostgreSQL workspace. The poll
/// decision names the exact cause with the evidence names
/// `task.admission.inspect` reports for each node component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HostedShortfall {
    /// The polling node lacks a component another node may still provide.
    Node(&'static str),
    /// No node can provide the workspace until the server, project or task
    /// changes.
    Task(&'static str),
}

/// The poll decisions of [`HostedShortfall`]. A shortfall returned from
/// composition carries one of these after [`HOSTED_SHORTFALL`].
pub(super) const HOSTED_CODES: [&str; 9] = [
    "hosted_workspace_git_home_unavailable",
    "hosted_workspace_execution_not_container",
    "hosted_workspace_environment_not_allowed",
    "hosted_workspace_backend_not_docker_local",
    "hosted_workspace_container_confinement_unavailable",
    "hosted_workspace_bind_paths_unadvertised",
    "hosted_workspace_environment_not_listed",
    "hosted_workspace_harness_container_unavailable",
    "hosted_workspace_template_not_ready_on_boot",
];
pub(super) const HOSTED_SHORTFALL: &str = "hosted workspace shortfall: ";

impl HostedShortfall {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::Node(code) | Self::Task(code) => code,
        }
    }
}

/// The decision code of a shortfall [`compile`] returned.
pub(super) fn hosted_code(reason: &str) -> Option<&'static str> {
    let code = reason.strip_prefix(HOSTED_SHORTFALL)?;
    HOSTED_CODES.into_iter().find(|known| *known == code)
}

/// Record `shortfall` for `task` and return the poll's refusal.
///
/// First-placement preflight owns the fleet-wide observation of a task
/// without attempt history. A task with history, including a retry, is held
/// with `hosted_workspace_capacity_unavailable` only when no node can host
/// it: a node-local shortfall does not hold the task while another node is
/// admitted with every hosted component ready at this poll. That node's own
/// poll still decides its slots, claims and boot.
pub(super) async fn hosted_unavailable(
    state: &AppState,
    binding: &crate::project_bindings::domain::ProjectBinding,
    node: Uuid,
    task: Uuid,
    metadata: &Value,
    shortfall: HostedShortfall,
) -> AppError {
    let refusal = refusals::OfferRefusal::HostedWorkspaceCapacityUnavailable;
    let project = binding.project_id;
    let has_history = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT FROM execution_attempts WHERE task_id=$1)",
    )
    .bind(task)
    .fetch_one(&state.store.pool)
    .await
    .inspect_err(
        |error| tracing::warn!(%task, %error, "could not check hosted workspace attempt history"),
    )
    .unwrap_or(false);
    let served_elsewhere = match shortfall {
        HostedShortfall::Node(_) if has_history => {
            admitted_elsewhere(state, binding, node, metadata).await
        }
        _ => None,
    };
    if has_history && served_elsewhere.is_none() {
        crate::role_settings::offer_refused(state, task, project, &refusal).await;
    } else if let Some(other) = served_elsewhere {
        tracing::debug!(
            %task, %node, admitted = %other, code = shortfall.code(),
            "hosted workspace shortfall is local to this node; another node is admitted"
        );
    }
    AppError::Conflict(format!("{HOSTED_SHORTFALL}{}", shortfall.code()))
}

/// Another node admitted for the task's hosted workspace now, by the
/// evidence `task.admission.inspect` reports. `None` on a read failure, so
/// the hold is recorded as before.
#[cfg(feature = "project_environments")]
async fn admitted_elsewhere(
    state: &AppState,
    binding: &crate::project_bindings::domain::ProjectBinding,
    node: Uuid,
    metadata: &Value,
) -> Option<Uuid> {
    let pool = &state.store.pool;
    let environment =
        crate::task_workspace_resume::hosted_environment(&binding.allowed_environments, metadata);
    let catalog = super::super::definitions::catalog(state, pool).await.ok()?;
    let scope = aq_environments::WorkerScope {
        binding,
        projects: &state.config.projects,
        offline_after_secs: state.config.workers.offline_after_secs,
        harnesses: None,
    };
    let now = (state.clock)().timestamp_millis();
    let nodes = aq_environments::hosted::inspect(pool, scope, &catalog, environment, now)
        .await
        .inspect_err(|error| tracing::warn!(%error, "could not inspect hosted workspace nodes"))
        .ok()?;
    nodes
        .into_iter()
        .find(|n| n.node_id != node && n.admitted)
        .map(|n| n.node_id)
}
#[cfg(not(feature = "project_environments"))]
async fn admitted_elsewhere(
    _: &AppState,
    _: &crate::project_bindings::domain::ProjectBinding,
    _: Uuid,
    _: &Value,
) -> Option<Uuid> {
    None
}
/// This node does not list `environment`: another node may take the task, or,
/// when no node lists it, the task waits with that reason (spec 0017 §5.4).
#[cfg(feature = "project_environments")]
async fn unlisted(
    state: &AppState,
    task: Uuid,
    workers: aq_environments::WorkerScope<'_>,
    (catalog, environment, needs, workspace): (
        &aq_environments::Catalog<'_>,
        &str,
        &[String],
        &[String],
    ),
) -> AppError {
    let (pool, now) = (&state.store.pool, (state.clock)().timestamp_millis());
    let project = workers.binding.project_id;
    let Ok(listed) = aq_environments::served(pool, catalog, workers, environment, needs, now).await
    else {
        return AppError::Internal;
    };
    if listed {
        return AppError::Conflict(format!("{INELIGIBLE}environment_not_on_node"));
    }
    let refusal = refusals::OfferRefusal::NoNodeHasEnvironment {
        additional_needs: needs
            .iter()
            .filter(|label| !workspace.contains(label))
            .cloned()
            .collect(),
        environment: environment.into(),
    };
    crate::role_settings::offer_refused(state, task, project, &refusal).await
}
fn digest<T: serde::Serialize>(value: &T) -> Result<String, AppError> {
    aq_profiles::digest(value).map_err(|_| AppError::Internal)
}

#[derive(Default)]
struct RouteTools {
    writable: bool,
    git: bool,
    pg17: bool,
    browser: bool,
}

impl RouteTools {
    fn missing(&self, required: &[String]) -> Option<String> {
        required
            .iter()
            .find(|name| match name.as_str() {
                "checkout_write" => !self.writable,
                "git_history" => !self.git,
                "postgres_17" => !self.pg17,
                "browser" => !self.browser,
                // Other tags qualify the candidate, e.g. broad_scope.
                _ => false,
            })
            .cloned()
    }
}

#[cfg(test)]
#[test]
fn route_tools_need_independent_evidence() {
    let needs = [
        "broad_scope",
        "checkout_write",
        "git_history",
        "postgres_17",
        "browser",
    ]
    .map(String::from);
    let mut tools = RouteTools::default();
    assert_eq!(tools.missing(&[]), None);
    for (i, tool) in needs.iter().enumerate().skip(1) {
        assert_eq!(tools.missing(&needs).as_ref(), Some(tool));
        match i {
            1 => tools.writable = true,
            2 => tools.git = true,
            3 => tools.pg17 = true,
            _ => tools.browser = true,
        }
    }
    assert_eq!(tools.missing(&needs), None);
}
