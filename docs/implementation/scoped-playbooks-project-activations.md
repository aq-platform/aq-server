# Project activations (spec 0023 S8)

With `scoped_playbooks`, the server resolves delivery and routing assignments
from project Settings, falling back through the empty project value to the
server default and finally the installed `delivery` / `routing` source IDs.
Projects come from `project_execution_bindings`; inheritance needs no Settings
row when a project is added.

The driver reconciles before collecting events and again before admitting a
new event. A token over project IDs, assignment Settings, saved active artifacts,
source records and source grants avoids rebuilding an unchanged catalog.
Saving or restoring a compile also reconciles immediately, passing its family
as an override while the authoring transaction finishes. A compile awaiting an
answer never changes the saved active catalog or this token.

The engine checks artifact scope against activation authority scope. The server
therefore derives sealed artifacts in `project:<uuid>` scope, leaving the saved
artifacts and descriptions intact. Derived binding names combine the project
UUID and a hash of the original binding, staying within the engine's identifier
grammar. Contract variants add the engine's project scope pattern; fingerprints
on invokes, waits and triggers are updated together. Host and plugin validation
accept these variants only when all other contract fields match an installed
contract. The vendored engine and its equal-string scope matching are unchanged.

A family's parent and children receive activations. Other callable dependencies
are installed with the derived closure but receive no activation unless assigned
independently. Dependency selection is frozen to exact derived artifacts from
the selected catalog; no new rule restricts which playbooks can call each other.
The host stages the whole replacement and commits it at one engine revision.
Refused batches leave the old catalog intact. Engine retention protects all
artifacts while the batch is staged and returns to its existing policy afterward.

Outbox bytes retain their original digest and sealed provenance. Before engine
admission, the driver derives an envelope with the event project's scope and
contract variant. The host selects the variant from installed immutable
contracts, including historical contracts retained by existing runs. Project provenance is retained before any command can run.
Existing engine runs and accepted events retain their artifact and dependency
snapshots when assignments change. The additive migration records derived-to-
authored digests so routing decisions retain their source revision. Routing
collection and fallback decisions resolve the event/task project's assignment.

Without the feature, deployment continues to use one activation per original
binding with scope `project`; the new reconciliation request and helpers are
absent. The graph explanation and step reference functions are already supplied
by the S0 vendor pin (see `scoped-playbooks-S0-vendor.md`).

Deterministic owner/engine tests live in
`aq-playbook-authoring::scoped_activations::tests`. Database regressions live in
the existing `it_playbook` binary, in `playbook_scoped_activations` and
`playbook_authoring::activation`. They cover default inheritance after adding a
project, clearing overrides, default changes, and the saved catalog staying
unchanged while a compile needs an answer.
