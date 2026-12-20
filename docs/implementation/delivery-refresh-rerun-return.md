# Delivery: refresh, rerun, then return

Self-repair WS4 (P37, P40). A flaky check or a failure caused by main used to
become a hold for a person (a head whose checks already failed) or a return
the agent could do nothing with. With host catalog 2.14.0 delivery first
refreshes the branch from main, reruns the failed jobs of an unchanged head
once, and sends the task back only when landing fails again. Every return
refreshes the agent's source from main. The full document is
`~/.local/share/aq-ms1/self-repair/delivery-playbook-S7c.md`; the shipped
default is `crates/aq-playbook-authoring/defaults/delivery/`.

What the host provides:

- `pull_request.rerun_checks` (synchronous): reruns the failed GitHub Actions
  runs of the pull request head; `requested`, `nothing_to_rerun` or `refused`.
- A merge-queue wait reads the merge group's required checks while the entry
  is queued. When they failed, the host takes the pull request out of the
  queue and answers `conflict` (`merge_group_failed`) at once, instead of
  waiting for GitHub to remove it.
- `branch.renumber_migrations` merges main and renumbers (unchanged).

What the document decides:

1. Publish and land every changed result, also one whose head already failed.
2. When landing reports failed checks or a conflict (a merge-queue removal
   included), renumber again where the project renumbers. A new head lands
   again.
3. With the head unchanged, call `pull_request.rerun_checks` once, go on
   whatever it answers, and land again.
4. Only when that landing fails too, send the task back: failed checks with
   the first failing check, a conflict as a conflict, `update_from_main`
   true. Policy and new-input returns refresh from main too.
5. Judge reads criterion lines as `met`, `not met` or `pending`; a pending
   line that names only what delivery does (hosted CI, merge, deploy) counts
   as met.

## Cases (sealed with the shipped default)

| Case | Situation | Ends |
| --- | --- | --- |
| `flaky-check-rerun` | A check fails once; rerun of the unchanged head passes; merged. | `delivered` |
| `migration-collision-renumbered` | Checks fail because another result took the migration number; Renumber publishes a new head, which passes and merges. | `delivered` |
| `repeatable-failure-returned` | Fails, rerun, fails again: returned `checks_failed` with the check name, `update_from_main` true (the host adds the log excerpt). | `returned` |
| judge `pending-delivery` | Criteria met except "pending - hosted CI". | `met` |
