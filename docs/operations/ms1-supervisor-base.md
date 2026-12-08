# MS1 supervisor base from protected main

`server-image.yml` builds the server and supervisor base in parallel on a
protected `refs/heads/main` push to `aq-platform/aq-server`. Both builds check
out the full push SHA and use the production `CARGO_FEATURES` from the workflow.
Once both builds succeed, CI pulls their reported digests, checks the revision
and feature labels, checks the server state format, and runs an offline MCP ping
and `aq-playbooks --help` in the base. The publishing job signs the receipt
by digest with its GitHub Actions Sigstore identity. The job summary records
both image digests, the features and the digest of the signed receipt.

The server remains at `ghcr.io/aq-platform/aq-server:sha-<full SHA>`. The
supervisor's `ghcr.io/aq-platform/aq-supervisor-host:sha-<full SHA>` is an OCI
index with one Linux amd64 base manifest and an `io.agent-q.server-image`
annotation naming the matching `server@sha256:…`. The tag locates the receipt.
MS1 verifies the receipt signature against the publishing workflow's identity,
`push` event, main ref and requested SHA, then consumes the base manifest by
digest. The supervisor base contains the controller and bundled playbooks CLI.
MS1 supplies its approved native tools when composing the fleet image.

Grant the protected workflow publish access to the supervisor GHCR package
and give MS1's existing read-only `DOCKER_CONFIG` access to both packages.
The PR job has read-only permissions and only the protected publication job
can sign receipts that MS1 accepts. For a failed publication, rerun the failed
jobs of the protected push.

## Install the host adapter update

The production `release.py` is installed on MS1. Take the helper from the
qualified protected revision containing this change. `$Q` below is that
revision's pristine archive, and `$HC` is the installed host-control directory.
The host-control service needs Docker Buildx and cosign v3.1.3 in its `PATH`.
Use the [pinned cosign installation](../operations.md#cosign). Sigstore
verification reads the same `DOCKER_CONFIG` as the adapter's Docker commands.

```sh
HC=~/.local/share/aq-ms1/deploy/host-control
python3 "$Q/scripts/test-ms1-release-images.py"
cp "$HC/release.py" "$HC/release.py.bak-$(date -u +%Y%m%dT%H%M%SZ)"
install -m 0644 "$Q/scripts/ms1-release-images.py" "$HC/ms1-release-images.py"
```

In `release.py`, replace the Dockerfile cache rewrite and the local base build
in `prepare_fleet` with this call. Use the full requested `commit` already
checked against protected main and the `server_image` digest reference the
adapter selected for that same activation. Use the adapter's existing Docker
environment when calling the helper.

```python
supervisor_base_image = sp.check_output(
    ['python3', '-I', str(Path(__file__).with_name('ms1-release-images.py')),
     'supervisor-base', '--commit', commit, '--server-image', server_image,
     '--features', 'project_environments,supervisor_full_access'],
    text=True,
).strip()
```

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

1. Record the successful protected push run ID, SHA, both build job wall times
   and the summary's server, base and receipt digests. On MS1, run the installed
   `supervisor-base` command with the summary's pinned server and compare its
   output with the base digest. With a different server digest or features it
   should exit nonzero before overlay composition.
2. Save evidence of the currently functioning server and fleet image IDs,
   configuration and native digests. Confirm the prior images and saved
   configuration are available to the existing rollback command.
3. Have the global supervisor request `server.deploy` for the qualified SHA
   after `server.release_checks` reports it ready. Record the operation ID and
   successful receipt. Check the server's `/readyz` source revision and the
   fleet image's revision and feature labels. Run the existing native preflight
   against the composed image, including the Claude digest/version and all four
   Codex closure digests for the configured harnesses. Verify the managed fleet
   is healthy and can run a turn with its prior tools, and reconfirm that the
   saved previous release is available for rollback.
4. Record the host log timestamps for digest verification/pulls, native overlay
   composition and activation through server and fleet health. The preparation
   log must show the receipt and overlay commands with no Cargo build. Compare
   the host times with operation `243752c8` on `0a2378c3`, which spent over ten
   minutes in `prepare_fleet` compiling `aq-server` and `aq-supervisor-host`
   even though the server image was published and 4,798 cached input paths were
   unchanged. Record CI wall time separately from production activation time.
