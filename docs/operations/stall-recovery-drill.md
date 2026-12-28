# Stall-and-recovery drill on a disposable scope

This drill produces the three receipts that task 895362f1 (deploy and verify
proactive supervisor recovery) needs, without fault injection into real work:

1. a **stall finding** for a deliberately stopped attempt;
2. an **automatic-recovery receipt**: the `settle_stopped_effects` supervisor
   notice operation id, the recovery-manager runtime pair
   (`task_attempt_recovery.owner`/`action` = `aq_server`/`settle_stopped_effects`)
   and the stopped-attempt settlement row;
3. a **downstream Started receipt** for A's replacement attempt or for the
   dependent task B.

The drill runs only in a disposable project with two disposable tasks, on one
disposable worker that runs the existing `fixture` harness, the scripted agent
of the [two-worker recovery test](two-worker-recovery.md)
(`scripts/handoff-fixture-agent.py`). No other project, user task, worker or
setting is written. After the operator stops A's attempt, no person settles,
abandons or disposes of anything. The deployed owners do that work:
the offer poll and housekeeping (`check_attempt_recovery`), the stopped-attempt
sweep (`profiled_execution::stopped_settlement`) and the stall detector
(`stall::followthrough`, the `aq_stall_ladder::followthrough` engine described in
[supervisors.md](supervisors.md#stall-follow-through-across-projects)).

For a stopped claim the stall detector does not replace the attempt itself.
It notifies the finding's owner: the drill project's supervisor when one is
enabled, else the global supervisor, which it also escalates to after 30
minutes of review. The finding's next action reads "Recover stop, source and
effect receipts from the original attempt. Verify delivery or the existing
disposition before replacing it." That supervisor replaces A's settled attempt
with `task.retry`, and the replacement's start is the downstream Started
receipt. This is the supervisor recovery that task 895362f1 verifies. Without
it, a settled stopped attempt stays unreplaced, which is what production boot
6164f49e showed.

The automated version is
`native_offers::node_slots::recovery_drill::stalled_dependency_yields_finding_recovery_and_started_receipts`
in the `it_native` test binary. It runs the same steps against an isolated
server on PostgreSQL:

```sh
cargo nextest run -p aq-server --test it_native -E 'test(/recovery_drill::/)'
# or, without nextest
cargo test -p aq-server --test it_native recovery_drill -- --nocapture
```

The test moves the server clock past the 30-minute windows for the
settlement sweep, the stall detector and the supervisor's `task.retry`. It
then sets the clock back to the fixture's window for the worker's return,
because the fixture's worker inputs (inventory, liveness, credentials) are
fresh only there. A deployed worker refreshes those itself when it comes back.
The test prints its receipts on one `drill receipts:` line. It also asserts
that no task other than A appears in attempt, recovery, settlement or hold
rows, that every finding belongs to the drill project, that no Graph edge was
written and that bindings, worker settings, stall settings, the settings
journal and supervisor controls did not change.

Running the drill in production is a separate, approved operation. The
supervisor arranges it with the global supervisor and records the receipts on
task 895362f1. Do not run any step below against production without that
approval.

## Prerequisites

Check each one before the drill window. If any is missing, stop. The drill
does not create or change them.

- The deployed server's revision includes this drill's test, and its migrations
  are current (`aq server deployment`).
- An installation owner session for the `aq` CLI (owner commands:
  `worker.enroll`, `attempt.cancel`, `project.*`), and read-only SQL access to
  the server's database (a `SELECT`-only role, as the
  [two-worker recovery](two-worker-recovery.md) driver uses).
- The fixture Settings documents from the two-worker recovery setup already
  exist: the `fixture-sandbox` execution profile, the `fixture-developer` role
  and the `fixture` intelligence profile. They were installed beforehand under
  their own owner approval. The drill does not install or edit them.
- A disposable, empty Git repository the owner created for the drill (for
  example `aq-drill-YYYYMMDD`), and a credential profile that already exists for
  it. Nothing else may publish to it.
- A disposable worker host with the pinned aq-worker runtime and the handoff
  template image (`handoff-template` target of `Dockerfile.worker`, see
  [two-worker recovery](two-worker-recovery.md#image-backend)). Its native
  template declares only the `fixture` harness. The server offers that harness
  only to a node that declares it, so no production worker can pick up a drill
  task and the drill worker can pick up nothing else.
- An enabled global supervisor (the stall detector reports to it).
- No stall-settings change is pending (`SELECT revision FROM stall_settings`).
  The drill relies on the deployed windows: a hold older than 30 minutes
  (`stall/followthrough/observe.rs`) and the Setting
  `global.stall_limits.report_overdue_secs` (1800, 30 minutes).

Write down these values before you start. Every later command uses them:

```sh
export DRILL=$(uuidgen)            # drill id, used in names and reasons
export PROJECT=$(uuidgen) REPO_ID=$(uuidgen)
export TASK_A=$(uuidgen) TASK_B=$(uuidgen)
export T0=$(date -u +%s%3N)        # drill start, epoch ms
```

Take the baseline snapshot of everything the drill must not change, and keep
the output:

```sql
-- baseline.sql: run before step 1 and again after step 8; both outputs must match
SELECT jsonb_build_object(
  'bindings',(SELECT jsonb_agg(jsonb_build_object('project',project_id,'revision',revision) ORDER BY project_id)
              FROM project_execution_bindings WHERE project_id <> :'project'),
  'workers',(SELECT jsonb_agg(to_jsonb(w) ORDER BY kind,id) FROM worker_settings w),
  'stall_settings',(SELECT jsonb_agg(to_jsonb(s)) FROM stall_settings s),
  'supervisors',(SELECT jsonb_agg(jsonb_build_object('conversation_id',conversation_id,'enabled',enabled)
                 ORDER BY conversation_id) FROM supervisor_controls));
```

```sh
psql "$AQ_READONLY_URL" -v project="$PROJECT" -f baseline.sql > baseline-before.json
```

The settings journal does change once in step 1, when the project binding is
created. Record `SELECT max(revision) FROM settings_journal` before and after
step 1: it must grow by exactly the project's own binding entry.

## Procedure

Run every SQL query below read-only, with the drill's values bound:

```sh
psql "$AQ_READONLY_URL" -v project=$PROJECT -v task_a=$TASK_A -v task_b=$TASK_B \
  -v attempt_a=$ATTEMPT_A -v drill_node=$DRILL_NODE -f query.sql
```

### 1. Create the disposable project

Onboard the disposable repository as a new project, with fast-forward
publication and the fixture profile in its binding template:

```sh
aq project onboard --param operation_id=$(uuidgen) --param project_id=$PROJECT \
  --param repository_id=$REPO_ID \
  --param 'github={"owner":"<org>","name":"aq-drill-YYYYMMDD"}' \
  --param transport=https --param credential_profile=<drill-profile> \
  --param 'publication={"mode":"fast_forward"}' \
  --param 'template={"execution_profile":"fixture-sandbox","role":"fixture-developer","intelligence":"fixture"}'
aq project show --param project_id=$PROJECT    # record its revision
```

### 2. Create tasks A and B (B waits on A)

Use one Graph mutation in the project's workspace, the same as
`handoff_stack.py` `task()` does:

```json
{"idempotency_key":"drill-$DRILL-tasks","reason":"stall-recovery drill $DRILL",
 "operations":[
  {"op":"create_node","id":"$TASK_A","kind":"task","task_state":"active",
   "title":"Drill $DRILL: A","body":"Stall-recovery drill task; the fixture agent edits its file.",
   "acceptance_criteria":"The fixture agent concludes."},
  {"op":"create_node","id":"$TASK_B","kind":"task","task_state":"active",
   "title":"Drill $DRILL: B","body":"Stall-recovery drill dependent of A.",
   "acceptance_criteria":"The fixture agent concludes."},
  {"op":"add_edge","source":"$TASK_A","target":"$TASK_B","edge_type":"blocks"}]}
```

```sh
curl -sS -H "Authorization: Bearer $GRAPH_TOKEN" -H 'Content-Type: application/json' \
  --data-binary @tasks.json "$GRAPH/v1/workspaces/$WORKSPACE/mutations"
```

`GET $GRAPH/v1/workspaces/$WORKSPACE/nodes/$TASK_B/readiness` must report
`ready: false` with A as its unsatisfied blocker.

### 3. Start the synthetic worker

On the disposable worker host, enroll one service machine with one node and
start it, exactly as in the two-worker recovery setup:

```sh
aq worker enroll                       # prints a one-time code
aq-worker service enroll --profile drill-$DRILL --server "$AQ_WORKER_URL" --nodes 1 \
  --name drill-$DRILL --machine-key drill-$DRILL --native-template native.json \
  --aq-git "$RUNTIME/aq-git" --git-executable "$RUNTIME/git-runtime/bin/git"   # code on stdin
aq-worker run --service-config "$CONFIG/service.toml" &
```

Wait until A has a started attempt on this node, then record its id:

```sql
SELECT a.attempt_id, a.node_id FROM execution_attempts a
 JOIN profiled_started_receipts r USING (attempt_id) WHERE a.task_id = :'task_a';
```

The fixture agent makes its edit, records a checkpoint and then waits. On a
first attempt it never concludes. `aq attempt activity --param project_id=$PROJECT --param task_id=$TASK_A`
shows it `working` or `declared_wait`. Export `ATTEMPT_A` and `DRILL_NODE` from the query.

### 4. Stop A's attempt without a result

```sh
aq attempt cancel --param attempt_id=$ATTEMPT_A --param operation_id=$(uuidgen) \
  --param reason="stall-recovery drill $DRILL: stop A without a result"
```

The node stops the agent and records the Stopped receipt. Confirm that the
attempt stopped and reported no result. The first query below returns one row
and the second returns none:

```sql
SELECT attempt_id FROM profiled_stopped_receipts WHERE attempt_id = :'attempt_a';
SELECT attempt_id FROM profiled_result_heads   WHERE attempt_id = :'attempt_a';
```

If a result head exists, the attempt was handed off rather than stopped and
cannot stall. Abort (see below) and repeat with a new drill id.

### 5. Keep the worker away

Stop the drill worker's service so that nothing is offered A's replacement:

```sh
kill -TERM <aq-worker run pid>        # graceful; the agent is already stopped
```

From here on, the operator runs nothing except the read-only queries below.
Do not run `task.retry` as owner, and do not run `attempt.abandon`,
`worker.slot.release`, `reconcile-native` or any manual settlement. Within
one housekeeping pass the recovery manager records A's recovery, and the
supervisor receives its notice (the recovery receipt's operation id, step 8):

```sql
SELECT owner, action, blocker FROM task_attempt_recovery
 WHERE attempt_id = :'attempt_a' AND task_id = :'task_a';
-- expected: aq_server | settle_stopped_effects | replacement_effects_unreconciled (or a later blocker)
```

### 6. Wait for settlement and the stall finding (≥ 31 minutes after step 4)

With the worker away, the slot is never reported free, so the stopped-attempt
sweep settles A's stopped attempt at the 30-minute report boundary (`trigger`
= `report_overdue`; `slot_freed` if the node reported the slot free before
it stopped, `slot_held` if it reported the slot held). Once A's hold is older than 30 minutes, the stall detector opens
a finding on A with B as its waiter:

```sql
SELECT trigger, effects_disposition FROM stopped_attempt_settlements
 WHERE attempt_id = :'attempt_a' AND task_id = :'task_a';

SELECT f.key AS finding_id, f.value #> '{cause}' AS cause, f.value -> 'status' AS status,
       f.value -> 'affected' AS affected
  FROM supervisor_followthrough, jsonb_each(ledger -> 'findings') f
 WHERE singleton AND f.value #>> '{cause,task}' = :'task_a';
```

The finding's `cause.project` must be `$PROJECT`, its `cause.stage` must be
`attempt` and its evidence must name `$ATTEMPT_A`. `affected.$TASK_B.state`
must be `waiting`. Its `next_action` names the replacement check quoted
above. If no finding appears 45 minutes after step 4, abort.

### 7. The supervisor replaces A; bring the worker back

The notified supervisor (or, when the drill is run with no supervisor
session, the global supervisor acting on the escalation) checks the settled
receipts (`attempt.show`, `task.work`) and replaces the attempt as itself:

```sh
aq task retry --param project_id=$PROJECT --param task_id=$TASK_A \
  --param expected_version=<A's version> --param operation_id=$(uuidgen) \
  --param reason="stall-recovery drill $DRILL: replace the settled stopped attempt"
```

The answer's `disposition` must be `confirmed`. Record who issued it: the
supervisor's `supervisor.actions` entry is part of the recovery evidence. If
the supervisor does not act within 30 minutes of the escalation, record that
as the drill's finding and abort. Do not issue the retry as owner instead.

Then start the drill worker again:

```sh
aq-worker run --service-config "$CONFIG/service.toml" &
```

The node's next poll is offered A's replacement. The fixture agent sees the
checkpointed edit, concludes as successor, and A delivers. B then becomes
ready and the same node starts it as the dependent. Record the first new
Started receipt:

```sql
SELECT a.task_id, r.attempt_id, r.operation_id FROM profiled_started_receipts r
  JOIN execution_attempts a USING (attempt_id)
 WHERE a.task_id IN (:'task_a', :'task_b') AND r.attempt_id <> :'attempt_a';
```

On the next sweep the finding leaves `recovering` and `escalated` and
resolves once B is no longer ready and unplaced.

### 8. Record the three receipts

Post them as one comment on task 895362f1:

| Receipt | Value | Source |
| --- | --- | --- |
| Stall finding | finding id, `cause.task` = A, the stopped attempt id | `supervisor_followthrough` query, step 6 |
| Automatic recovery | supervisor-notice operation id, pair `aq_server`/`settle_stopped_effects`, settlement `trigger` | query below, plus steps 5 and 6 |
| Downstream Started | replacement or dependent attempt id, Started `operation_id`, task id, and the supervisor's `task.retry` operation id | step 7 |

The recovery notice's operation id:

```sql
SELECT o.operation_id FROM mailbox_operations o
  JOIN mailbox_messages m ON m.message_id = (o.response ->> 'message_id')::uuid
 WHERE o.response ->> 'contract' = 'internal-work-supervisor-notice-1'
   AND m.body LIKE '%Attempt ' || :'attempt_a' || '.%' AND m.body LIKE '%Owner aq_server.%';
```

Also record the server revision (`aq server deployment`), `$DRILL`, `$T0`
and the scope check:

```sql
-- the drill node ran only A and B, and A and B ran only on the drill node
SELECT DISTINCT task_id FROM execution_attempts WHERE node_id = :'drill_node';
SELECT DISTINCT node_id FROM execution_attempts WHERE task_id IN (:'task_a', :'task_b');
```

Then compare `baseline.sql` with the baseline taken before step 1. The outputs
must be identical.

## Cleanup

Run every step, in this order, on success and after an abort:

1. Stop the drill worker's service (`kill -TERM`). Then revoke its machine:
   `POST /api/v1/actions` with `kind: "worker.revoke"` and subject
   `{"type":"machine","id":"drill-$DRILL"}` (same body as `machine_action` in
   `scripts/handoff_stack.py`). Delete the worker host's configuration,
   state and runtime roots and its sandbox containers (the handoff template's
   containers only).
2. Retire A and B with a Graph `update_node` mutation
   (`{"retired": true, "retirement_reason": "stall-recovery drill $DRILL"}`),
   as `handoff_stack.py` `retire()` does.
3. `aq project disable --param project_id=$PROJECT --param operation_id=$(uuidgen) --param expected_revision=<rev>`,
   then `aq project delete --param project_id=$PROJECT --param operation_id=$(uuidgen) --param expected_revision=<rev> --param reason="stall-recovery drill $DRILL"`.
   If delete refuses with `live_attempts`, `held_attempts`, `pending_deliveries`
   or `open_operations`, wait for the deployed sweeps (a stopped attempt
   settles on its own), then repeat the same operation id. Do not abandon
   attempts to make deletion pass. Get the global supervisor's approval first
   if you must.
4. The owner deletes or archives the disposable repository. AQ never deletes
   a repository.
5. Run `baseline.sql` again and confirm that it matches.

A resolved finding stays in the follow-through ledger as history. That is
expected and is not part of cleanup.

## Abort

Abort when a prerequisite check fails, when step 4 yields a result head, when
a drill task is offered to any node other than `drill-$DRILL`, when any
baseline value changes, or when no finding appears within 45 minutes:

1. Stop the drill worker's service immediately. This is the only action that
   can still start drill work.
2. `aq project pause --param project_id=$PROJECT --param operation_id=$(uuidgen) --param reason="drill $DRILL aborted"`.
   Paused projects admit no new attempt and run no delivery.
3. Record what was observed (all queries above, as far as they got) on task
   895362f1, marked as aborted.
4. Run Cleanup.

## Rollback

The drill writes only disposable records: one project, its binding, two Graph
tasks with one edge, one worker enrollment, the drill's attempts and their
recovery, settlement and follow-through rows. Cleanup removes or retires
everything that can act again. The audit rows stay by design.

If the baseline comparison shows that something outside the drill changed,
treat it as an incident. Pause the drill project and report the differing
key to the owner. Restore that setting through its normal owner command
(`settings.set` with the previous revision's value from `settings_journal`),
never by direct SQL. If a drill task ran on a non-drill worker, stop that
attempt with `attempt.cancel` and let the stopped-attempt sweep settle it.
Do not abandon it.
