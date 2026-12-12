# Vendored harness catalog (spec 0022 §1)

Slice 1 of [spec 0022](../specs/0022-provider-records-and-harness-bundles.md).
The server reads harness facts from one vendored copy of aq-worker's
`aq-harness-catalog` crate:

- Crate: `vendor/aq-harness-catalog-0.1.0`. It is pinned `=0.1.0` as the
  workspace dependency `aq-harness-catalog` and listed in the workspace
  `exclude` list.
- Source: aq-worker `d647662e87c47972e73112f8e310cc3de7c91d12` (PR #248),
  release `protocol/releases/aq-harness-catalog-0.1.0.tar.gz`.
  The extracted files are copied byte for byte, and
  every file's size and SHA-256 are recorded in
  `vendor/aq-harness-catalog-0.1.0-source.json`.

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
- The historical Claude and Codex pins in `aq-admission::preparation_shared`,
  which must not follow the catalog.

## Behaviour change

`DOCKER_LOCAL_PROFILES` gains the Antigravity row: adapter
`aq.antigravity-docker-result-local-adapter`, profile
`antigravity-1.5.25-docker-local-result-local-v1` and recipe
`aq.antigravity-docker-local-result-local-recipe`. So an Antigravity
docker-local manifest is admitted for the long phase, its result startup
accepts its pinned recipe, and project environments derive its adapter
definition. Because `worker_observed_provider("antigravity")` is now `google`,
the unobserved-harness startup warning for Antigravity names the exact
`(google, antigravity)` pair.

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
2. Copy that whole crate directory, unchanged, to
   `vendor/aq-harness-catalog-<version>`. When the version changes, use a new
   directory and update the workspace dependency (`path` and `=<version>`) and
   the `exclude` entry in the root `Cargo.toml`. Remove the old directory once
   nothing uses it. When the version is unchanged, replace the files in place.
   Never edit the vendored files by hand.
3. Rewrite `vendor/aq-harness-catalog-<version>-source.json`:
   `source_revision`, `crate_version`, `vendor_root`, and each file's `bytes`
   and `sha256`. These come from
   `(cd vendor/aq-harness-catalog-<version> && find . -type f | sort | xargs sha256sum)`
   and `wc -c`. If the version changed, update the paths in
   `crates/aq-admission/src/docker_local.rs`'s `vendored_catalog_matches_its_source_pin`.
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
