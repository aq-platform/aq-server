# December 11 main-sync refusal evidence

On 2026-12-11 at about 16:30 UTC, AQ Server deferred main sync with
`source_git_operation_failed` for projects `86fab20a`, `821397dc`, `f3a48e57`,
`247ad3c0` and `c8fb7af5`. AQ knowledge
`6b1f0c2e-4a7d-4e59-9c3a-2f8e1d7b5a90` pins boot `35a69f94` to deployed
revision `6c648d12813601a7c39d090c1b52eb84ada10d21` at 16:07 UTC. The global
supervisor's incident summary on task `5b0e2c71` (comment `7c1e9a52`) ties that
boot to the five deferrals. The operator's aq-git log search for 16:30–16:50 UTC
found one `temp_pack_sweep` with zero errors and no refusal or timeout. Decision
556 preserved that finding on task `d2f4a6c8` (comment `bc961a1a`).

The old per-project warning carried an operation UUID. The retained incident
summary gives the project IDs and reason. The missing evidence
is an original AQ warning with its UTC timestamp and operation UUID, joined to
the corresponding aq-git `repo.retain_ref` failure response or journal entry
for that UUID and the incident repository binding. That record must identify
the bounded error code and operation state, including whether the response
omitted state. The incident aq-git revision is also unverified. The reported
`temp_pack_sweep` has no demonstrated relationship to a deferral.

## Attribution

`sync_bound` uses the same UUID for its warning's `operation` and the
`request_id` and `operation_id` it sends to aq-git for `repo.retain_ref`.
`protocol::decode` requires the reply's request ID to match and checks its
operation ID when supplied. `source_git_operation_failed` means AQ parsed an
aq-git error response and classified it as a refusal. AQ maps a socket failure
or local exchange timeout to `git_transport`, a bad envelope to `git_protocol`,
and failure to record a successful retain to `source_database`. A transient
`overloaded`, `io_error` or `state_busy` response qualifies as busy only with
`safe_same_operation`, no uncertainty indication and pending or omitted
operation state.

PR #690 changed workspace-target discovery to read the latest recorded head,
removing its inline refresh load. The periodic retain kept its refusal
classification. [#690 incident analysis](2026-12-11-readiness-failing.md)

The retained #759 patch at
`1640c854b3b64ef4cbece6dd74e4a64622bb01e7` preserves the classification and
adds `git_error_code` and `git_operation_state` to the warning. Its retained
report `1472eb80-cc85-46fb-8fc0-9445323bd8e9`, revision
`2dc5c7f0b42fcc46e4d2cd7212ce668cefbf1700158a3aebc3f05145c1920b9f`, identifies
the diagnostic patch and its fixture. The size- and SHA-256-verified patch
passed `git apply --reverse --check --include=crates/aq-delivery/src/main_sync/follower.rs`
on the supplied source at `0986379548e0512337108c1692f4420bfcf04a1b`,
confirming those warning changes are present at the revision global checked.

## December 14 deployed check

Global checked `platform.diagnostics` on boot `8bc50953` (booted at
07:31 UTC), deployed AQ Server revision
`0986379548e0512337108c1692f4420bfcf04a1b`. Task `76c5dc41` comment
`156bd094` reports 200 of 286 retained warnings, zero errors, and no
`main sync deferred`, `source_git_operation_failed` or `repo.retain_ref`
match in the returned slice. The diagnostic ring is per boot. The check
establishes absence in that slice and yielded no operation UUID to look up.

## Collection trigger

Keep the activation hold pending the #752 rollout. Global can check the
already-running server with read-only `server.status` and
`platform.diagnostics`. On a boot confirmed to contain #759, monitor
`server_log.lines` for target `aq_delivery::main_sync::follower` across
ordinary main-sync passes. The trigger is the next `main sync deferred`
warning with reason `source_git_operation_failed`. The
default-branch follow loop runs that pass for enabled, bound named-ref
projects in the delivery allowlist when the profiled runtime is configured
and no task allowlist is set. It sleeps for `main_sync_interval_ms` after each
pass (60 seconds by default).

1. Record the warning's UTC time, AQ boot and deployed commit, project ID,
   operation UUID, `git_error_code` and `git_operation_state`. Record absent
   fields as absent. Accept a code only if it matches `[a-z0-9_]{1,64}`.
   The warning also omits codes that fail this filter. The recognized states
   are `pending`, `complete` and `failed`.
2. Ask the aq-git owner through global to resolve the repository and binding
   generation at that time. Use the original UUID as `target_operation_id`
   for the read-only aq-git `operation.show` lookup under that binding.
   Confirm the matched operation is `repo.retain_ref`. Record the aq-git
   runtime revision or image digest and the bounded receipt fields. Record
   the journal state with its lookup time and the response state with the
   deferral. If no entry is available, record the lookup outcome and request
   the original bounded response evidence.
3. Record a later match with its own UTC time, boot and revisions. Attribute
   it to December 11 only if an original incident-side UUID and response or
   journal evidence match. Keep raw responses, log lines, adapter messages,
   details, remote URLs and credentials out of the retained diagnostics.

AQ queued this read-only evidence request to global as message
`e98af617-cee7-452f-b1dd-109e91f38e71` on 2026-12-14. Owner acceptance and a
production receipt are still unconfirmed.

## Local verification

`cargo test -p aq-delivery --locked --lib main_sync::` passed all seven tests
on the supplied source revision `0986379548e0512337108c1692f4420bfcf04a1b`.
The Unix-socket fixture answers with `overloaded`, then with
`binding_changed` and state `failed`. The test verifies that the retry uses
the exact request, checks the warning's reason, code and state, and verifies
that the adapter message and details stay out of it. The fixture's refusal
was injected locally. The December 11 error code and operation state remain
unknown.
