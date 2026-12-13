# AQ supervisor base from protected main

Examples use default deployment names. For an existing installation, preserve
its configured units, Compose project, images and state paths; see
[existing host configuration](deployment-name-audit.md#existing-host-configuration).

`server-image.yml` builds the server and supervisor base in parallel on a
protected `refs/heads/main` push to `aq-platform/aq-server`. Both builds check
out the full push SHA and use the production `CARGO_FEATURES` from the workflow.
Once both builds succeed, CI pulls their reported digests, checks the revision
and feature labels, checks the server state format, and runs an offline MCP ping
and `aq-playbooks --help` in the base. It also checks the provider config
importer in the server image when `provider_records` is enabled. Before
signing, the publishing job builds `Dockerfile.supervisor-fleet` from the
pulled base digest with a fixture for the host-owned Claude executable.
`verify-fleet` checks the base layers,
launch configuration, both executable checksums and behavior, and the fixture
checksum under the fleet's native UID. The qualification below checks the
installed native closure on AQ. The publishing job signs the receipt by digest
with its GitHub Actions Sigstore identity. The job summary records both image
digests, the features and the digest of the signed receipt.

The server remains at `ghcr.io/aq-platform/aq-server:sha-<full SHA>`. The
supervisor's `ghcr.io/aq-platform/aq-supervisor-host:sha-<full SHA>` is an OCI
index with one Linux amd64 base manifest and an `io.agent-q.server-image`
annotation naming the matching `server@sha256:…`. The tag locates the receipt.
AQ verifies the receipt signature against the publishing workflow's identity,
`push` event, main ref and requested SHA, then consumes the base manifest by
digest. The supervisor base contains the controller and bundled playbooks CLI.
AQ supplies its approved native tools when composing the fleet image.

Grant the protected workflow publish access to the supervisor GHCR package
and give AQ's existing read-only `DOCKER_CONFIG` access to both packages.
The PR job has read-only permissions and only the protected publication job
can sign receipts that AQ accepts. For a failed publication, rerun the failed
jobs of the protected push.

## Install the host adapter update

The production `release.py` is installed on AQ. Take the helper from the
qualified protected revision containing this change. `$Q` below is that
revision's pristine archive, and `$HC` is the installed host-control directory.
The host-control service needs Docker Buildx and cosign v3.1.3 in its `PATH`.
Use the [pinned cosign installation](../operations.md#cosign). Sigstore
verification reads the same `DOCKER_CONFIG` as the adapter's Docker commands.

```sh
HC=~/.local/share/aq/deploy/host-control
python3 "$Q/scripts/test-release-images.py"
cp "$HC/release.py" "$HC/release.py.bak-$(date -u +%Y%m%dT%H%M%SZ)"
install -m 0644 "$Q/scripts/release-images.py" "$HC/release-images.py"
```

In `release.py`, replace the Dockerfile cache rewrite and the local base build
in `prepare_fleet` with this call. Use the full requested `commit` already
checked against protected main and the `server_image` digest reference the
adapter selected for that same activation. Use the adapter's existing Docker
environment when calling the helper.

```python
supervisor_base_image = sp.check_output(
    ['python3', '-I', str(Path(__file__).with_name('release-images.py')),
     'supervisor-base', '--commit', commit, '--server-image', server_image,
     '--features', 'project_environments,supervisor_full_access,provider_records'],
    text=True,
).strip()
```

For the first provider-records release, make this change while deployment is
paused and follow the provider-records cutover in the [automated deploy runbook](automated-deploy.md).
For pre-cutover releases, use the saved adapter with
`project_environments,supervisor_full_access`.

Pass `supervisor_base_image` as the first base reference in the existing native
tools composition. For a Claude-only overlay that uses
`Dockerfile.supervisor-fleet`, it is `SUPERVISOR_BASE_IMAGE`. If the installed
fleet adds the Codex closure before that overlay, give the Codex layer this
digest as its `FROM` and pass the resulting image on to the Claude layer as
before. Keep the native digests and paths, fleet image ID pin, service manager
preflight, health checks, and saved previous image IDs used for rollback.

Run the helper during preparation before accepting any staged fleet image.
If the adapter reuses a staged overlay, include the verified base digest in
its reuse check. A failed helper call fails preparation, before live services
are changed. There is no automatic local build fallback. The existing rollback
command uses the saved previous release and its local images. To undo the
adapter update, restore the saved `release.py`.

## Production qualification

1. Use `aq --json server release-checks --commit "$sha"` to select a qualified
   main revision that advances the live release. From `checks[]`, take the
   `server-image.yml` push run ID and attempt. With the Actions-read identity,
   download its exact artifact and retain the JSON with the rollout evidence.

   ```sh
   receipt_dir=$(mktemp -d)
   gh run download "$run_id" --repo aq-platform/aq-server \
     --name "release-$sha-$run_attempt" --dir "$receipt_dir"
   cat "$receipt_dir/release.json"
   ```

   For a text-only client, the successful `build and publish` job's check
   annotation also records the uploaded JSON. Use that job's check run ID.

   ```sh
   gh api "repos/aq-platform/aq-server/check-runs/$publish_check_id/annotations" \
     --jq '.[] | select(.title == "AQ release image digests") | .message'
   ```

   Record the run ID, attempt, SHA, both build job wall times, the artifact's
   `server_digest` and `supervisor_digest`, and the signed OCI receipt digest
   from the job summary. On AQ, pass `ghcr.io/aq-platform/aq-server@<server_digest>`
   as `--server-image` to the installed `supervisor-base` command. Confirm
   that it returns `ghcr.io/aq-platform/aq-supervisor-host@<supervisor_digest>`.
   With a different server digest or features it should exit nonzero before
   overlay composition.
2. Save evidence of the currently functioning server and fleet image IDs,
   configuration and native digests. Confirm the prior images and saved
   configuration are available to the existing rollback command.
3. Have the global supervisor request `server.deploy` for the qualified SHA
   once `server.release_checks` reports `ready_to_deploy: true`. Record the
   operation ID and successful receipt. Require the server's readiness
   `source_revision` and the live fleet image's OCI revision to equal the
   requested SHA. Compare the fleet image's feature label with the receipt.
   Run [`verify-fleet`](host-control.md#aq-immutable-image-preparation) using
   the pulled base and composed image IDs and the approved native manifest.
   Run the existing native preflight, including the Claude digest and version
   and all four Codex closure digests for the configured harnesses. Verify the
   managed fleet is healthy and can run a turn with its prior tools. Confirm
   that rollback can still use the saved previous release.
4. Record host start and finish times for receipt verification and pulls,
   native overlay composition, and activation through server readiness and
   fleet health. Keep the complete host command log and plain BuildKit output
   with the operation receipt. They must show the verified base digest used
   as `FROM`, the native-only overlay, and pinned-image activation (`docker
   compose up --no-build --pull never` when Compose is used). Check those logs
   for any build of `Dockerfile.supervisor-host` or invocation of `cargo` or
   `rustc`. Compare the host times with operation `243752c8` on `0a2378c3`,
   which spent over ten minutes in `prepare_fleet` compiling `aq-server` and
   `aq-supervisor-host`. Record CI wall time separately from host times.
