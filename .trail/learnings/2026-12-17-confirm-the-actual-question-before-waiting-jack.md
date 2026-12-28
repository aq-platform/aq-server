---
title: Confirm the actual question before waiting for the owner
author: Jack
date: 2026-12-17
branch: recovery/mail-handoff
cost: { minutes: 30, tokens: 68160 }
id: l-3d8ff948
scope: repo
status: active
src: agent
touches:
  - crates/aq-supervisor-host/src/session/goal.rs
  - crates/aq-supervisor-host/src/session/global_role.txt
  - crates/aq-server/src/agent_access/messaging/global/inbox.rs
  - crates/aq-notification-service/src/escalations.rs
---

## Decided
A supervisor should keep reviewing existing evidence within its authority even if a notification did not confirm. Preserve explicit approvals and pauses. Record the next step for unfinished requests before any action that takes them out of the unread inbox.

## Tried and ruled out
Two reports waited on descriptive labels after Global said both escalation attempts were unconfirmed. The calls were allowed but neither task had an actual decision. The original payloads were unavailable. A separate rollout interrupted a supervisor after it marked a request read and before it forwarded it. Replaying the delivery journal would risk repeating completed instructions because it records a wake before the terminal paste.

## Watch out
In the code: crates/aq-supervisor-host/src/session/goal.rs adds guidance even for saved roles. question.show is evidence about a question. supervisor.owner_escalation.show describes a notification. In crates/aq-server/src/agent_access/messaging/global/inbox.rs even a partial message.body read records read status. The next supervisor starts with notes.md and unread mail.
