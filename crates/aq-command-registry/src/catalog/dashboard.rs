//! Dashboard and operational reads.
use super::*;

/// Any task agent: no grant, and nothing a deploy's reason or detail holds.
const fn deployment() -> CommandSpec {
    let mut c = read(
        "server.deployment",
        "",
        TargetRule::Own,
        "The commit the AQ server runs (deployed_commit, source_revision) and whether a server.restart or server.deploy is open (open_operation: its state, the phases the host has started in progress, or null) and how the last one ended (last_operation: state and typed error). Never the reason or detail, which server.status shows the owner",
    );
    c.grant = None;
    c.agent = Some(Route::get("/v1/agent/server/deployment", &[]));
    c
}

pub(super) const COMMANDS: &[CommandSpec] = &[
    owner(
        "dashboard.bootstrap",
        "dashboard.read",
        "Dashboard bootstrap: principal, product and capabilities",
        "/api/v1/bootstrap",
    ),
    owner(
        "dashboard.overview",
        "dashboard.read",
        "The dashboard overview",
        "/api/v1/overview",
    ),
    owner(
        "dashboard.capacity",
        "dashboard.read",
        "Worker capacity",
        "/api/v1/capacity",
    ),
    owner(
        "dashboard.swarm",
        "dashboard.read",
        "Swarm: machines, worker nodes and running agents",
        "/api/v1/swarm",
    ),
    owner(
        "dashboard.provider_usage",
        "dashboard.read",
        "Provider usage and quota",
        "/api/v1/provider-usage",
    ),
    owner(
        "project.list",
        "dashboard.read",
        "Projects",
        "/api/v1/projects",
    ),
    owner(
        "session.list",
        "dashboard.read",
        "Sessions",
        "/api/v1/sessions",
    ),
    read(
        "session.show",
        "dashboard.read",
        TargetRule::Own,
        "One session",
    )
    .with_owner(Some(Route::get(
        "/api/v1/sessions/{id}",
        &[("id", "session_id")],
    ))),
    read(
        "session.operations",
        "dashboard.read",
        TargetRule::Own,
        "A session's operations",
    )
    .with_owner(Some(Route::get(
        "/api/v1/sessions/{id}/operations",
        &[("id", "session_id")],
    ))),
    read(
        "session.events",
        "dashboard.read",
        TargetRule::Own,
        "A session's observed events",
    )
    .with_owner(Some(Route::get(
        "/api/observations/sessions/{attempt}/events",
        &[("attempt", "attempt_id")],
    ))),
    read(
        "session.usage",
        "dashboard.read",
        TargetRule::Own,
        "A session's observed usage",
    )
    .with_owner(Some(Route::get(
        "/api/observations/sessions/{attempt}/usage",
        &[("attempt", "attempt_id")],
    ))),
    CommandSpec {
        supervisor: Some(Route::get(
            "/v1/supervisor/conversations/{conversation}/telemetry",
            &[("conversation", "conversation_id")],
        )),
        ..read(
            "session.supervisor.telemetry",
            "dashboard.read",
            TargetRule::Own,
            "Read a supervisor conversation's recorded wake, turn, usage and lifecycle telemetry. Events include nullable cause_at_ms in Unix epoch milliseconds from recorded wake metadata; missing timestamps are not inferred. No message bodies",
        )
        .with_owner(Some(Route::get(
            "/api/human/conversations/{conversation}/telemetry",
            &[("conversation", "conversation_id")],
        )))
    },
    read(
        "terminal.show",
        "dashboard.read",
        TargetRule::Own,
        "A terminal",
    )
    .with_owner(Some(Route::get(
        "/api/v1/terminals/{terminal}",
        &[("terminal", "terminal_id")],
    ))),
    read(
        "terminal.output",
        "dashboard.read",
        TargetRule::Own,
        "A terminal's output",
    )
    .with_owner(Some(Route::get(
        "/api/v1/terminals/{terminal}/output",
        &[("terminal", "terminal_id")],
    ))),
    read(
        "terminal.tail",
        "dashboard.read",
        TargetRule::Own,
        "A terminal's tail",
    )
    .with_owner(Some(Route::get(
        "/api/v1/terminals/{terminal}/tail",
        &[("terminal", "terminal_id")],
    ))),
    read(
        "terminal.receipt",
        "dashboard.read",
        TargetRule::Own,
        "A terminal mutation receipt",
    )
    .with_owner(Some(Route::get(
        "/api/v1/terminals/{terminal}/receipts/{operation}",
        &[("terminal", "terminal_id"), ("operation", "operation_id")],
    ))),
    owner(
        "notification.list",
        "dashboard.read",
        "Notifications",
        "/api/notifications",
    ),
    read(
        "notification.show",
        "dashboard.read",
        TargetRule::Own,
        "One notification",
    )
    .with_owner(Some(Route::get(
        "/api/notifications/{message}",
        &[("message", "message_id")],
    ))),
    owner(
        "review.decision.list",
        "dashboard.read",
        "Review decisions",
        "/api/reviews/decisions",
    ),
    read(
        "review.decision.show",
        "dashboard.read",
        TargetRule::Own,
        "One review decision",
    )
    .with_owner(Some(Route::get(
        "/api/reviews/decisions/{id}",
        &[("id", "decision_id")],
    ))),
    owner(
        "playbook.inspection.runs",
        "dashboard.read",
        "Playbook runs",
        "/api/playbooks/inspection/runs",
    ),
    read(
        "playbook.inspection.run",
        "dashboard.read",
        TargetRule::Own,
        "One playbook run",
    )
    .with_owner(Some(Route::get(
        "/api/playbooks/inspection/runs/{id}",
        &[("id", "run_id")],
    ))),
    owner(
        "playbook.inspection.admissions",
        "dashboard.read",
        "Playbook admissions",
        "/api/playbooks/inspection/admissions",
    ),
    owner(
        "playbook.catalog.definitions",
        "dashboard.read",
        "Playbook catalog definitions",
        "/api/playbooks/inspection/catalog/definitions",
    ),
    owner(
        "playbook.catalog.activations",
        "dashboard.read",
        "Playbook catalog activations",
        "/api/playbooks/inspection/catalog/activations",
    ),
    owner(
        "playbook.loaded_definitions",
        "dashboard.read",
        "Loaded playbook definitions",
        "/api/playbooks/inspection/loaded-definitions",
    ),
    owner(
        "provider.accounts",
        "dashboard.read",
        "Provider accounts",
        "/api/human/provider-accounts",
    ),
    read(
        "project.show",
        "dashboard.read",
        P,
        "One project: its current binding, repository and execution settings",
    )
    .with_owner(Some(Route::get(
        "/api/projects/{id}",
        &[("id", "project_id")],
    ))),
    read(
        "project.admission.capacity",
        "dashboard.read",
        P,
        "Live admission artifact pressure and settlement candidates for one project",
    )
    .with_owner(Some(Route::get(
        "/api/projects/{id}/admission-capacity",
        &[("id", "project_id")],
    ))),
    read(
        "attempt.activity",
        "dashboard.read",
        P,
        "Fresh activity evidence for this project's own task attempts before you nudge or stop one: last provider progress and observation with their ages, terminal output and peer contact times (never progress; a live peer without telemetry is running_unobserved, not a stall), an ingest refusal of the newest observation source, declared waits, nudges, stop and replacement start. The worker slot and boot ID identify the original assignment for diagnosis. Without a filter, the attempts holding a task; with task_id, that task's attempts",
    )
    .with_owner(Some(Route::get(
        "/api/projects/{project}/attempt-activity",
        &[("project", "project_id")],
    ))),
    read(
        "project.revision.show",
        "dashboard.read",
        P,
        "A project's binding as it was at an earlier revision",
    )
    .with_owner(Some(Route::get(
        "/api/projects/{id}/revisions/{revision}",
        &[("id", "project_id")],
    ))),
    owner(
        "worker.list",
        "dashboard.read",
        "Worker nodes: version, last seen, status and storage",
        "/api/workers",
    ),
    read(
        "attempt.show",
        "dashboard.read",
        TargetRule::Own,
        "One execution attempt's state, including worker_build: the node's registered worker_version captured when offered and worker_commit (the 8-40 hex commit suffix after +, or null when unavailable); null for attempts predating build capture; workspace_sources lists each sibling project checkout the attempt was offered with and its pinned commit_oid",
    )
    .with_owner(Some(Route::get(
        "/api/execution/attempts/{id}",
        &[("id", "attempt_id")],
    ))),
    owner(
        "server.status",
        "dashboard.read",
        "The server's version, health and update state, this boot (control.boot_id, control.booted_at_ms), the deployed commit and the state of server.restart and server.deploy (control): the open and last operation with its reason, the phases the host has started (progress) and its detail (a failed step's command, exit and output tail, a failed health check's last probe, and the host's log tail)",
        "/api/status",
    ),
    deployment(),
    read(
        "server.release_checks",
        "dashboard.read",
        TargetRule::Own,
        "Whether a commit of the configured AQ Server release may be deployed: the exact repository, push event, branch, commit, workflow, run id and conclusion of each required GitHub Actions workflow (ci.yml and server-image.yml on main by default), read through the server's GitHub App with no credential exposed. state is qualified only when every required run succeeded, pending until each has finished, and failed, cancelled or superseded otherwise; runs for a pull request, another branch or another commit are listed as ignored and never qualify. rollout cross-checks the deployed commit and any open or last server.deploy; ready_to_deploy is true only when nothing blocks (not_ready says what does). Read-only: deploying stays server.deploy",
    )
    .with_owner(Some(Route::get("/api/server/release-checks/{commit}", &[]))),
    owner(
        "server.logs",
        "dashboard.read",
        "The last lines of one log on the AQ host, such as a worker service, the session host, aq-git, the server, PostgreSQL or host control (owner and global supervisor; read-only). Without source it lists the names the host configures (sources). lines asks for fewer than the host's bound. Credentials are redacted on the host. A source the host cannot read answers available false with the reason",
        "/api/server/logs",
    ),
    owner(
        "supervisor.list",
        "dashboard.read",
        "Supervisors, with the profiles a supervisor can run on",
        "/api/supervisors",
    ),
    owner(
        "session.manual.list",
        "dashboard.read",
        "Sessions the owner started by hand, with the workers, slots and projects to start one on",
        "/api/manual-agents",
    ),
    owner(
        "intelligence.registry.show",
        "dashboard.read",
        "The intelligence registry: credentials and recent observations",
        "/api/intelligence/registry",
    ),
    // Long-running supervisors (design 7.4): bounded, read-only excerpts for the
    // global supervisor and the owner. The supervisor route is set in `catalog()`.
    owner(
        "platform.diagnostics",
        "dashboard.read",
        "Platform diagnostics: the standing health check (health: builds behind main, held slots, runs that lost work or ended with no result report, low disk and the last reclaim, questions pending on a closed task; each finding names the command that clears it), recent server warnings and errors, Postgres lock waits and long statements, owner-loop lag and the event rate (global supervisor and owner; read-only; bounded by the supervisor Settings)",
        "/api/platform/diagnostics",
    ),
];
