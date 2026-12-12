# Catalog

The commands and events this playbook may use, and what the host says about each. `aq-playbooks commands describe <name>` and `aq-playbooks events describe <name>` show the same contracts as JSON, with these notes. Where a meaning says "Not stated", the catalog does not say: do not rely on it, and ask the owner when the document depends on it.

## Commands

### `branch.publish` 1.0.0

Publishes the task's result branch, `aq/<task-id>`, from the central git to the forge. It answers later, on `aq.delivery.completed`.

A change that answers later: its `accepted` edge binds `{handle}`, and the answer arrives as `aq.delivery.completed`. Read it with a join. The host answers within 60000 ms. Needs: `branch.publish`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `task` | string ≤ 4096 B | The task's id: the event's `task_id`. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `accepted` | {handle} | The publication is queued; the edge binds `{handle}`. Join the handle under a key, accepting only `published`, or `published` and `conflict` when the document says what to do with a conflict. |
| `conflict` | {} | The branch could not be published as it is: the forge's branch of that name has commits the result does not have. Nothing was published. The document says what follows: usually `work.return` with `update_from_main` true and reason `publish_conflict`. |
| `published` | {head} | The branch is on the forge. `head` is the commit it points at (a commit id of at most 128 bytes): pass it to `pull_request.merge` as `expected_head_sha`. |
| `refused` | {reason} | Nothing was published. `no_branch`: the task has no result branch; `unknown_task`: no such task; `unreachable`: the forge did not answer. |

### `environment.admit` 1.0.0

Records each build as the project's next environment version, adds it to the project's environments and makes it available to nodes. It answers later, on `aq.environment.completed`.

A change that answers later: its `accepted` edge binds `{handle}`, and the answer arrives as `aq.environment.completed`. Read it with a join. The host answers within 60000 ms. Needs: `environment.admit`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `builds` | array ≤ 32 of {digest, name, recipe_hash, toolchains} | The `builds` of the `built` answer of `environment.build`, unchanged. |
| `project` | string ≤ 4096 B | The project whose rebuilt environments are admitted. Give `project` or `subject`, not both. |
| `subject` | {id, revision} | The task whose builds are admitted. Give `subject` or `project`, not both. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `accepted` | {handle} | The admission is queued; the edge binds `{handle}`. Join the handle under a key. |
| `admitted` | {} | Every build is now the project's next environment version and is available to nodes. An attempt already placed keeps its environment. |
| `refused` | {reason, step} | Nothing was admitted and the previous version stays. `reason` is `unknown_build` (no such build was published), `unknown_task`, `unknown_project` or `unreachable` (the registry did not answer); `step` names the failing step. |

Admit after the merge: when `pull_request.merge` completes with `merged`. A squash merge makes a new commit with the same recipe bytes, so the builds still match.

### `environment.build` 1.0.0

Builds the environment recipes under `.aq/environments/` whose bytes differ from the project's admitted version, for a task's result head or for the project's admitted recipes on the current base. It answers later, on `aq.environment.completed`.

A change that answers later: its `accepted` edge binds `{handle}`, and the answer arrives as `aq.environment.completed`. Read it with a join. The host answers within 60000 ms. Needs: `environment.build`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `project` | string ≤ 4096 B | The project whose admitted recipes to rebuild on the current base (after `aq.environment.base_changed`). Give `project` or `subject`, not both. |
| `subject` | {id, revision} | The task whose result head to build, at the revision of the trigger. Give `subject` or `project`, not both. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `accepted` | {handle} | The build is queued on the builder; the edge binds `{handle}`. Join the handle under a key. |
| `built` | {builds} | Every changed recipe was built, checked, scanned and published by digest. `builds` has one entry per recipe: its `name`, image `digest`, `recipe_hash` and `toolchains` (`{name, version}`). Pass `builds` to `environment.admit` unchanged. |
| `failed` | {log, recipe, step} | A recipe did not build. `recipe` names it, `step` the step that failed and `log` is the redacted log. The previous environment version stays in place; nothing was registered. |
| `unchanged` | {} | No recipe differs from the admitted version; there is nothing to admit. |

The build runs on the builder, outside attempt capacity, and compares recipe bytes itself: no fact about changed files is needed.

Build before the merge, so that a broken recipe never merges: on `failed`, send the task back with `work.return` and the failure as its detail.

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

### `supervisor.notify` 1.0.0

Tells the project's supervisor something, once per identity.

A change, made once per call: a repeat of the same call returns the first result. The host answers within 10000 ms. Needs: `supervisor.notify`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `identity` | string ≤ 4096 B | The key that makes the call once-only, at most 4096 bytes: use an id of the thing it is about, such as the event's `result_id`. A second call with the same identity in the project sends nothing. |
| `project` | string ≤ 4096 B | The project's id: the event's `project_id`. |
| `text` | string ≤ 2048 B | What to tell, at most 2048 bytes. A playbook cannot build text: write the document's own sentence, or a fact value such as the failed checks. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `duplicate` | {} | The supervisor was already told with this identity; nothing was sent. Go on. |
| `sent` | {} | The supervisor has been told. Go on. |

Both outcomes mean the supervisor knows. Neither is a failure.

### `work.complete` 1.0.0

Accepts the task's result and completes the task. Call it only after the result has been published (here: merged); nothing else completes a delivered task.

A change, made once per call: a repeat of the same call returns the first result. The host answers within 10000 ms. Needs: `work.complete`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `result_id` | string ≤ 4096 B | The result being accepted: the event's `result_id`. The host refuses a result that is not the task's latest. |
| `task` | string ≤ 4096 B | The task's id: the event's `task_id`. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `completed` | {} | The task is completed with that result. End the run. |
| `refused` | {reason} | Nothing changed. `stale_result`: the task has a newer result than `result_id`; end, the newer result has its own run. `unknown_result`: the task has no such result; end. `unknown_task`: there is no such task; end. |

A repeat of the same call returns the first answer. It does not merge or publish anything: do those first, with `pull_request.merge`.

### `work.hold` 1.0.0

Holds the task's result: the task is neither completed nor sent back. Use it when the document says to stop and leave the task for a person.

A change, made once per call: a repeat of the same call returns the first result. The host answers within 10000 ms. Needs: `work.hold`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `reason` | one of `checks_failed`, `checks_timed_out`, `merge_conflict`, `not_mergeable`, `policy`, `publish_conflict`, `pull_request_closed`, `returns_exhausted` | Why, one of the same codes as `work.return`'s `reason`, such as `returns_exhausted` when the document's limit on returns is reached. A code, never a sentence. |
| `result_id` | string ≤ 4096 B | The result being held: the event's `result_id`. |
| `task` | string ≤ 4096 B | The task's id. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `held` | {} | The task is held. End the run, or tell the supervisor with `supervisor.notify` first. |

Holding does not tell anyone. When the document says to tell the supervisor, call `supervisor.notify` after it.

### `work.read` 2.5.0

Reads the facts of a task as it is now, with those of its latest result (whether it changed anything, its branch and pull request, and how many times delivery has sent it back) and its sandbox environment facts: what it needs and which environments its project allows.

A read: safe to repeat. The host answers within 10000 ms. Needs: `work.read`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `subject` | {id, revision} | The task's `{id, revision}`. Today the host reads the task as it is now, whatever revision is given. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `observed` | {facts, reference, subject} | `subject` carries the task's current revision: pass this subject on, not the trigger's, so that a later write to a changed task is refused as stale. `reference` is `<id>@<revision>` of the task as read (one value per task version). `facts` holds what a document can test (below). |
| `refused` | {reason, reference, subject} | The host refuses with `unknown_task` (there is no such task) or `not_on_router` (the task's project is not routed automatically). End the run: nothing is wrong with the playbook. |

Today the host answers only for a task in a project on the automatic router. If the document expects to read tasks of any project, ask the owner.

`facts`, all always present: `kind` (the kind whoever filed the task gave, such as `bugfix`, or `""`; a claim, not a classification); `title` (at most 512 bytes); `description` (at most 8192 bytes); `origin` (`owner`, `agent`, `supervisor`, `playbook` or `unknown`: who filed it); `level_hint` (the level whoever filed it asked for, or `""`); `charged_failures` (earlier attempts that failed for a real reason and were charged to the task: escalate on this, and only this); `ended_attempts` (earlier attempts that ended for any reason, outages included: never escalate on it); `route` (`none`, `router` or `owner`: who set the current route).

The facts of the task's latest result, always present, and empty when the task has no result yet: `outcome` (the outcome the agent reported for the result, at most 64 bytes, or `""`; the catalog does not list its values, so compare it only with a value the document names, and ask the owner what a value means when the document does not say); `changed` (boolean: the result differs from `base`; `false` when there is no result); `branch` (the result's branch in the central git, `aq/<task-id>`, or `""`); `head` (the commit the branch points at, or `""`); `base` (the commit of main the result was made on, or `""`); `main_head` (the commit main points at now, or `""`; it differs from `base` when main moved after the result was made); `returns` (integer 0..1000: how many times delivery has sent the task back to its agent with `work.return`); `pull_request` (`null` until `pull_request.open` has opened one, otherwise `{number, url, state, mergeable, checks}`: `state` is `open`, `closed` or `merged`; `mergeable` is `mergeable`, `conflicting` or `unknown`, and `unknown` means the forge has not decided yet; `checks` is `{state, failed}` where `state` is `none` (the pull request has no checks), `pending`, `passed` or `failed`, and `failed` lists at most 64 names of the checks that failed, each at most 256 bytes).

A fact is what the host knew when it answered. Do not stand it in for a later state: `pull_request.checks` read here is not the outcome of `pull_request.await_checks`, and `main_head` can move after the read. To act on a pull request, use the delivery commands, not these facts.

To send a task back only while it has been sent back fewer than N times, test `returns` with `lt` against the document's N. `returns` counts only `work.return`; `charged_failures` and `ended_attempts` count attempts, not deliveries.

`facts` does not hold: who owns or is assigned the task, its priority or urgency, its status (open, finished, cancelled), when it was created or last changed, its project, labels or tags, or provider load. A document that tests any of these cannot be followed with this command: ask the owner. Never stand another field in for it.

The environment facts, always present: `needs` (at most 64 capability names the task asks for, from its `aq:needs` metadata; empty when it asks for none); `default_environment` (the id of the project's default environment, or `""` when it has none); `environments` (the project's allowed environments, at most 64 `{id, provides}`, where `provides` lists at most 64 capability names the environment provides). To choose an environment, pick one whose `provides` holds every name in `needs`; the document says how to choose among them.

### `work.return` 1.0.0

Sends the task back to its agent with a reason, so that the agent makes a new result. It counts toward the `returns` fact.

A change, made once per call: a repeat of the same call returns the first result. The host answers within 10000 ms. Needs: `work.return`.

| Input field | Type | Meaning |
| --- | --- | --- |
| `detail` | string ≤ 1024 B | Optional, at most 1024 bytes: a value of a fact that tells the agent more, such as the name of a failed check from `pull_request.checks.failed`. Leave it out when the document gives no such value. |
| `reason` | one of `checks_failed`, `checks_timed_out`, `merge_conflict`, `not_mergeable`, `policy`, `publish_conflict`, `pull_request_closed`, `returns_exhausted` | Why, one of `checks_failed`, `checks_timed_out`, `merge_conflict`, `not_mergeable`, `policy`, `publish_conflict`, `pull_request_closed` or `returns_exhausted`. A code, never a sentence: a playbook cannot build text. |
| `result_id` | string ≤ 4096 B | The result being sent back: the event's `result_id`. The host refuses a result that is not the task's latest. |
| `task` | string ≤ 4096 B | The task's id. |
| `update_from_main` | boolean | `true` when the agent must base its next result on the current `main`; `false` to send the task back as it is. |

| Outcome | Returns | When, and what next |
| --- | --- | --- |
| `refused` | {reason} | Nothing changed. `stale_result`: the task has a newer result; `unknown_result`: no such result; `unknown_task`: no such task. End in each case. |
| `returned` | {} | The task is back with its agent, and `returns` is one higher. End the run. |

Decide whether to send a task back or hold it from the `returns` fact, with `lt` against the document's number. Send it back while `returns` is below that number; otherwise use `work.hold`, and tell the supervisor with `supervisor.notify`.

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

### `aq.environment.base_changed` 1.0.0

A new base template was admitted, so a project's environments must be rebuilt on it.

**Sent:** Today the host sends it once per project when it admits a new base template (a new OS or runtime image in the builder's configuration).

Correlation fields: none. Kept 86400000 ms.

| Payload field | Type | Meaning |
| --- | --- | --- |
| `project` | string ≤ 4096 B | The project's id. Pass it as `project` to `environment.build` and then `environment.admit`. |

A project whose rebuild fails stays on its previous environment; report the failure to the project's supervisor. Other projects are not affected.

### `aq.environment.completed` 1.0.0

The answer to a sandbox environment command that answers later: `environment.build` or `environment.admit`.

**Sent:** Only as the completion of an operation a playbook started with one of those commands, once per operation. Join the handle, which types the answer per outcome; do not wait on this event or start a playbook on it.

Correlation fields: `operation`. Kept 86400000 ms.

| Payload field | Type | Meaning |
| --- | --- | --- |
| `outcome` | one of `admitted`, `built`, `failed`, `refused`, `unchanged` | The outcome of the command that was called: one of its business outcomes, never `accepted`. |
| `output` | {builds} or {log, recipe, step} or {} or {reason, step} | That outcome's output: `builds` for `built`, `recipe`, `step` and `log` for `failed`, `reason` and `step` for `refused`. |

It carries no task or revision: the join correlates it by the operation.

### `aq.work.result_ready` 1.0.0

A task has a result that has not been settled: not completed, not sent back and not held.

**Sent:** Today the host sends it on its own, level-triggered as `aq.work.route_needed` is: while a task has a result that no run has settled with `work.complete`, `work.return` or `work.hold`. A worker's result is pushed to the central git before it is sent. How often it is repeated is the host's: a run that ends without settling the result is followed by another run.

Correlation fields: none. Kept 86400000 ms.

| Payload field | Type | Meaning |
| --- | --- | --- |
| `attempt_id` | string ≤ 4096 B | The id of the attempt that made the result. |
| `project_id` | string ≤ 4096 B | The task's project id. Pass it as `project` to `main.sync` and `supervisor.notify`. |
| `result_id` | string ≤ 4096 B | The id of the result. Pass it to `work.complete`, `work.return` and `work.hold`: the host refuses a result that is not the task's latest. |
| `task_id` | string ≤ 4096 B | The task's id. Pass it as `task` to the delivery commands and as `subject.id` to `work.read`. |
| `version` | integer 0..9223372036854775807 | The version of the task the event was made for. Pass it as `subject.revision` to `work.read`, which reads the task as it is now whatever revision it is given. |

A trigger has no guard, so every emission starts a run.

Settle the result on every way through the run, or end deliberately: an unsettled result starts another run.

## Playbooks

The playbooks this playbook may call. Call one with a `call` step: `dependency` is the name below, `entry` one of its entries and `mode` `"wait"`. The step goes on by the outcome the called run ends with, binding its output, and needs an edge for each outcome below, and for `failed` and `cancelled` (the run ended without an outcome). The called playbook runs under this playbook's authority, so its capabilities count as this playbook's.

### `land`

The playbook `aq.land_pull_request`. Needs: `operation.get`, `pull_request.await_checks`, `pull_request.merge`, `pull_request.open`.

#### Entry `main`

Input: {expected_head_sha, task}.

| Input field | Type |
| --- | --- |
| `expected_head_sha` | string ≤ 128 B |
| `task` | string ≤ 4096 B |

| Outcome | Output field | Type |
| --- | --- | --- |
| `checks_failed` | | null |
| `failed` | | null |
| `held` | | null |
| `merged` | | null |
