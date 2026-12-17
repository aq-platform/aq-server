# Environment checks before the first offer

A project can lose its last qualified worker before that worker ever polls.
Work now checks first placement when an active task would otherwise appear
ready. The server also scans Graph independently of dashboard reads and worker
polls. This applies to servers built with `project_environments`.

## How to interpret Work

| Observation | Next action |
| --- | --- |
| `environment_missing_capability` | Compare the missing labels with the task, workspace services and permitted environments. Supply one environment with all required capabilities. |
| `no_node_has_environment` | Check for a current worker boot with the selected version, project authorization and execution profile. Compare the reported definition digest with the admitted one when services or labels are required. |
| `environment_workers_ineligible` | Check the count of stopped, draining, unauthorized or otherwise held workers. Resume or authorize a worker only after resolving its own hold. |
| `hosted_workspace_capacity_unavailable` | Check the hosted node and boot mapping, container support, approved PostgreSQL version, current boot's template readiness and Git service configuration. |
| `hosted_environment_identity_conflict` | Reconcile the admitted definition and the retained artifact at the pinned version. Keep the original artifact immutable. |
| `harness_unavailable` | Inspect required harnesses on the route and allowed harnesses on the execution profile. A worker that has the environment on another harness cannot satisfy that requirement. |
| Capacity wait | Admission controls the wait. A compatible worker can be busy. Leave its assignments intact. |

## Reconciliation

The placement sweep reads up to eight Graph-ready tasks for one enabled
project every three seconds. It advances to the next project after each
page and continues each project's cursor on its next turn. After restart
the scan begins again. Shared workspaces require explicit project metadata.
When a check finds a changed environmental observation, it verifies Graph
readiness and the task revision again, checks the current project revision
and compares the previous refusal before writing. A scan cannot evict an
unrelated observation to fit a new one in the configured refusal history.
A task with an earlier execution remains with the existing attempt and
replacement owners.

The sweep does not make an offer or reserve a slot. Actual dispatch must
still check permissions, credentials, measured capacity, route constraints
and the worker's current inventory. Check for a Started receipt on the
intended worker and boot before counting the task as running. Record
verification against the exact submitted revision if a separate verifier
is required.

## Regression cases

The native offer tests exercise a missing environment before the first
poll, stable evidence across a sweep restart, a newly eligible worker
after a binding revision, expired inventory, a stale PostgreSQL boot,
a separate approval refusal, and a required harness missing from the route.
The two-worker case then verifies that exactly one offer selects the
expected environment.
