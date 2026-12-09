# Worker parser drift and refused observations

The worker's observation engine (aq-worker `crates/aq-observation-engine`)
stamps every event with a parser reference: an id, `0.0.1-engine`, and a
SHA-256 digest of the format module (`src/formats/<harness>.rs`) followed by
`normalize.rs`, `framing.rs`, `json.rs` and `rows.rs`. Any edit to one of
those five files changes the digest. The server admits an enrolled source's
records only when its accounting catalog lists that exact reference
(`[[intelligence.accounting.sources]]`, `parsers[].parser` and
`category_claim`). Otherwise it records one terminal `parser` row in
`observation_source_refusals` for the source generation and drops that
generation's records. The session then has an enrolled source and no accepted
event. That silence does not show whether the job stopped.

## The 2026-12-06 Codex drift

| Harness | Catalog (`vault.production.example`) | Worker computes | State |
| --- | --- | --- | --- |
| claude | `claude-v1-9a9b8e8` `9288a6738990e4f9…` | `9288a6738990e4f9…` | authorized |
| codex | `codex-rollout-67f0994` `feadbbde6a051b5f…` | `cc88934723d19e09…` | refused (`parser`) |

The hosted workers aq-worker `2052f6f5` and `661f58e7`, and the pinned
candidate `e192de5c` (0.5.1, `vendor/worker-candidate.json`), all compute
`cc88934723d19e09123b50bb5325f2b2cdb5bfbdd2cb8c306273e0292d066de3`. Over ten
hours of the hosted sample, 18 of 23 completed Codex attempts with sources had
a parser refusal, and none of 21 Claude attempts did.

The release's `artifacts/capabilities.json` lists the same digest. Its
`fixture_provenance` is `synthetic; no actual selected CLI qualification`, and
`selected_released_cli_qualified` is false. The artifact therefore names the
parser, but it does not qualify the parser against a real CLI. A digest is
added to the catalog only after the qualification below.

## 1. Check before deploying a worker or changing the catalog

Run this on the operator host, against the server's effective `config.toml`.
The file stays on that host; the check only reads it:

```sh
python3 scripts/check-observation-parsers.py --config "$AQ_VAULT_DIR/config.toml" check
```

The check reads the immutable worker release selected for deployment.
`--manifest` defaults to `vendor/worker-candidate.json`. It verifies the
archive's SHA-256 against the manifest, then recomputes each harness's parser
digest from the release's own source files. If the release's
`capabilities.json` disagrees with that computation, the check fails. The
check also fails closed when the digest derivation in `normalize.rs` changes
shape. For a hosted revision that is not the pinned candidate, write a
manifest next to a `git archive --format=tar.gz` of that aq-worker revision,
with the fields `archive`, `archive_sha256` and `source_revision` (the full
40-character SHA).

It covers `claude` and `codex` and prints one JSON report. Each harness gets
one of these statuses:

- `authorized`: the catalog lists the worker's exact reference.
- `parser_drift`: the catalog does not list the reference. Sessions on this
  harness will be refused. `drift` names the two digests.
- `category_claim`: the parser is listed, but with another category claim.
  The server would not account the parser's usage.
- `no_source`: the harness has no catalog source.

The exit status is 0 only when every harness is `authorized`. Do not roll out
a worker release whose check exits 1. Either keep the current worker or carry
out steps 2 to 4 first.

## 2. Qualify the new parser against the selected real CLI

Record a qualification as a JSON file on the operator host:

```json
{
  "schema_version": 1,
  "harness": "codex",
  "parser": {"id": "codex-rollout-67f0994", "version": "0.0.1-engine",
             "digest": "cc88934723d19e09123b50bb5325f2b2cdb5bfbdd2cb8c306273e0292d066de3"},
  "worker_source_revision": "<the release's 40-character revision>",
  "cli": {"name": "codex", "version": "<the qualified_harnesses cli_version>"},
  "transcript": {"path": "rollout.jsonl", "sha256": "<sha256 of that file>"},
  "model_attribution": {"models": ["<each model the transcript names>"], "verified": true},
  "counter_semantics": {"counter_basis": "native_cumulative", "verified": true},
  "missing_values": {"absent_fields": "unknown_never_zero", "verified": true},
  "qualified_by": "<operator>",
  "qualified_at": "<date>"
}
```

The transcript is a rollout file that the selected Codex CLI wrote. Run that
CLI with a disposable prompt and keep the file only on the host. Before
recording `verified: true`, run the release's engine over the transcript and
compare its events with the transcript:

- Model attribution: each usage event names the model of its turn.
- Counter semantics: the totals are cumulative, unchanged totals are
  suppressed, and the deltas match `token_count`.
- Missing values: absent fields are `unknown`, never `0`.

Then run:

```sh
python3 scripts/check-observation-parsers.py --config "$AQ_VAULT_DIR/config.toml" \
  authorize --qualification /path/on/host/qualification.json
```

The check refuses the record in any of these cases:

- It names a digest that the selected release does not compute. Unrelated
  digests and the legacy `feadbbde…` digest are refused.
- It was made for another worker revision.
- Its CLI version is not the one `cli_version` of that harness in the
  effective `[[intelligence.qualified_harnesses]]`.
- The transcript's digest differs from the record, or the transcript was
  written by another CLI version. A synthetic fixture has no matching
  `session_meta.cli_version`, so it is refused.
- Its models differ from the transcript's models.
- Its counter basis or missing-value policy differs from the release's
  capability artifact.
- The transcript has no usage counters for the claimed basis.

A record that passes prints the change. The change is not written anywhere.

## 3. The catalog change and its rollback

For the Codex drift, the change to the server's `config.toml` affects one
line: `parsers` of the `provider = "openai"`, `harness = "codex"` source.

Before (and the rollback):

```toml
parsers = [{ parser = { id = "codex-rollout-67f0994", version = "0.0.1-engine", digest = "feadbbde6a051b5f839c6592b92f3fdf04b42a609a2beb14aef2e832f5373b22" }, category_claim = { id = "codex-rollout-67f0994", version = "0.0.1-engine", digest = "feadbbde6a051b5f839c6592b92f3fdf04b42a609a2beb14aef2e832f5373b22" }, priority = 1 }]
```

After:

```toml
parsers = [{ parser = { id = "codex-rollout-67f0994", version = "0.0.1-engine", digest = "feadbbde6a051b5f839c6592b92f3fdf04b42a609a2beb14aef2e832f5373b22" }, category_claim = { id = "codex-rollout-67f0994", version = "0.0.1-engine", digest = "feadbbde6a051b5f839c6592b92f3fdf04b42a609a2beb14aef2e832f5373b22" }, priority = 1 }, { parser = { id = "codex-rollout-67f0994", version = "0.0.1-engine", digest = "cc88934723d19e09123b50bb5325f2b2cdb5bfbdd2cb8c306273e0292d066de3" }, category_claim = { id = "codex-rollout-67f0994", version = "0.0.1-engine", digest = "cc88934723d19e09123b50bb5325f2b2cdb5bfbdd2cb8c306273e0292d066de3" }, priority = 1 }]
```

How the change works:

- **Versioning.** `authorize` prints a `change_id`, which is a digest of the
  before line, the after line and the qualification record. Keep the
  `change_id`, the worker revision and the record's SHA-256 with the host's
  change log. The catalog is not part of the registry digest, so the change
  needs a server restart, not a higher `revision`. After the restart the
  server derives a different source digest. Each running attempt then enrolls
  the next source generation, and its predecessor is revoked.
- **Historical attribution.** The legacy entry stays, so events stamped
  `feadbbde…` still resolve to the same policy. Source generations are
  immutable: `observation_sources` and `observation_source_refusals` rows are
  never updated, and a refused generation stays refused.
- **Priority.** The new entry takes the legacy entry's priority, so a replay
  that either parser reads produces identical facts. The ledger deduplicates
  those facts and does not count them twice.
- **Other parsers.** A parser that matches neither entry is still refused
  with reason `parser`.
- **Scope.** Change only the operator host's `config.toml`. Do not copy the
  new digest into `vault.production.example` or `scripts/ms1-profiled.py`
  until a fresh run is verified (step 4).

To roll back, restore the before line and restart the server. Generations
enrolled under the new catalog keep their accepted events. New sessions
enroll under the restored catalog, and their `cc889…` records are refused
again.

## 4. Verify fresh accepted observations

After the restart, run one fresh end-to-end Codex task on a worker of the
checked release. Then save that attempt's `session.events` pages, for example
with `aq run session.events` (the `GET /api/observations/sessions/{attempt}/events` route; follow `next_after`), on the operator host, and run:

```sh
python3 scripts/check-observation-parsers.py --config "$AQ_VAULT_DIR/config.toml" \
  verify-fresh --harness codex --after-ms <restart time in ms> \
  --events /path/on/host/events-1.json [--events ...]
```

The check first requires the effective catalog to authorize the release's
parser. It then requires, at or after `--after-ms`, events under the release's
parser and at least one usage event. Each usage event must have:

- a model;
- the qualified counter basis (`cumulative` for Codex, `per_call` for
  Claude);
- every unknown counter with a reason;
- a `contribution_recorded` or `not_charged` accounting mark.

Any problem exits 1 with the text `roll back the catalog change`. The check
proves that observations are admitted. It does not prove that the totals are
correct: a rollout that claims correct cumulative totals also needs AQ Server
task b8a74408 and its protected tests.

## 5. Recognize a refused session

The supervisor digest reports an attempt whose newest source generation has a
refusal as an **observation gap**, with the cause
`observation_refused: <reason>`. The finding names the node sequence and the
time of the refusal, and says that whether the session still runs is unknown.
The digest does not list the attempt under "Tasks without progress". A
`parser` refusal also points to this page. The stall ladder already treats a
refused source as "observations unavailable" and does not stop the session.
This finding uses the same no-progress threshold as the stall finding it
replaces. Check the session's own result or terminal for whether it is still
working.

## 6. A Codex session with no observation source at all (2026-12-09)

The failure in sections 1 to 5 has an enrolled source and a `parser`
refusal. Task a4c7e2b9 found a second failure, which happens one step
earlier. The Codex attempts on node 863c386e report `no_observation_source`,
and the worker logs `no observation store or catalog entry` at info level.
The worker logs that line only when the launch's `manifest.modules` has no
`aq.observation-source/v1/...` module (aq-worker
`aq_observation_store::node::SourceSpec::of_launch` returns `None`). The
observation store itself is present: Claude attempts on the same node use it.
The server appends that module in one place,
`crates/aq-server/src/profiled_execution/producer/build.rs`. It does so only
when `accounting.source(provider, harness)` finds an entry for the selected
pair, and the pair must match exactly. Enrollment
(`observations::catalog::owner_source`) uses the same lookup. So the
effective server catalog has no `[[intelligence.accounting.sources]]` entry
for `provider = "openai"`, `harness = "codex"`. Either the entry is missing,
or it names another provider or harness string. The case "the entry exists
and lists another digest" would instead enroll the source and record a
`parser` refusal. That is section 5's state, not this one.

How it is surfaced now:

- At startup the server logs a warning for each qualified harness without a
  source for the pair the worker stamps (`claude`/`anthropic`,
  `codex`/`openai`), naming that pair.
- Each launch that carries no observation source logs a warning with the
  attempt, provider and harness. Both warnings appear in
  `platform.diagnostics`.
- `intelligence.registry.show` returns `observation_catalog`: every source's
  provider, harness and reference, the parser references it authorizes, and
  the same warnings. A supervisor can compare those digests with the
  deployed worker's `capabilities.json` without reading the host's
  `config.toml`.

Deploy steps (operator host):

1. Read `observation_catalog` from `intelligence.registry.show`, or the
   startup warnings. Confirm that no source has `provider = "openai"` and
   `harness = "codex"`.
2. Get the parser reference the deployed worker stamps on Codex records,
   `{id, version, digest}`. It is in its
   `crates/aq-observation-engine/artifacts/capabilities.json` (harness
   `codex`). Then run step 1 of this page with `--manifest` for that worker
   revision. The hosted worker of task a4c7e2b9 reports a digest that starts
   `a6855e88`. The repository does not hold that revision, so take the full
   64-hex value from the worker itself.
3. Add or fix the `openai`/`codex` source in the host's `config.toml`, as in
   section 3. Use the example's `reference`
   (`aq.accounting.source/openai-codex`), or keep the one the host already
   has, so that the source identity stays stable. List the worker's digest in `parsers` and
   `category_claim`, next to the entries you keep for historical
   attribution. Qualify the digest first (section 2).
4. Restart the server. The catalog is not part of the registry digest, so
   the restart is what applies the change.
5. Run one fresh Codex task. Its session must show an observation source
   (no `no_observation_source`), and the worker must not log the info line.
   Then check accepted events as in section 4.

The server-side regression tests are in
`crates/aq-server/tests/it_access/observations/accounting/codex_catalog.rs`.
The first test runs this repository's example `openai`/`codex` entry through
the same path as production: the launch module, the source the worker
derives from it, enrollment, and ingestion of the records a codex-cli
0.166.0 rollout turn yields. Records under each listed parser are accepted.
The second test covers the two failures: without the entry nothing is
enrolled, and with an unlisted digest the source is refused `parser`.
