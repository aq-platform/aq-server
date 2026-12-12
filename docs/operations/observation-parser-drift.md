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

## The 2026-12-12 Codex drift on worker 05b2ca9a

Worker `05b2ca9af3b95f723471131e47a7b1be6e66d89f` stamps Codex parser
`codex-rollout-67f0994`, version `0.0.1-engine`, digest
`a6855e88540d36fff894720f6ee66abd805689fdd7b4823f5ae4d272e343e901`.
The digest changes because the Codex format now skips auxiliary
`world_state` and `token_usage_record` rows, and the shared normalizer adds
the Antigravity format. The worker's test against its recorded Codex 0.166.0
rollout verifies model attribution and cumulative deltas. Its normalizer tests
also verify missing counters and suppress repeated totals.

The production example lists this exact reference and category claim beside
the historical entry with the same priority. On the operator host, use that
worker revision's manifest and apply the exact entry that `authorize` emits
to the effective catalog. Use `check --harness codex` for the targeted check
and run the full check for all harnesses deployed from that revision. After
restart, use a fresh attempt and `verify-fresh` as below. Roll back by
removing the added entry.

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
  before text, the after text and the qualification record. Keep the
  `change_id`, the worker revision and the record's SHA-256 with the host's
  change log. The catalog is loaded at server startup. After restarting, use
  fresh attempts so their immutable offers carry the source reference and the
  worker and server start with the same source generation.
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
The digest lists the attempt under "Observation gaps". A `parser` refusal
also points to this page. The stall ladder treats a refused source as
"observations unavailable", including when a terminal peer still has contact.
This finding uses the same no-progress threshold as the stall finding it
replaces. Check the session's own result or terminal for whether it is still
working.

## 6. Claude and Codex attempts with no observation source

The worker registers both harnesses through `claude_docker::observe`. Its
`no observation store or catalog entry` log can mean either an unavailable
store or an offer without the `aq.observation-source/v1/…` module. On node
863c386e, task 6af476c6 verified that the store forwarded the Codex rollout.
Check the selected offer and the server's effective catalog for each attempt.

| Harness | Offer and enrollment lookup | Repository config evidence |
| --- | --- | --- |
| Codex 0.166.0 | `openai` / `codex` | The production example's commented source lists `feadbbde…` and `a6855e88…`. The pinned worker 0.5.1 emits `cc889347…`. |
| Claude 2.1.318 | `anthropic` / `claude` | The production example's commented source lists `9288a673…`, which matches worker 0.5.1. The historical MS1 credential-only example has no accounting source. |

Offer assembly uses `observations::catalog::offer_module`. Enrollment uses
`observations::catalog::owner_source`. Both select a catalog entry by the
exact provider and harness. An absent or misnamed entry leaves the attempt
with `observation_source=false` and `no_observation_source`. A source whose
configured parsers omit the worker's full reference can enroll, then its
observations are refused with `RefusalReason::Parser`. The server's attempt
view will show that a source was enrolled.

A correct catalog was not enough before task 0890c907. The server enrolls an
attempt's source when the attempt reports Started, and again before it
ingests a batch. Worker 0.5.1 launches through accepted preparation
(`/v1/worker/profiled-v2/proposal`, `accept`, `prepare`) and reports
`/v1/worker/profiled-v2/started`, as the `gate04-codex-*` evidence logs show.
Only the legacy `/v1/worker/profiled/started` enrolled, so such an attempt had
no source until a batch was admitted, and `attempt.activity` showed
`observation_source=false` with no progress. The phase Started route now
enrolls too. This is a different fault from the request-capacity 503s on
`/v1/terminal-relay/upload` (task e020). Those use the `TerminalOutput`
admission budget. Phase Started falls to the `General` request class plus
the phase terminal work capacity, legacy Started uses `Control`, and
observation batches use `Observation` (`crates/aq-server/src/admission.rs`).
Terminal output never writes `observation_sources`.

The server warns at startup about each qualified harness missing a source
and at launch about each selected pair missing a source. Admission warns
with the attempt ID, provider, catalog reference and rejected parser ID,
version and digest on the first parser refusal for a source generation.
`intelligence.registry.show` exposes the effective `observation_catalog`.
The live vault and deployed capability artifact for the `a6855e88…` build
are needed to confirm the two hosted attempts' effective config and digests.

Deploy on the operator host:

1. Read `observation_catalog` and run section 1 with the manifest of each
   deployed worker revision. `check` reports `no_source` for a missing exact
   pair and `parser_drift` for a missing parser reference. Get the full
   digest from the deployed worker's
   `crates/aq-observation-engine/artifacts/capabilities.json`. Use the
   verified release archive for the worker that emitted it.
2. Qualify each needed parser with section 2. For a missing source,
   `authorize` prints the full `[[intelligence.accounting.sources]]` block
   to append, including the correct provider, layout and parser reference.
   For an existing source, apply the printed replacement `parsers` line.
   For rollback, remove the new block or restore the prior line.
3. Run `check` against the edited config for both harnesses. Restart the
   server to load that config. Offers already issued keep their manifests.
4. Start one fresh attempt per harness. Confirm `observation_source=true`
   in `attempt.activity` and run section 4 for both `--harness codex` and
   `--harness claude` using accepted events from the respective attempts.

The server regressions in
`crates/aq-server/tests/it_access/observations/accounting/transcript_catalog.rs`
use the pinned worker's normalized output for synthetic CLI-shaped transcripts
in `crates/aq-server/tests/fixtures/observations`. They exercise module
selection, the authenticated batch route, source enrollment and the
persisted observations for both harnesses. They also distinguish a missing
source from a parser refusal.

`crates/aq-server/tests/it_phase/phase_terminal_started/observation_source.rs`
starts a Codex attempt through the phase Started route. It checks that the
source is enrolled before any batch, and that a Codex usage record then gives
the attempt progress.

## Silent Codex sandbox on a heartbeating worker

The node heartbeat and the Codex sandbox's output use separate paths. In the
pinned worker, `aq-sandbox-archive/src/pane.rs` stops forwarding output if
Docker's attach stream closes or the pane write fails. That exit is local to
the relay. The driver waits independently in `sandbox_driver/drive.rs` for
a stop marker, runner exit or execution deadline. A relay exit can leave a
silent session with current node heartbeats. A Codex process that is itself
waiting or hung presents the same signals.

The AQ failure was that H3 used transcript observations alone. An offer
without a matching provider and harness accounting entry could reach
Started without enrolling an observation source. The worker's
`native/launch/claude_docker.rs` treats that enrollment as optional. With no
entry or no admitted events, `task.work` had no event timestamp and the
supervisor digest reported `no_observation_source`. Terminal output and a
current heartbeat could be present while the attempt stayed granted. The
records supplied for the three December 11 attempts establish those AQ
symptoms. A worker-side trace is needed to establish why each Codex stream
went quiet.

To reproduce relay loss in the pinned worker, give `Relay::start` a Tokio
duplex attach and a pane writer that returns `BrokenPipe`. Send one frame.
The output task joins successfully and the attach remains open through the
input task. The sandbox driver has no output-task completion signal in its
running loop, so it takes a separate lifecycle event to end the attempt.

H3 now checks the silence window from the latest of verified Started,
terminal output and harness events. Set `harness_silence_secs` under
`[workers]` to change the default of 3600 seconds. An authenticated
heartbeat on the current launch boot establishes worker contact. Only new
output or events reset the timer. AQ rechecks the evidence under the
cancellation locks and records the stop request and the quarantine together.

Inspect `task.work` at `execution.stall` for the observation source, last
output and event timestamps, workspace identity, stop and retention evidence.
A missing retention receipt means custody is still being reconciled. The
pinned docker-local worker stops the sandbox before acknowledging Stopped.
Its existing recovery can salvage a preserved stopped sandbox. An explicit
retry uses the original attempt's stop, retained-source and effect receipts.
The original keeps the task claim until those proofs allow a safe release.

The server regression runs a verified Started attempt with no transcript
source, advances time, and records worker heartbeats independently of terminal
output. At the bound it checks the persisted cancellation and task hold,
followed by the verified Stopped receipt and continuing task claim.

```sh
cargo test --locked -p aq-server --test it_access observation_activity::
```
