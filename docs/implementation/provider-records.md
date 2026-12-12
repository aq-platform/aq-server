# Provider records (spec 0022 §2)

Provider-record commands from §2 of [spec 0022](../specs/0022-provider-records-and-harness-bundles.md),
behind the compile-time feature `provider_records` (off by default; it turns
on `aq-command-registry/provider_records`). Slice 1 is
[harness-catalog-vendoring.md](harness-catalog-vendoring.md).

## What a record is

One row in `provider_records` (migration 0276) per provider account:
provider id, a catalog credential kind, account and endpoint references,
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
32) and `max_machines` (default 64, at most 256). Both are owner-write Settings
under `global.provider_limits`. `global.rate_cards` owns the accounting card
revisions (`cards`); existing configured cards are imported once into the database.
Settings writes validate, journal and replay through the existing Settings service.
Rate cards refresh locally after a Settings save and on other processes at their
next registry fence. An `"all"` local endpoint only admits machines that have
an address in `local_endpoints`.

## Not in this slice

- `provider.login.import`, the config cutover (import of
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
  `--features provider_records`. One test needs no database: every generated
  adapter passes the server's result-startup opt-in and its qualification
  passes the inventory match. The rest use the test database: add and replay,
  a second server view that applies the record at its fence, remove and
  masking, membership synchronization, owner Settings, machine scope, local endpoints and refusals.
