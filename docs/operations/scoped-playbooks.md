# Releasing project-scoped playbooks

The published server and supervisor images use the same ordered feature list
`project_environments,supervisor_full_access,provider_records,scoped_playbooks`
(`supervisor_full_access` is an inert host-adapter compatibility flag, see
[Compatibility feature label](automated-deploy.md#compatibility-feature-label)).
The matching dashboard bundle is built with `VITE_SCOPED_PLAYBOOKS=true`.
A local Cargo build still needs the features selected explicitly.

## Before switching

1. Verify the release workflow receipt, revision, image digests and feature labels
   for both images. Check that the host release adapter accepts that exact
   pair and agrees with the running manager. Resolve any mismatch first.
2. Preserve the current pair, dashboard bundle and operator configuration.
   Back up the database and playbook engine state consistently. Record the
   active source and artifact digests, outstanding deliveries, owner holds
   and per-project assignments. Exercise the upgrade on a disposable copy.
3. Confirm that each assigned root and its children have a saved active
   version and the necessary grants. A project inherits the server default
   when its assignment is empty. A delivery choice that does not listen to
   `aq.work.result_ready` will not receive new results. Routing similarly
   requires `aq.work.route_needed`.
4. Check each project's repository, migration renumbering and required checks.
   The installed delivery playbook holds unconfigured projects. An explicitly
   empty check list authorizes delivery without waiting for checks. Preserve
   the distinction when migrating settings.

## Verify the switch

Follow the installation's normal coordinated server and supervisor rollout.
Verify that the engine opens and keep the existing dashboard until the library
and project Settings reads work for the owner. A temporary 503 on playbook
routes means the owner is still opening. Inspect the startup error and retry
logs. A healthy server alone does not establish engine readiness.

Open the new dashboard and verify the tree, a call step, its source link and
the two Settings choices for each enabled project. Confirm the active versions
and grants against the preflight. Existing saved policies remain in force on
upgrades. The bundled defaults seed an empty installation.

Use a controlled repository to observe a newly routed task and a delivered
change. Record the project ID, run IDs, selected versions, retained result,
published revision, pull request, CI result and final settlement. Check that
the event reached exactly one intended workflow in that project, and none in
the comparison project. Recheck the history and assignments after restart.
An in-flight run should retain its original artifact and grant.

## Recovery

If a restore or rollback disconnects or reaches the 15-second HTTP deadline,
check the active run before retrying. An authorized switch that reached
publication may continue for up to 75 seconds from that point. The engine
can also finish a queued operation after losing its reply. Allow the next
driver pass to reconcile the committed family, then compare the parent run,
all children and the affected project bindings. Check the switch warning
and driver health if they still disagree.

The source restore endpoint checks the selected run, its active predecessor
and the unchanged authoring inputs. Repeating a successful restore returns
409. A rollback selects the previous run each time, so a blind retry can
step back twice. A library restore also records a description revision.

Restore the previous assignment or saved version for a policy regression.
Verify that a new event uses the restored policy and older runs keep their
pins. If the problem is confined to the dashboard, restore the compatible
bundle. For runtime failures, pause new work and preserve pending operations
and receipts. Project reconciliation replaces installation-wide activations.
A binary downgrade alone cannot restore them. Verify schema compatibility
and the prior activation set on a copy before switching the service pair.
Reconcile any work accepted after the backup before considering a database
restore. Preserve explicit holds and owner decisions throughout recovery.

See [project activation semantics](../implementation/scoped-playbooks-project-activations.md)
and [the rollout milestone](../specs/0023-scoped-playbooks-plan.md).
