# Catalog

The commands and events this playbook may use, and what the host says about each. `aq-playbooks commands describe <name>` and `aq-playbooks events describe <name>` show the same contracts as JSON, with these notes. Where a meaning says "Not stated", the catalog does not say: do not rely on it, and ask the owner when the document depends on it.

## Commands

### `operation.get` 3.0.0

Reads the state of an operation a playbook started.

A read: safe to repeat. The host answers within 60000 ms. Needs: `operation.get`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `handle` | string ≤ 4096 B | The operation's handle, from the `accepted` edge. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `cancelled` | {reference, subject} | It was cancelled. |
| `completed` | {outcome, output} or {outcome, output} or {outcome, output} or {outcome, output} | It finished; `outcome` and `output` are its answer. |
| `failed` | {reference, subject} | Not stated. |
| `indeterminate` | {reference, subject} | The host cannot tell. |
| `refused` | {reference, subject} | Not stated. |
| `running` | {reference, subject} | It has not finished. |

It is the reconciliation command of the asynchronous commands, which the tool adds by itself. A playbook reads an answer through a join, not through this command; it does not carry `judgment.assess` answers.

### `pull_request.await_checks` 1.0.0

Waits until the task's pull request has final checks, is closed, or turns out to conflict with main, or until the deadline. It answers later, on `aq.delivery.completed`, with exactly one final completion.

A change that answers later: its `accepted` edge binds `{handle}`, and the answer arrives as `aq.delivery.completed`. Read it with a join. The host answers within 60000 ms. Needs: `pull_request.await_checks`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `deadline_ms` | integer 1000..604800000 | How long to wait, 1000 to 604800000 ms. Set it from the document's own limit. Set the join's own `deadline_ms` above it, or the join gives up first and takes its `timeout` edge. |
| `required` | array ≤ 64 of string ≤ 256 B | Optional, at most 64 names of at most 256 bytes: the checks that must pass. When it is left out, all of the pull request's checks must pass. |
| `task` | string ≤ 4096 B | The task's id: the event's `task_id`. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `accepted` | {handle} | The wait is started; the edge binds `{handle}`. Join the handle under a key. Accept `passed` and `failed` to go on in the one case and send the task back in the other; the other outcomes then arrive on the join's `no_match` edge. |
| `closed` | {} | The pull request was closed without being merged while the command waited. Hold the task, or as the document says. |
| `conflict` | {} | The pull request conflicts with main. Send the task back with `update_from_main` true, or hold it, as the document says. |
| `failed` | {names} | At least one required check failed. `names` lists at most 64 of them, each at most 256 bytes. Read it only on the join's `completed` edge, and only when the join accepts `failed` alone. |
| `passed` | {} | Every required check passed (and the pull request is open). |
| `timeout` | {} | The deadline passed with checks still pending. Hold the task, or as the document says. |

Exactly one completion is sent for each call, whichever of the five outcomes it is: a playbook does not need its own timer, but the join's own `deadline_ms` must be above `deadline_ms` here, or the join gives up first.

The `timeout` outcome is the command's own deadline; the join's `timeout` edge is the join's.

### `pull_request.merge` 1.0.0

Merges the task's pull request, and deletes the task's branch on the forge and in the central git. It answers later, on `aq.delivery.completed`.

A change that answers later: its `accepted` edge binds `{handle}`, and the answer arrives as `aq.delivery.completed`. Read it with a join. The host answers within 60000 ms. Needs: `pull_request.merge`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `expected_head_sha` | string ≤ 128 B | The commit the pull request's branch must point at, at most 128 bytes: the `head` of the `published` outcome of `branch.publish`, or of the `head` fact. If the branch has moved the host refuses with `head_changed` instead of merging something nobody checked. |
| `method` | one of `merge`, `rebase`, `squash` | How to merge: `merge`, `squash` or `rebase`. Take it from the document; never choose. |
| `task` | string ≤ 4096 B | The task's id: the event's `task_id`. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `accepted` | {handle} | The merge is queued; the edge binds `{handle}`. Join the handle under a key, accepting `merged`. |
| `conflict` | {} | The merge conflicts with main. Nothing was merged. The document says what follows: usually `work.return` with `update_from_main` true and reason `merge_conflict`. |
| `merged` | {} | The pull request is merged and the branch is deleted on the forge and in the central git. Complete the task with `work.complete`. |
| `not_mergeable` | {} | The forge will not merge it (for example a required review is missing or a rule blocks it) although it does not conflict. Nothing was merged. Hold the task, as the document says. |
| `refused` | {reason} | Nothing was merged. `head_changed`: the branch is not at `expected_head_sha`; `no_pull_request`: the task has no open pull request; `unknown_task`: no such task; `unreachable`: the forge did not answer. |

Merge only after `pull_request.await_checks` has said `passed`, unless the document says otherwise.

`work.complete` is a separate call: merging does not complete the task.

### `pull_request.open` 1.0.0

Opens a pull request on the forge for the task's published branch against main, or finds the one already open. It answers later, on `aq.delivery.completed`.

A change that answers later: its `accepted` edge binds `{handle}`, and the answer arrives as `aq.delivery.completed`. Read it with a join. The host answers within 60000 ms. Needs: `pull_request.open`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `task` | string ≤ 4096 B | The task's id: the event's `task_id`. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `accepted` | {handle} | The request is queued; the edge binds `{handle}`. Join the handle under a key, accepting only `opened`. |
| `opened` | {number, url} | A pull request is open. `number` (1 or more) and `url` (at most 2048 bytes) identify it. Both stay readable in the `pull_request` fact of `work.read`. |
| `refused` | {reason} | No pull request was opened. `not_published`: the branch is not on the forge (call `branch.publish` first); `unknown_task`: no such task; `unreachable`: the forge did not answer. |

## Events

### `aq.delivery.completed` 1.0.0

The answer to a delivery command that answers later: `main.sync`, `branch.publish`, `pull_request.open`, `pull_request.await_checks`, `pull_request.merge` or `pull_request.close`.

**Sent:** Only as the completion of an operation a playbook started with one of those commands, once per operation. Join the handle, which types the answer per outcome; do not wait on this event or start a playbook on it.

Correlation fields: `operation`. Kept 86400000 ms.

| Payload field | Type | Meaning |
| --- | --- | --- |
| `outcome` | one of `closed`, `conflict`, `failed`, `merged`, `not_mergeable`, `opened`, `passed`, `published`, `refused`, `synced`, `timeout` | The outcome of the command that was called: one of its business outcomes, never `accepted`. |
| `output` | {reason} or {head} or {} or {reason} or {number, url} or {reason} or {names} or {reason} | That outcome's output. |

It carries no task or revision: the join correlates it by the operation.
