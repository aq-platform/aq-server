---
title: Check reviewer sign-ins through AQ before declaring a login repaired
author: Jack
date: 2026-12-16
branch: recovery/codex-login-metadata
id: l-9cf3f142
scope: repo
status: active
src: agent
touches:
  - crates/aq-supervisor-host/Cargo.toml
  - crates/aq-supervisor-host/src/internal.rs
  - crates/aq-supervisor-host/src/subscription.rs
  - crates/aq-supervisor-host/src/internal/codex.rs
---

## Decided

Use a synthetic internal judgment through the supervisor host to qualify both supported Codex login formats. A direct CLI login check can succeed even when the host rejects the file before starting Codex.

## Tried and ruled out

The CLI answered a probe under the dedicated account, yet the next fallback failed in milliseconds. A controlled host test reproduced the failure with the same fake executable and the same synthetic login by adding the two new CLI metadata fields. The retained result was correct. Repeating the assigned work left delivery without the original checkout evidence.

## Watch out

A failed reviewer and an adverse assessment have different meanings. Check the individual internal attempts before changing a prompt or reassigning the job. Preserve the raw login for refresh and recovery. Never print it in a diagnostic.

In the code: crates/aq-supervisor-host/src/internal/codex.rs maps stage_login errors to LOGIN_UNUSABLE. Check subscription.rs for staging, copy-back and recovery. Test both legacy tokens and the paired login_owner_id and oauth_provenance fields with synthetic data.
