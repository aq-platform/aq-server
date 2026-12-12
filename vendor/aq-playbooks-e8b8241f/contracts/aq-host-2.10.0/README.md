# AQ host catalog 2.10.0

Builds on 2.9.0. Every command and event adds the registration marker
`project:<uuid>` beside `project`, and advances to version 2.10.0. Payloads,
capabilities and other contract fields are unchanged. Earlier catalogs are frozen.
The manifest fingerprints the version and registry using canonical model JSON.

With the off-by-default `scoped_playbooks` Cargo feature enabled, concrete scopes
may name a project UUID (8-4-4-4-12 hexadecimal digits). Empty and malformed UUIDs
are refused with `invalid_scope`. The marker belongs only in contract scope sets,
never in an event or activation. `project` remains valid. Destination selection,
trigger indexing, waits and dependencies compare concrete strings exactly, with
no case normalization, cross-project matching or fallback to legacy `project`.

The CLI forwards the feature to the compiler, model, runner, simulation and
Postgres adapter. Postgres stores concrete scope strings without conversion.
With the feature disabled the previous behavior and catalog defaults remain.
`notes.json` provides these scope rules with each contract's authoring notes.
