# Codex CLI 0.177.3 server rollout pin

Source: aq-worker `d647662e87c47972e73112f8e310cc3de7c91d12` (PR #248).
The release archives and companion JSON manifests in `vendor/` are byte copies
of `protocol/releases/` at that revision. Extracted sources are unchanged.

SHA-256 values for the PR description:

| Release file | SHA-256 |
| --- | --- |
| aq-admission-0.3.4.tar.gz | a6e2379b7ce45c6983748092105b3565f0fc22ac0f0e4a54fc1822ecca2049ae |
| aq-admission-0.3.4.json | c261db5c34fcec3dfffaeadda7c77bf9ca1afd638fb9c8d59402cf576b07eca1 |
| aq-harness-catalog-0.1.0.tar.gz | 9334f41567897b89c75dbe335ab556bd5f439ce32c35de73e4d74e418e12bbe8 |
| aq-harness-catalog-0.1.0.json | 195d483729aee20e3cdaedd0f2c97024cb240cd0be15fe0609f2535fab1e0b17 |

The root Cargo patch resolves the release's version-only catalog dependency.
The new publication is qualified alongside the retained 0.3.3 sandbox contract.
Both delegated-permit consumers keep using 0.3.3: the pinned worker's 0.3.4
publication omits its `SharedBuildCache` capability and two cache fixtures, so
replacing the sandbox contract would regress existing registrations. The
unchanged 0.3.3 publication, archive and inventory remain vendored and its wire
fixtures remain consumer conformance inputs, alongside the 132 fixtures from
0.3.4. The server's current preparation
policies admit both Codex versions independently of that sandbox contract.
No migration is needed.

## Definition bodies and revisions

`protocol/harness-catalog-rollout/v1/` retains the pinned worker's compiled
public Definition exports, built without default features, once without and
once with `provider_records`. The catalog/export test verifies every recipe's
exact body digest, identity, version, profile and CLI version in both modes.
The Codex image recipe changes from
`453e000ecaa7f18d8c575fe37e03e2bcb875e45e94abcd4b55f789478111bbd9`
to `78a73f84885dc2831af173eca344c269e8191025055b89c00c3d352d4d19564c`.
Its bundle recipe is
`eded195b6b01b2120f168a5a8a77ab9e0907f3a8e9135c635fcb476b67f78ee4`.
The worker's protocol recipe versions and historical profile IDs are preserved.

Server-generated adapter and qualification Definitions take the updated
catalog references. Their revisions are `g-<body digest>`; changed bodies
therefore advance their revisions automatically. The provider-record test
checks the updated Codex adapter reference and its changed content revision.
Full boot adapter Definitions contain installation-specific runtime,
environment, permissions and client references and are supplied through vault
configuration, rather than checked into this repository. Their deployment
revisions must advance when that configuration is regenerated, as required by
the existing stack generator's revision setting. No live vault was changed.

During rollout the previous Codex image and bundle recipes remain explicitly
pinned. Bundle recipes still require the `provider_records` feature.
The two current long-phase preparation policies accept exactly 0.166.0 and 0.177.3 for
Codex. An unlisted version retains the existing manifest refusal text:
`long execution requires explicit interactive Codex or docker-local Claude or Codex manifest`.
Placement still requires the exact selected CLI version in the node's bundle
advertisement or, for legacy nodes, in the template. A mismatch retains
`node_missing_selected_harness_version` or
`template_missing_selected_harness_version`, respectively.
Historical one-hour receipt validation keeps its original rules.

Image/template deployment, helper installation, node updates and live Astra
qualification remain operator work after server deployment.
