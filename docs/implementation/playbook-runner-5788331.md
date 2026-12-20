# Playbook-owner CPU fix restored in the vendored runner

AQ Server consumes aq-playbooks protected main `5788331e03c52f6d7855481eb7bd815b1dbf7e3e`: `5a841a3` plus aq-playbooks PR #20, "Verify each stored artifact once per handle, and encode State without artifacts". Crate versions remain at 0.2.0. No server code, catalog binding or migration changes; only the vendored paths move.

## Why

Every namespace read decrypted and fully re-verified every stored artifact (70 to 100 ms each). With 18 artifacts in the live routing and delivery namespace, one engine transition took 3 to 10 seconds on the single playbook owner thread.

The fix first reached production only as a backport inside `vendor/aq-playbooks-c6c3f18`. PR #436 replaced that tree with upstream `7e1d8b9`, which did not contain it because PR #20 was still open upstream, and `5a841a3` (PR #461) carried the same gap. From the deploy after #436 (first failed run 2026-12-06 06:01 UTC) the time from a `work.read` intent to its dispatch went from 0.1–0.2 s to 3–10 s, the read was rejected, and every routing and delivery run ended `failed`.

PR #20 is now merged upstream, so a later re-vendor of protected main cannot drop it again.

## Pin

The archive uses the path list from the `5a841a3` release. Its SHA-256 is `8476ba47be5bb286016109ee5eba8d616613a6c6c80c802325592333bd3ccf5b` (see the [source manifest](../../vendor/aq-playbooks-source-0.2.0-5788331.json), which records the archive command, modes, sizes and hashes of all 501 files). Run `python3 scripts/check-playbook-source.py` to verify the working tree.

## After deploy, check

- intent-to-dispatch time of the `read` step in `aq_playbooks.run_history` receipts is back under one second;
- playbook runs end in outcomes other than `failed`;
- `delivery_decisions` gains new rows.
