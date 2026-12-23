# LFS publication recovery

The server uses the existing central `publish` operation for both the first
`branch.publish` and later branch heads. Its candidate, repository ID, binding
generation and destination lease stay together. Central Git owns upstream
credentials and LFS transfer; no worker request carries an upstream URL or
credential. The central publisher must make the objects of every newly
reachable commit available before updating the ref, including intermediate
versions absent from the tip. The protected merge and its checks retain their
existing authority and exact-head fences.

The server keeps a known LFS failure in the same running branch operation only
when `operation.show` proves `status=pending`, `phase=intent` for that exact
publication. `SocketGit` validates its repository generation, task ref or
candidate, expected source, expected old head and canonical payload hash. A
second journal read contributes only an allowlisted LFS error code and must
match the first read's payload hash and journal generation. Dispatched,
indeterminate, terminal, different-source and inconsistent journals never
supply permission to push. Existing retained-publication recovery owns every
resumption and reconciliation; this gate neither pushes nor resolves a hold.

The existing operation request retains `lfs_publication_wait` with repository,
generation, head, operation ID, fixed cause, responsible service, next action,
last change time and next check time. Rechecks use the configured delivery poll
interval bounded to 1–60 seconds. The next delivery step revalidates current
result and project authority. Repeated identical causes keep their change time
and emit no additional escalation. An unreadable journal preserves an existing
wait and schedules another read. No task attempt or retry budget is changed.
Raw peer messages, credential paths, remote URLs and error details are never
copied into this diagnostic.

Executable coverage:

- `it_playbook` `playbook_host9::delivery::commands::lfs_publication::` uses
  private PostgreSQL and deterministic command replies to check the durable
  wait, exact scope, redaction and rejection of mismatched journals.
- `it_profiled` `source_retention::delivery::delivery_lfs_upload_faults_keep_exact_candidate_and_destination_recoverable`
  checks that failed object transfer preserves immutable candidate evidence,
  central retention and the original destination hold across service restart.
- Existing `read_recovery::published` tests cover publication acknowledgement
  loss, server restart, one PR and one settlement with no replacement attempt.
- `tests/check-child-source-custody.sh` explicitly selects
  `lfs_first_branch_publication_uploads_reverted_history_before_ref_and_recovers_lost_reply`
  against the pinned central Git, official Git LFS and HTTPS fixture. It checks
  denied upload before first branch creation, both retained object versions,
  lost first-success acknowledgement, central Git restart and a clean PR-head
  checkout whose asset bytes and pointer agree. A zero-test selection fails.
  This real-peer test requires the provisioned protected CI environment; the
  deterministic tests do not establish wire compatibility.
