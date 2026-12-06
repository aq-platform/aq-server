# Checkpoint approval from Results comments

Task 562a70cc. Marketplace CP3 stayed held after the owner wrote "Looks good
to me!" on the exact Results revision the checkpoint asked about. Nothing
connected that comment to the question, so the comment answered nothing.
This change connects them. Migration 0224 holds the new tables.

## Binding a checkpoint when it is asked

`question.ask` takes an optional `checkpoint`:

```json
{"question": "...", "checkpoint": {"result_id": "<result or report id>", "revision": "<64 hex>", "signoff": "comment"}}
```

- `aq question ask "..." --checkpoint-result ID --checkpoint-revision REV [--explicit-signoff]`
  sends the same request.
- The revision must be a pinned result revision of the asking attempt's
  project. Otherwise the request is refused with `not_found`.
- The binding (`question_checkpoints`) commits with the question and its wait,
  and never changes afterwards.
- `signoff` defaults to `comment`, which lets the supervisor approve from the
  owner's unambiguous comment. With `explicit`, only the owner's own answer
  approves the checkpoint. Use `explicit` for stronger gates.
- A question without `checkpoint` behaves exactly as before.

## Response contract (dashboard task e43b5172)

The agent's question view, `GET /api/questions/decisions` and
`GET /api/questions/decisions/{id}` all carry `checkpoint` in each item. It is
`null` for an ordinary question. For a checkpoint it looks like this:

```json
{
  "result_id": "uuid",
  "report_id": "uuid",
  "revision": "64 hex",
  "signoff": "comment | explicit",
  "comment_answer": null
}
```

`comment_answer` stays `null` until a supervisor answers the question from a
comment. It then has this shape:

```json
{
  "operation_id": "uuid",
  "outcome": "approved | changes_requested",
  "comment_id": "uuid",
  "comment_revision": "1",
  "author_id": "uuid",
  "acting_user_id": "uuid",
  "supervisor_actor_id": "uuid | null",
  "recorded_at_ms": 0
}
```

`result_id` and `revision` link to `/api/v1/results/{result_id}/revisions/{revision}`.
The schema is `QuestionCheckpoint` in `aq-dashboard-contract`.

## Who wrote a comment

`author_id` is the owner's ID in three cases: the owner in a browser, an
owner-mode `aq` client, and a supervisor acting through the owner bridge. On
its own it therefore cannot show that a human wrote the comment.

Each comment revision now records its origin (`result_comment_origins`):

- `supervisor`: the request came through the owner bridge. The bridge sets
  `DelegatedSupervisor` beside the delegated owner, and HTTP input cannot set
  it.
- `human_session`: the request was not delegated and was a same-origin browser
  fetch (`Sec-Fetch-Site: same-origin`, `Sec-Fetch-Mode: cors|same-origin`).
  Browsers set these headers themselves and page script cannot set them. The
  `aq` client and the command surface do not send them.
- `unattested`: anything else. Comments written before migration 0224 have no
  origin row, so they are not human-attested either.

## Delivery to the supervisor

A comment revision is queued for delivery (`checkpoint_feedback_deliveries`)
when it is `human_session` and lands on a pending checkpoint's exact result
revision. This applies to new comments, replies and corrections. The row is
queued in the comment's own transaction.

Delivery happens right after the write commits. A background loop also
delivers anything still queued, at server start (after a restart) and every
10 s. Each row is claimed with `SKIP LOCKED` and settled in the same
transaction that appends the notice, so it is delivered exactly once.

The notice to the project supervisor's inbox contains:

- the decision and its revision;
- the comment and its revision;
- the quoted comment text;
- AQ's conservative reading of it (`approves`, `qualified`,
  `requests_changes` or `unclear`);
- the exact commands the supervisor can run.

Rows whose checkpoint is no longer pending, or whose comment has a newer
revision, are skipped instead of delivered.

## Recording a decision: `question.comment_decide`

```sh
aq question comment-decide --decision-id D --expected-revision 1 \
  --comment-id C --comment-revision 1 --outcome approve|changes_requested|clarify [--message "..."]
```

This is an owner-only action kind (grant `question.answer`). The owner bridge
scopes a project supervisor to questions of its own project. The server
refuses with a reason code, and records nothing, unless all of these hold:

| Check | Refusal |
| --- | --- |
| the question exists and is a checkpoint | `not_found`, `not_a_checkpoint` |
| it is still pending at the expected revision and has not expired | `already_answered`, `stale_revision` (both conflicts), `expired` |
| a project supervisor acts only in its own project | `scope_denied` |
| the comment is on the bound report and revision | `wrong_result_revision` |
| the named revision is the comment's current one | `stale_comment` |
| the comment revision is not older than the question | `comment_predates_checkpoint` |
| the revision is `human_session` and its author is an owner | `not_human_origin` |
| `approve` is used only on a `comment` checkpoint | `explicit_signoff_required` |
| `approve` only when AQ does not read the comment as qualified or a change request | `not_an_unambiguous_approval` |
| `changes_requested` not on a comment AQ reads as plain approval | `comment_approves` |

The outcomes:

- `approve` answers the question. The answer is recorded as the comment's
  author and quotes the comment, so the waiting attempt's wait is satisfied as
  for any answer. No second owner action is needed.
- `changes_requested` answers the question with the comment as requested
  changes.
- `clarify` posts `message` as a reply in the comment's thread, with origin
  `supervisor`, and leaves the question pending.

Every outcome is retained in `checkpoint_comment_outcomes`, which is immutable
and holds at most one answer per question. A row records:

- the comment and its revision, and the comment's author;
- the result revision;
- the acting identity and the supervisor;
- the outcome, plus the message and reply for a clarification.

A direct answer and a comment decision both lock the question's row, so
whichever commits first answers it. The other one gets a conflict (the
button's replay check, or `already_answered`). Retrying the same operation
returns its first receipt.
