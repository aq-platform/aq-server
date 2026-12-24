# PR description: Claude CLI 2.1.357 server companion

Vendor catalog 0.1.4 and sandbox admission 0.3.9 from merged aq-worker commit
`d7ccdaad4e426d1eccf862a45e03454574d31dcd` (aq-platform/aq-worker#380,
"Bump claude CLI 2.1.318 to 2.1.357"). The catalog is the unmodified output of
that revision's `scripts/vendor-harness-catalog.py`. Release archives and JSON
manifests are copied byte for byte from that revision's `protocol/releases/`.
The admission source retains the existing server shared-build-cache extension;
`vendor/admission-contract.json` inventories it separately from the archive.
Prior publications remain unchanged.

`protocol/harness-catalog-rollout/v3/` contains compiled `ms1-definitions`
exports from that same worker revision, without default features and with
`provider_records` respectively. The catalog/export test checks recipe bodies,
digests, versions and IDs in both modes. Server-generated adapter and
qualification Definitions use the updated catalog and advance their
`g-<body digest>` revisions automatically. Installation-specific boot adapter
Definitions must be regenerated with the matching worker during rollout.
No profile, recipe or adapter IDs change, and no database migration is needed.

Operator rollout of matching server/worker bundles stays with worker task
`a25ffd20-cffb-5da0-9668-9015636c74fe`. This companion changes source pins and
retained Definitions only. Image/template publication, helper installation,
live configuration/Definitions installation, node restart and canary checks
remain with that worker task under the harness CLI update runbook.
