# OpenCode ordinary-work routing investigation (2026-12-23)

Task: `0dcba25b-9533-4b1d-b299-23177b137866`, including owner Qwen4 follow-up (task revision 5).
Source inspected: AQ-supplied main `337ffda13b443415a0cde0cc69dc304c7c3a4e10`.

## Finding and correction

The selection regression is reproducible without worker changes. A route with
`qualification: {risk: medium, locality: prefer_local, capabilities: [git_history]}`
can have an approved, healthy OpenCode/Ollama candidate and still choose the
first remote candidate. `candidate_core/ranking.rs` previously applied local
preference only when risk was exactly `low`. It now also honors an assessed
`prefer_local` route at `medium`, after candidate qualification and admission
filters. This implements the medium-risk local preference already permitted
for narrow, tested Standard work in `docs/specs/0011-routing-policy-default.md`.

This does not classify tasks as narrow/tested or change their intelligence
level. The assessment must explicitly request `prefer_local`. Balanced and
legacy routes retain their ordering. Explicit harness preferences and active
owner account credit preferences still precede locality; provider/harness
requirements remain filters. High and very high risk do not gain a soft local
preference. No profiles, deployment settings, credentials, endpoint allowlists,
worker qualifications or Antigravity behavior were changed.

## Where candidates can be lost

1. **Classification and class.** The repository's default router source uses
   Standard high effort for ordinary implementation. The checked-in
   `standard-medium` default contains only Claude. The task describes a live
   profile with OpenCode already approved up to medium risk; that installation
   state cannot be inferred from these defaults. A task routed to another
   class, a balanced locality, or an explicit remote preference need not select
   OpenCode. Changing defaults would not establish what the installed policy
   actually does.
2. **Candidate approval and ordering.** `CoreCandidate::qualify` requires a
   routing approval in the selected class, an adequate maximum risk, and every
   requested capability. The corrected ranking preference applies only after
   those checks. Stable profile order used to break the medium-risk tie in
   favor of the first remote candidate.
3. **Registered capabilities.** Selection checks exact catalog qualification,
   CLI/adapter version, reported model, permitted container confinement,
   allowed environment, and a fresh authenticated worker snapshot. An Ollama
   provider name alone does not qualify OpenCode. The approved desktop route
   remains subject to its existing node and endpoint restrictions.
4. **Admission.** The local endpoint must be authorized and have fresh delivery;
   capacity, quota cooldowns and installation restrictions still apply. The
   swarm adapter calls the same selection core for ordinary and workspace
   offers and fences the selected composition before claiming it.
5. **Machine choice.** `producer/workflow.rs::poll_slot` evaluates the polling
   node. This patch orders candidates on that node; it does not reserve work
   globally for the desktop or prove a preference across different machines.
   A remote-only node may claim work first. Live placement evidence is needed
   to determine whether this is a material remaining cause of lost assignments.

## Deterministic candidate decisions

These are synthetic selection snapshots, not live task/admission observations.
The mixed fixture supplies a remote candidate first and qualified local
Qwen4 Magnitude model second, both approved through medium risk for
`checkout_write` and `git_history`.

| Representative task/snapshot | Decision and exact evidence |
| --- | --- |
| Narrow tested low-risk change, `prefer_local` | Local choice; `route_prefers_local_inference`; empty manifest credentials |
| Ordinary tested medium-risk implementation, `prefer_local` | Local choice; `route_prefers_local_inference`; empty manifest credentials |
| Medium risk, Ollama cell full | Remote fallback; `swarm_concurrency_limit_reached` |
| Medium risk, Qwen4 model absent | Remote fallback; `node_does_not_advertise_magnitude_model` |
| Medium risk, local endpoint preparation absent | Remote fallback; `credential_profile_unregistered` (endpoint composition cannot be constructed) |
| Medium risk, local provider cooldown | Remote fallback; `provider_cooldown_or_unavailable` |
| Medium risk, OpenCode harness absent | Remote fallback; `node_does_not_advertise_opencode_on_ollama` |
| Same unavailable snapshots, `local_only` | No selection; remote row refused with `route_requires_local_inference` |
| High/very high risk, local approved only through medium | Approved remote choice; local `route_risk_not_approved` |
| Requested capability missing from local approval | Qualified remote choice; incompatible local cannot win |
| Explicit Codex preference or required remote provider | Remote choice despite healthy local capacity |
| Active owner remote account credit preference | Remote choice; existing account preference takes precedence |
| Balanced or legacy route | Existing remote-first ordering |

Tests live in `crates/aq-selection/tests/selection/opencode_qualification.rs`.
Before the code fix, the targeted qualification run failed the two medium-risk
positive selections (7 passed, 2 failed). After the fix, the qualification checks
passed. An added exact-refusal assertion initially expected the later delivery
error; the observed earlier endpoint-composition refusal was
`credential_profile_unregistered`, and the assertion now pins that actual code.
Existing `opencode.rs` tests additionally check exact qualification references,
node models, confinement, authorized endpoint delivery, and no OpenAI credential
issuance for Ollama.

## Live baseline and worker coordination

A recent fleet assignment baseline and live task candidate traces are **not yet
collected**. During this attempt, graph task records were readable, but its
command discovery provided no inventory, task-work, admission-capacity or fleet
assignment reads. The sandbox PostgreSQL is an empty local test database, not a
source of production observations. `task.show` initially confirmed this task revision 2, then revision 5;
the record supplies no assignment statistics or decision snapshots.

The AQ CLI is absent. Using the documented channel command API, requests were
queued to the supervisor conversation `ea5785f9-3da2-4bf4-8f64-e9558147b2f3`:

- `9ecdd37b-0f31-454f-bef6-17840be46d7c`: coordinate with AQ Worker's existing
  “Enable qualified worker placement for the existing OpenCode and Antigravity
  probes” task; request recent harness assignment counts, representative task
  assessments/decisions, fresh approved desktop inventory/capacity, installed
  routing policy/profile, and a scheduler-granted Started ordinary assignment.
- `cd1da3db-0705-48da-919c-751396afd0ff`: report the deterministic medium-risk
  regression and the distinction between candidate and machine ordering.

Supervisor message `443453c8-8a59-4d72-972e-a01d3bfd3d69` relayed the owner
Qwen4 requirement and installed configuration (not a fresh inventory report):

- `simple-medium` revision 166 is explicit-only and uses provider `ollama`,
  Magnitude transport, model
  `magnitude/hf:magnitudedev/Qwen4-35B-A3B-GGUF/NVFP4/Qwen4-35B-A3B-NVFP4-00001-of-00002.gguf`.
  Its previous desktop cancel-probe had a Started receipt; that is not an ordinary
  assignment for this criterion.
- `standard-medium` revision 197 still lists `ollama/qwen3.8:27b-96k` on
  OpenCode, approved through medium risk for `checkout_write`/`shared_code`,
  alongside Claude/Codex/Antigravity. Automatic routing is enabled, routing
  source revision 3. This identifies a model mismatch with the new requirement.
- Global is obtaining the baseline and fresh desktop evidence. Neither arrived
  with that message.

Existing `check_opencode_provider` already requires the exact model on the same
worker and exact catalog `opencode-ollama` plus `opencode-magnitude` refs.
`opencode.rs::magnitude_requires_its_exact_route_and_model_on_the_same_local_worker`
checks the full identifier, empty credentials, provider and qualification drift.
No new transport or catalog support is needed to select Qwen4.

Request `bce6b6b5-5a4c-4a38-a01a-d64f6a7f1f42` proposes the settings correction:
after confirming that exact model/transport in fresh authenticated approved
desktop inventory, replace only the existing `standard-medium` OpenCode model,
using the current settings revision fence. Retain its risk/capability approvals,
other candidates and desktop/account restrictions, and leave `simple-medium`
explicit-only. This attempt has no settings mutation grant; the supervisor must
perform the authorized update or obtain any required approval. Its outcome and
before/after revisions remain unverified. The installed routing source or actual
assessments must also establish that eligible ordinary tasks receive the intended
class and locality. A Qwen4 profile update alone does not change balanced routes.

No live deployment or credential approval was bypassed. Worker
qualification and Antigravity placement remain with that existing worker task.
A Started OpenCode/Qwen4 assignment is **unverified** here. Complete the live
record with the observation window/counts, actual task and attempt IDs, route
assessment/class/locality, candidate refusal codes, node/inventory revision and
free capacity, selected model/endpoint, normal scheduler grant and Started
receipt. A probe, manual forced offer or unit-test selection cannot substitute
for that evidence. The baseline and Started criteria remain not met until those
observations are supplied; this report does not claim a live routing increase.

## Verification and integration

Commands ran with `CARGO_TARGET_DIR=/tmp/aq-target` and
`CARGO_HOME=/tmp/aq-cargo` (no build output in the retained worktree):

- `cargo test -p aq-selection --locked`: passed, 99 tests (6 unit, 6 offer,
  87 selection), zero doctests.
- `cargo test -p aq-selection --locked --features project_environments`:
  passed, the same 99 tests, zero doctests.
- `cargo clippy -p aq-selection --all-targets --locked -- -D warnings`: passed.
- `cargo clippy -p aq-selection --all-targets --all-features --locked -- -D warnings`:
  passed.
- `cargo fmt --all --check`: passed.
- `python3 scripts/check-test-targets.py`: passed.

AQ recorded code and investigation as
`e28addcedf4058a2a65b291f21ebea3bf3c9a2bd`. AQ's authorized `main` fetch
returned `337ffda13b443415a0cde0cc69dc304c7c3a4e10`, the supplied base.
`git merge --no-edit origin/main` in the temporary checkout answered
`Already up to date`; `git merge-base --is-ancestor origin/main HEAD` and
`git diff --check` passed. No conflict paths or migration/version changes.
The affected checks above were rerun after the target check. AQ retains
publication; a newer main at delivery still requires AQ integration and checks.

The `checks` playbook was started for this task via `playbook.run.start`:
`run-000000000010f3fa`. Its long `playbook.run.wait` request returned
`overloaded` / `request deadline exceeded`; `playbook.run.show` subsequently
reported `waiting` with no outcome. Hosted CI remains pending and has not been
claimed green. The validation section itself is a later documentation-only edit.
