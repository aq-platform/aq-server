# Delivery document: failed merge-queue checks are failed checks, not a merge conflict

Incident 2026-11-29: supervisors P9 (#366) and P5 (#368) were each returned
four times as `merge_conflict` and ran out of returns. The pull requests were
green; GitHub's merge queue took them out because
`it_server commands::every_mounted_route_is_a_command_or_reviewed` failed on
the merge group (merge-group runs 46261345596 and 46263625282). Each agent
merged main, handed off the same code and failed the same test again.

## The mechanism

Catalog 2.10.0's `pull_request.merge` has the outcomes `conflict`, `merged`,
`not_mergeable` and `refused`, and empty outputs: there is no failed outcome
and no field to carry names. So a merge the queue removed for failed checks
still answers `conflict` (diagnostic `merge_group_failed`), and the host
records the merge group's failed required checks and a bounded excerpt of
their logs (nextest `FAIL [` lines, each panic with its message, compiler
errors; at most Settings `delivery-limits.check_log_bytes`) on the pull
request. `work.read` (2.9.0) then shows them as `facts.failed_checks_head`.
A return of that result posts the excerpt to the task as a comment and puts
it in the next attempt's startup evidence.

Before this change none of that happened: the host looked the merge group up
by the branch `gh-readonly-queue/<base>/pr-<n>-<pull request head>`, but GitHub
names the branch after the base commit the group was built on. It found no
run, recorded no failed checks and no log. It now reads the group commit from
the removal event itself (`RemovedFromMergeQueueEvent.beforeCommit`).

## Rule to add (exact Markdown)

The live document's wording and its sealed cases are prepared outside the
repository; this is the rule they carry.

````markdown
## Failed checks in the merge queue

pull_request.merge also answers conflict when GitHub's merge queue took the pull request out because its required checks failed on the merge group the queue built (the pull request merged onto main): the merge contract has no failed outcome. The host then records those checks on the pull request, so work.read shows facts.failed_checks_head (the pull request head). A real conflict records no failed checks, and every check wait of the run records its own result first, so a failed checks head read after the conflict is this merge's.

Whenever the conflict path would return with merge_conflict (before three returns, after any renumbering), first call work.read again for the event task at the event revision. When that read's facts.failed_checks_head is not empty, return with checks_failed and update_from_main true instead, without detail (the host posts the failed checks and what they showed to the task with the return). When it is empty, or the read is refused or fails, return with merge_conflict and update_from_main true as before. The returns limit, its hold and the renumbering are unchanged.
````

No detail is given because `facts.pull_request` may be null, and the
language cannot read a field of a value that may be null.

## draft.json steps

In the published 2.3.0 example, `await_merge` accepts `merged` and
`conflict`, and its `completed` edge goes to `merged_or_reread`. In the live
draft, `conflict_can_return`'s `true` edge goes to `reread_conflict`, which
observes into `conflict_checks_failed`; `send_back` is `return_checks_without_names`,
`send_back_conflict` is `return_conflict`, and `facts_of` is `observed`.

```json
{
  "merged_or_reread": {
    "op": {"kind": "decide", "predicate": {"op": "eq",
      "left": {"op": "ref", "root": "merged", "path": ["m", "outcome"]},
      "right": {"op": "literal", "value": "merged"}}},
    "edges": {"true": "complete", "false": "may_return_conflict", "unknown": "failed"},
    "on_error": null
  },
  "may_return_conflict": {
    "op": {"kind": "decide", "predicate": {"op": "lt",
      "left": {"op": "ref", "root": "facts_of", "path": ["facts", "returns"]},
      "right": {"op": "ref", "root": "definitions", "path": ["max_returns"]}}},
    "edges": {"true": "reread_conflict", "false": "hold", "unknown": "failed"},
    "on_error": null
  },
  "reread_conflict": {
    "op": {"kind": "invoke", "command": "work.read", "bind": "after_conflict", "retry": null,
      "input": {"op": "object", "fields": {"subject": {"op": "object", "fields": {
        "id": {"op": "ref", "root": "input", "path": ["task"]},
        "revision": {"op": "ref", "root": "input", "path": ["version"]}}}}}},
    "edges": {"observed": "conflict_checks_failed", "refused": "send_back_conflict"},
    "on_error": "send_back_conflict"
  },
  "conflict_checks_failed": {
    "op": {"kind": "decide", "predicate": {"op": "not", "value": {"op": "eq",
      "left": {"op": "ref", "root": "after_conflict", "path": ["facts", "failed_checks_head"]},
      "right": {"op": "literal", "value": ""}}}},
    "edges": {"true": "send_back", "false": "send_back_conflict", "unknown": "send_back_conflict"},
    "on_error": null
  },
  "send_back_conflict": {
    "op": {"kind": "invoke", "command": "work.return", "bind": "return_conflict_op", "retry": null,
      "input": {"op": "object", "fields": {
        "task": {"op": "ref", "root": "input", "path": ["task"]},
        "result_id": {"op": "ref", "root": "input", "path": ["result"]},
        "reason": {"op": "literal", "value": "merge_conflict"},
        "update_from_main": {"op": "literal", "value": true}}}},
    "edges": {"returned": "returned", "refused": "failed"},
    "on_error": "failed"
  }
}
```

## Where the pieces are tested

- The merge group read from the removal event, its failed check names and a
  log excerpt with the nextest `FAIL [` line and the panic message; a real
  queue conflict records no failed checks:
  `github::tests::commands::queue` in `aq-delivery`.
- The steps above, spliced into the published delivery example, check and
  seal against catalog 2.10.0; a failed merge group is returned as
  `checks_failed`, a real conflict as `merge_conflict`:
  `builtin::tests::the_merge_queue_checks_rule_checks_on_catalog_2_10_0` in
  `aq-playbook-authoring`.
- The comment and startup evidence for a `merge_group_failed` merge:
  `native_offers::holds` in `it_native`.
