# Vendored harness catalog (spec 0022 §1)

Slice 1 of [spec 0022](../specs/0022-provider-records-and-harness-bundles.md).
The server reads harness facts from one vendored copy of aq-worker's
`aq-harness-catalog` crate:

- The workspace dependency and crates.io patch select
  `vendor/aq-harness-catalog-0.1.6` at `=0.1.6`. All five files come from
  aq-worker `1fb84d9f0e24b3f22d66178a7c20b228bfba3f50` (the head of the
  aq-worker harness cutover PR #411, which re-lands aq-worker #379, #380 and
  #381 in one change), produced by that
  revision's `scripts/vendor-harness-catalog.py`. They are byte-identical to
  its `aq-harness-catalog-0.1.6` release archive. Their sizes and SHA-256
  digests are in `vendor/aq-harness-catalog-0.1.6-source.json`. Catalog 0.1.6
  pins OpenCode 1.19.6 and also carries the worker's earlier Claude 2.1.357
  (0.1.4) and Codex 0.180.0 (0.1.5) bumps, which the server had not vendored
  separately. Antigravity is unchanged.
- `vendor/admission-contract.json` pins admission 0.3.11 from the same
  revision. Upstream 0.3.11 differs from 0.3.8 only in its version and its
  exact catalog dependency. Its extracted source retains the server's opt-in
  shared-build-cache capability. The manifest names the five files carrying
  that extension. Both upstream archives and release manifests are retained in
  `vendor/`. Catalog 0.1.3 and admission 0.3.8 remain intact for the preceding
  release, admission 0.3.7 for the one before it, and catalog 0.1.2 and
  admission 0.3.6 for the one before that.
- Catalog 0.1.1 remains available to the retained admission 0.3.5 source.
  Profile validation and selection still refuse the eleven retired Gemini 3
  Antigravity model IDs.
- Node protocol: `vendor/aq-protocol-0.1.8-source.json` pins the exact worker
  protocol source and model-capability fixture. The official worker source
  candidate at `1fb84d9f0e24b3f22d66178a7c20b228bfba3f50` contains the same bytes.
- Worker source: `vendor/aq-worker-source.tar.gz` is the `git archive` of the
  same revision, so the fixture workers that CI builds from it (LFS custody,
  two-worker recovery, checkpoint runtime) bundle catalog 0.1.6 and advertise
  the recipes the server pins. The profiled stack's CLI version and the
  handoff fixture report Claude 2.1.357. The checkpoint qualification fixture
  (`tools/qualification/managed_checkpoint_agent.py` in the worker archive)
  still reports `2.1.318 (deterministic AQ qualification fixture)` at that
  revision, so `scripts/checkpoint-runtime.py`, its probe and the
  `checkpoint-template` stage keep that exact string.

New launch IDs have no CLI versions and no legacy aliases. See the
[PR description and rollout window](harness-catalog-pr-description.md).

## Where the server reads it

| Location | What comes from the catalog |
| --- | --- |
| `aq-admission::DOCKER_LOCAL_PROFILES` | `crates/aq-admission/build.rs` generates one row per catalog harness in catalog order (Claude, Codex, OpenCode, Antigravity). Each row pins the CLI version, adapter ID, result profile, image recipe and bundle recipe. |
| `aq-selection::harness_catalog` | `<HARNESS>_VERSION` and `<HARNESS>_ADAPTER` for each harness, Antigravity's bundle pin (`ANTIGRAVITY_ARCHIVE_*`, `ANTIGRAVITY_BINARY_SHA256`) and `ANTIGRAVITY_MODELS` (`crates/aq-selection/build.rs`). The required capabilities and the OpenCode and Antigravity route resolution are read at run time. `placement::NODE_SANDBOX_*_ADAPTER` and `is_node_sandbox_adapter` use the catalog's adapters. |
| `aq-profiles::roles` | `harness_supports` reads the catalog's reasoning levels. `provider_fits_harness` reads the route providers: a harness whose routes all name one provider runs only that provider, and other harnesses take any provider. `HARNESSES` is the catalog's names plus `gemini`. Gemini has no executor, so it has no catalog entry, and a unit test keeps the list equal to the catalog. |
| `aq-intelligence-config::worker_observed_provider` | The single provider of the harness's catalog observation sources. It replaces the former `WORKER_OBSERVED_PROVIDERS` table. |

The constants stay `pub const` (generated into `OUT_DIR` by build scripts), so
their callers and tests are unchanged.

Facts the catalog does not hold stay where they were:

- The OpenCode Responses proxy route (an `openai` API key), which has no
  catalog row.
- `ANTIGRAVITY_INSTALL_PATH`.
- Antigravity's refusal of `aq.harness.confined-worktree`.
- The interactive Codex adapter (`aq.codex-result-local-adapter`) and its
  recipe in `result_startup.rs`.
- The historical Claude and Codex pins in `aq-admission::preparation_shared`
  stay fixed. Current interactive Codex admission uses the catalog CLI version.

## Behaviour change

All four catalog harnesses use version-free result profiles, with exact image
recipe (version 1) and installed-bundle recipe (version 2) digests generated into
admission metadata. Provider-record Definitions select the bundle recipe the
worker compiles with `provider_records`. Startup validates that recipe's exact
version and digest when the server enables the feature. New launches require
version-free profile and recipe IDs. Retained Definitions and historical
admission dialects stay intact.

### Native Antigravity terminal

Catalog 0.1.3 adds version 3 of the Antigravity bundle recipe. It uses the
native CLI and the existing owner-controlled tmux channel on either Google
credential route. The execution manifest still disables finite input. The
old image and bundle recipes keep their stream-JSON behavior. The catalog
alone never selects the new recipe.

For a server with provider records enabled, select one existing generated
Antigravity bundle qualification in the server config. Copy the complete
version 2 installation qualification reference from the intended node's
fresh inventory. The generated qualification version contains its SHA-256.
For example, substituting the actual digest in both fields gives this table.

```toml
[antigravity_native_terminal_for]
id = "aq.provider-record-harness-qualification/antigravity"
version = "g-<qualification-sha256>"
digest = "<qualification-sha256>"
```

The server retains the old adapter and adds one new adapter and matching
qualification only for that exact environment and runtime. Leave room for
one additional qualification in the registry's existing limit of 16. An
absent or stale reference enables no new recipe. Provider record changes
recompute the selection from the same owner pin. Other nodes keep the
old behavior until explicitly configured with the new adapter and qualification.

Deploy the compatible signed server image with its config first. Verify both
generated references for the chosen installation. While the worker is idle
and drained, save its old composite and configuration, then install the
verified worker build, version 3 composite, matching adapter and matching
qualification together. Check the new boot and inventory before accepting
work. To disable or move the opt-in, restore version 2 on any affected worker
under the same drain procedure first. Then remove or replace this table in
the next signed server deployment. Restore the previous config together
with the previous server image on rollback. Older images reject the new
setting. Keep all prior retained definitions and observations.

### Recipe exports

`protocol/harness-catalog-rollout/v3/` holds the `aq-worker ms1-definitions`
exports of aq-worker `1fb84d9f`, built with `--no-default-features` (image
recipes) and with `--no-default-features --features provider_records` (bundle
recipes). They match catalog 0.1.6 in both recipe modes. The v1 and v2 exports are
retained unchanged; v2 matches catalog 0.1.2 and 0.1.3.

The OpenCode Ollama and Magnitude route qualification bodies keep
`cli_version` 1.18.35, matching the bytes that worker revision's node service
advertises (`crates/aq-node-service/src/ollama_inventory.rs`).

Antigravity node reports advertise the union of runnable models. Selection
checks the model against the chosen Google credential route as well as the
node's own inventory. API keys use the Gemini API proxy. Subscription logins
use Google login egress, including for the Claude model IDs on that route.
The catalog maps each Antigravity model to either `Gemini Models` or
`Claude and GPT models`. Each pool has a weekly and a five-hour window
per Google account. The owner can submit a provider-reported balance to
`POST /api/intelligence/observations` using the model in the exact credential
scope and an `antigravity_quota` object with `window` (`weekly` or `five_hour`),
`remaining_percent` (0 to 100), and `resets_at_ms` (Unix milliseconds).
Use an account-wide scope (`node_id: null`), `state: "available"`, and
`cooldown_ms: 0` for these readings. The report's `ttl_ms` can extend up to the
window duration. Each window has its own sequence stream for that model,
credential scope, and operator. Balance readings and
availability have independent streams.

The server uses the newest accepted balance across sibling models and current
credential scopes for each account, pool, and window. A zero balance defers
Antigravity dispatch while both the observation and its reset time are current.
A reset or expired observation leaves the balance unknown until another report
arrives. `GET /api/v1/provider-usage` includes `antigravity_quota_pools` on
Google accounts with remaining percentages, reset times, and observation
freshness for both windows. Worker session accounting continues to report
token usage.

Selection requires catalog sandbox adapters to have a fresh installed bundle
with the exact catalog archive digest. A present `runnable_models` is exhaustive,
including an empty list; `unsupported_models` denies even provider-selected
models. A model with `minimum_cli_versions` needs both a qualifying CLI and a
model capability report. Current interactive Codex admission also follows the
catalog CLI pin; historical dialects keep their original pins.

## Checks

- `aq-admission` `docker_local::tests::docker_local_profiles_pin_the_catalog_recipes`
  fails when the current compiled recipe pins (and version, adapter, profile) differ
  from the vendored catalog.
- `aq-admission` `docker_local::tests::vendored_catalog_matches_its_source_pin`
  fails when a vendored file, including a recipe digest in
  `harness-catalog.json`, differs from the source pin record.
- `aq-profiles` `roles::tests::validation::harnesses_are_the_catalog_harnesses_and_gemini`.
- `aq-intelligence-config` `tests::worker_observed_providers_come_from_the_harness_catalog`.
- The vendored crate's own `catalog_is_complete_and_unambiguous`:
  `cargo test -p aq-harness-catalog`.

## Updating the vendored copy

A CLI version, recipe or route change ships as an aq-worker release first. The
server follows it:

1. Take the merged aq-worker commit that holds the new catalog. Note its full
   SHA and the crate version in `crates/aq-harness-catalog/Cargo.toml`.
2. Run that worker revision's `scripts/vendor-harness-catalog.py --output
   /path/to/aq-server/vendor/aq-harness-catalog-<version>` with a fresh output
   directory. Never hand-edit its output. Update the workspace dependency and
   exclusion to the exact version. Keep an older catalog when a retained
   admission package still pins it.
3. Record the worker revision and each output file's bytes and SHA-256 in
   `vendor/aq-harness-catalog-<version>-source.json`. Update the source-pin test's
   directory names when the version changes.
4. Run `cargo update -p aq-harness-catalog` if the version changed. Then run
   `cargo test -p aq-harness-catalog -p aq-admission -p aq-selection -p aq-profiles -p aq-intelligence-config`. A test that pins an old value fails here
   on purpose: check that the change is intended, then update it.
5. A new harness gets a docker-local row by itself. Check that the server has
   an executor path for it (selection validation, routes, material) before you
   enable it in a profile.

The [earlier Codex rollout pin record](codex-cli-0.177.3-rollout.md) preserves
the release hashes and Definition exports for catalog 0.1.0. The current
preparation families use the CLI pin from catalog 0.1.2. The historical
one-hour dialect retains its original version rules and receipt digests.

## Rollout

This change is the aq-server half of the harness cutover, paired with
aq-worker PR #411 (head `1fb84d9f`). It does not merge without the owner's
explicit OK. Operator rollout of that worker revision (sandbox template,
worker restage and node install) stays with the aq-worker side. Do not deploy
a server built from this change before the fleet workers run `1fb84d9f`: workers
on an older catalog advertise recipe digests this server refuses, so their
native offers would be declined.
