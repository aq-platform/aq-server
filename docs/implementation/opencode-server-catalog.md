# OpenCode server qualification

The server accepts `opencode` in profile documents and `task.route.set` harness
limits. The qualified CLI pin is **1.18.35**, with adapter id
`aq.opencode-result-local-adapter` and capability
`aq.harness.container-confinement` version 1. Configure the exact adapter,
environment and qualification artifact references in
`[[intelligence.qualified_harnesses]]`; those references remain owner supplied,
content addressed artifacts, not values inferred from the harness name.
Unknown CLI versions and adapters are refused. Selection requires the selected
environment's advertised template to carry `opencode` at that exact version.
Native confinement is not qualified, including on nodes without a sandbox
advertisement. Both selection and admission recheck the template version.

The route mapping matches the worker recipe in architecture 0005 §8.3:

| Provider | Credential kind | Route |
| --- | --- | --- |
| openai | subscription-login | subscription |
| openai | api-key | responses-proxy |
| ollama | none (node-reported local service) | ollama |

The Ollama recipe requires no credential file. Credentialless server selection
requires the node's exact `opencode-ollama` catalog reference and reported model
inventory; see [the wire contract](opencode-ollama-pr.md). Route names describe
the worker's transport; they are not new `task.route.set` fields.

## Docker-local result startup

The server and worker pin this row for schema-3 long-phase execution with
container confinement and terminal input disabled.

| Harness | CLI | Adapter | Result profile | Recipe | Recipe version | Recipe SHA-256 |
| --- | --- | --- | --- | --- | --- | --- |
| `opencode` | `1.18.35` | `aq.opencode-result-local-adapter` | `opencode-1.18.35-docker-local-result-local-v1` | `aq.opencode-docker-local-result-local-recipe` | `1` | `e6f3c5a36377a0402d2ef48b8a535c298b06911953ef4741bc281e0fc8cb1a93` |

The adapter reference pins the digest of the retained canonical composite
Definition bytes. The recipe reference in that Definition pins the recipe
separately. The pinned profile and recipe enable the counted result startup
instruction and the long phase.

## Subscription material

The `opencode` / `openai` / `subscription-login` route receives one
`opencode_chatgpt_auth` login lease per attempt. The existing schema-1
`MaterialLease` and `MaterialDelivery` envelopes carry the provider, binding,
and material digest. The worker derives the login kind from the selected route.
API-key and Ollama routes are ineligible for this login kind.

Configure a protected OpenCode `auth.json` and a `material_store` for the
subscription credential. Delivery returns the raw file as
`application/octet-stream` with `aq-material-delivery` and
`aq-material-version`. The configured base file is version 0. The byte bound
is 65,536. The file must contain only an `openai` object with `type: "oauth"`,
nonempty ASCII graphic `access`, `refresh`, and `accountId` values of at most
16,384 bytes each, and a positive representable epoch-millisecond `expires`.
`enterpriseUrl` may be absent or null.

After proving stop, the worker posts refreshed bytes to
`/v1/worker/profiled/material/refresh` with the schema-1
`aq-material-refresh` header and the delivered base version. A same-account
refresh with a strictly greater expiry advances version N to N+1. A stale
base yields HTTP 409 with the current version. The next attempt leases the
newest stored version.

This matches aq-worker **59e4a16c** and installer **e414d18c**.

## Worker image authorization follow-up

No released worker image digest containing launch slice **9a960ace** and template
pin/version advertisement slice **67929b55** (epic **87b7ecb6**) is supplied by this
workspace. The pinned `vendor/worker-candidate.json` identifies source revision
`e192de5cb5cfb46a35ae2fdf7c6b0f16bb4f945c`, version 0.5.1, and a source archive
checksum; that checksum is not a worker image digest. The archive contains the
OpenCode recipe, but recipe presence does not prove the requested launch is
released. No worker image digest is added speculatively.

Release follow-up: after aq-worker publishes the image containing both slices,
record its immutable image digest and release evidence, verify the template
advertises `opencode: 1.18.35` and container confinement, and authorize that exact
worker digest in the deployment's owner-controlled catalog with the matching
adapter/environment/qualification references. Re-pin the worker candidate only
from the released source manifest. Subscription and Responses proxy availability
must not be reported as live qualification merely from these mapping tests.
