# Hosted workspace refusal while qualified nodes were admitted

Incident (2026-12-18 11:27:05 UTC): task `78f5c4e8-7e16-46ec-90de-bedaa6bebdc0`
was held with `hosted_workspace_capacity_unavailable` after authorized retry
`af7013cd-8046-4674-a641-731c19838869`. Five seconds later
`task.admission.inspect` showed Git Home ready and nodes `4674c951` and
`ce69353e` admitted. Each had current-boot qualification, DockerLocal bind
paths and `postgres17-canary@3` ready. This investigation uses the source and
a database-backed reproduction. The production poll history and per-node
slot counts at 11:27:05 were not available here. Which node's poll recorded
the hold is therefore inferred from the code, not observed.

## Root cause

The offer path checks hosted workspace components at three points: the poll's
node check (`producer/workflow.rs`), composition (`producer/compose.rs`) and
publication. For each check, a failure on the polling node called
`compose::hosted_unavailable`. That function recorded the task-wide hold for
every task with attempt history. A retry always has attempt history. The
first-placement preflight skips such tasks, so nothing else re-evaluates the
fleet.

So a poll from any node lacking a component recorded the same hold: a node
outside the qualification map, a node on a different boot, or a node without
DockerLocal, container confinement, bind paths, a listed definition or a
ready template. That happened even when another node was admitted. The hold's
message says AQ is waiting for a qualified worker, which contradicted the
inspection. The poll decision was the generic
`hosted_workspace_capacity_unavailable`, so it did not name the polling node's
missing component.

Inspection also could not show slot exhaustion. `admitted` means qualified,
not idle. A poll that advertises zero available slots returns before any task
is considered and records only `zero_available_slots` without a task. The
docker evidence was refreshed only by polls with idle slots. A qualified node
whose slots were all busy therefore stayed `admitted`. Meanwhile any other
node with a free slot could record the hold. This matches the incident:
admitted nodes, no capacity warning and no lock waits.

## Change

- A node-local shortfall holds a task with history only when no other node
  is admitted, by the same evidence `task.admission.inspect` reports. A
  read failure keeps the previous behaviour of recording the hold. A
  shortfall that no node can fix still records the hold as before: Git Home
  unavailable, an execution profile without container confinement, or the
  environment not allowed. Tasks without history are still left to the
  preflight.
- Each refusal records a specific poll decision named after its inspection
  evidence: `hosted_workspace_git_home_unavailable`,
  `..._execution_not_container`, `..._environment_not_allowed`,
  `..._backend_not_docker_local`, `..._container_confinement_unavailable`,
  `..._bind_paths_unadvertised`, `..._environment_not_listed`,
  `..._harness_container_unavailable` and `..._template_not_ready_on_boot`.
  Composition previously recorded these as `composition_refused`.
- Every poll records the slots each node slot advertised, including
  zero-slot polls. The inspection reports `available_slots` and
  `slots_observed_at_ms` for each node. When no admitted node advertised an
  idle slot, the task is `excluded` with `hosted_workspace_no_idle_slot` and
  the admitted nodes.

Capacity safety is unchanged. Each poll still checks its own node, boot,
runtime and template; publication rechecks the template under the offer
transaction; and the task claim and slot reservation are untouched. An
unqualified or stale-boot node still receives no offer.

## Verification

`native_offers::environments::hosted_workspace::a_retry_waits_for_an_admitted_node_instead_of_holding_on_another_nodes_poll`
(`it_native`, feature `project_environments`, PostgreSQL) runs a first
attempt that fails and is released, so the retry has history. A second node
is admitted with all components and an idle slot. Then:

1. The polling node polls without workspace bind paths. It gets no offer,
   records `hosted_workspace_bind_paths_unadvertised`, and the task has no
   hold. With the fix disabled, the same test fails on the recorded
   `hosted_workspace_capacity_unavailable` hold with the incident's message.
2. The admitted peer's latest poll advertises zero slots. Inspection then
   reports `hosted_workspace_no_idle_slot` naming the peer.
3. Neither node's template is ready on its current boot. No node is
   admitted, the hold is recorded, and no attempt is created.
4. The polling node's template is ready on its current boot and it has an
   idle slot. The
   retry is granted there once, a repeated poll redelivers the same attempt,
   exactly one attempt holds the task, and the hold clears.

The previous decision assertion in
`ineligible_hosted_polls_preserve_missing_capability_until_review` now
expects `hosted_workspace_bind_paths_unadvertised`.

Self-repair (2026-12-19) retired the operator's node map
`[projects.hosted_git_postgres_nodes]` and its two decisions
(`..._node_not_qualified`, `..._qualified_boot_differs`). Nodes now qualify
themselves with the project's `sandbox_check` Setting; an unqualified node
records `node_not_qualified` after selection.

## Open with Global

Production evidence would confirm which node polled at 11:27:05:
`performance_scheduling_decisions` rows for the task and the two nodes'
advertised slots at that time. After deployment, a recurrence shows the
polling node's cause in the poll decision. It shows idle-slot exhaustion in
`task.admission.inspect`. A hold recorded earlier stays until an offer is
published.
