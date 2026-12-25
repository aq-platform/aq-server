//! The query params each GET command route accepts, keyed by route path.
//!
//! A read's published schema and the params `forward` lets through both come
//! from this table, so it must say what the handler's `Query<T>` accepts.
//! Each entry names its handler (paths under `crates/aq-server/src`). A
//! param the handler accepts but ignores is left out. Add an entry when a
//! GET command is added (`every_get_route_declares_its_query...` requires
//! one), and change it with the handler's query type.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryParam {
    pub name: &'static str,
    /// A JSON Schema for the value.
    pub schema: &'static str,
    pub required: bool,
}
const fn opt(name: &'static str, schema: &'static str) -> QueryParam {
    QueryParam {
        name,
        schema,
        required: false,
    }
}
const fn req(name: &'static str, schema: &'static str) -> QueryParam {
    QueryParam {
        name,
        schema,
        required: true,
    }
}

const UUID: &str = r#"{"type":"string","format":"uuid"}"#;
const CURSOR: &str = r#"{"type":"string","minLength":1,"description":"Opaque: the cursor a previous page returned"}"#;
const SCOPE: QueryParam = opt(
    "scope",
    r#"{"type":"string","pattern":"^(all_authorized|project:[0-9a-f-]{36})$","default":"all_authorized"}"#,
);
const PROJECT: QueryParam = opt("project_id", UUID);
const TEXT: &str = r#"{"type":"string","minLength":1,"maxLength":256,"description":"Text to match; not blank, no control characters"}"#;
const SEQUENCE: &str = r#"{"type":"integer","minimum":0,"maximum":9223372036854775807}"#;
const MILLIS: &str = r#"{"type":"integer","minimum":0,"description":"Unix time in milliseconds"}"#;
const DECIMAL: &str = r#"{"type":"string","pattern":"^[1-9][0-9]{0,18}$"}"#;
const DIGEST: &str = r#"{"type":"string","pattern":"^sha256:[0-9a-f]{64}$"}"#;
const STATE: QueryParam = opt("state", r#"{"enum":["open","closed"],"default":"open"}"#);

const NONE: &[QueryParam] = &[];

/// Scoped library HTTP handlers in aq-playbook-authoring. GET and DELETE
/// share a path, but only DELETE takes the required revision query.
#[cfg(feature = "scoped_playbooks")]
pub(super) fn playbook_library(route: &crate::Route) -> Option<&'static [QueryParam]> {
    let path = route
        .path
        .strip_prefix(crate::OWNER_PREFIX)
        .unwrap_or(route.path)
        .strip_prefix("/api/playbooks/library")?;
    Some(match (route.method, path) {
        ("GET", "") => const { &[PROJECT] },
        ("GET", "/{id}/graph") => const { &[opt("compile", DECIMAL)] },
        (
            "GET",
            "/{id}" | "/{id}/description" | "/{id}/compiles" | "/{id}/compiles/{cid}/description",
        ) => NONE,
        ("DELETE", "/{id}") => const { &[req("expected_revision", SEQUENCE)] },
        _ => return None,
    })
}
/// dashboard_api.rs `ReadQuery`, for the reads that use only its scope.
const SCOPED: &[QueryParam] = &[SCOPE];
/// dashboard_api.rs `ReadQuery`.
const DASHBOARD_PAGE: &[QueryParam] = &[
    SCOPE,
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":100,"default":25}"#,
    ),
    opt("cursor", CURSOR),
];
const HUMAN_LIMIT: QueryParam = opt(
    "limit",
    r#"{"type":"integer","minimum":1,"maximum":64,"default":25}"#,
);
/// agent_access/human.rs `Page`, for knowledge.
const HUMAN_PAGE: &[QueryParam] = &[HUMAN_LIMIT, opt("cursor", CURSOR), opt("q", TEXT)];
/// An exact label or a label prefix: Graph's label selector rule.
const LABEL: &str = r#"{"type":"string","minLength":1,"maxLength":128,"description":"Opaque, exact (never trimmed): 1-128 UTF-8 bytes, no control characters"}"#;
/// agent_access/human.rs `Page`, for tasks: also an exact label.
const HUMAN_TASK_PAGE: &[QueryParam] = &[
    HUMAN_LIMIT,
    opt("cursor", CURSOR),
    opt("q", TEXT),
    opt("label", LABEL),
];
/// aq-human-work label_progress.rs `Query`: exactly one of label and label_prefix.
const LABEL_PROGRESS: &[QueryParam] = &[
    PROJECT,
    opt("label", LABEL),
    opt("label_prefix", LABEL),
    opt(
        "open_only",
        r#"{"type":"boolean","default":false,"description":"Only groups with a draft or active task"}"#,
    ),
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":100,"default":50,"description":"Groups per read"}"#,
    ),
];
/// aq-human-work label_durations.rs `Query`: one project and one exact label.
const LABEL_DURATIONS: &[QueryParam] = &[req("project_id", UUID), req("label", LABEL)];
const PLAYBOOK_LIMIT: QueryParam = opt(
    "limit",
    r#"{"type":"integer","minimum":1,"maximum":25,"default":25}"#,
);
const PLAYBOOK_AFTER: QueryParam = opt(
    "after",
    r#"{"type":"string","minLength":1,"maxLength":256,"description":"Opaque: where the previous page ended"}"#,
);
/// playbooks/inspection.rs `PageQuery`.
const PLAYBOOK_PAGE: &[QueryParam] = &[PLAYBOOK_AFTER, PLAYBOOK_LIMIT, PROJECT];
/// playbooks/inspection/catalog.rs `CatalogQuery`.
const PLAYBOOK_CATALOG: &[QueryParam] = &[
    PROJECT,
    PLAYBOOK_LIMIT,
    opt("exact", DIGEST),
    opt("after", DIGEST),
    opt("incarnation", DECIMAL),
    opt("metadata_revision", DECIMAL),
];
/// aq-terminal-relay api.rs `ViewQuery`.
const TERMINAL_VIEW: &[QueryParam] = &[
    req("subscription_id", UUID),
    req("after_sequence", SEQUENCE),
];
const RESULT_LIMIT: QueryParam = opt(
    "limit",
    r#"{"type":"integer","minimum":1,"maximum":100,"default":20}"#,
);
const RESULT_PROFILE: QueryParam = opt(
    "profile",
    r#"{"enum":["recorded_native_v2","recorded_legacy_native_only"]}"#,
);

/// aq-supervisor-control panes.rs `PageQuery`.
const SUPERVISOR_PANE: &[QueryParam] = &[
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":100,"default":25}"#,
    ),
    opt("cursor", CURSOR),
];

/// aq-supervisor-control panes.rs `BodyQuery`: one bounded chunk of a body.
const SUPERVISOR_BODY: &[QueryParam] = &[
    opt(
        "offset",
        r#"{"type":"integer","minimum":0,"default":0,"description":"Byte offset in the UTF-8 body: 0, or a body_next_offset or next_offset the server returned"}"#,
    ),
    opt(
        "max_bytes",
        r#"{"type":"integer","minimum":1024,"maximum":16384,"default":16384}"#,
    ),
];

// agent_access/messaging/global/telemetry.rs `Page`.
const SUPERVISOR_TELEMETRY: &[QueryParam] = &[
    opt("session_id", UUID),
    opt("after_sequence", SEQUENCE),
    opt("through_sequence", SEQUENCE),
    opt("from_ms", MILLIS),
    opt("until_ms", MILLIS),
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":100,"default":50}"#,
    ),
];

const TASK_GRAPH: &[QueryParam] = &[opt(
    "limit",
    r#"{"type":"integer","minimum":1,"maximum":63,"default":63}"#,
)];

const TASK_COMMENTS: &[QueryParam] = &[
    opt("cursor", CURSOR),
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":100,"default":50}"#,
    ),
];

const RECORD_REVISION: &[QueryParam] = &[opt(
    "revision",
    r#"{"type":"integer","minimum":1,"description":"An earlier revision; the current one when omitted"}"#,
)];

const TASK_OVERVIEW: &[QueryParam] = &[
    PROJECT,
    opt(
        "project_limit",
        r#"{"type":"integer","minimum":1,"maximum":8,"default":4}"#,
    ),
    opt(
        "task_limit",
        r#"{"type":"integer","minimum":1,"maximum":32,"default":16}"#,
    ),
    opt(
        "after",
        r#"{"type":"string","format":"uuid","description":"The last project of the previous page; not with project_id"}"#,
    ),
];

const CONVERSATION_HISTORY: &[QueryParam] = &[
    opt(
        "before",
        r#"{"type":"string","pattern":"^[1-9][0-9]*(\\.[1-9][0-9]*)?$","description":"A message position; not with after"}"#,
    ),
    opt(
        "after",
        r#"{"type":"string","pattern":"^(0|[1-9][0-9]*(\\.[1-9][0-9]*)?)$","description":"A message position; not with before"}"#,
    ),
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":16,"default":16}"#,
    ),
];

const DASHBOARD_SEARCH: &[QueryParam] = &[
    req("q", TEXT),
    SCOPE,
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":100,"default":25}"#,
    ),
    opt("cursor", CURSOR),
    opt(
        "types",
        r#"{"type":"string","pattern":"^(task|session|result|playbook|knowledge)(,(task|session|result|playbook|knowledge))*$","description":"Comma-separated; every type when omitted"}"#,
    ),
];

const RESULT_COMMENTS: &[QueryParam] = &[RESULT_LIMIT, opt("cursor", CURSOR)];

const RESULT_FEED: &[QueryParam] = &[
    opt(
        "mode",
        r#"{"enum":["latest","needs_review","following"],"default":"latest"}"#,
    ),
    opt(
        "scope",
        r#"{"enum":["all_authorized","project"],"description":"project needs project_id"}"#,
    ),
    PROJECT,
    opt("task_id", UUID),
    opt(
        "media",
        r#"{"enum":["any","image","video","none"],"default":"any"}"#,
    ),
    opt("since_ms", MILLIS),
    opt("until_ms", MILLIS),
    RESULT_LIMIT,
    opt("cursor", CURSOR),
];

const HUMAN_RESULTS: &[QueryParam] = &[
    RESULT_PROFILE,
    PROJECT,
    opt(
        "task_id",
        r#"{"type":"string","format":"uuid","description":"Only this task's results, held or unsettled ones included"}"#,
    ),
    opt(
        "after",
        r#"{"type":"string","format":"uuid","description":"The last result of the previous page"}"#,
    ),
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":25,"default":10}"#,
    ),
];

const NOTIFICATION_INBOX: &[QueryParam] = &[
    opt(
        "recipient",
        r#"{"type":"string","format":"uuid","description":"The caller when omitted"}"#,
    ),
    opt("after", r#"{"type":"integer","minimum":0,"default":0}"#),
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":64,"default":32}"#,
    ),
];

const PLAYBOOK_RUNS: &[QueryParam] = &[
    PLAYBOOK_AFTER,
    PLAYBOOK_LIMIT,
    PROJECT,
    opt("since_ms", MILLIS),
    opt(
        "until_ms",
        r#"{"type":"integer","minimum":1,"description":"Unix time in milliseconds; after since_ms"}"#,
    ),
];

const QUESTIONS: &[QueryParam] = &[
    STATE,
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":50,"default":25}"#,
    ),
    PROJECT,
    opt("cursor", CURSOR),
    opt(
        "result_id",
        r#"{"type":"string","format":"uuid","description":"With result_revision: only questions linked to exactly this result revision"}"#,
    ),
    opt(
        "result_revision",
        r#"{"type":"string","pattern":"^[0-9a-f]{64}$","description":"With result_id"}"#,
    ),
];

const REVIEW_DECISIONS: &[QueryParam] = &[
    PROJECT,
    STATE,
    opt(
        "order",
        r#"{"enum":["decision","impact"],"default":"decision","description":"impact needs state open"}"#,
    ),
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":50,"default":25}"#,
    ),
    opt(
        "cursor",
        r#"{"type":"string","minLength":1,"maxLength":4096,"description":"Opaque: the cursor a previous page returned"}"#,
    ),
];

const SESSION_EVENTS: &[QueryParam] = &[
    opt("after_sequence", SEQUENCE),
    opt("through_sequence", SEQUENCE),
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":16,"default":16}"#,
    ),
];

const INTERNAL_RUNS: &[QueryParam] = &[
    opt(
        "affected_kind",
        r#"{"type":"string","minLength":1,"description":"The kind of thing the run is for, for example task"}"#,
    ),
    opt(
        "affected_id",
        r#"{"type":"string","minLength":1,"description":"The ID of the thing the run is for"}"#,
    ),
    opt(
        "purpose",
        r#"{"enum":["routing_classification","playbook_compilation","playbook_call","decision_revision","result_processing"]}"#,
    ),
    opt(
        "status",
        r#"{"enum":["queued","running","answered","failed"]}"#,
    ),
    opt("cursor", CURSOR),
    opt("limit", r#"{"type":"integer","minimum":1,"maximum":100}"#),
];

const SETTINGS_LIST: &[QueryParam] = &[
    opt("prefix", r#"{"type":"string","default":""}"#),
    PROJECT,
    opt("depth", r#"{"enum":["units","fields"],"default":"units"}"#),
    opt("after", CURSOR),
    opt(
        "limit",
        r#"{"type":"integer","minimum":1,"maximum":200,"default":100}"#,
    ),
];
const SETTINGS_GET: &[QueryParam] = &[
    req("key", r#"{"type":"string","minLength":1}"#),
    opt(
        "after",
        r#"{"type":"string","pattern":"^[1-9][0-9]*$","description":"Journal page cursor from the previous settings.get"}"#,
    ),
];

/// The declared query of the GET route at `path`. A supervisor read through
/// the owner bridge is the owner's handler behind a gate that passes the
/// query string through, so it takes the owner route's params.
pub fn declared(path: &str) -> Option<&'static [QueryParam]> {
    let path = path.strip_prefix(crate::OWNER_PREFIX).unwrap_or(path);
    Some(match path {
        "/api/projects/{project_id}/tasks/{task_id}/delivery-holds" => NONE,
        // capability_refresh.rs::show
        "/api/worker-nodes/capabilities/refreshes/{operation_id}" => NONE,
        "/api/v1/settings/list" | "/v1/supervisor/settings/list" => SETTINGS_LIST,
        "/api/v1/settings/value" | "/v1/supervisor/settings/value" => SETTINGS_GET,
        // agent_access/human.rs::tasks
        "/api/human/projects/{project}/tasks" => HUMAN_TASK_PAGE,
        // agent_access/human.rs::knowledge
        "/api/human/projects/{project}/knowledge" => HUMAN_PAGE,
        // agent_access/human.rs::label_progress (aq-human-work `label_progress::Query`)
        "/api/human/work/label-progress" => LABEL_PROGRESS,
        // agent_access/human.rs::label_durations (aq-human-work `label_durations::Query`)
        "/api/human/work/label-durations" => LABEL_DURATIONS,
        // agent_access/human.rs::project_durations (aq-human-work `label_durations::ProjectQuery`)
        "/api/human/work/project-durations" => const { &[req("project_id", UUID)] },
        // agent_access/human.rs::task; human/work.rs::summary, ::work
        "/api/human/projects/{project}/tasks/{node}"
        | "/api/human/projects/{project}/tasks/{node}/summary"
        | "/api/human/projects/{project}/tasks/{node}/work" => NONE,
        // agent_access/human/admission.rs::read
        "/api/human/projects/{project}/tasks/{node}/admission" => NONE,
        // agent_access/human.rs::graph (`GraphPage`)
        "/api/human/projects/{project}/tasks/{node}/graph" => TASK_GRAPH,
        // agent_access/human/work.rs::history (`HistoryPage`)
        "/api/human/projects/{project}/tasks/{node}/history" => const { &[opt("cursor", CURSOR)] },
        // agent_access/human/comments.rs::read (`Page`)
        "/api/human/projects/{project}/tasks/{node}/comments" => TASK_COMMENTS,
        // agent_access/human.rs::document (`Revision`)
        "/api/human/projects/{project}/knowledge/{node}" => RECORD_REVISION,
        // agent_access/human/overview.rs::read (`QueryArgs`)
        "/api/human/overview/tasks" => TASK_OVERVIEW,
        // agent_access/messaging/global/writes.rs::lookup; marker.rs::read
        "/api/human/conversations/{conversation}/operations/{operation}"
        | "/api/human/conversations/{conversation}/read-marker" => NONE,
        // agent_access/messaging/global/reads.rs::history (`Page`)
        "/api/human/conversations/{conversation}/messages" => CONVERSATION_HISTORY,
        "/api/human/conversations/{conversation}/telemetry"
        | "/v1/supervisor/conversations/{conversation}/telemetry" => SUPERVISOR_TELEMETRY,
        // dashboard_api.rs::bootstrap
        "/api/v1/bootstrap" => NONE,
        // dashboard_api.rs::capacity, ::overview, ::provider_usage, ::swarm,
        // ::operations, ::detail (`ReadQuery`; limit and cursor are refused or ignored)
        "/api/v1/capacity"
        | "/api/v1/overview"
        | "/api/v1/provider-usage"
        | "/api/v1/swarm"
        | "/api/v1/sessions/{id}/operations"
        | "/api/v1/sessions/{id}" => SCOPED,
        // dashboard_api.rs::projects, ::sessions (`ReadQuery`)
        "/api/v1/projects" | "/api/v1/sessions" => DASHBOARD_PAGE,
        // dashboard_api/search.rs::read (`QueryParams`)
        "/api/v1/search" => DASHBOARD_SEARCH,
        // dashboard_api/actions/mod.rs::get_operation; the machine listener's
        // agent_access/human/enqueue/supervisor.rs::lookup; agent_access/mutations.rs::agent_get
        "/api/v1/operations/{id}" | "/v1/agent/operations/{operation_id}" => NONE,
        // aq-environments agent.rs::job
        "/v1/agent/environments/try/{job_id}" => NONE,
        // aq-supervisor-control diagnostics.rs::show (operation ID in the path)
        "/v1/supervisor/held-slot-diagnostics/{operation_id}" => NONE,
        // aq-manual-sessions diagnostics/checks.rs::list (headers only)
        "/api/worker-checks" => NONE,
        // aq-supervisor-control read.rs (headers only)
        "/v1/supervisor/projects" => NONE,
        // results_feedback/api.rs::draft_status, ::detail
        "/api/v1/feedback-tasks/{id}" | "/api/v1/results/{id}/revisions/{revision}" => NONE,
        // results_feedback/api.rs::comments (`Page`; only these two are not refused)
        "/api/v1/results/{id}/revisions/{revision}/comments" => RESULT_COMMENTS,
        // results_feedback/api.rs::feed (`Page`)
        "/api/v1/results" => RESULT_FEED,
        // profiled_execution/human_results.rs::list (`Page`)
        "/api/human/results" => HUMAN_RESULTS,
        "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/correction"
        | "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/overlap" => {
            const { &[req("repository_id", UUID)] }
        }
        // profiled_execution/human_results/independent.rs::inspect (no query)
        "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/delivery/independent" => {
            NONE
        }
        // profiled_execution/human_results/publication.rs::inspect (`Inspection`)
        "/api/projects/{project_id}/results/{report_id}/revisions/{revision}/publication" => {
            const {
                &[
                    req("repository_id", UUID),
                    opt("after", UUID),
                    opt("publication_operation_id", UUID),
                ]
            }
        }
        // profiled_execution/human_results.rs::detail (`Page`; after and limit do nothing here)
        "/api/human/results/{id}/revisions/{revision}" => const { &[RESULT_PROFILE, PROJECT] },
        // result_media/api.rs::list (refuses any query string)
        "/api/human/results/{report}/revisions/{revision}/media" => NONE,
        _ => return operational_query(path),
    })
}

fn operational_query(path: &str) -> Option<&'static [QueryParam]> {
    Some(match path {
        // notifications/api.rs::inbox (`Page`), ::inspect
        "/api/notifications" => NOTIFICATION_INBOX,
        "/api/notifications/{message}" => NONE,
        // notifications/escalations.rs::show
        "/api/owner-escalations/{decision_id}/revisions/{revision}" => NONE,
        // playbooks/inspection/catalog.rs::activations, ::definitions
        "/api/playbooks/inspection/catalog/activations"
        | "/api/playbooks/inspection/catalog/definitions" => PLAYBOOK_CATALOG,
        // playbooks/inspection.rs::admissions, ::detail (`PageQuery`)
        "/api/playbooks/inspection/admissions" | "/api/playbooks/inspection/runs/{id}" => {
            PLAYBOOK_PAGE
        }
        // playbooks/inspection.rs::runs (`RunsQuery`)
        "/api/playbooks/inspection/runs" => PLAYBOOK_RUNS,
        // playbooks/inspection/definitions.rs::loaded_definitions (`DefinitionsQuery`)
        "/api/playbooks/inspection/loaded-definitions" => const { &[PROJECT] },
        // provider_accounts.rs::read
        "/api/human/provider-accounts" => NONE,
        // provider_records.rs list, show
        "/api/provider-records" | "/api/provider-records/{record_id}" => NONE,
        // agent_access/questions/inbox.rs::list_http (`ListQuery`), ::detail_http
        "/api/questions/decisions" => QUESTIONS,
        "/api/questions/decisions/{id}" => NONE,
        // reviews/inbox.rs::inbox_http (`InboxQuery`); reviews.rs::inspect_http
        "/api/reviews/decisions" => REVIEW_DECISIONS,
        "/api/reviews/decisions/{id}" => NONE,
        // observations/api.rs::events (`Page`), ::usage
        "/api/observations/sessions/{attempt}/events" => SESSION_EVENTS,
        "/api/observations/sessions/{attempt}/usage" => NONE,
        // terminal/api.rs::output, ::tail (`ViewQuery`); ::inspect, ::receipt
        "/api/v1/terminals/{terminal}/output" | "/api/v1/terminals/{terminal}/tail" => {
            TERMINAL_VIEW
        }
        "/api/v1/terminals/{terminal}" | "/api/v1/terminals/{terminal}/receipts/{operation}" => {
            NONE
        }
        // agent_access/waits/routes.rs::owner_list (`ListQuery`), ::owner_show
        "/api/waits" => const { &[PROJECT] },
        "/api/waits/{wait_id}" => NONE,
        "/api/settings/performance/delivery/{id}" => {
            const {
                &[opt(
                    "work_class",
                    r#"{"type":"string","minLength":1,"maxLength":128}"#,
                )]
            }
        }
        // source_retention/finalize.rs::observe, ::reconcile accept only path parameters.
        "/api/projects/{project}/source-transfers/{transfer}"
        | "/api/projects/{project}/source-transfers/{transfer}/reconcile" => NONE,
        // profiled_execution/source_exports/pressure.rs::show, ::reconcile
        "/api/projects/{project}/source-exports"
        | "/api/projects/{project}/source-exports/{operation}/reconcile" => NONE,
        // observations/activity.rs::read (`ActivityQuery`)
        "/api/projects/{project}/attempt-activity" => {
            const {
                &[
                    opt("attempt_id", UUID),
                    opt("task_id", UUID),
                    opt(
                        "limit",
                        r#"{"type":"integer","minimum":1,"maximum":50,"default":20}"#,
                    ),
                ]
            }
        }
        // project_bindings.rs::inspect, ::history
        "/api/projects/{id}"
        | "/api/projects/{id}/binding/refs"
        | "/api/projects/{id}/admission-capacity"
        | "/api/projects/{id}/revisions/{revision}"
        | "/api/projects/{home}/tasks/{task}/workspace"
        | "/api/projects/{target}/workspace-requests" => NONE,
        // admin_api.rs::workers, ::status; execution/api.rs::inspect
        "/api/workers" | "/api/status" | "/api/execution/attempts/{id}" => NONE,
        // server_control/logs.rs::read (`Params`)
        "/api/server/logs" => {
            const {
                &[
                    opt(
                        "source",
                        r#"{"type":"string","minLength":1,"maxLength":128,"description":"A name from sources; omit it to list them"}"#,
                    ),
                    opt(
                        "lines",
                        r#"{"type":"integer","minimum":1,"maximum":4294967295,"description":"Default and most: the host's max_lines"}"#,
                    ),
                ]
            }
        }
        // server_control/release_checks.rs::read
        "/api/server/release-checks/{commit}" | "/api/worker-rollouts/{operation}" => NONE,
        // aq-server agent_access.rs::server_deployment
        "/v1/agent/server/deployment" => NONE,
        // aq-supervisor-control api.rs::list
        "/api/supervisors" => NONE,
        // aq-server platform_diagnostics.rs::read
        "/api/platform/diagnostics" | "/api/supervisors/{id}/inspect" => NONE,
        // aq-supervisor-control activity.rs::read
        "/api/supervisors/{id}/activity" => NONE,
        // aq-supervisor-control panes.rs::inbox, ::actions (`PageQuery`); ::body (`BodyQuery`); ::notes
        "/api/supervisors/{id}/inbox" | "/api/supervisors/{id}/actions" => SUPERVISOR_PANE,
        "/api/supervisors/{id}/inbox/{message_id}" => SUPERVISOR_BODY,
        "/api/supervisors/{id}/notes" => NONE,
        // aq-manual-sessions api.rs::list (`Scope`)
        "/api/manual-agents" => const { &[PROJECT] },
        // aq-role-settings http.rs::read; intelligence.rs::inspect
        "/api/settings/intelligence-profiles"
        | "/api/settings/selection-defaults"
        | "/api/settings/profiles/limits"
        | "/api/settings/routing-document"
        | "/api/settings/observation-limits"
        | "/api/settings/node-limits"
        | "/api/settings/authoring-limits"
        | "/api/settings/source-retention-limits"
        | "/api/settings/supervisor-document"
        | "/api/settings/delivery-document"
        | "/api/settings/delivery-limits"
        | "/api/settings/supervisor-limits"
        | "/api/settings/global-supervisor-document"
        | "/api/intelligence/registry" => NONE,
        // repository_onboarding.rs::show; profiled_execution/disposition.rs::read;
        // aq-supervisor-control api.rs::operation
        "/api/repositories/onboard/{operation_id}"
        | "/api/execution/attempts/{id}/disposition"
        | "/api/supervisors/{id}/operations/{operation}" => NONE,
        // aq-playbook-authoring http.rs::list, ::read; aq-internal-work http.rs::read,
        // ::operation, ::run; routing/http.rs::policy, ::routes
        "/api/playbooks/sources"
        | "/api/playbooks/sources/{id}"
        | "/api/playbooks/sources/{id}/tests"
        | "/api/playbooks/sources/{id}/tests/{test_id}"
        | "/api/settings/internal-work"
        | "/api/settings/internal-work/operations/{id}"
        | "/api/internal-work/runs/{id}"
        | "/api/settings/routing"
        | "/api/tasks/{id}/routes" => NONE,
        // playbooks/api.rs::status, ::admission
        "/api/playbooks/status" | "/api/playbooks/admissions/{id}" => NONE,
        // aq-internal-work runs.rs::Query
        "/api/internal-work/runs" => INTERNAL_RUNS,
        _ => return None,
    })
}
