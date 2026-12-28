# Held-slot identity wire contract

Worker-machine schema 1 reports retain `slot_availability.node_id`, `boot_id`, `observed_at_ms` and `unavailable`. Every `unavailable[]` entry retains `slot`, `code` (the allowlisted hold code) and `since_ms` (the supervisor's observed hold onset), and adds a required emitted `identity` object:

{"status":"known","attempt_id":"<UUID>","assignment_generation":1,"boot_id":"<UUID>"}

The UUIDs are non-nil and `assignment_generation` is a positive u64. `identity.boot_id` is the sealed journal's originating worker session, including holds surviving restart. It can differ from the report envelope's `boot_id`, which is the reporting worker's current session. Never substitute the envelope boot or infer identity from attempt activity or a historical slot occupant.

If the worker cannot validate the binding, it still lists the slot with:

{"status":"unknown","missing_evidence":"journal_missing"}

Unknown has no empty or guessed identity fields. `missing_evidence` is a fixed, nonempty code: identity_not_observed (unenriched/legacy local history), native_template_unavailable, slot_state_unavailable, hold_unreadable, hold_absent, slot_state_changed, current_state_missing, recovery_in_progress, current_state_unavailable, journal_attempt_missing, journal_format, journal_checksum, journal_node_mismatch, journal_inconsistent, journal_missing, or journal_unreadable. Observations use bounded reads under the slot recovery lock and never write the journal, release a slot, or change retained source custody. A busy or changing slot remains listed as unknown; inspect a later report for its identity.

For a `held_slot_diagnosis_v1` request, copy `identity.attempt_id` to `expected_attempt_id`, `identity.assignment_generation` to `expected_generation`, and `identity.boot_id` to the job's `boot_id`; use the report's `node_id` and entry's `slot`. A matching identity returns `details.status = "observed"` with the existing diagnosis, which can still contain evidence gaps. A mismatched held-slot binding returns `ok = false`, `phase = "held_slot_diagnosis"`, `details.status = "assignment_mismatch"`, and `details.expected_identity` with the same known identity shape. If only a conflicting hold marker is available, the expected identity is typed unknown with its missing-evidence code. No raw marker text, local paths, credentials, or private error strings are projected. Retry a known expected identity with a new `operation_id`; the same operation replays its saved report. Existing node-enrollment refusals and available-slot stop-evidence behavior are unchanged.

## aq-server follow-up (outside this worker change)

Accept and persist `slot_availability.unavailable[].identity` in worker-machine schema 1 ingestion, including both tagged variants. Project it together with `node_id`, `slot`, `code`, `since_ms`, and the envelope reporting `boot_id` and `observed_at_ms` in a supervisor-readable node/slot read. Preserve the nested originating boot separately from the current reporting boot. Also accept and project diagnosis `details.status = "assignment_mismatch"` and its `details.expected_identity`. Existing servers with strict field/status schemas need these additions before this worker contract can be consumed. This task does not change aq-server or claim that its supervisor reads already expose the fields. Missing identity on older worker reports must be treated as unknown, never as an empty known identity or inferred from historical activity.

## Server storage and reads

The server accepts identity as an optional field in worker-machine schema 1.
Legacy entries remain absent on reads and carry no assignment evidence. Known
identity validates non-nil UUIDs and a positive u64 generation; unknown identity
accepts only the fixed codes above. The latest machine report stores the full
nested identity in JSONB, so this addition requires no database migration.

Capacity and swarm node `slots.availability.report` reads preserve the report
and its nested identities. `worker.hold_diagnosis.show` projects a mismatched
receiver receipt under `result.status` and `result.expected_identity`; its outer
status is `unavailable`. A mismatch supplies no physical stop proof. Replaying
an operation preserves the original receipt, including the identity.

## Post-stop stage receipts

Every dispatched `held_slot_diagnosis_v1` job carries
`accepted_sections: ["post_stop_v1"]`. A worker that sees it may add
`diagnosis.completion_waits` (0 to 7 entries, one per wait stage, each scoped to
the expected attempt) and `journal_attempt.report_intent_recorded` and
`journal_attempt.result_failure`. Each field is optional, typed and
allowlisted. A wrong attempt is a conflict. Any other invalid value refuses the
receipt. A receipt without these fields is stored and replayed exactly as
before. `worker.hold_diagnosis.show` projects the stored fields to the owning
project's scope, and a replay that changes them is a conflict.
