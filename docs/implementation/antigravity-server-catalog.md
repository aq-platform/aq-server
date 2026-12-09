# Antigravity server catalog and routing

The qualified CLI is 1.5.25, adapter `aq.antigravity-result-local-adapter`.
The server catalog in `aq-selection::harness_catalog` records the authoritative
archive URL, both SHA256 pins, archive member and installed path. Template
builders must verify the archive and extracted binary and check that
`/opt/aq/harnesses/antigravity/agy --version` reports 1.5.25.

Antigravity accepts only the 25 exact API-key model slugs in that catalog,
provider `google`, and reasoning `default` (effort is part of the model slug).
Selection requires container confinement, the advertised template's exact
`antigravity: 1.5.25` harness version, and server lease preparation. Native
and confined-worktree qualification are refused, including absent placement.
The configured credential kind is carried into selection; only `api-key`
maps to `GeminiApiProxy`. Subscription Google login and ADC are unqualified.
Material issuance independently rechecks the configured route. The qualified
worker adapter must start GeminiApiProxy using the leased Google API key
before launching Antigravity; server mapping tests do not constitute a live
proxy or Google provider run.

## PR description / worker image authorization follow-up

Add Antigravity catalog validation, exact model validation, Google API-key
routing and container-only selection/admission checks, following worker
qualification d6f29959 section 10. No worker image containing the Antigravity
launch is released yet. After release, authorize its immutable worker image
digest in the owner-controlled deployment catalog with release evidence for
the adapter recipe, AntigravityAgentHome, bundle pin and observation reader.
Verify its template advertises 1.5.25 and container confinement, its build
checks `agy --version`, and its adapter starts GeminiApiProxy with the lease.
Do not substitute a source archive checksum for the worker image digest.
No digest is authorized speculatively by this change.
