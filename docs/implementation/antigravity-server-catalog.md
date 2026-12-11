# Antigravity server catalog and routing

The qualified CLI is 1.5.25, adapter `aq.antigravity-docker-result-local-adapter`.
This is the worker's `ms1-definitions` adapter id; retain its artifact reference
when constructing `intelligence.qualified_harnesses` in step 6 of the companion
worker's `docs/operations/template-rollout.md` runbook.
The server catalog in `aq-selection::harness_catalog` records the authoritative
archive URL, both SHA256 pins, archive member and installed path. Template
builders must verify the archive and extracted binary and check that
`/opt/aq/harnesses/antigravity/agy --version` reports 1.5.25.

Antigravity accepts only the 25 exact API-key model slugs in that catalog,
provider `google`, and reasoning `default` (effort is part of the model slug).
Selection requires container confinement, the advertised template's exact
`antigravity: 1.5.25` harness version, and server lease preparation. Native
and confined-worktree qualification are refused, including absent placement.
The configured credential kind selects the route: `api-key` maps to
`GeminiApiProxy`; `subscription-login` for provider `google` maps to
`Subscription` and leases the complete Antigravity consumer login file as
byte-exact `model-authentication` material. This route requires a versioned
`material_store` and does not require or use GeminiApiProxy or
`GOOGLE_GEMINI_BASE_URL`. Signed-in requests go to
`https://daily-cloudcode-pa.googleapis.com`. ADC remains unqualified.
Material issuance independently rechecks the configured route and login shape.
Accounting derives `SubscriptionAllocation` from the credential kind, so this
usage is attributed to the subscription rather than API token rates.

The worker launch contract assumed here is the existing schema-1 MaterialLease
(provider `google`, purpose `model-authentication`), its private octet-stream
file body, and `aq-material-version` for refresh write-back. No route field
is added to the lease: the companion worker must recognize the consumer JSON
login rather than treat it as an API key. The worker must
install it at `$HOME/.gemini/antigravity-cli/antigravity-oauth-token`, mode 0600,
and set `AGY_CLI_DISABLE_AUTO_UPDATE=true`; no keyring or browser flow runs in
the sandbox. The API-key adapter continues to start GeminiApiProxy.

The owner's 2026-12-10 observation qualifies the one-file consumer login shape
on agy 1.5.27. This checkout has no companion worker signed-in model catalog or
new artifact pins: the existing exact model slugs and 1.5.25 artifact pin are
retained, with no invented signed-in aliases or speculative version upgrade.
Deployment must use the companion worker's recorded signed-in models and
qualified pin when available. These server checks are not a live signed-in
Google or worker launch qualification. See the
[login delivery runbook](../operations/worker-login-delivery.md) for import and
shared-source refresh behavior.

## PR description / worker image authorization follow-up

Add Antigravity catalog validation, exact model validation, Google API-key
routing and container-only selection/admission checks, following worker
qualification d6f29959 section 10. No worker image containing the Antigravity
launch is released yet. After release, authorize its immutable worker image
digest in the owner-controlled deployment catalog with release evidence for
the adapter recipe, AntigravityAgentHome, bundle pin and observation reader.
Verify its template advertises 1.5.25 and container confinement, its build
checks `agy --version`, and its adapter installs the subscription login or
starts GeminiApiProxy for an API-key lease, according to the configured route.
Do not substitute a source archive checksum for the worker image digest.
No digest is authorized speculatively by this change.
