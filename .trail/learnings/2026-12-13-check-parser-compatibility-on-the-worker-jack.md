---
title: Check parser compatibility on the worker revisions in service
author: Jack
date: 2026-12-13
branch: fix/vendor-admission-0.3.6-catalog-0.1.2
id: l-bbd39403
scope: repo
status: active
src: agent
touches:
  - crates/aq-intelligence-config/src/parser_authorization.rs
  - crates/aq-intelligence-config/src/parser_authorization/tests.rs
  - scripts/check-observation-parsers.py
  - vendor/worker-candidate.json
---

## Decided
Check the release parser reader against each deployed worker revision and the proposed worker revision because the contract pin and the worker distribution pin move independently. A reduced Git archive containing the observation engine and harness catalog is enough to compare every parser reference and capability record with the official candidate.

## Tried and ruled out
The ordinary parser tests passed immediately after the catalog update. They exercise only the official worker archive. A green run therefore gave no evidence about either live build.

## Watch out
Two workers can agree on parser ID and CLI version but disagree on the parser reference because the format module and four shared engine files all participate in the digest. Keep repository-relative paths in the reduced archive and supply its actual SHA-256 and full source revision.

In the code: crates/aq-intelligence-config/src/parser_authorization.rs, its tests, scripts/check-observation-parsers.py and vendor/worker-candidate.json. The two Git archive paths are crates/aq-observation-engine and crates/aq-harness-catalog/harness-catalog.json.
