---
title: Supervisor restarts can stall on an exited child of an empty tmux server
author: Jack
date: 2026-12-15
branch: recovery/supervisor-native-restart
id: l-b75c16d6
scope: repo
status: active
src: agent
touches:
  - crates/aq-supervisor-host/src/session/global_tools.rs
  - crates/aq-supervisor-host/src/session/mod.rs
  - crates/aq-supervisor-host/src/session/proof.rs
  - crates/aq-supervisor-host/tests/supervisor_session/native_zombies.rs
---

## Decided
Use the same native stop proof for restarts and launches as for orderly shutdown. An enabled controller had a fresh heartbeat through more than 58,000 failed restart steps. A queued resume request was waiting behind the very same proof. Once the empty server exited the controller acknowledged the original request and the inbox advanced without a control change.

## Tried and ruled out
The process summary listed only the controller and tmux, and tmux reported no sessions. That missed a native zombie. Repeating a kill against an already exited child cannot reap it while its parent is still alive. A CLI resume can separately fail and fall back to a fresh session. Check that history before claiming the same CLI session resumed.

## Watch out
In the code: crates/aq-supervisor-host/src/session/proof.rs checks the native UIDs in /proc, child state, parent, socket owner and session count. Preserve all of those checks. tests/supervisor_session/native_zombies.rs exercises an empty server, a replacement on the same socket and refusals. Compare last_controller_step_at_ms and controller_errors alongside the heartbeat, and check the launch mode and cursor progress.
