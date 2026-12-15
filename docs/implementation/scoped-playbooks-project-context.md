# Scoped playbooks S4: project reads

`aq-server/scoped_playbooks` is off by default and forwards to the playbook
authoring, host and domain crates. There is still one namespace, engine owner,
catalog, and set of bindings. No playbook kinds, command allowlists, call restrictions,
settings, or timing limits are added.

With the flag, an inspection query or dashboard action checks the requested
project against the installation's central project bindings (including disabled
projects, excluding deleted projects). Execution uses that project's bound
graph workspace as well as its project ID. Missing projects retain the hidden-scope
404. The namespace ID and generation remain unchanged.

Manual admission seals the caller project into the opaque engine admission key
as `/project/<uuid>`. The existing request digest covers that key, so replaying
an operation for another project conflicts. Old keys retain their home-project
interpretation. Event fanout records the event project and exact root run IDs
in the retained engine receipt before runs tick. Result-ready events carry the
project directly; other events resolve it through their task placement/launch
or their causing host operation. Host-sealed events retain the project internally in the outbox metadata before
acceptance. Only an engine `key` marks that metadata as an acceptance receipt.
This carries context through completion and plugin events without changing
their closed payload or correlation contracts. Events without project provenance retain the
namespace default, as installation schedules do.

The embedding host passes the engine's root run ID before dispatch, recovery,
and cancellation. Children therefore inherit their root's context. Namespace
locking and effect identities continue to use the original namespace. Runtime
project reads use a separate contextual namespace or `Service::project_id()`.
Asynchronous host operations retain `_aq_project_id` in their internal request
JSON so their completion events and human decision comments use that project.
The public contracts and engine artifact format do not change.

## Inventory

Paths below are relative to `crates/aq-server/src` unless a crate is named.
This inventories both direct reads and the domain helpers passed a namespace.

| Previous namespace-project reader | What it reads with the flag |
| --- | --- |
| `playbooks/actions.rs`: action scope and operation lookup | Existing caller project; run start passes it to `prepare_for_project`. Activation remains namespace-wide. |
| `playbooks/service/admissions.rs`: default manual admission | Explicit caller project when supplied; old `prepare` API defaults to the namespace project. Project is retained in the sealed admission key. |
| `playbooks/inspection.rs`: runs, timeline, admissions | Existing query project; runs filter by root provenance before projection, timeline first requires a matching run. Admissions filter by the retained key. Cursors still advance over the bounded underlying page. |
| `playbooks/inspection/catalog.rs`, `definitions.rs`, `playbook_view.rs` | Existing query project for validation and response labels; definitions and activations are shared by the one namespace. |
| Domain `inspection.rs`, `loaded_definitions.rs`, `catalog_view.rs`, `view_store.rs` | Caller-context namespace supplied by the server; no relaxation of the pure query validators. |
| `playbooks/service/grants.rs`: `scoped_grant`, grant/source-grant issuance | Grant project may be any existing installation project; the grant workspace must match that project's binding. Owner, capability, expiry and revision checks remain. |
| `playbooks/host_adapters/integration.rs`: prepare, publish, pause, review evidence | Root event/caller project for repository binding, pause state and review lookup. Frozen pending calls retain their original repository and generation. |
| `playbooks/host_adapters/delivery_port.rs`: `DeliveryIntegration::own` | Requested project and workspace; the real binding still must name that project/workspace and be enabled. Stored `project` is only the flag-off guard. |
| `playbooks/host_adapters/requests/judgments.rs`, `assess.rs` | Root event/caller project for credential profile selection and provenance. |
| `playbooks/host_adapters/requests/checks.rs`; domain `check_admission.rs` | Contextual namespace for pinned check selection and executor project. |
| `playbooks/host_adapters/requests/decisions.rs`; domain `host_operations.rs` | Contextual binding and project on request; retained operation project when answering/commenting later. Namespace IDs still key operation storage. |
| `playbooks/host_adapters/work.rs`, `context.rs` | Root event/caller project for newly ensured tasks and project context views. Work-key identity stays namespace-wide. |
| `playbooks/host_adapters/messages.rs`, `plugins.rs`; domain `plugin_effects.rs` | Root event/caller project in notifications and plugin invocation context. |
| `playbooks/findings.rs` | Current execution project for finding notifications; installation scans use the namespace default. |
| `playbooks/host_adapters/delivery_decisions.rs` | Named result/event project; scoped flag enables the existing installation-routing exception. Notification authorization still requires a bound project. |
| `playbooks/host_adapters/delivery_commands.rs`; domain `delivery_runs.rs`, `delivery_decisions.rs` | Named result/event/caller project through the existing installation-routing exception and origin fences. A resultless closed delivery request keeps the namespace fallback and does no forge work. |
| `playbooks/host_adapters/routing.rs`, `environment_commands.rs`, `cancellation.rs` | Located task/result/caller project; scoped flag enables the existing installation-routing exception. |
| `playbooks/host_adapters.rs`: refusal notice fallback | Located task project, otherwise current execution project. |
| `playbooks/triggers.rs`; domain `route_store.rs` | All installation projects with the scoped flag, as with installation routing; row project for offers, namespace fallback for legacy rows. |
| `playbooks/service/event_collection.rs`, `settlement_events.rs` | All installation projects with the flag; flag-off SQL retains the home-project predicate. Decision events retain their source project context. |
| `agent_access/human/work.rs` | Scoped flag permits the existing routing notification path for caller projects outside the namespace home. |
| `playbooks/service/namespace.rs`; domain `namespace_store.rs` | Original configured project as namespace identity and startup workspace validation (the existing installation-mode check with the scoped flag). Runtime context never rewrites this identity. |
| `playbook_authoring.rs` | Original configured namespace project for initial source-grant/bootstrap defaults, rather than the project of a currently executing run. |
| `dashboard_api/search/owners.rs` | Project returned by the inspection projection, now the query project when specified. |
| `playbooks/service/projects.rs` | Original project only as the legacy/default fallback; otherwise retained event/caller project. |

The flag-off paths retain their original project guards, key format, grant
scope checks and event collection predicates. Existing tests are unchanged;
the two project regressions are feature-gated additions to existing binaries.
No migration or new integration test binary is introduced.
