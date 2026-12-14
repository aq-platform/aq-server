---
title: The playbook source pin omits the upstream release workflow
author: Jack
date: 2026-12-13
branch: deliver/731
cost: { minutes: 27, tokens: 78750 }
id: l-2826e753
scope: repo
status: active
src: agent
touches:
  - scripts/check-playbook-source.py
  - vendor/aq-playbooks-source-0.2.0-e8b8241f.json
---

## Decided

Verify a repinned playbook engine with the server's frozen source checker. Run the vendored Rust tests with a build directory outside that source tree. Run the upstream release-workflow assertion on the full checkout of the pinned engine revision.

## Tried and ruled out

Running the upstream harness release Python suite inside the vendor tree passed seven tests. The scheduling assertion failed when it tried to open the upstream workflow YAML. The manifest and archive both omit the workflow. Adding a copy would break the exact source inventory and could test a workflow from a different revision.

## Watch out

The vendoring check can pass while the workflow assertion needs an upstream checkout.

In the code: `scripts/check-playbook-source.py` verifies the files pinned by `vendor/aq-playbooks-source-0.2.0-e8b8241f.json`. The upstream test `scripts/tests/test_harness_releases.py::ReleaseTests.test_schedule_pins_worker_and_publishes_status` expects `.github/workflows/harness-releases.yml` at the upstream repository root.
