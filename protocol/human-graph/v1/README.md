# Human Graph reads, version 1

`human-graph-1` is a distinct body contract from dashboard-read-1. The browser talks to AQ's human listener. AQ uses its installed service Graph client after resolving the current human Owner and exact project binding. An agent session ACL does not grant access here. No worker/agent credential is used or returned.

Routes:

- `GET /api/human/projects/{project}/tasks?limit=25&cursor=...&q=...&state=...&sort=...&label=...`
- `GET /api/human/projects/{project}/tasks/{task}`
- `GET /api/human/projects/{project}/tasks/{task}/graph?limit=200`
- `GET /api/human/projects/{project}/tasks/{task}/work`
- `GET /api/human/projects/{project}/tasks/{task}/admission`
- `GET /api/human/projects/{project}/tasks/{task}/history?cursor=...`
- `GET /api/human/projects/{project}/tasks/{task}/summary`
- `GET /api/human/projects/{project}/tasks/{task}/comments?limit=50&cursor=...`
- `GET /api/human/projects/{project}/knowledge?limit=25&cursor=...&q=...`
- `GET /api/human/projects/{project}/knowledge/{node}?revision=1`

Every success has `{contract, project:{id,name,revision,workspace_id}, observed_at, data}`. Revision/version values are positive decimal strings. Page data is `{items,next_cursor}`; detail data is the explicit public node projection; graph data is `{root_id,parent,nodes,edges,truncated,omitted,expansion}`. Task pages also carry `executions` and the open tasks' `state_counts` (below). There are no acceptance or settlement assertions, and no project-wide total of all tasks. Node content/provenance is deliberately readable by the project Owner; arbitrary node metadata is excluded. Unknown configured facts are not synthesized. Graph attributes every AQ write to AQ's one mutation identity; where `created_by` or `last_verified_by` is that identity and AQ's own operation journal names the owner whose dashboard operation created (operation ID = node ID) or last verified the record, the field carries that owner's email instead.

Limits: list default 25 / max 64; q nonempty <=256 bytes and no controls; cursors <=4096 bytes. The task list's optional `label` is described under "Label filters" below. Authenticated encrypted cursors bind actor, project, project revision, workspace, kind, limit and search, expire after 30 seconds and become invalid after router restart. They do not grant access and never expose the upstream cursor. Knowledge history listing is deferred, while an exact content revision is supported.

Graph view is depth 1 with up to `limits.graph.context_relationship_limit` nodes (default and maximum 200, set through `settings.profiles.limits.set`), <=256 retained edges and a 262144-byte upstream budget. It filters cross-kind nodes/edges and reports truncation when the neighborhood cannot be represented. Nodes and edges retain exact graph-owned revisions. Full response <=1 MiB. Four running requests (twelve more wait up to 2 seconds, then 503) and a separate four-connection read pool bound this API; total handler timeout 5 seconds. Reads never hold database locks across Graph HTTP.

Ordinary errors use existing AQ `{error,message}` semantics: invalid bounds 400, unauthorized human 401/403, absent project/node 404, cursor/binding/authorization drift 409, unavailable/unsupported upstream 503. AQ rechecks the human role and project binding before response delivery. No automatic fallback to mock data or machine routes exists.

`task.admission.inspect` returns the task's Graph readiness and worker admission evidence. `candidate` names a task with live offer assembly. `excluded` includes a typed reason from current admission gates or a recent poll decision with its observation time. `unobserved` reports that no current gate or recent poll decision explained the lack of a candidate. Project supervisors may inspect tasks in their own project's exclusive Graph workspace. When the task needs its project's hosted Git history and PostgreSQL 17 workspace (2026-12-18), `hosted_workspace` reports the server's `git_home` and, for each node eligible for the project, its inventory boot and freshness and the components `inventory`, `docker_local_bind_paths` and `postgres_template`, each `ready`, `excluded` or `unavailable` with its `evidence`. `admitted` is true only when every component is ready; without such a node the task is `excluded` with `hosted_workspace_unavailable` and the `missing` components, whatever a poll last decided. Admission reserves no slot: each node also reports `available_slots`, the most available slots any slot of it advertised in its latest poll on that boot (2026-12-18). When no admitted node advertised an idle slot and no offer assembly is current, the task is `excluded` with `hosted_workspace_no_idle_slot` and the admitted `nodes`.

Integration requires mounting `agent_access::human::routes(&state)` inside AQ's protected human router, then publishing `human.graph.read`, `tasks.read`, `knowledge.read` v1 only for eligible Owner access with an installed Graph Runtime. Bootstrap wiring and the actual UI adapter must land together; this module alone does not enable those capabilities.

## All-project Work list

`GET /api/human/work/tasks` requires an Owner and the `human.work.tasks.read` capability. It accepts `limit` (default 50, maximum 64), `q`, `state`, `sort`, an optional exact `label`, and an opaque `cursor`. The `human-work-task-list-1` response has `items` (task ID, workspace ID, title, lifecycle state, update time, and for an open task `state` and optional `reason`), `projects` (project ID, workspace ID, name for the items' current bindings), `unavailable_projects`, `next_cursor` and `state_counts` (see "Readiness on task lists").

AQ sends one bounded request to Graph's `POST /v1/task-list` for each page, plus the open-task reads below. Graph checks the credential in each requested workspace and orders authorized task summaries by most recent update and task ID. Search and state are applied before pagination. AQ checks the current Owner and project bindings again before returning the page. Cursors expire after 15 minutes and changing the filters, project bindings, or Graph authorization restarts the list. Refresh returns the latest ordering as tasks change. Roll out the Graph endpoint and its indexes before enabling this view through AQ.

## Readiness on task lists (added 2026-12-12, optional fields)

Both task lists (`GET /api/human/projects/{project}/tasks` and `GET /api/human/work/tasks`) show each open (active or draft) task's work state, so the Work list and the Gantt show the same state for the same task:

- `state` on the row: `ready`, `running`, `waiting`, `held`, `draft`. It is the value the task's work read returns as `readiness.state`, computed by the same server code for each open task. Completed and canceled rows carry no `state`.
- `reason` on the row (optional): `{code, count?, hold_reason?, valid_until_ms?}`, the most important reason of that readiness. `waiting` gives `blockers_unsatisfied` with the number of unsatisfied prerequisites, otherwise the hierarchy code (`ancestor_draft`, `ancestor_retired`, `has_live_children`) with its count, otherwise the first readiness reason code (for example `harness_unavailable`). `held` and `running` give the first readiness reason code (`task_held` adds its `hold_reason`). A held row with a current merge queue observation instead shows `merge_queued` and `valid_until_ms`. Stop showing queue membership at that UTC epoch millisecond even if refreshing fails. The state and counts still include the task as held. `ready` and `draft` have none. A failed or incomplete readiness assessment makes a state-filtered or `sort=readiness` page and the all-project list unavailable; no additional list state is invented. A project list page in Graph's order (no `state`, no `sort=readiness`) still returns its rows and `executions` and leaves out `state`, `reason` and `state_counts`. Search hits carry no readiness.
- `state_counts` on the page: `{ready,running,waiting,held,draft,open,complete}` over the open tasks of the whole filtered set (`q`, `label` and `state`), not only the page. The five counts sum to `open`. A readiness-state filter narrows both rows and counts. The project list writes them as decimal strings, the all-project list as integers. `complete` is false when Graph could not read every requested workspace.
- `state` filter: the all-project list also accepts `ready`, `running`, `waiting`, `held` (`draft` was already a task state); the project list accepts `ready`, `running`, `waiting`, `held` and `draft`.
- `sort`: `updated` (default, Graph's order) or `readiness`, which lists open tasks ready, running, waiting, held, draft, each most recently updated first. On the all-project list it cannot be combined with `state=completed` or `state=canceled`.

A state filter or `sort=readiness` pages the open tasks AQ read, with an opaque cursor bound to the filter and order; counts enumerate the whole filtered set, across all Graph pages. To compute the states, AQ reads the open tasks of the filtered set from Graph's `POST /v1/task-list` (64 a request) and runs the work read's readiness for each active task, three at a time. Drafts need no reads.

Live before/after list timing has not been measured: the task sandbox has no
live dataset or baseline deployment. This remains required evidence for the PR.
A local sandbox measurement (2026-12-13; debug build, local PostgreSQL 15, the
`human_work` fake Graph over loopback, 500 project tasks of which 100 active,
`GET /api/human/projects/{project}/tasks?limit=25`, 21 requests after 21 warm-up)
gave median 29.5 ms / p95 33.8 ms without the readiness reads and median
868 ms / p95 1069 ms with them; it is indicative only. Measure both list endpoints on the same dataset (about 500 project
tasks and 100 open tasks across projects), with the same filters, page size,
build profile and server resources, and report request counts and median/p95
latency before and after. The 600-task fixture checks counts and paging without
timing assertions; it does not establish polling performance.

## Label filters

On Graph versions with task label search, `q=JIRA-512` matches task title or body text or membership in the exact label. `label=JIRA-512` matches only tasks carrying that label. Both filters apply before readiness counts and state sorting.

Labels are opaque strings; the examples use `group:alpha` and `group:beta`. A label selector (an exact `label` or a `label_prefix`) is 1–128 UTF-8 bytes with no control characters, Graph's own rule. AQ never trims or case-folds it; anything else is 400 before Graph is asked. Label management, colors and saved views are unchanged.

- `GET /api/human/work/tasks?label=group%3Aalpha` keeps only tasks carrying that exact label. It combines with `q`, `state`, `limit` and `cursor`, and AQ sends it in the same `POST /v1/task-list` request. The response envelope is unchanged.
- `GET /api/human/projects/{project}/tasks?label=group%3Aalpha` keeps only tasks carrying that label, with every returned row's `labels` containing it. Without `q`, AQ passes `label` to Graph's node list, so pages are full and `next_cursor` pages the filtered list. With `q`, Graph search has no label filter: AQ keeps the labelled rows of each search page, so a page can hold fewer than `limit` rows (even none) while `next_cursor` continues. The response envelope is unchanged. The knowledge list takes no `label` (400).
- Cursors are bound to the label: a cursor used with another label, or without one, is 409. Cursors of unlabelled reads keep their earlier binding.
- An unlabelled read behaves exactly as before, also on a Graph without label reads.

A filtered read first requires the Graph capability (`GET /v1/capabilities`: `task-list.label` for the all-project list, `nodes.label` for the project list). A Graph that predates label reads answers that probe with 404, and could otherwise reject or ignore the label. AQ then returns its normal unavailable read problem (503, `{"error":"identity_unavailable","message":"Graph read unavailable"}`) rather than an unfiltered page, also when the page would be empty or every row happens to carry the label. A project list row without the requested label is also unavailable.

## Label progress

`GET /api/human/work/label-progress` (command `task.label_progress`, CLI `aq task label-progress`) requires an Owner. It returns `human-work-label-progress-1`: per-label task counts, story points and percent complete, with the label's live documents, across every project the Owner can see. AQ supplies the Graph workspaces itself, as the all-project Work list does: the configured projects' workspaces. The caller cannot name workspaces.

| Parameter | Meaning |
| --- | --- |
| `project_id` | Optional project UUID. If provided, only that project contributes to progress. A missing or removed project requires a refresh (409). |
| `label` or `label_prefix` | Exactly one is required. `label` selects one exact label; `label_prefix` selects every label starting with it, compared literally (byte prefix, `%`, `_` and `\` have no pattern meaning). |
| `open_only` | `true` or `false` (default). When `true`, only groups with at least one draft or active task. |
| `limit` | Groups per read, 1–100, default 50. `has_more` is true when more groups matched. |

Unknown parameters are 400. AQ sends one `POST /v1/label-progress` to Graph, for example for `?label_prefix=group%3A&open_only=true&limit=100`:

```json
{"workspace_ids":["00000000-0000-0000-0000-000000000002"],"label_prefix":"group:","open_only":true,"limit":100}
```

The response for `?label=group%3Aalpha` over the shared fixture ([examples/work-label-progress/label-alpha.json](examples/work-label-progress/label-alpha.json)):

```json
{
  "contract": "human-work-label-progress-1",
  "groups": [
    {
      "label": "group:alpha",
      "task_counts": {"draft": 2, "active": 1, "completed": 2, "canceled": 1},
      "story_points": {"draft": 2, "active": 3, "completed": 8, "canceled": 8},
      "unestimated_tasks": 1,
      "document_count": 2,
      "documents": [
        {"id": "00000000-0000-0000-0000-0000000a0101", "workspace_id": "00000000-0000-0000-0000-000000000002", "title": "Alpha design notes", "content_type": "note"},
        {"id": "00000000-0000-0000-0000-0000000a0102", "workspace_id": "00000000-0000-0000-0000-000000000002", "title": "Alpha rollout checklist", "content_type": "note"}
      ],
      "documents_truncated": false,
      "percent_complete": {"by_count": 40.0, "by_points": 61.53846153846154}
    }
  ],
  "has_more": false,
  "unavailable_projects": 0
}
```

- **Groups** are Graph's, unchanged: one per distinct matching label, ordered by label in byte order. `task_counts` and `story_points` always have all four states. Tasks are every non-deleted task carrying the label in the authorized workspaces (retired tasks included, as in Graph). A group may hold only documents or only canceled tasks; `open_only` excludes both. No match is `"groups":[]`.
- **Story points** follow the AQ precedence, computed by Graph: the task's distinct labels matching `^sp:[1-9][0-9]*$`; exactly one, with a number 1–1000, is the estimate; otherwise the native `aq:story_points` (an integer 1–1000); otherwise the task is unestimated and counted in `unestimated_tasks`. `story_points` sums the estimates per state. Two distinct `sp:` labels conflict even when one is out of range.
- **Documents** are live (not deleted, not retired) knowledge records carrying the label, `{id, workspace_id, title, content_type}`, at most 20, ordered by title in byte order then ID. `document_count` is exact; `documents_truncated` is true when it exceeds the list.
- **`percent_complete`** is computed by AQ, once: `by_count` is `100 * completed / (draft + active + completed)` of `task_counts`, and `by_points` the same of `story_points`. Canceled tasks are excluded. Each value is a JSON number from 0 through 100, a percentage, unrounded (an IEEE double, so 8/13 is `61.53846153846154`), or `null` when its denominator is zero (for example a group of canceled or unestimated tasks only). Clients round for presentation only.
- **`unavailable_projects`** counts projects without a configured Graph and projects whose workspace Graph did not authorize; their records are never counted.

AQ checks the response against the request before returning it: each label matches the selector, groups are ordered and within `limit`, counts are consistent, and documents come only from authorized workspaces. Anything else, a Graph without the read (404), or any Graph failure is the normal unavailable read problem (503). AQ rechecks the Owner and the project bindings after the Graph read (409 when they changed). Viewers are 403.

The examples in [examples/work-label-progress](examples/work-label-progress) are the fixture shared with aq-graph and aq-dashboard (copied from aq-dashboard `contracts/proposed/work-label-progress` at `9f54a24754bd2d6359799df198098d597a1d3f95`): `tasks.json` holds the Graph rows and the story-point precedence cases, and `label-alpha.json`, `prefix-group.json` (`label_prefix=group:`) and `prefix-group-open.json` (with `open_only=true`) the responses. Graph's numbers serialize as integers there; AQ's percentages are floats (`40.0`), equal as JSON numbers.

## Label durations

`GET /api/human/work/label-durations?project_id=...&label=...` (command `task.label_durations`, CLI `aq task label-durations`) requires an Owner, as label progress does, and returns `human-work-label-durations-1`: for one exact label in one project, the work left and how long the label's completed tasks took, from the task state transitions Graph recorded. It is the input of the Work page's time-remaining estimate. The JSON Schema is [label-durations.schema.json](label-durations.schema.json); a client pins the `contract` value. A change of meaning or a removed field gets a new contract name (`-2`); fields may be added to version 1.

| Parameter | Meaning |
| --- | --- |
| `project_id` | Required project UUID: one of the Owner's projects with a configured Graph. A project the Owner no longer has, before or after the Graph reads, is 409; a project without a configured Graph is 503. |
| `label` | Required exact label, Graph's selector rule (1–128 UTF-8 bytes, no control characters, never trimmed or case folded). There is no prefix form. |

Unknown or missing parameters are 400 and viewers 403, before Graph is asked.

**Membership** is label progress's, in the project's one Graph workspace: every non-deleted task carrying the exact label, retired tasks included. AQ requires the Graph capability `nodes.label` and enumerates them with Graph's node list (`GET /v1/workspaces/{w}/nodes?kind=task&label=...&include_retired=true`, pages of 200). Every row must be a non-deleted task of that workspace carrying the label, each once; anything else is unavailable (503), as is a label with more than 2000 tasks.

**Story points** follow label progress's precedence: exactly one distinct `sp:N` label with N in 1–1000, otherwise the native `aq:story_points` (1–1000), otherwise unestimated.

**`remaining`** counts only non-terminal tasks, `draft` and `active`: `tasks`, `story_points` (their estimates summed) and `unestimated_tasks` (non-terminal tasks without an estimate). Completed and canceled tasks never count here, so `remaining.story_points` equals label progress's `story_points.draft + story_points.active` for the same label and project. A reopened task that is open again is remaining work and is not a sample.

**Start and completion** come only from the lifecycle entries in the task's Graph history (`GET /v1/workspaces/{w}/nodes/{id}/history`, every page, up to 5 pages of 200 entries), ordered by sequence. `updated_at`, revisions, edges, attempts and results never supply a time.

- A state change is a lifecycle entry `created` (`data.to`), `transitioned` (`data.to`) or `restored` (`data.task_state`); `deleted` entries are skipped.
- **Completion** (`completed_at`) is the time of the newest state change, which must be a `created` or `transitioned` entry into `completed`.
- **Start** (`started_at`) is the time of the first `created` or `transitioned` entry into `active` (the task was created active, or moved there). Time spent as a draft before it is not counted.
- `duration_seconds` is `completed_at - started_at` in whole seconds; `active_seconds` is the time in `active` between them (for a reopened task, without the time it sat completed or in another state).
- `reopened` is true when the task entered `completed` more than once. A reopened, completed task is measured from its first start to its final completion.

A completed task that cannot be measured is counted in `completed.unmeasured`, by reason, and has no sample: `no_recorded_start` (no recorded entry into `active`, for example a task created completed or moved from draft straight to completed), `no_recorded_completion` (the newest state change is a restore, or there are no lifecycle entries), `history_truncated` (more than 5 history pages) and `unusable_history` (a lifecycle operation AQ cannot interpret, such as a legacy `set_task_state`, or a state change older than the one before it). Duplicate history sequences or a malformed entry make the read unavailable.

**Samples and bounds.** At most 100 completed tasks are read. When the label has more, AQ reads the 100 most recently updated (`updated_at` only chooses which tasks are read, never a time) and counts the rest in `completed.not_read`. So `completed.tasks = measured + Σ unmeasured + not_read`, and `samples` (ordered by `completed_at`, then task ID) has `measured` entries `{task_id, story_points, started_at, completed_at, duration_seconds, active_seconds, reopened}`. Timestamps are RFC 3339 UTC with microseconds (`2026-11-02T10:20:00.000000Z`).

**`aggregate`** is over the samples: `sample_count`; the date range `started_from` (earliest start), `completed_from` and `completed_to` (earliest and latest completion), each null without samples; `mean_duration_seconds` and `median_duration_seconds` (null without samples; the median of an even count is the mean of the middle two); and over the samples with an estimate, `estimated_sample_count`, `estimated_story_points`, `estimated_duration_seconds`, `estimated_active_seconds`, and `seconds_per_point` and `active_seconds_per_point` (the duration or active sums divided by the points; null without estimated samples). Unestimated samples count in the date range and the mean and median, not in the per-point values. AQ computes no estimate of its own: a client multiplies `remaining.story_points` by a per-point value and decides how to treat `remaining.unestimated_tasks`.

The response for `?label=group%3Aalpha` over the fixture [examples/work-label-durations/tasks.json](examples/work-label-durations/tasks.json) (Graph rows and histories) is [examples/work-label-durations/label-alpha.json](examples/work-label-durations/label-alpha.json); aq-server's tests compare a read with it and check it against the schema. In that fixture task `…d0001` waited as a draft for an hour, `…d0002` was reopened, `…d0003` has no estimate and `…d0004` was created completed (`no_recorded_start`).

## Project durations

`GET /api/human/work/project-durations?project_id=...` returns `human-work-project-durations-1`. The dedicated route selects project-wide history for the Work page's ETA fallback. The command is `task.project_durations` (`aq task project-durations --project-id <uuid>`). Consumers can pin the `contract` value and use the [response schema](project-durations.schema.json).

The only parameter is the required, nonzero `project_id` UUID. Missing, invalid, duplicate and unknown parameters return 400, including `label`, `label_prefix` and `scope`. The read uses the same Owner and project binding checks as [label durations](#label-durations). Viewers receive 403. A project outside the Owner's scope or an ownership or binding change during the read returns 409. A project without a configured Graph or a failed Graph read returns 503.

Every non-deleted task in the project's Graph workspace is eligible, including retired and unlabeled tasks. AQ pages Graph's `GET /v1/workspaces/{w}/nodes?kind=task&include_retired=true` in pages of 200 and validates each row's kind, workspace and identity. The read returns 503 for more than 2000 tasks or inconsistent Graph data.

The response includes `contract`, `project_id` and the same `remaining`, `completed`, `aggregate` and `samples` fields, units and lifecycle rules as [label durations](#label-durations). AQ counts all completed tasks and reads the histories of up to 100, selected by most recent update. `completed.not_read` counts completions beyond that limit. The aggregate covers the measured samples. With no measurable history, `samples` is empty, `aggregate.sample_count` is zero, and duration averages, date ranges and per-point values are null. See the [project response example](examples/work-label-durations/project.json) with an unlabeled task and a retired task carrying a different label.

## Work view projections (G11 X8-X13)

These additions serve the dashboard Work view. Counts are decimal strings.

- **Graph omitted counts and expansion (X10).** `graph?limit=N` (1-63, default 63) shows at most N neighbor tasks. `omitted` is `{tasks, tasks_by_state:{draft,active,completed,canceled,unknown}, other_nodes, edges, exact}`. It counts the neighbor tasks, cross-kind nodes and edges that AQ dropped. `edges` also includes the relationships Graph's Context left out. Those are reported exactly by type in the optional `relationships` (`{edge_type: count}`, zero counts absent), and `edges_total` (optional) is every live relationship in the neighborhood. `exact` is false when the upstream Context itself was truncated: the task and node counts are then lower bounds, while `relationships` and `edges_total` stay exact. `expansion` is `{limit}`, the next limit that would show the hidden tasks, or null when nothing more can be shown.
- **Routing (spec 0011 §8).** Work data may carry an optional `routing` object; consumers that do not know it are unaffected. It is present whenever the project's binding runs its agent on an automatic router, and absent otherwise. `{state:"routed",route:{class,harnesses,providers,prefer,lane,provider_intent,source,policy_digest},since_ms}`: `class` is e.g. `standard-high`, `source` is `router` or `owner`, and `since_ms` is when the newest route was written. `{state:"waiting",since_ms}`: routing is on, the task is ready and has no route (or its route cannot be placed); AQ does not offer it, and `since_ms` is the task node's last update time, the nearest time the read has to when it became ready. This is not a hold and carries no reason entry. `{state:"unrouted"}`: no route and nothing is held back for routing (routing is off, or the task is not ready); the owner can still set one. If the field cannot be computed it is omitted and the read still succeeds. New servers add optional `prefer_providers` and `prefer_harnesses` arrays in effective order. The harness order starts with the explicit `prefer` list and then adds the historical `harnesses` entries without repeating names. These servers return `provider_intent: "any"`, including when a stored route carries the legacy `pinned` value. Older servers may omit both fields and return the historical mode. The owner-only `GET /api/tasks/{task}/routes` history includes the same effective preference fields on non-null routes alongside their original reasons and classification.
- **Story points.** Task detail, task pages and dependency nodes expose
  `story_points`, an integer from 1 to 1000 or null for an unestimated task.
  Older servers can omit the field.
- **Role (spec 0014 §5.5).** Every task node (task detail, task pages, graph nodes) and work data carries `role: {id, source}`: the task's effective role. `source` is `task` when the task names the role (Graph metadata `aq:role`) and `project_default` when it names none and the project binding's `default_role` applies. The owner changes it with the `task.role.set` action until an attempt of the task has been granted. Knowledge nodes have no `role`. A server built with the compile-time feature `project_environments` (spec 0017 §5.4) also shows `needs` on the same reads: the task's Graph metadata `aq:needs` capability labels, sorted, empty when it names none.
- **Parent hierarchy (X9).** `parent` on graph and work data comes from a live `parent-child` edge whose target is the task (the edge source is the parent). It is `{id,kind,title,task_state,edge_id}`, or null when the depth-1 Context holds no such edge. If the parent node is not in the Context, only `id` and `edge_id` are known.
- **Readiness and blockers (X8).** Work data is `{task_id,task_state,version,role,readiness:{state,blockers,complete,reasons},parent,execution}`. Blockers are live `blocks` edges that target the task. `satisfied` is true only for a `completed` source and null when the source is not in the Context. The state is the first match in this order:
  1. `draft`, `completed` or `canceled` from the task state.
  2. `running` when an attempt holds the task and is still executing: its authority status is not `finished`, `declined` or `never_granted`, and it has no Stopped or NotStarted proof.
  3. `held` when an attempt holds the task but has stopped or finished, or when an active task has a `task_held` hold or a role hold (below). The task is not running and no new attempt starts until the claim is released or the hold clears.
  4. `waiting` when any blocker is not satisfied, or when `hierarchy` (below) is present.
  5. `unknown` when the Context, or the ancestry read, was truncated or unavailable (`complete` is false).
  6. `ready` otherwise.

  When the Context is truncated, blockers come from Graph's blocker aggregate (`GET .../nodes/{id}/readiness`), which counts every live `blocks` edge. `blockers` then lists the Context's blockers plus each unsatisfied blocker the aggregate names (`edge_id` null and `title`, `task_state` null when the Context did not hold it); a blocker the Context did not hold is satisfied unless named. The optional `blocker_counts` is `{total,satisfied,unsatisfied}` as decimal strings, exact. Graph's `ready` also covers the hierarchy rules, so a ready aggregate gives `ready` with `complete` true. If the aggregate read fails, the state stays `unknown` with `context_truncated`.

  `hierarchy` (added 2026-11-21, optional; absent when empty, so older readers see the shape they know) names the hierarchy relationships that keep an active task out of Graph's runnable queue, as `{relationship,level,id,title,task_state,retired,edge_id,code}`: nearest ancestor first, then at most 16 live children. `relationship` is `ancestor` (`level` 1 is the parent, 2 the grandparent, Graph's three-level maximum) or `child`. `code` is `ancestor_draft` or `ancestor_retired` (the ancestor `id` must be activated or restored; a draft epic keeps its human approval) or `has_live_children` (the task is a container, not a leaf; its children run instead). Ancestors above the parent come from one extra bounded incoming Context read, made only when the task has a parent; when it fails or is truncated, `complete` is false and a task that would be `ready` is `unknown`. It is computed only for an active task.

  `reasons` explains an incomplete Context or a hold. `context_truncated` is `{code,message}` and is always present when `complete` is false, so `unknown` never has empty reasons. A hold is shown as `{code,attempt_id,status,message}` (plus `hold_reason` for `task_held`). `code` is one of:
  - `cancelled_attempt_holds_task`: the attempt was cancelled (B3) and has stopped. A cancelled attempt keeps its retained source for a replacement (B4), so it keeps the claim until the task is retried or the owner abandons the attempt. This is a known limitation.
  - `attempt_stopped_not_released`: the attempt finished and stopped; the claim stays until its result is settled, the task is retried or the attempt is abandoned.
  - `attempt_finished_stop_unconfirmed`: the attempt finished but no stop proof is recorded yet.
  - `task_held` (R6, added 2026-11-08): AQ does not offer this active task, because a server-side hold was recorded on it: an exhausted retry, time or cost budget (`lineage_retry_budget_exhausted`, `replacement_policy_retry_budget_exhausted`, ...), a quarantine (`stall_quarantined`), a lost attempt whose retry was not admitted, or a successor refused on every poll for 10 minutes and at least 20 times (`handoff_successor_stuck`, `replacement_successor_stuck`; AQ keeps trying those). `hold_reason` carries the server reason code (only on this code), `attempt_id` and `status` the attempt the hold is about, and `message` a fixed phrase for the code. The state is `held`. The hold clears when the task gets a new attempt or its claim is released, or when AQ observes the task closed or retired (this read clears it on sight). The swarm read's `tasks_held` count reads the same holds. The hold is named once in a system comment on the task. A reader that does not know `task_held` should show the task as not running. A delivery playbook can also hold the current result. Its reason appears in `hold_reason`, and the message identifies the result. For example, `returns_exhausted` means delivery reached its repair-return limit.

  - `role_disabled`, `role_missing` (spec 0014 §5.5, added 2026-11-16): AQ does not offer this active task because its effective role is disabled, or because the active roles no longer hold it. This reason is `{code,role,message}` and has no `attempt_id`, `status` or `hold_reason`; `message` names the role. The state is `held`. It clears when the role is enabled or created, or the task's role (or the project's default role) is changed. It is computed on each read and is not recorded as a task hold, so the swarm read's `tasks_held` does not count it.
  - `level_missing` (spec 0014 §5.2, added 2026-11-16): AQ does not offer this active task because no intelligence profile has the id of the level it would run on: the class it was routed to, otherwise the project's default. This reason is `{code,level,message}`; `message` names the level. The state is `held`. It clears when that intelligence profile is added, the task is routed again, or the project's default changes. It is computed on each read and is not recorded as a task hold. It is listed only when the role itself can run.

  - A current scheduler observation can put an otherwise ready task in `waiting`. The reason contains `code`, `provider`, `intelligence_class`, and `message`. The scheduler reports `swarm_concurrency_limit_reached`, `provider_removed`, or `swarm_intelligence_class_unavailable`. Task reads omit expired observations and report an active attempt through its ordinary execution state.

  - `startup_over_limit`, `platform_text_missing` (spec 0014 §6.1, added 2026-11-16): the last offer of this active task was refused before any attempt existed. `startup_over_limit` is `{code,bytes,limit,execution_profile,profile_limit,project_ceiling,sources?,limiting,message,recorded_at_ms}`: the startup text is `bytes` long, over `limit`, the smaller of the execution profile's `startup_context_bytes` and the startup ceiling Setting (`project_ceiling`, since 2026-11-29 `startup.ceiling_bytes` of the profiles limits, no longer the project's `context_bytes`); `limiting` is `startup_context_bytes` or `project_context_bytes`; `sources` (added 2026-11-29) is `[{source,bytes}]`, what each source of the text contributes; an owner `task.retry` overrides the refusal. `platform_text_missing` is `{code,environment,message,recorded_at_ms}`. The state is `held`. The offer path records the reason (one row per task, a rolling set) and removes it when a later offer of the task composes, so it clears at the next worker poll after the limit is raised or the text shortened. It is listed only while the task is active and no attempt holds it. With the `project_environments` feature (spec 0017 §5.4) two more codes: `environment_missing_capability` `{code,environment,missing,message,recorded_at_ms}`, no allowed environment provides every label of the task's `aq:needs` (`missing` lists those `environment`, the one the task would run in, lacks); `no_node_has_environment` `{code,environment,message,recorded_at_ms}`, the task was placed in an environment no node's unexpired inventory lists. `slot_resources_short` `{code,node_id,required,available,message,recorded_at_ms}` (added 2026-11-24): the assembled offer needs more than one slot of node `node_id` provides; `required` and `available` are `{cpu_millis,memory_bytes,disk_bytes}` and `message` names each short resource with both values. It stays until an offer of the task is published, and is written again only when the reason changes. `node_lacks_capability` `{code,node_id,capability,message,recorded_at_ms}` (added 2026-12-19): node `node_id`'s worker does not register `capability`, which the task's start needs (`leased_branch_v1` for a repair task that starts on another task's branch); other nodes still get the task. `handoff_candidate_not_ready` `{code,predecessor,reason,service,action,blocker_owner,wake_condition,message,recorded_at_ms}` (added 2026-12-19): the successor of handed-off attempt `predecessor` is held because the candidate built from its saved work is not ready (`reason`: `predecessor_result_missing`, `predecessor_ended_without_result`, `saved_source_unconfirmed`, `saved_source_rejected`, `saved_source_task_mismatch`, `candidate_service_unavailable`, `candidate_refused`, `candidate_conflicted` or `candidate_receipt_invalid` or `predecessor_not_started`); `service` names who acts and `action` the next action, and `recorded_at_ms` is the last change. `blocker_owner` and `wake_condition` (added 2026-12-19, X7c) name who clears the hold and the event that clears it: `aq_worker`/`predecessor_result_recorded` (`predecessor_result_missing`), `aq_worker`/`saved_source_retained` (`saved_source_unconfirmed`), `aq_git`/`candidate_service_restored` (`candidate_service_unavailable`), `aq_operator`/`handoff_evidence_repaired` (`saved_source_task_mismatch`, `candidate_receipt_invalid`), and `project_owner`/`owner_retry_authorized` for the terminal reasons and `predecessor_not_started`. No attempt starts from the original base. Each poll rechecks the same candidate operation; the hold clears once the candidate is ready and the successor starts from it once, with no owner action. A terminal reason means the candidate can never be ready: the predecessor ended without a result (only its launch export is retained, or an owner disposed of it, and no checkpoint upload is in flight), every checkpoint upload of its result was rejected, or the candidate operation's outcome is final (`candidate_conflicted`, `candidate_refused`). The next poll then holds the task as `task_held` with hold reason `handoff_saved_work_unavailable` (`blocker_owner` `project_owner`, `wake_condition` `owner_retry_authorized`, one system comment, a supervisor recovery notice `start_handoff_fresh`). A plain `task.retry` is refused; `task.retry` with `fresh=true` starts the task fresh from the project's current source and clears both reasons. A new checkpoint upload of the predecessor reopens the ordinary hold. A predecessor proven never started (stop `not_started` with a launch-closure or never-started receipt) records no result: since 2026-12-20 its successor's candidate is built from the most recent retained result of an earlier generation of the task instead, and `handoff_nonstart_receipts` records that inheritance. Without such a result the hold is `predecessor_not_started` with `service` `project owner`; an owner `task.retry` then records the settlement (its receipt adds `{type:"handoff_nonstart_settlement",id:<predecessor>}`) and the successor starts from the predecessor's retained source, which it never changed.
  - `route_approval_missing` is `{code,message,recorded_at_ms}`. No candidate at the chosen level and role is approved for the requested risk and capabilities.
  - `route_tool_unavailable` is `{code,tool,message,recorded_at_ms}`. A required tool lacks a matching grant or workspace. Profile approvals alone cannot grant access.
  - `hosted_environment_identity_conflict` is `{code,environment,message,recorded_at_ms}`. The admitted environment differs from an immutable definition retained under the same name and version. AQ holds the task before Git export until an owner approves a compatible version.
  - `node_not_qualified` is `{code,node_id,harness,output_tail?,message,recorded_at_ms}` (self-repair, 2026-12-19). Node `node_id` has not passed the project's `sandbox_check` Setting for `harness` at its current boot and worker build. Without `output_tail` its qualification job is queued or running; with it the commands failed there and `output_tail` is the last 4 KiB of their output. A failure runs again when the project's main head or the attempt's sandbox setup changes, and any new boot, worker build or command list. Kept until an offer of the task is published.
  - `hosted_workspace_capacity_unavailable` is `{code,message,recorded_at_ms}`. The hosted workspace needs Git Home and a multi-UID rootless DockerLocal worker with the PostgreSQL 17 template ready on its current boot. This hold clears when an offer is published. A poll from a node that lacks a hosted component holds a task with attempt history only when no other node is admitted; the poll decision names the cause (`hosted_workspace_<evidence>`, for example `hosted_workspace_bind_paths_unadvertised`).
  - **Environment worker eligibility.** Work reads recheck `no_node_has_environment` against live workers' current inventories. If workers report the requested environment and all are held or unauthorized for the project, the reason is `environment_workers_ineligible` with `environment`, `observed_at_ms`, `message`, and `capacity`. The capacity counts include reporting, draining, stopped, unauthorized, and offer-held workers. Draining and unauthorized counts can include the same worker. A worker that passes the project and machine gates clears this reason. Graph dependencies and other holds still apply.

  - `result_ready_no_delivery_policy`, `result_ready` (spec 0016 §7, added 2026-11-18; only from a server built with delivery by playbook): a stopped attempt holds this active task with a recorded result that no playbook has decided. This reason is `{code,attempt_id,result_id,message}`. `result_ready_no_delivery_policy` means no delivery playbook is active for the project: AQ does not complete, publish or send back a result by itself, so the result waits until one is activated. `result_ready` means a delivery playbook is active and has not decided yet. The state is `held`. It is computed on each read, listed next to the attempt's own reason, and is not recorded as a task hold.
  - `owner_question_pending` gives the pending question's `decision_id`. AQ waits for the owner's answer before admitting a replacement, even if a parked attempt's wait has reached its deadline. The reason uses `blocker_owner: project_owner` and `wake_condition: owner_question_answered`.

  `held` and `reasons` were added on 2026-11-06 (QA P1-01). A reader that does not know `held` should show the task as not running.
- **Attached execution (X12).** `execution`, and each entry of a task page's `executions`, is `{task_id,attempt_id,session_id,status,node_id,last_event_at_ms,assignment_generation}` (`assignment_generation` added 2026-12-07: the generation of the attempt's launch binding, the value `result.delivery.ancestry` and `result.delivery.merged` name for the attempt's result, `null` only when the attempt's record carries none; `node_id` and `last_event_at_ms` added 2026-11-30: the node the attempt runs on, and the epoch-millisecond time the server last recorded an observation event of the attempt, `null` when none has arrived, so a silent granted attempt can be read as a hung launch or a quiet run; the stall ladder stops a session with an expected observation source that records nothing for the policy's `silence_bound_ms`, 60 minutes) with, since 2026-11-16 (spec 0014 §7.1), an optional `ran_with` `{role,level,provider,model,reasoning,harness,execution_profile,snapshot_digest}`: what the attempt ran with. For an attempt recorded before roles and profiles it is filled from the launch record and `snapshot_digest` is `null`; it is absent when the attempt has no such record. It is that object for the `profiled_v1` attempt holding the task in this project. Pages list only tasks that have one. Since 2026-12-11 (task bd9a1c5e) it also has an optional `service_provisioning`: a list of at most two reports `{report,recorded_at_ms,workspace_required,backend,services}`, `report` being `started` or `launch_closure`, holding the `service_provisioning` evidence the attempt's worker sent with that request (each service `{service,status,reason?,detail?,version?}`, `status` `provided` or `unavailable`, optional open `reason` such as `required_service_unavailable` or `postgres_capability_missing`). The first report of each kind is kept. It is the worker's claim, not server verification, and it is absent when the worker sent none. The wire member is described in `crates/aq-admission/artifacts/service-provisioning.schema.json`.
- **History timeline (X13).** History data is `{task_id,items,next_cursor,attempts,attempts_truncated}`. Each entry of `attempts` is `{attempt_id,session_id,holds_task,status}` with the same optional `ran_with` and `service_provisioning` as an attached execution. Since 2026-12-09 (task e3a91f5c) an entry also has `started_by` `{mechanism,actor,reason,predecessor_attempt_id}`: what started the attempt, read from its recorded predecessor and the decisions made before launch. `mechanism` is `first_attempt` (the scheduler admitted the ready task), `wait_resume` (a hibernated predecessor's handoff), `task_retry` (`actor` is the principal who authorized the predecessor’s retry, with reason `owner_retry` or `resume_held`), `hold_expiry` (AQ followed the hold-expiry policy, with actor `aq.swarm` and reason `hold_expired`), `delivery_return` (the delivery playbook's `work.return`), `settlement_rework` (the default settlement policy refused the result), `automatic_replacement` (the scheduler replaced an ended attempt) or `unknown` (no launch record; `actor` is `null`). Delivery returns and settlement rework show the exact recorded reason. The scheduler’s stopped-attempt recovery policy shows `stopped_attempt_recovery` when a predecessor produced no result and a release receipt proves stop, source retention and quiescent effects. A machine handoff shows its recorded reason, such as `owner_stop`. An approved checkpoint continuation shows `checkpoint_continuation` if it has no rework reason. A result-bearing predecessor keeps its delivery custody until an explicit retry or a recorded settlement authorizes rework. Redispatch queues publication of that same result. It carries no retry authority. `not_mergeable` holds remain eligible for delivery reconciliation and require settlement or an explicit release to end. `items` are Graph history entries (25 per page): sequence, entry id, category, operation, actor, reason, time and `change`, with the entry payload excluded.
  - **Actor.** Graph records AQ's one mutation identity as the actor of every AQ write. When an owner's journalled operation confirmed the entry's Graph change set (a dashboard action, or a human task create), or the entry is the creation of a task whose ID is an owner's operation ID, `actor_id` carries that owner's email instead. Other actors are unchanged.
  - **Change.** `change` is null when AQ cannot describe the entry, otherwise `{summary,fields,edge,complete}`, derived from the Graph payload. `summary` is a short text (at most 512 characters), such as `active → completed`, `priority 0 → 5; title` or `added blocks from 3f2a1b9c`. `fields` lists `{field,from,to}` for each changed field (`title`, `body`, `acceptance_criteria`, `labels`, `priority` for metadata `aq:priority`, `role` for metadata `aq:role`, `metadata` for any other key, `task_state`, `provenance`, `content_type`, `retired`, `retirement_reason`, `successor_id`, `valid_from`, `valid_until`, `review_at`, `deleted`). `from` and `to` are strings for task state, priority, role (null when the task names none), content type, retired and deleted, and null otherwise, so record text never appears there. Lifecycle entries give the state `from` and `to`. Edge entries set `edge` to `{edge_type,direction,node_id}`: `incoming` when the task is the edge target (for `blocks`, the task is blocked by `node_id`), `outgoing` when it is the source. Revision entries compare the snapshot with the task's previous revision: from the same page, or read from Graph (`/revisions/{n}`) for the page's oldest one. When that read fails, `complete` is false and `fields` is empty. The cursor is the same encrypted, bound cursor that lists use. `attempts` holds up to 16 of the task's recorded attempts, with the holding attempt first. Validated result bodies and the latest result stay with the G6 Results feed (`GET /api/v1/results?task_id=`).
- **Per-scope completion (X11).** Summary data is `{task_id,scope:"descendants",implementation:{total,by_state,complete},delivery}`. It counts the live task descendants in a bounded Graph tree (depth 5, limit 200, 1 MiB). `complete` is false when any level was truncated. Delivery belongs to D1, and until D1 has a human read model it is reported as `{state:"unavailable",owner:"D1"}`.

## Task comments (aq-dashboard spec 0004 §4.1)

`GET /api/human/projects/{project}/tasks/{task}/comments?limit=N&cursor=...` reads the task's comment thread. Comments are an aq-server model keyed by `(project_id, task_id)`, not Graph content (`crates/aq-task-comments`, table `task_comments`). Bootstrap advertises `tasks.comments.read@1` (owner with a configured Graph runtime) and `tasks.comments.write@1` (also requires dashboard actions).

- Data is `HumanComments`: `{task_id, items, next_cursor}`. `items` are `HumanComment`s, newest first (insertion order). `limit` defaults to 50 and is 1-100; anything else is 400.
- A comment is `{comment_id, task_id, author, body, created_at, edited_at, deleted_at, revision, can_edit}`.
  - `author` is `{kind, user_id, display_name, session_id, attempt_id}`, with every key present. `kind` is `owner`, `agent`, `supervisor` or `system`. Owners carry `user_id` and their current email as `display_name`. Agents carry `session_id` and `attempt_id` (link `/agents/{session_id}`). Supervisors carry `session_id`; system authors carry their component name as `display_name`.
  - `body` is Markdown, at most 16 KiB. A deleted comment is a tombstone that keeps its position: `body` is null and `deleted_at` is set.
  - `revision` is a positive decimal string. Edit and delete target it exactly.
  - `can_edit` is true only for the requesting owner's own live comments. Owners can edit or delete only comments they wrote.
- `next_cursor` is the same encrypted, bound cursor as lists (actor, project, project revision, workspace, task and limit). Because comment pages are keyset positions, a comment cursor expires after 10 minutes instead of 30 seconds; it still becomes invalid after a server restart or project binding change (409: restart from the first page).
- The read does not consult Graph: an unknown task returns an empty thread.
- Writes are `dashboard-actions-1` kinds `task.comment.add`, `task.comment.edit` and `task.comment.delete` (see that contract). Agents add and read their own task's thread through `protocol/agent-comments/v1`.

## Work hold observation

Work data also reports `milestone` (boolean) and `capture_policy` (null for an
ordinary task, otherwise the existing results-feedback `CapturePolicy` with
its revision and capture requirements). An empty requirements list identifies
a summary-only milestone. Clearing a milestone returns `false` and `null`.
These fields are optional in the contract for compatibility with older reads.

The owner Work response can include `data.hold_observation`, an optional
`HumanHoldObservation` in `HumanWork`. Treat absence as unavailable and
continue to use the existing readiness state, reasons and blockers. The
observation describes the action currently gating progress. A confirmed
missing branch supersedes prior check or queue evidence, and an outstanding
owner decision supersedes automatic work waiting for that decision.

Delivery evidence is scoped to the current result and holding attempt, the
project and repository binding, and the tracked PR and head. The delivery
driver records checks and queue entries on its existing polling path. A branch
loss requires a successful forge ref read confirming absence. The Work
endpoint reads the retained evidence locally in one read-only query, with a
500 ms budget for the optional projection. Live forge observations expire
after one minute or at the command deadline if it comes sooner. A failed
revalidation marks retained facts stale and keeps their original event
timestamp and deadline. Merge queue check counts are the last counts observed
on the same PR head. Queue position is optional.

A started replacement uses its recorded start time and the earlier of its
grant and execution deadlines. A task has no launch backoff of its own (launch
health belongs to the node and harness). An owner retry reconciliation can supply a
check time while result capture is pending. Stalled recovery confirms that a
retry is unscheduled and supplies `"next_retry_at_ms": null`. A missing
schedule key means AQ has no schedule evidence to show. Result capture and
delivery use the recorded stop and result event times. The envelope timestamp
dates the response. AQ uses the read time for a dependency derived from that
read's Graph context.

The [pinned Work examples](examples/work-hold-observations.json) cover the
delivery, decision, capture and recovery transitions, including expired
evidence and a response with no observation. They use the
[`human-graph-1` schema](schema.json).
