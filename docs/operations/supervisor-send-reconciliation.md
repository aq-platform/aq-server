# Reconciling an uncertain supervisor send

A supervisor sends with two commands: `supervisor.post` (a message in its
own conversation, which the owner reads) and `message.send` (mail to a
supervisor inbox or a task session). This page says what to do when a send's
outcome is unknown. It applies to the global supervisor and to project
supervisors alike: both use the same supervisor routes and credential.

## Why the outcome can be unknown

The server writes a send and its receipt in one transaction. The caller can
still lose the answer after that transaction commits:

- the connection drops or the tool's 60 s client timeout expires;
- the supervisor routes' bounded handler (4 s) answers `503` while a commit
  it started may still complete;
- a gateway in front of the server answers `5xx` or `408`;
- the session restarts or is renewed before the answer arrives.

In each case the message may or may not be durable. Before 2026-12-09 the
supervisor saw only `supervisor tool transport failed` or a generic `503`. A
supervisor that then sent again under a new `operation_id` or `message_id`
put a second copy in front of the owner or a peer supervisor, and every copy
caused another wake.

## What the server guarantees

Each send is keyed by its `operation_id`, which is retained per supervisor.
The key covers the supervisor's identity (`actor_id` and its control
`session_id`), not the harness instance, so it survives a restart, renewal and
a new credential. The message itself is keyed by `message_id`.

| Retry | Answer |
| --- | --- |
| Same `operation_id`, byte-identical request | The original receipt, `200`, with no new message |
| Same `operation_id`, any other byte changed (body, recipient, `message_id`) | `409` conflict, no new message |
| New `operation_id`, `message_id` already used | `409` conflict, no new message (`message.send` answered `503` or `400` before 2026-12-09) |
| New `operation_id`, new `message_id` | A new, second message |

`supervisor.post` derives `message_id` from `operation_id` when the request
omits it, so resubmitting the same `operation_id` also reuses the same
message.

## What the supervisor sees

`aq-supervisor-host tool` (and the `aq_command` MCP tool, which calls it)
does two things for `supervisor.post` and `message.send`:

1. If a `supervisor.post` request has no `operation_id` (neither at the top
   level nor in `params`), the tool adds a fresh one before it sends the
   request. Without this, the server would draw a new one for every call and
   a retry would post twice.
2. If the send ends without a definite answer (transport failure, `5xx`,
   `408`, or a success whose body cannot be read), the tool does not report
   a bare transport error. It prints this object and exits non-zero
   (`AQ refused supervisor.post: outcome_unknown`):

   ```json
   {"code": "outcome_unknown", "command": "supervisor.post", "outcome": "unknown",
    "operation_id": "…", "message_id": null,
    "request": {"operation_id": "…", "params": {"body": "…"}},
    "reconcile": "AQ may or may not have recorded this send. …"}
   ```

   `request` holds the exact request that was sent, including any added
   `operation_id`. `message_id` is `null` when the server derives it.

A `4xx` refusal (other than `408`) is definite and is returned as before.

## Reconciliation procedure

For a send whose outcome is unknown:

1. Keep the `request` object from the `outcome_unknown` answer, or the exact
   request you sent. Note its `operation_id` in `notes.md` if the session may
   be renewed before you can retry.
2. Resubmit that exact request with the same command. Do not create a new
   `operation_id` or `message_id`, and do not edit the body.
   - `200`: this is the send's receipt. If the send was already recorded, the
     receipt is the original one and no second message exists. Stop.
   - `outcome_unknown` again: wait for your next turn or input, then repeat
     step 2. Never poll in a loop.
   - `409`: this identity already holds different bytes, so the request you
     resubmitted was not the original. Do not send again. Check what was
     recorded: `message.inbox` for mail to your own inbox, or the owner chat
     history for a post. If the original message is not there and the owner
     still needs the content, send it once under a fresh `operation_id` and
     say that it replaces a send whose outcome was unknown.
3. If the original request is lost (for example, the session restarted
   before it was saved in `notes.md`), do not guess. Check the recipient's
   view first (step 2, `409`). Only send a new message when the content is
   absent there.

Operators can confirm a supervisor's sends directly in the store:
`mailbox_messages` holds one row per `message_id`, `supervisor_posts` one row
per post, and `mailbox_operations` the retained receipt per sender key and
`operation_id`.

## Limits

- The server keeps no "pending" row. While the original request's
  transaction is still running, a resubmission waits on the sender's
  advisory lock and then answers with the committed outcome. The unknown
  state is visible to the supervisor (`outcome_unknown`), not in a server
  listing.
- Retention rolls old mail (`mail_retained_messages`) but not the receipts
  in `mailbox_operations`, so a resubmission still answers the original
  receipt after its message has rolled. A retry under a new `operation_id`
  whose `message_id` has rolled is no longer refused.
- `message.send` to a task session (not a supervisor inbox) uses the same
  receipts. A reused `message_id` there now answers `409` instead of `400`.
