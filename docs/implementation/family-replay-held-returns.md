# Family replay of never-answering commands

The cause is in the replay harness, not a lost engine timer. The engine fires
an extracted child's join deadline while its caller waits. The child executes
its timeout path and reaches a return, but remains `finishing` until its owned
external operation settles. A wait-mode caller deliberately waits for that
settlement. The model's FORMAT.md documents this requirement: a host must
eventually deliver a final completion, even when its own deadline expires.

Single-playbook case checks already judge a held `pending_return` as the
business outcome. Family replay used that convention only for the root. With
a child holding the return, it instead advanced to the parent's duration limit
and reported an exhausted run at the call step.

Family replay now projects a successful held child return into its waiting
caller's binding and outcome edge before advancing time again. It immediately
advances the caller through the engine, preserving its normal execution checks
and refreshing its indexes. Both the projected branch and that transition count
against the replay budget. This is private to the in-memory replay: no child or
operation is marked settled or removed, failed children are not projected, and
live engine behavior and the frozen vendor source are unchanged.

The regression starts with the existing `escalate-on-judgment` single-playbook
cases, including `judgment-never-answers`, and extracts their execution into a
child with default limits. Before the fix the unchanged save failed with
`execution budget exhausted: duration` at the parent's call. It now carries the
previous case with identical host calls, inputs, and outcome. Companion checks
still refuse changes to that outcome or the fallback host input. A direct live
engine check proves that the child's 180000 ms join deadline fires while the
caller waits, and that the unanswered operation remains live.

After deployment, compile the library playbook `delivery` with
`playbook.library.compile` and verify that the active run has a parent and six
children. This sandbox cannot
perform or verify that live save; the fixture tests the same server-side save
check without a database.
