# Provider records (spec 0022 §2)

Provider-record commands from §2 of [spec 0022](../specs/0022-provider-records-and-harness-bundles.md),
behind the compile-time feature `provider_records` (off by default; it turns
on `aq-command-registry/provider_records`). Slice 1 is
[harness-catalog-vendoring.md](harness-catalog-vendoring.md).

## What a record is

Each provider account has one row in `provider_records` with its provider id,
a catalog credential kind, account and endpoint references,
machines (`"all"` or a list of node ids), an optional shared login or key
file on the server host (`source_file`), and for a credential-free local
endpoint (`credential_kind = "none"`) a host and port per machine. The
crate `aq-provider-records` validates a record against the vendored harness
catalog: some catalog route must take (provider, credential kind), a local
endpoint must be loopback or link-local and needs no file, and every listed
machine of a local endpoint has its address.

Records are never deleted. `provider.remove` disables one.

## What is generated

`aq_provider_records::generate` is a pure function of the records, the
startup configuration and the catalog:

- **Credential.** One per record, profile `aq.provider-record/<record id>`
  version 1, registry revision 1, machine scope from `machines`
  (`allowed_node_ids`, or `allow_enrolled_nodes` for `"all"`). A record with
  `source_file` uses `server_material_v1` delivery. A local endpoint is
  provisionable without a file.
- **Composite adapter definition and harness qualification** for every
  catalog harness that some record routes (an enabled harness), in every
  (environment, runtime) whose docker-local composite adapter the startup
  configuration already qualifies. The adapter body is that composite's body
  with the catalog's result profile and recipe. A harness that the
  configuration already qualifies in an environment and runtime is not generated again.
- **Accounting source** for each (provider, harness) of a record, from the
  catalog's observation source and parser, unless one is configured.

A generated artifact's version is `g-<sha256 of its bytes>`, so changed
content always gets a new version and an (id, version) never names two
bodies (`store::retain` refuses other bytes under a stored version).
Generated bodies are kept in `provider_generated_definitions`.

`compose` adds the generated parts to the startup `[intelligence]` section.
The composed revision is the configured one plus the number of records, so
each added record installs a higher revision.

## Antigravity observations

For Google/Antigravity, the generated source keeps the catalog's original
`aq-observation` parser and its source descriptor. The server also lists
the two reviewed `aq-observation-engine` identities for the exact 1.5.25
CLI binary and catalog entry. Worker releases 61d4371b and 16ac98e9 share
one identity. Release 2c8b835b has another because its shared normalizer
changed. Registration alone grants no parser authority.

The worker's pinned CLI replay in
`crates/aq-observation/tests/normalizers/antigravity.rs` checks 27 recorded
streams against a loopback provider. Fixture F23 reports 276 input tokens
and 1024 separate cache reads. Its 56 output tokens already include 50
thinking tokens. The layout descriptor covers these overlap flags. Each
parser has priority 1 and its own category claim. Usage stays partial.

Before adding an engine identity, verify the exact release archive against
its capability artifact, replay the selected CLI fixtures and check the
proposed catalog with `scripts/check-observation-parsers.py`. After a
server rollout, verify the effective observation catalog and accepted
events from a new attempt. Existing generations retain their authority.
On installations using the provider-records cutover, configured sources
come from the imported base and take precedence over generated entries.

## Applying without a restart

The server keeps a live view (`Config::provider_records`), rebuilt from the
stored records whenever they differ from the ones it was built from:

- at start (`run`),
- at every registry fence (`intelligence::registry::current`, so every
  admission, renewal and inventory recheck) and at `/api/intelligence/register`,
- after `provider.add` commits.

`AppState::intelligence()` answers the live registry (the startup one when
there are no records). Admission, inventory, offer composition and accounting read this live view. The registry digest is computed from the composed registry, so a
record added by this or another server process is installed by
`provider.add` and accepted at the next fence.

Generated definitions are found beside the configured `definition_bodies`
(`definitions::with_generated`): result startup, offer composition and
definition retention read both. With `project_environments` on, spec 0017's
boot catalog still holds the configured bodies only; offer composition falls
back to the generated ones.

Selection: a record's credential is in the pool exactly when its record is
enabled (`provider_records::mask`, after Settings › Providers membership).
Settings membership and record enablement share one control: adding the first
enabled record includes its provider, removing the last excludes it, and a
Settings membership change enables or disables that provider's records. Saving
unchanged membership preserves individual account removals. A reserved
attempt keeps its frozen view, so `provider.remove` stops new starts only, and
the registry keeps the credential so renewals still find it.

## Commands (owner)

| Command | Route |
| --- | --- |
| `provider.add` | `POST /api/provider-records` |
| `provider.remove` | `POST /api/provider-records/remove` |
| `provider.list` | `GET /api/provider-records` |
| `provider.show` | `GET /api/provider-records/{record_id}` |

Writes replay by `(actor, operation_id)` and take the registry install lock
(advisory lock 712009). Adding the same account and endpoint again enables
the disabled record; with other settings it is refused.

Limits: `provider_record_settings` holds `max_records` (default 16, at most
32), `max_machines` (default 64, at most 256), and `login_max_bytes`
(default and maximum 65536). These are owner-write Settings
under `global.provider_limits`. `global.rate_cards` owns the accounting card
revisions (`cards`); existing configured cards are imported once into the database.
Settings writes validate, journal and replay through the existing Settings service.
Rate cards refresh locally after a Settings save and on other processes at their
next registry fence. An `"all"` local endpoint only admits machines that have
an address in `local_endpoints`.

## Sign-in state

Contract `provider-sign-in-1` (`aq_login_store::sign_in`). `provider.list`
gives each record a `sign_in` object and `provider.show` gives one for the
record. Both answers also carry `server_time_ms` (the server clock, Unix ms),
`sign_in_fresh_for_ms` (1800000) and `sign_in_contract`.
`provider.login.import` answers the record's `sign_in` after it probes the
imported login. Its stored receipt still holds only record ID, provider and
version. `provider.accounts` carries the same object on each profile and
account (see [worker-login-delivery.md](../operations/worker-login-delivery.md)).

```json
{"state": "verified", "reason": null, "evidence_at_ms": 1766580000000,
 "fresh_until_ms": 1766581800000}
```

| `state` | `reason` | Meaning |
| --- | --- | --- |
| `verified` | null | A read-only provider probe accepted the record's newest stored login at `evidence_at_ms`. Holds until `fresh_until_ms`. |
| `needs_reload` | `refresh_token_reused`, `invalid_grant` | The provider refused the newest stored login at `evidence_at_ms` (a probe answer or `provider.credential.report_rejection`). Not selected. A newer login (import or reload) clears it. `fresh_until_ms` is null because a refusal does not expire. |
| `unknown` | `evidence_stale` | Acceptance at `evidence_at_ms` is older than the bound (`fresh_until_ms` has passed). |
| `unknown` | `not_validated` | The newest login has not been accepted yet: it was never probed, or the probe got no answer (transport failure, or a provider status that is not a refusal). |
| `unknown` | `no_live_probe` | The provider has no qualified read-only probe (Google). Only the login's format is checked. |
| `unknown` | `no_login` | No login is stored: an upload-only record before its first import, or a source file that was missing at startup. |
| `unknown` | `not_a_login` | An API key or credential-free local endpoint. These have no sign-in. |

The server applies the bound when it answers. A client that keeps an answer
should treat `verified` as `unknown` once `fresh_until_ms` is not after its
own estimate of the server time, which is the client's clock adjusted by the
skew observed against `server_time_ms`.

Evidence sources:

- An import is probed right away when its record has no current evidence.
  Every new version starts without evidence, so a replay with the same
  `operation_id` does not probe again.
- `provider.credential.reload`, and the 60-second source adoption for Codex
  and Google, probe the source file before it is adopted.
- The same 60-second timer re-probes every enabled subscription login that
  has a live probe and a stored login (an import, a refreshed version or the
  startup source file) once its evidence is 10 minutes old. A refused login
  is not probed again.
- A probe is a read-only authenticated GET of the provider's usage endpoint
  (Codex `https://chatgpt.com/backend-api/wham/usage`, also with an OpenCode
  ChatGPT login, and Claude `https://api.anthropic.com/api/oauth/usage`). It
  never refreshes a token. The network call holds no lock, and its answer is
  recorded only while the probed login is still the newest version.
- An operator version (import or reload) deletes the older login's
  acceptance. A node's refresh write-back keeps it, because it renews the
  same login.
- `provider.credential.report_rejection` marks a login imported without a
  source file, as it marks one with a `source_file`.

Nothing in these answers, the evidence tables (`credential_login_validations`,
`credential_login_states`) or the logs holds login bytes, paths, fingerprints
or provider response text.

## Not in this slice

- The config cutover (import of
  `[[intelligence.credentials]]` and `[[intelligence.qualified_harnesses]]`
  at start, then refusal).
- A login file that appears or changes after `provider.add` changes the
  record credential's private fingerprint at the same registry revision. The
  next install refuses that as an unannounced rotation, as it refuses a
  changed configured `secret_file`. Store the login before adding the record.
- Internal work and `aq-server import-login` still read the startup registry.

## Tests

- `cargo test -p aq-provider-records`: catalog validation, generation for
  every harness, the identity rule, machine scope, local endpoints, limits.
- `it_access`, module `intelligence::provider_records`, with
  `--features provider_records`. `intelligence::provider_records::sign_in`
  covers sign-in state for imported and file logins (verified, refused,
  unanswered and stale), and checks that no login material appears in
  answers, logs or tables. Two tests need no database: upload-only lineage and default store checks, and every generated
  adapter passes the server's result-startup opt-in and its qualification
  passes the inventory match. The rest use the test database: add and replay,
  a second server view that applies the record at its fence, remove and
  masking, membership synchronization, owner Settings, machine scope, local endpoints and refusals.

### Import a login from the owner's machine

With `provider_records` enabled on the server, sign in using the provider's own
CLI, then upload its file from the machine where that CLI runs:

```sh
aq provider login import google --file ~/.gemini/antigravity-cli/antigravity-oauth-token
```

The registered command is `provider.login.import`. It accepts `provider`, the
UTF-8 file contents as `login`, an `operation_id`, and optionally `record_id`.
Use `--record-id` when several enabled subscription records share a provider.
Use `--operation-id` with the same file to replay an uncertain import safely.
The command is restricted to the owner, including refusal through the supervisor
owner bridge. The dashboard does not upload login bytes.

Imports use the existing operator login lineage: each new operation appends the
next version, supersedes leases from older versions, and wins over node
write-backs. Receipts contain only record ID, provider and version; operation
journals retain a request digest and that receipt. Format failures and account
mismatches return fixed errors. Codex and Google imports must match the account
of the existing login, when one exists. The first import establishes the account
for a record without a source file. Claude tokens retain the existing trimming
and format checks.

A subscription record without a server-host source file has a stable upload-only
lineage. Selection masks it until the first import. Stored bytes remain in the
existing owner-only material store, with no additional source copy. When no
`material_store` is configured, records use `provider-logins` under the server
state root. Records with
shared source files retain the existing 60-second adoption and worker write-back
behavior. `global.provider_limits.login_max_bytes` sets the upload size limit
(default and maximum 65536 bytes); the transport envelope allows for JSON
escaping. Migration 0276 adds that setting.
