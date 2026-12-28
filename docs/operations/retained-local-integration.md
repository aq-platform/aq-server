# Recover an unpublished local fast-forward result

For a project with a named main source and `fast_forward` publication, a fresh
worker admission retains the current remote ref. AQ's earlier publication head
and a warm follower cache cannot replace it. Fixed-source policies and retained
continuations keep their existing meaning.

After a definitive publication refusal, the project supervisor can use the
existing `task.retry` command with `fresh: true`, its current task version and
a stable operation UUID. Stop, source retention, quiescent effects and the
existing retry authorization must already hold. An uncertain publication still
requires observation/reconciliation; it cannot authorize an integration retry.

Before releasing the original attempt, AQ verifies and stores its exact binary
patch, base, head, source receipt, report revision, conclusion and original
criteria. The new attempt is a scoped integration of that retained implementation
on current main. It is the same Graph task, with one new attempt, rather than
another implementation task. Its required startup context includes the complete
base64 patch and its SHA-256. A changed task, missing patch, incompatible repository
or startup budget that cannot contain the input refuses admission. No patch is
silently truncated. A substantive conflict is reported as blocked by this one
integration attempt with its paths and original evidence.

Migration 0217 keeps the input immutable and permits one attempt binding for a
recovery operation. Replaying `task.retry` uses the existing owner journal and
release receipt. An integration that fails cannot automatically start another
attempt. The original report, source admission, source receipts and settlement
remain unchanged. Normal task completion still compares Graph's current content.

The integration result waits for an explicit CI receipt on its exact retained
head. The owner or project supervisor runs the applicable repository CI commands
against that head, then records the executed commands and exit codes:

```json
{
  "command": "result.integration.check",
  "params": {
    "project_id": "PROJECT_UUID",
    "report_id": "INTEGRATION_RESULT_UUID",
    "revision": "INTEGRATION_REPORT_DIGEST",
    "operation_id": "STABLE_CHECK_UUID",
    "head": "EXACT_RETAINED_INTEGRATION_COMMIT",
    "commands": [{"command": "repository CI command", "exit_code": 0}]
  }
}
```

This is an authenticated supervisor/owner attestation of executed CI, not a
worker claim or an automatic CI runner. Empty command lists are refused. Any
nonzero exit records a failed check; it cannot publish. The original required
checks are also retained. Replaying the identical receipt is idempotent; changing
its bytes conflicts. Keep the UUID and bytes on transport uncertainty.

### The integration attempt records its own CI

The integration attempt can record this receipt itself, so its result does not
wait on a supervisor relay. This works in projects that have no host CI or
host exec setting. The attempt runs the applicable repository checks in its
sandbox on the exact commit it hands in. Then, before it ends, it records the
commands and their exit codes for its own attempt with
`result.integration.submit`:

```json
{
  "command": "result.integration.submit",
  "params": {
    "assignment_generation": 2,
    "head": "EXACT_COMMIT_THE_ATTEMPT_HANDS_IN",
    "commands": [{"command": "repository CI command", "exit_code": 0}]
  }
}
```

With the CLI, this is `aq result integration submit --param assignment_generation:=2
--param head=COMMIT --param 'commands:=[{"command":"…","exit_code":0}]'`.
Note the `:=`: a plain `=` sends a JSON string. A sandbox without the CLI posts
the same params object to `/v1/agent/results/integration/check` on its channel.
`assignment_generation` is the attempt's own generation (`aq whoami` reports it
as `session_generation`). In an AQ sandbox, record the final tree at the
workspace commits endpoint first and use the commit it names as `head`. Change
nothing after that, because the result's retained head must be that commit.

The attempt credential supplies the attempt, task and project, and the body
cannot name others. AQ refuses a receipt with 409
`integration check receipt refused: <reason>` and records nothing when:

- the generation is not the attempt's current assignment generation;
- the task has no current retained integration, or the caller is not that
  integration's bound attempt (the original attempt and any ordinary task
  attempt included);
- the attempt's result is already recorded and the head is not its retained
  head, or the result belongs to another assignment;
- a different receipt is already recorded for that head. The first receipt for a
  head is final. Replaying the identical receipt returns it.

A receipt recorded before the result waits for it. Settlement applies it only
to that attempt's result, at the same assignment generation and retained head,
while its integration is still the task's current one. A receipt for any other
head is never applied. When the result is already recorded, settlement runs at
once and the answer includes it. A nonzero exit records a failed check. That
result is reworked as `required_check_failed` and never publishes. The
integration lineage then holds as `retained_integration_attempt_exhausted`,
and the original result is untouched. An owner or supervisor
`result.integration.check` row, when present, takes precedence over the
attempt's receipt. A receipt is CI evidence only. It approves no human phase
and bypasses no publication, Graph or owner gate.

The `checks` playbook is not this path. It publishes the task branch and waits
for its pull request checks, but it records no `retained-integration-ci`
evidence. Start it with `--param 'input:={"task":"TASK_UUID"}'`. A plain
`input=` sends the input as a JSON string, which the entry refuses with 400
`The input does not match this playbook entry`. The playbook ID is `checks`.
Its binding `aq.checks`, or any playbook the project cannot see, is answered
404 `No such playbook run in this project`.

After passed checks, the existing delivery owner publishes with the admitted
main commit as its compare-and-set lease and Git's fast-forward policy. If main
moves again, publication refuses. A lost acknowledgment remains indeterminate
under the existing dispatch fence; recovery never force-pushes or resends an
uncertain publication. The ordinary settlement path produces one completion
receipt. A CI receipt grants no independent human review or phase approval;
human-owned policies remain with their separate decision owner.

## Settle an indeterminate publication already on main

A publication can end `indeterminate` (a lost acknowledgment, or AQ's recorded
head moved during the compare-and-set) although the exact retained commit did
reach main. Such a result is held as `delivery_indeterminate`, its replacement
is refused as `replacement_effects_unreconciled`, and `task.retry` cannot
recover it. When main has moved on and still contains that commit, the owner or
project supervisor runs the applicable repository CI on the exact latest synced
main commit and records it:

```json
{
  "command": "result.delivery.ancestry",
  "params": {
    "project_id": "PROJECT_UUID",
    "report_id": "ORIGINAL_RESULT_UUID",
    "revision": "ORIGINAL_REPORT_DIGEST",
    "operation_id": "STABLE_OBSERVATION_UUID",
    "attempt_id": "ORIGINAL_ATTEMPT_UUID",
    "assignment_generation": 1,
    "original_head": "EXACT_RETAINED_COMMIT",
    "published_head": "LATEST_SYNCED_MAIN_COMMIT",
    "commands": [{"command": "repository CI command", "exit_code": 0}]
  }
}
```

AQ binds the receipt to the original report revision, attempt, assignment
generation and retained head, and to the project's `fast_forward` target as
last recorded by main sync; any other head or a moved main is refused with
409. It then reads, through aq-git only: the commit ancestry of the retained
head in that main commit, the original patch (lineage base to retained head)
and the later patch (retained head to main). Both are read per path, with
each file's existence, blob and mode (creations, deletions, renames, copies
and mode-only changes included). Only the paths the original changed are
judged, and only on what it changed there: a later change to another file, or
to an attribute the original left alone, is kept as unrelated. A changed path,
blob or mode back at its exact pre-change value is a revert
(`delivered_change_reverted`). Any other later change of the same attribute
(an edit after a revert, a deletion or move of a changed file, a blob Git did
not print, a patch this reader does not parse exactly) cannot be proven and
holds the result as `delivery_ancestry_unverifiable`, with the path and cause
in the observation's `detail`. Only an ancestor with passing commands and an
intact change records `published` delivery evidence (kind
`aq.delivered-by-ancestry.v1`, keeping the earlier indeterminate evidence under
`previous`); the default completion policy then re-evaluates and completes the
task through the ordinary Graph compare-and-set. Otherwise the result stays held
and the reason (`delivered_change_reverted`, `published_head_ci_failed`,
`original_head_not_in_published_main` or `delivery_ancestry_unverifiable`) is
returned and kept as `ancestry_observation` beside the indeterminate evidence.
Repeating the request after delivery changes nothing and sends nothing. A result
under a human review policy records the delivery fact only; its approval stays
with the owner. When the later patch is more than aq-git serves in one read
(above the `diff.patch` bound of 4 MiB, or refused with a Git limit of aq-git's
own), AQ reads the later edits only for the paths the original changed
(`diff.patch.paths`, recorded as `later_paths_selection_sha256`) and judges
them the same way. An aq-git without `diff.patch.paths` falls back to comparing
the exact tree entries of at most 128 original paths. A refusal names the path,
or the read (`original`, `later`, `later_paths`, `original_paths`), its commits
and the exact failure, for example a contract check aq-git's answer broke or
`the path proof is incomplete: the original change lists more than 128 paths`.
Limit: work built on later in the same file is held as unverifiable, never
delivered, until an owner decides.

## Record external delivery of a Git-granted result

A result of a delivery-enrolled (Git-granted) attempt is delivered by the
delivery playbook: publish the task branch, open the pull request, wait for
checks, merge, `work.complete`. When the playbook could not dispatch (the
result is held `result_ready` with no publication operations) and the owner
merged the exact retained result head outside AQ, the same
`result.delivery.ancestry` request records that delivery. Use it instead of
`attempt.abandon` followed by `task.complete`, which loses the link from the
result to its delivery. `original_head` is the retained result head (the
pushed task branch head that `result.show` and `result.publication.show`
report), and `published_head` is the latest synced main commit of the
project's delivery branch (the publication target, else the onboarded default
branch), on which CI ran.

AQ checks the receipt against the exact current report, attempt, assignment
generation and retained head, runs the same ancestry and revert reads as above,
and then:

- records the delivery once in `delivery_ancestry_receipts` (kind
  `aq.delivered-by-ancestry.v1`, returned as `delivery`);
- settles the result as the playbook settles a merged one: `work.complete`'s
  settlement completes the task through Graph and releases the attempt's claim
  on the validated receipt, and the result's delivery decision becomes
  `completed` (`settlement` in the answer: `settled` is `completed`, `pending`
  while Graph has not answered, or `stale` when the attempt no longer holds the
  task; repeat the same request to continue a `pending` one);
- counts the recorded head as the task's landed delivery for the tasks that
  depend on it.

The same operation ID returns the same answer. Another operation ID, or another
main that also contains the head, records nothing more and returns the delivery
already recorded. Reusing an operation ID for a different observation is
refused.

Unlike the path above, nothing is held beside the result: every negative
answer is a 409 `delivery ancestry observation refused: <reason>` that records
nothing, and the result stays with its playbook. The reasons are
`original_head_not_in_published_main`, `delivered_change_reverted`,
`delivery_ancestry_unverifiable` (with the path and cause),
`published_head_ci_failed`, and `publication_in_flight` while the playbook has
a live publication operation for the result (a running `branch.publish`,
`branch.renumber_migrations` or `pull_request.*` command, or a queued or
authorized `result.publication.redispatch` not yet sent). Wait for that
operation to finish, or inspect it with `result.publication.show`.

For a Git-granted result whose current attempt is held with
`pull_request_head_changed`, an owner or supervisor can use
`result.delivery.ancestry` to settle that exact retained result. AQ requires
central Git to prove the retained head is in the latest synced main and
requires passing CI on that main SHA. Later path contents do not participate
in this decision. The ancestry receipt records
`ancestry_basis: pull_request_head_changed` and the exact heads and CI.
The supervisor sweep can use the same operation after collecting CI.
Graph completion releases the held attempt and records a completed delivery
decision. Existing human review and in-flight publication gates still apply.

A verified external merge can supersede a queued first publication. Record the
merge with `result.delivery.merged`, then attest CI on the latest synced main
with `result.delivery.ancestry`. For the same result and destination, the
server checks the queued request, the immutable merge receipt and the absence
of a possible outgoing push. The delivery receipt identifies both operation
IDs. Inspect the settlement and Graph task state to confirm release. An issued
or ambiguous push retains its existing publication fence. A result that
already has a `completed` or `returned` delivery decision, or a task with a
multi-repository workspace, is refused too. The request never pushes, forces,
merges or approves a human phase: a result that still needs a human checkpoint
records its delivery and stays `stale` until that decision is made.

## Reviewed overlap for AQ-managed repositories

Use `result.delivery.overlap.show` and `result.delivery.overlap.accept` when a
successful, retained result is an ancestor of the latest synced branch and later
commits edited the same paths. For an AQ-managed repository, the enabled
project execution binding must use `fast_forward`. The reviewed branch comes
from that binding. An owner or project-scoped supervisor still reviews every
pinned criterion and every reported overlapping path.

Configure the trusted watcher per project in the server vault. Use absolute
paths accessible to the server.

```toml
[host_ci."<project UUID>"]
required_suite = "marketplace-required-v1"
max_age_seconds = 3600
receipt_file = "/var/lib/aq/host-ci/marketplace.json"
key_file = "/vault/host-ci/marketplace.key"
```

Provision a dedicated 32-byte random key shared by the trusted watcher and
the server. Keep the key and receipt writer outside the checked-out repository
and its CI commands. The watcher verifies the complete named suite on the
exact commit and tree and checks every step's exit code and log digest.
Version the suite name when its requirements change.

Publish the receipt atomically to `receipt_file`. Its JSON envelope has
`receipt` and `mac` fields. The watcher fills in the following receipt fields.

| Field | Value |
| --- | --- |
| `schema_version` | `1` |
| `project_id`, `repository_id` | Exact project and repository UUIDs |
| `binding_generation` | Current repository binding generation |
| `commit`, `tree` | Exact lowercase SHA-1 object IDs |
| `suite` | Configured required suite name |
| `completed_at_ms` | UTC Unix milliseconds at suite completion |
| `steps` | Nonempty object keyed by step name. Each value has integer `exit_code` and the 64-hex-digit `log_sha256`. |

Compute `mac` as hex-encoded HMAC-SHA256 over the UTF-8 bytes
`aq.host-ci-receipt.v1`, one zero byte, then the compact UTF-8 JSON of
`receipt` with keys sorted recursively and integers encoded as JSON numbers.
The envelope is bounded to 16 KiB. The server confirms the original source
retention, reads the integrated tree from central Git, and checks receipt
freshness and scope before first Graph dispatch. The signed receipt forms
part of the review digest. If the branch, binding, or receipt moves before
acceptance, inspect and review the current evidence again.
