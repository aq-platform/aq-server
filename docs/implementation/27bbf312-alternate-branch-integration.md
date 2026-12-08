# Retained results integrated through another pull request's branch (task 27bbf312)

## Case

Two retained results were integrated into protected `main` through a pull
request of another branch, not their own `aq/<task>` branch:

| Task | Retained head | Integration |
| --- | --- | --- |
| c7a1e3f0-5b2d-4e8a-9f61-3d0b7a24c915 | 449148a167667ea4b2ce93c4efbc46c45bf6f61b | aq-server PR 438, a verification branch |
| 81dec455-bcbd-52be-947d-9084892c00d7 | 3442c9100247a7978b1562b8ebfaa3eacc5a9554 | aq-server PR 441, another task's branch |

Each task pins ten admission artifacts that can be released one by one. On
protected main 6e05f56a the exact CI passed. Then:

- `result.delivery.ancestry` refused. Later edits of `host_rejection.rs` and
  `catalog/results.rs` are "the same file changed again later", which
  `delivered_ancestry::survival` cannot prove harmless.
- `result.delivery.correction.show` refused with "no scoped pull request merged
  into the protected branch", because no pull request of the task branch was
  merged.

Neither refusal establishes that the task's criteria were met.

## Recovery path

The fix extends the existing reviewed delivery. It adds no new recording or
settlement path.

1. **Candidates come from the retained commit.** When the task branch has no
   merged pull request, `reviewed_revision::observe` falls back to
   `aq_delivery::alternate_integration::observe`. GitHub's commit association
   (`GET /commits/{sha}/pulls`, `GitHubAdapter::commit_pull_requests`) lists the
   merged pull requests into the onboarded protected base that carry the exact
   retained head. Each one is confirmed by its detail read.
2. **Proven ancestry.** A candidate is kept only when central aq-git, under the
   result's repository binding and generation, proves three things: the merge
   is in synced main, the merge contains the pull request head, and the head
   contains the retained commit. These are refused:
   - a pull request with the same patch in another commit;
   - a fork's pull request;
   - a merge not yet in synced main;
   - a squash merge;
   - more than one candidate (ambiguous integration);
   - a binding of another repository or an older generation.
3. **Later edits are checked against the original.**
   `delivered_ancestry::later_edits` judges the original patch (source base to
   retained head) against every later edit (retained head to synced main):
   - An exact revert is refused.
   - An ambiguous later edit of a changed file is listed by path under
     `basis.integration.later_edits` (`review_required`). The review must then
     give `later_edits` evidence for exactly those paths.
   - Other content carried by a multi-task pull request is judged only through
     this task's own patch. Each task is proven and accepted separately with its
     own report.
4. **CI.** The pull request head and synced main must have passing checks, and
   the protected branch head must still be the synced main.
5. **Same authority and settlement.** `result.delivery.correction.accept` (owner,
   or a supervisor under owner delegation) needs:
   - evidence for every pinned criterion;
   - evidence for each listed later edit;
   - passing CI commands;
   - the review digest over the exact basis.

   The existing gates still apply: pending owner decision, in-flight
   publication, workspace delivery, another settlement and stale basis.
   `complete_reviewed_revision` settles through the guarded Graph path. The
   original report and its evidence are not changed. Repeating an accepted
   review returns the same receipt.
6. **Supervisor follow-through.** When the granted ancestry evidence fails for
   an overdue Git-granted result, the follow-through checks for an alternate
   integration (`human_results::alternate_review`). This uses the same reads,
   plus the owner and publication gates. If one verifies, it sets the
   `integrated_elsewhere` fact. The `reviewed_integration` path is then chosen
   and `result.delivery.ancestry` is never selected again for that result. The
   path sends the acting supervisor the verified evidence and the exact
   `show`/`accept` commands. After the bounded attempts it escalates to the
   owner.

## Disposition of the two original cases

This change was written in a sandbox without production access. It records
what the deployed path does with the two cases. It does not record a verdict
on them.

- **c7a1e3f0 (PR 438).** Not completed and not to be completed by ancestry. Once
  this ships, the follow-through or `result.delivery.correction.show` finds PR
  438 from 449148a1. It proves the ancestry into synced main and lists the
  later edits of `host_rejection.rs` and `catalog/results.rs` for review. The
  task completes only after a reviewer accepts with per-criterion and per-path
  evidence. If the reviewer cannot establish the criteria, the owner decides,
  for example a fresh retry.
- **81dec455 (PR 441).** Same as above, from 3442c910. The pull request also
  carried another task's change. That change is judged only as a later edit of
  this task's files, and the other task needs its own report and review.

If PR 438 and PR 441 both turn out to carry the same retained commit, the
integration is refused as ambiguous and the owner decides.
