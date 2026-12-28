# Discord owner decisions

AQ prompts the owner on Discord for two kinds of decision, and both resolve
through the same revision-checked action as AQ supervisor chat:

- a startup checkpoint exception (below), prompted as soon as it opens, and
- an F5 owner question that the global supervisor escalated with
  `supervisor.owner_escalate`, or that a supervisor asked with `question.ask`
  (see "Escalated decisions" below).

AQ can ask the owner to allow the exact startup input for a task whose startup
text exceeds its configured limit. A decision identifies the task revision,
project revision, harness, execution profile, input and byte bounds. A change
to the input or its bound requires a fresh decision. The renderer's hard limit
and the scheduler's other checks still apply. AQ records the reply origin,
choice and outcome, then sends the project's supervisor an inbox notice after a
confirmed exception. The acknowledgment reports recorded holds and project
pause status. Scheduling confirms any subsequent start.

## Provisioning

1. Compare the authorized Discord user, guild and channel from the host's
   existing integration with the owner's Discord account and its intended AQ
   channel. Use the immutable numeric IDs. Confirm the AQ owner's UUID and
   bound issuer and subject from the AQ owner account. AQ checks that binding
   and the current owner role on each reply.
2. Use the existing protected host bot-token source. Mount or provision its
   value as an owner-only regular file in the server's protected vault. AQ
   reads the file as its service user. Use mode `0600` and a single hard link.
3. Add the mapping to the server vault configuration. The example IDs and
   identity below are placeholders.

```toml
[discord_decisions]
owner_id = "00000000-0000-0000-0000-000000000001"
owner_issuer = "<bound issuer>"
owner_subject = "<bound subject>"
guild_id = "100"
channel_id = "200"
user_id = "300"
token_file = "/vault/discord-bot-token"
```

4. Enable the Discord application's Message Content intent. Grant the bot
   View Channel, Send Messages and Send Messages in Threads for the configured
   channel. Discord must deliver component interactions over the Gateway.
   Leave the application's Interactions Endpoint URL unset for Gateway delivery.
   Restart AQ after provisioning or changing the binding.

AQ sends prompts to the configured channel. Use a private owner channel if task
IDs and startup limits are private. Buttons act on the decision on that exact
message. Plain text can be a Discord reply to the prompt or a reply in the
public thread started from it. For example, say “go ahead” or “keep blocked.”
A conditional or mixed reply asks for an explicit choice.

## Escalated decisions

For a read-only workspace re-pin, attach structured scope before asking the
owner; see [Task-scoped workspace binding reapproval](workspace-binding-owner-approval.md).

When `supervisor.owner_escalate` names the ID of an open owner question or
startup exception, AQ checks it against the decision itself: the escalation's
project and task (if given) must be the decision's, and its `revision` must be
the decision's current open revision (`1` for both kinds today). Otherwise the
escalation is refused with `409 notification_conflict`. A retry of a recorded
escalation replays, even after the owner answered. An ID that is not an AQ
decision becomes a supervisor question first (migration 256): AQ records it
with the escalation's choices and recommendation at that ID and revision, then
escalates it as an open question. A supervisor's `question.ask` takes the same
path. So every escalation gets a prompt with buttons; there is no
notification-only escalation any more. See
[supervisors.md](supervisors.md#asking-the-owner).

AQ records the escalation once per decision revision (migration 0227). The
answer adds `decision` (`kind`, `task_id`, the `choices` its prompt offers and
`link`, the owner's view at `GET /api/human/owner-decisions/{decision}`), and
the escalation's notification links to that view. The prompt's buttons are
the decision's own: the supervisor's choices for a question, and "Allow this
startup input" and "Keep blocked" for a startup exception. A startup exception
that already had its prompt keeps that one message. The bot posts the prompt in
the configured channel, not through the notification webhook, because Discord
sends component interactions only for the application's own messages. Its
message ID is stored once, and buttons and replies resolve to that decision
revision.

A selected question choice is recorded as the owner's answer at the
question's revision, through the same answer path as the AQ inbox. The asking
attempt wakes by its wait, or its continuation gets task mail. A startup
choice releases or keeps only its own refusal. Either way the project's
supervisor gets an inbox notice. For a supervisor's own question the answer
goes once to the asking supervisor's inbox instead, and closes the
escalation's notification episode. The owner can also answer a supervisor's
question in free text from AQ (`question.answer` with `answer`); on Discord a
reply that fits no choice asks for an explicit choice. A plain reply selects a choice when it is the
choice's text, or a clear go-ahead ("go ahead", "yes, go ahead") or refusal
("keep blocked", "do not proceed") that fits exactly one choice. A choice is an
approval when it starts with words such as "approve", "allow", "proceed" or
"go"; two approvals, or none, make a go-ahead ask again. A reply after the
decision was answered elsewhere is `stale` and changes nothing.

If Discord does not accept a prompt, AQ retries it and tells the global
supervisor once, in its inbox. `supervisor.owner_escalation.show` reports the
prompt as `interactive` (`pending`, `sent` with its `message_id`, or `failed`)
and sets `attention` to `interactive_delivery_failed` until it is sent.

## Reply from AQ supervisor chat

`aqv2 chat --decisions` lists the current decision IDs and revisions.
Submit a reply to the chosen thread with
`aqv2 chat --decision <id> --decision-revision <revision> --once 'go ahead'`.
Keep the operation ID and repeat the same reply with `--operation-id <id>`
to retrieve the existing receipt after an interrupted submission.

The authenticated chat API exposes the same operations at
`GET /api/human/conversations/{conversation}/decisions` and
`POST /api/human/conversations/{conversation}/decisions/{decision}/reply`.
The reply body has `operation_id`, `expected_revision` and `text`.
The global conversation lists all open decisions, including escalated owner
questions (`kind` `question`, with the supervisor's choices). A project
conversation lists its own. The server requires a direct owner login for a decision reply.
