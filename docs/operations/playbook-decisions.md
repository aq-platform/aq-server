# Answer a host playbook decision with curl

Use the admin origin and authenticate as an installation owner. Only an owner
listed in the decision's `responders` can answer it. Use the
UUID in `handle` for the detail and answer paths.

For local development with dev authentication enabled, set `AQ_BASE` to the
admin origin and use your configured owner email.

```sh
curl --fail-with-body -sS -H 'X-AQ-Dev-Email: owner@localhost' \
  "$AQ_BASE/api/playbooks/decisions"

curl --fail-with-body -sS -H 'X-AQ-Dev-Email: owner@localhost' \
  "$AQ_BASE/api/playbooks/decisions/$AQ_DECISION_HANDLE"

curl --fail-with-body -sS -H 'X-AQ-Dev-Email: owner@localhost' \
  -H 'X-AQ-Request: 1' -H 'Content-Type: application/json' \
  --data '{"choice":"rejected","note":"Add a worked example for the recovery path."}' \
  "$AQ_BASE/api/playbooks/decisions/$AQ_DECISION_HANDLE/answer"
```

On a hosted installation, authenticate through its configured identity
provider. For Cloudflare Access, use an authenticated owner's Access
session cookie in place of the dev header. Set `AQ_DECISION_HANDLE` to an
open decision from the list and use one of its offered `choices`.
The expiry is expressed in Unix milliseconds.

The note is optional and may be up to 2,048 UTF-8 bytes. A note with text is
also posted as a comment when the subject is a task. A successful response
returns the retained `outcome` and `output`. Repeating an answer returns
the original completion. The server returns HTTP 403 when the owner isn't
listed as a responder and HTTP 409 when the decision has expired.

### Reapprove a stale sibling workspace binding

An owner or global supervisor can apply an answered owner question with
`aq workspace binding reapprove`. Project supervisors and task agents cannot
apply this command. Supply `decision_id`, `decision_revision` (the answered
revision), `home_project_id`, `task_id`, `workspace_id`, `target_project_id`,
and `access` (`read` or `write`). The decision's project, task and workspace
must match, and its answer must come from the current approving owner.

The owner answer must be a JSON object with `action` set to
`workspace.binding.reapprove` and the exact `home_project_id`, `task_id`,
`workspace_id`, `target_project_id` and `access` being approved. A prose answer
is insufficient; ask a new question with this explicit approval format when
an older answer is ambiguous. This avoids interpreting a refusal or a narrower
approval as permission to expand access.

The command refreshes only the binding revision of an existing approved
source. It preserves the repository, binding generation, commit and access,
and rechecks the current sharing policy. A changed repository or access needs
a new source request and review. The audit records the decision ID, answered
revision, approved scope and previous source. AQ then rechecks the task's
`workspace_binding_reapproved` wake condition.

The same command approves a **pending** source request (a task held on
`workspace_expansion_approval_pending`) when the answered scope names it
exactly: the request must be pending at the current target binding revision,
with the current repository and binding generation and the same access. AQ
marks that request approved without changing its pinned commit, records the
same audit with the pending request as the previous source, and the task
wakes on `workspace_request_approved`. A pending request for another task,
another target revision or wider access than the answer approves is refused.
