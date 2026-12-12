# Vendored harness catalog (spec 0022 §1)

Slice 1 of [spec 0022](../specs/0022-provider-records-and-harness-bundles.md).
The server reads harness facts from one vendored copy of aq-worker's
`aq-harness-catalog` crate:

- Crate: `vendor/aq-harness-catalog-0.1.1`. It is pinned `=0.1.1` as the
  workspace dependency `aq-harness-catalog` and listed in the workspace
  `exclude` list.
<<<<<<< HEAD
- Source: aq-worker `3f06b424743bb89838a676092e48511c69634862` (PR #249).
  The fresh vendor directory is the byte-for-byte output of that revision's
  `scripts/vendor-harness-catalog.py --output /aq/work/vendor/aq-harness-catalog-0.1.1`.
  Every file's size and SHA-256 is recorded in
  `vendor/aq-harness-catalog-0.1.1-source.json`.
- Admission metadata: `vendor/admission-contract.json` pins the same revision's
  published aq-admission 0.3.5 archive and records the server's existing
  shared-build-cache extension. The server and delegated permits consume that
  contract.
- Node protocol: `vendor/aq-protocol-0.1.7-source.json` pins the exact worker
  protocol source and model-capability fixture. This is independent of the older
  worker image candidate, whose source archive is not changed here.

New launch IDs have no CLI versions and no legacy aliases. See the
[PR description and rollout window](harness-catalog-pr-description.md).
=======
- Source: aq-worker `d647662e87c47972e73112f8e310cc3de7c91d12` (PR #248),
  release `protocol/releases/aq-harness-catalog-0.1.0.tar.gz`.
  The extracted files are copied byte for byte, and
  every file's size and SHA-256 are recorded in
  `vendor/aq-harness-catalog-0.1.0-source.json`.
>>>>>>> refs/remotes/central/main

## Where the server reads it

| Location | What comes from the catalog |
| --- | --- |
| `aq-admission::DOCKER_LOCAL_PROFILES` | `crates/aq-admission/build.rs` generates one row per catalog harness in catalog order (Claude, Codex, OpenCode, Antigravity), followed by the previous Codex row during rollout. Each row pins the CLI version, adapter ID, result profile, image recipe and bundle recipe. |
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
worker compiles with `provider_records`; startup validation accepts only the
matching version and digest. Versioned legacy profiles are rejected for new
launches. Retained old definitions and historical admission dialects stay intact.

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
   exclusion to the exact version; remove the unused previous catalog directory.
3. Record the worker revision and each output file's bytes and SHA-256 in
   `vendor/aq-harness-catalog-<version>-source.json`. Update the source-pin test's
   directory names when the version changes.
4. Run `cargo update -p aq-harness-catalog` if the version changed. Then run
   `cargo test -p aq-harness-catalog -p aq-admission -p aq-selection -p aq-profiles -p aq-intelligence-config`. A test that pins an old value fails here
   on purpose: check that the change is intended, then update it.
5. A new harness gets a docker-local row by itself. Check that the server has
   an executor path for it (selection validation, routes, material) before you
   enable it in a profile.

## Codex 0.177.3 rollout

The current image recipe is `78a73f84885dc2831af173eca344c269e8191025055b89c00c3d352d4d19564c`.
The previous Codex 0.166.0 image recipe,
`453e000ecaa7f18d8c575fe37e03e2bcb875e45e94abcd4b55f789478111bbd9`,
remains explicitly admitted alongside it. With `provider_records`, startup also
accepts the previous and current bundle recipes. Profile and adapter IDs stay
unchanged.
Both current preparation families admit the two CLI versions; the historical
one-hour dialect retains its original version rules and receipt digests.
The existing manifest refusal reason is unchanged for unlisted versions.

See [the rollout pin record](codex-cli-0.177.3-rollout.md) for release hashes,
Definition exports and revision handling. Published admission 0.3.4 is qualified alongside the retained sandbox contract and
resolves its version-only catalog dependency through the root Cargo patch. Admission 0.3.3,
its archive and its source inventory are retained unchanged; the consumer
conformance tests continue to validate its fixtures with the updated consumer.
