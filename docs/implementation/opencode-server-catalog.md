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
| ollama | api-key (local endpoint profile) | ollama |

The Ollama recipe itself requires no credential file. This change does not
introduce credentialless server selection: the existing authorized endpoint
profile and availability checks still apply. Route names describe the worker's
transport; they are not new `task.route.set` fields.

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
