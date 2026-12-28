---
title: Compare migration order to the live target branch before queueing
author: Jack
date: 2026-12-18
branch: fix/delivery-current-target
cost: { minutes: 7, tokens: 0 }
id: l-f899fddb
scope: repo
status: active
src: agent
touches:
  - crates/aq-delivery/src/github/pulls/queue.rs
---

## Decided
When a task is ready to land, use the named target branch's current commit for migration ordering. Preserve the original task result when the delivery host prepares a new head. The normal playbook can then recheck the head and finish the same task.

## Tried and ruled out
During the L9 incident the PR checks passed and its recorded base still ended at 0311. Another change had already landed as 0312. Replaying the original branch against the newer target and renumbering produced the exact Git tree that a separate repair PR eventually shipped. Creating a second ticket instead left the original dependency waiting. Reserving numbers during development would tie merge order to task start order.

## Watch out
GitHub's PR metadata can lag the actual target by several commits. A manual dequeue signals an intentional stop and interrupts ordinary conflict recovery. A content conflict still requires resolving the overlapping edits before deriving versions.

In the code: crates/aq-delivery/src/github/pulls/queue.rs uses baseRef.target.oid for the current tip. Preserve baseRefOid when matching a stored PR observation. See crates/aq-delivery/src/github/tests/commands/queue/live_target.rs and docs/operations/version-preparation.md.
