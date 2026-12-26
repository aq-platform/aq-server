# PR description: Claude CLI 2.1.357 server companion

Vendor catalog 0.1.4 and sandbox admission 0.3.9 from merged aq-worker commit
`d7ccdaad4e426d1eccf862a45e03454574d31dcd` (aq-platform/aq-worker#380,
"Bump claude CLI 2.1.318 to 2.1.357"). The catalog is the unmodified output of
that revision's `scripts/vendor-harness-catalog.py`. Release archives and JSON
manifests are copied byte for byte from that revision's `protocol/releases/`.
The admission source retains the existing server shared-build-cache extension;
`vendor/admission-contract.json` inventories it separately from the archive.
Prior publications remain unchanged.

| Release file | SHA-256 |
| --- | --- |
| `aq-harness-catalog-0.1.4.tar.gz` | `6c7c6641824f84708caa04ef32770af6ff3810740f4e1b50f234ef511c3380a8` |
| `aq-harness-catalog-0.1.4.json` | `1287365cb6e93d1a36adf2eb24d15a01a3ff6df4b868503fff77908a17abdf28` |
| `aq-admission-0.3.9.tar.gz` | `72ece77846bf7420309fd07d3be959fa12fdda2d943a4cbd9573abdd5c6ac615` |
| `aq-admission-0.3.9.json` | `39de665da24273ba20fa545137b631c5cf297fd979f3e7d8a7435a506dd9439c` |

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

Per the owner's coordinated cutover requirement, publish this companion together
with the OpenCode and Codex companions (#1114 and #1121) and the shared LFS
fixture fix (#1145, task `67a9f4c8-03c1-48dc-b2de-c3cd955b6d1b`). The cutover
must reconcile the official worker candidate's Claude 2.1.318 recipe with this
catalog's 2.1.357 recipe. Until then, the LFS custody smoke's unsupported result
opt-in failure remains unresolved; this companion does not replace the worker
candidate or incorporate the shared fixture fix. Protected CI must pass on the
combined cutover before delivery.
