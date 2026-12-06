# Agent questions v1

> **Deprecated (spec 0006 §9, phase 7).** These `/v1/agent/*` routes are kept only while a supported sandbox template ships `aq-agent`. Agents call the same handlers through the registry commands named in `routes.json` (`POST /api/v1/commands/{name}`, `protocol/commands/v1`). The removal checklist is in aq-worker `docs/implementation/0006-P7.md`.

These are the agent-facing question routes served by `aq-server` (F5). An agent asks its owner one question and waits for the answer. `routes.json` lists the routes, their bodies and their error codes. The unit test `question_routes_match_contract` checks the route table against it.

## Rules

- **Authentication:** the per-attempt machine credential. The node and attempt come from the authenticated binding.
- **Ask** (`POST /v1/agent/questions`): creates a typed `question` decision bound to the task, attempt and session. The subject is the task, and `subject_revision` is `attempt:{attempt_id}:{generation}`. `question_digest` is the digest of the question bytes. The same transaction registers an H4 `human_decision` wait (`wait_id` in the response), so the decision and the wait exist together or not at all. Because there is one active wait per attempt, asking while another wait is active gets `wait_conflict`. The F4 `question.asked` notification carries only the decision ID, never the question text.
- **Checkpoint** (optional `checkpoint`): binds the question, when it is asked, to the result revision it asks the owner to review: `{"result_id": uuid, "revision": 64 hex, "signoff": "comment"|"explicit"}` (`signoff` defaults to `comment`). The revision must be a pinned result revision of the caller's project (`not_found` otherwise); the binding never changes. Responses then carry `checkpoint` with the resolved `result_id`, `report_id`, `revision`, `signoff` and `comment_answer` (set once a supervisor answered it from a Results comment). With `signoff: comment`, the owner's human Results comments on that exact revision are delivered to the project supervisor, which may record an unambiguous approval with the owner action `question.comment_decide` (see `docs/implementation/checkpoint-comment-approval.md`); with `explicit`, only the owner's own answer approves it.
- **Replay:** the same `operation_id` with the same question (and the same checkpoint, if any) returns the same decision. A different question or checkpoint under the same `operation_id` gets `id_conflict`.
- **Show** (`POST /v1/agent/questions/show`): the caller task's own decision, with `answer` and `receipt_digest` once it has been answered.
- **Answer:** only the owner answers, through the G1b action `question.answer` (dashboard inbox or an authenticated link). The answer targets the exact `decision_revision`. A stale revision is a conflict and changes nothing. Replaying the same owner operation with the same text returns the same receipt; any other second answer is a conflict. Discord replies and notification acknowledgements are never answers.
- **Delivery:**
  - while the asking attempt is live (still holding the task, not cancelled, binding not revoked), the answer wakes it exactly once through the wait (`delivery.kind = "wait"`);
  - once the attempt has ended, the answer is queued as task-addressed mail on thread `decision_id` from the system component `question_answer`, for the continuation (`delivery.kind = "task_mail"`). Session-addressed mail is never retargeted.

## Grants (spec 0006 phase 0)

Each route also requires the spec 0006 grant named in its `grant` field, sealed with the launch (`agent_launch_grants`). An attempt that does not hold it, or holds it at a scope that does not reach the target, is refused before any effect. The body is the closed agent-access-1 `ErrorResponse` (`unsupported_capability` for a missing grant, `scope_denied` for a scope or quota refusal) whose `message` names the command, the missing grant and the grants of the same family the attempt holds. A client that sends `X-AQ-Refusal-Version: 1` gets the structured refusal instead (`protocol/commands/v1/schema.json#/$defs/Refusal`). Every decision, allow or deny, is recorded in `command_audit`.
