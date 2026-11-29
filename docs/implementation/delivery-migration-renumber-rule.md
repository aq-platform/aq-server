# Delivery document: renumber a migration-number clash instead of returning the task

Task e8fd200b (incident 2026-11-28: supervisors P1, #347, returned three times,
twice as `merge_conflict` because #345 and then #348 took its migration number
on main first). The delivery document is a Setting (Settings › Delivery), so
this change does not edit it: the owner applies the Markdown below, in the
document's own words, after host catalog 2.10.0 is live.

Catalog 2.10.0 adds one command, `branch.renumber_migrations` (input
`{task}`). The host merges the default branch into the task's forge branch,
runs the default branch's own `scripts/renumber-migrations.py` (and
`scripts/migration_catalog.py`), commits, and pushes under the branch's lease.
It answers `published {head}` when it renumbered and pushed, `passed` when
there was nothing to renumber (nothing pushed), `conflict` for a real content
conflict with main, `not_mergeable` when main has no tool or it failed, and
`refused` otherwise. A renumbering is recorded as the result's branch refresh,
so the next check wait and merge, with the same `expected_head_sha` (the
result's head), accept the renumbered head. Whether to ask for it is the
document's policy, below; the host only provides the operation.

## Rule to add (exact Markdown)

````markdown
### A migration-number clash is renumbered, not returned

Parallel results often add the same migration number: whichever merges second
then fails the migration catalog. Before sending a task back because its
checks failed, or because its merge answered `conflict`, ask the host to
renumber its migrations (`branch.renumber_migrations`) and wait for the
answer for up to sixteen minutes:

- `published`: the host merged main into the branch and renumbered the
  result's migrations after main's newest. This is not a return. Wait for the
  checks again (up to thirty minutes), and when they pass merge again exactly
  as before (squash, the result's `head` as `expected_head_sha`), then
  complete the task. If they fail, send the task back as for any failed
  check. If the merge answers `conflict` again, send it back as for a
  conflict.
- `passed`, `conflict`, `not_mergeable`, or a refusal: renumbering does not
  help. Do what the document does without this rule: after failed checks,
  send the task back as for a failed check; after a merge conflict, send it
  back with the reason `merge_conflict` and `update_from_main` true, as long
  as it has been sent back fewer than `max_returns` times, and otherwise hold
  it and tell the supervisor.

If no answer comes in time, hold the task.
````

## Fixture cases to add (exact Markdown)

````markdown
#### Case: the second of two results adding the same migration is renumbered and merged

Facts: `facts.outcome` `success`, `facts.changed` `true`, `facts.returns`
`0`. The checks pass; the merge answers `conflict` (main took the migration
number first); `branch.renumber_migrations` answers `published` with a new
head; the checks pass again and the merge answers `merged`.

Expected: `branch.publish`, `pull_request.open`, `pull_request.await_checks`,
`pull_request.merge`, `branch.renumber_migrations`,
`pull_request.await_checks`, `pull_request.merge` (the same
`expected_head_sha`), `work.complete`. No `work.return`.

#### Case: checks failed by the clash are renumbered and merged

Facts: as above. The checks fail; `branch.renumber_migrations` answers
`published`; the checks pass and the merge answers `merged`.

Expected: `branch.renumber_migrations` after the first check wait, then
`pull_request.await_checks`, `pull_request.merge`, `work.complete`. No
`work.return`.

#### Case: a real content conflict is still returned

Facts: as above. The checks pass; the merge answers `conflict`;
`branch.renumber_migrations` answers `conflict`.

Expected: `work.return` with the reason `merge_conflict` and
`update_from_main` true, after `branch.renumber_migrations`.

#### Case: a renumbered head whose checks fail is returned for failed checks

Facts: as above. The checks pass; the merge answers `conflict`;
`branch.renumber_migrations` answers `published`; the checks then fail.

Expected: `work.return` with the reason `checks_failed`, after the second
`pull_request.await_checks`. No second `pull_request.merge`.

#### Case: a second merge conflict after renumbering is returned

Facts: as above. The checks pass; the merge answers `conflict`;
`branch.renumber_migrations` answers `published`; the checks pass again and
the merge answers `conflict` again.

Expected: `work.return` with the reason `merge_conflict` after the second
`pull_request.merge`. Renumbering is asked once per result.

#### Case: failed checks that renumbering cannot help are returned as before

Facts: as above. The checks fail; `branch.renumber_migrations` answers
`passed` (nothing to renumber).

Expected: `work.return` with the reason `checks_failed`, as without the rule.
````

## draft.json steps

Add these steps to `steps` of the delivery draft and change two existing
ones. In the published 2.3.0 example: `passed`'s `false` edge (to
`may_return`) goes to `renumber_checks` instead; `await_merge` accepts the
outcomes `merged` and `conflict`, and its `completed` edge goes to
`merged_or_renumber` instead of `complete`. Use the live draft's step names
where they differ: `complete`, `may_return`, `hold`, `park`, `returned` and
`failed` are the example's completion, return-or-hold, hold, park and `return`
steps; `pub` is the binding of the `branch.publish` join, `merged` that of the
merge join, `facts_of` that of `work.read`, and `max_returns` the
document's definition.

```json
{
  "merged_or_renumber": {
    "op": {
      "kind": "decide",
      "predicate": {
        "op": "eq",
        "left": {
          "op": "ref",
          "root": "merged",
          "path": [
            "m",
            "outcome"
          ]
        },
        "right": {
          "op": "literal",
          "value": "merged"
        }
      }
    },
    "edges": {
      "true": "complete",
      "false": "renumber_merge",
      "unknown": "failed"
    },
    "on_error": null
  },
  "renumber_merge": {
    "op": {
      "kind": "invoke",
      "command": "branch.renumber_migrations",
      "bind": "renumber_merge_op",
      "retry": null,
      "input": {
        "op": "object",
        "fields": {
          "task": {
            "op": "ref",
            "root": "input",
            "path": [
              "task"
            ]
          }
        }
      }
    },
    "edges": {
      "accepted": "await_renumber_merge",
      "published": "failed",
      "passed": "failed",
      "conflict": "failed",
      "not_mergeable": "failed",
      "refused": "failed"
    },
    "on_error": "failed"
  },
  "await_renumber_merge": {
    "op": {
      "kind": "join",
      "members": [
        {
          "op": "ref",
          "root": "renumber_merge_op",
          "path": []
        }
      ],
      "member_keys": [
        "r"
      ],
      "mode": "all",
      "accepted_outcomes": [
        "published",
        "passed",
        "conflict",
        "not_mergeable"
      ],
      "deadline_ms": 960000,
      "remaining": "track",
      "bind": "renumbered_merge"
    },
    "edges": {
      "completed": "renumbered_merge",
      "no_match": "may_return_conflict",
      "timeout": "park"
    },
    "on_error": "failed"
  },
  "renumbered_merge": {
    "op": {
      "kind": "decide",
      "predicate": {
        "op": "eq",
        "left": {
          "op": "ref",
          "root": "renumbered_merge",
          "path": [
            "r",
            "outcome"
          ]
        },
        "right": {
          "op": "literal",
          "value": "published"
        }
      }
    },
    "edges": {
      "true": "recheck",
      "false": "may_return_conflict",
      "unknown": "failed"
    },
    "on_error": null
  },
  "renumber_checks": {
    "op": {
      "kind": "invoke",
      "command": "branch.renumber_migrations",
      "bind": "renumber_checks_op",
      "retry": null,
      "input": {
        "op": "object",
        "fields": {
          "task": {
            "op": "ref",
            "root": "input",
            "path": [
              "task"
            ]
          }
        }
      }
    },
    "edges": {
      "accepted": "await_renumber_checks",
      "published": "failed",
      "passed": "failed",
      "conflict": "failed",
      "not_mergeable": "failed",
      "refused": "failed"
    },
    "on_error": "failed"
  },
  "await_renumber_checks": {
    "op": {
      "kind": "join",
      "members": [
        {
          "op": "ref",
          "root": "renumber_checks_op",
          "path": []
        }
      ],
      "member_keys": [
        "r"
      ],
      "mode": "all",
      "accepted_outcomes": [
        "published",
        "passed",
        "conflict",
        "not_mergeable"
      ],
      "deadline_ms": 960000,
      "remaining": "track",
      "bind": "renumbered_checks"
    },
    "edges": {
      "completed": "renumbered_checks",
      "no_match": "may_return",
      "timeout": "park"
    },
    "on_error": "failed"
  },
  "renumbered_checks": {
    "op": {
      "kind": "decide",
      "predicate": {
        "op": "eq",
        "left": {
          "op": "ref",
          "root": "renumbered_checks",
          "path": [
            "r",
            "outcome"
          ]
        },
        "right": {
          "op": "literal",
          "value": "published"
        }
      }
    },
    "edges": {
      "true": "recheck",
      "false": "may_return",
      "unknown": "failed"
    },
    "on_error": null
  },
  "recheck": {
    "op": {
      "kind": "invoke",
      "command": "pull_request.await_checks",
      "bind": "recheck_op",
      "retry": null,
      "input": {
        "op": "object",
        "fields": {
          "task": {
            "op": "ref",
            "root": "input",
            "path": [
              "task"
            ]
          },
          "deadline_ms": {
            "op": "literal",
            "value": 1800000
          }
        }
      }
    },
    "edges": {
      "accepted": "await_recheck",
      "passed": "failed",
      "failed": "failed",
      "conflict": "failed",
      "closed": "failed",
      "timeout": "failed"
    },
    "on_error": "failed"
  },
  "await_recheck": {
    "op": {
      "kind": "join",
      "members": [
        {
          "op": "ref",
          "root": "recheck_op",
          "path": []
        }
      ],
      "member_keys": [
        "k"
      ],
      "mode": "all",
      "accepted_outcomes": [
        "passed",
        "failed"
      ],
      "deadline_ms": 1860000,
      "remaining": "track",
      "bind": "reverdict"
    },
    "edges": {
      "completed": "rechecked",
      "no_match": "may_return_conflict",
      "timeout": "park"
    },
    "on_error": "failed"
  },
  "rechecked": {
    "op": {
      "kind": "decide",
      "predicate": {
        "op": "eq",
        "left": {
          "op": "ref",
          "root": "reverdict",
          "path": [
            "k",
            "outcome"
          ]
        },
        "right": {
          "op": "literal",
          "value": "passed"
        }
      }
    },
    "edges": {
      "true": "merge_again",
      "false": "may_return",
      "unknown": "failed"
    },
    "on_error": null
  },
  "merge_again": {
    "op": {
      "kind": "invoke",
      "command": "pull_request.merge",
      "bind": "merge_again_op",
      "retry": null,
      "input": {
        "op": "object",
        "fields": {
          "task": {
            "op": "ref",
            "root": "input",
            "path": [
              "task"
            ]
          },
          "method": {
            "op": "literal",
            "value": "squash"
          },
          "expected_head_sha": {
            "op": "ref",
            "root": "pub",
            "path": [
              "p",
              "output",
              "head"
            ]
          }
        }
      }
    },
    "edges": {
      "accepted": "await_merge_again",
      "merged": "failed",
      "conflict": "failed",
      "not_mergeable": "failed",
      "refused": "failed"
    },
    "on_error": "failed"
  },
  "await_merge_again": {
    "op": {
      "kind": "join",
      "members": [
        {
          "op": "ref",
          "root": "merge_again_op",
          "path": []
        }
      ],
      "member_keys": [
        "m"
      ],
      "mode": "all",
      "accepted_outcomes": [
        "merged"
      ],
      "deadline_ms": 300000,
      "remaining": "track",
      "bind": "merged_again"
    },
    "edges": {
      "completed": "complete",
      "no_match": "may_return_conflict",
      "timeout": "park"
    },
    "on_error": "failed"
  },
  "may_return_conflict": {
    "op": {
      "kind": "decide",
      "predicate": {
        "op": "lt",
        "left": {
          "op": "ref",
          "root": "facts_of",
          "path": [
            "facts",
            "returns"
          ]
        },
        "right": {
          "op": "ref",
          "root": "definitions",
          "path": [
            "max_returns"
          ]
        }
      }
    },
    "edges": {
      "true": "send_back_conflict",
      "false": "hold",
      "unknown": "failed"
    },
    "on_error": null
  },
  "send_back_conflict": {
    "op": {
      "kind": "invoke",
      "command": "work.return",
      "bind": "return_conflict_op",
      "retry": null,
      "input": {
        "op": "object",
        "fields": {
          "task": {
            "op": "ref",
            "root": "input",
            "path": [
              "task"
            ]
          },
          "result_id": {
            "op": "ref",
            "root": "input",
            "path": [
              "result"
            ]
          },
          "reason": {
            "op": "literal",
            "value": "merge_conflict"
          },
          "update_from_main": {
            "op": "literal",
            "value": true
          }
        }
      }
    },
    "edges": {
      "returned": "returned",
      "refused": "failed"
    },
    "on_error": "failed"
  }
}
```

## Where the pieces are tested

- The renumbering itself, against a bare forge repository with the real git
  and this repository's scripts (two results adding migration 3: the second
  is renumbered to 4 after the first merged, main merged in, the number
  rewritten where the branch wrote it, `migration_catalog.py` passing; a
  content conflict pushes nothing; a moved or missing branch, a missing tool,
  and a replay of the same operation):
  `migration_renumber::tests` in `aq-delivery`.
- Catalog 2.10.0 vendored and pinned, its fixtures and compatibility section
  agreeing with its registry, its one added command accepted by a delivery
  namespace and by no other: `host10::tests::catalog_2_10_0_fixtures_agree_with_its_registry`
  (`aq-playbook-domain`) and `playbook_host9::delivery::host10_accepts_the_delivery_records_catalogs_2_6_0_to_2_10_0`.
- The host command end to end on the database, a bare forge and the fake
  forge API (two results adding the same migration number: after the first
  merges, the second is renumbered, its checks pass on the renumbered head and
  it merges with no return; a real content conflict answers `conflict`):
  `playbook_host9::delivery::commands::a_migration_clash_is_renumbered_and_merged_without_a_return`.
- The steps above, spliced into the published delivery example, pass the
  authoring check and seal against the delivery record's catalog 2.10.0, and
  the six fixture cases run as written:
  `builtin::tests::the_migration_renumber_rule_checks_on_catalog_2_10_0` in
  `aq-playbook-authoring`.
