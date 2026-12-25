# Protected supervisor build cache for AQ releases

Examples use default deployment names. For an existing installation, preserve
its configured units, Compose project, images and state paths; see
[existing host configuration](deployment-name-audit.md#existing-host-configuration).

For normal deploys, use the immutable base described in
[AQ immutable image preparation](host-control.md#aq-immutable-image-preparation).
The cache policy below applies to release preparations that compile locally.

The AQ release adapter, `~/.local/share/aq/deploy/host-control/release.py`
(`prepare`), builds `Dockerfile.supervisor-host` from a pristine `git archive`
of a protected main commit. The adapter file is installed on the host and is
not kept in any repository. Until now its cache step was this rewrite:

```python
dockerfile = (tree / 'Dockerfile.supervisor-host').read_text()
dockerfile = re.sub(r'id=([^,\s]+)(,sharing=locked,target=/build/target)',
                    'id=aq-supervisor-host-protected-tree-' + tree_id + r'\2', dockerfile)
write(STAGE / 'Dockerfile.supervisor-host', dockerfile)
```

Each git tree got its own empty cargo target cache, so every main revision
(a test-only one too) was a cold release build. The #438 prebuild spent 18m16s
on aq-supervisor-host alone before it started on the vendored playbooks
binary.

`scripts/supervisor-release-cache.py` in this repository now does that rewrite.
The adapter keeps a pinned copy of it and calls it instead of the `re.sub`.

## What it decides

| Mode | When | Cache id |
| --- | --- | --- |
| `protected-content` | The build stage runs `scripts/content-mtimes.py` in the same `RUN` as cargo, before it, joined by `&&`, with its state in the target cache. It tracks every path the stage copies into `/build`, the base image is digest-pinned, and the Dockerfile's own id does not start with `aq-supervisor-host-protected-` | `aq-supervisor-host-protected-content-<key>` |
| `protected-tree` | Anything else: legacy Dockerfiles with the touch step, and any other unsupported layout | `aq-supervisor-host-protected-tree-<tree id>`, the adapter's original rewrite byte for byte |

`<key>` hashes the policy scheme, the Dockerfile's own cache id (the
content-mtimes scheme version), the build stage's instructions (comments
dropped: the toolchain image digest, `ENV`, the cargo commands and profile
flags), `rust-toolchain.toml`, `scripts/content-mtimes.py` and the sorted
cargo features. So:

- A **source or test change** keeps the key. content-mtimes gives each changed
  input a new mtime, and cargo rebuilds only those crates, including `vendor/`
  path crates and the vendored playbooks workspace. Branch switches and
  reverts with misleading mtimes are covered too (`scripts/test-content-mtimes.py`).
- A **toolchain, feature, build-recipe or scheme change** gives a new key, so
  the build starts from a new, empty cache.
- **Release and development caches stay apart.** A development build
  (`docker build -f Dockerfile.supervisor-host`, the smoke scripts) uses the
  Dockerfile's literal id. A Dockerfile whose literal id has the release prefix
  falls back to `protected-tree`, and the test checks that nothing else in the
  repository names that prefix.
- The pristine archive is not touched. The Dockerfile is written to the stage
  directory, and `--out` inside `--tree` is refused. `sharing=locked`, the
  commit-labeled tag and the build arguments do not change, so release builds
  on one cache still run one at a time.

Output is one JSON line: `mode`, `cache_id`, `dockerfile`, and either `inputs`
(the key's inputs) or `reason` (why it fell back).

Tests: `python3 scripts/test-supervisor-release-cache.py` (CI lint job). It
checks the policy cases and runs real cargo over protected revisions that share
one cache. Each of those builds is compared with a clean build.

## Install (global supervisor, with the owner's approval)

Do this after the change is on protected main. `$AQ_SERVER` is a clone of
aq-server and `$REV` is the qualified main commit.

```sh
HC=~/.local/share/aq/deploy/host-control
Q=$(mktemp -d)
git -C "$AQ_SERVER" fetch origin
git -C "$AQ_SERVER" merge-base --is-ancestor "$REV" origin/main      # must succeed
git -C "$AQ_SERVER" archive "$REV" | tar -x -C "$Q"
python3 "$Q/scripts/test-supervisor-release-cache.py"                 # must pass
cp "$HC/release.py" "$HC/release.py.bak-$(date -u +%Y%m%dT%H%M%SZ)"
install -m 644 "$Q/scripts/supervisor-release-cache.py" "$HC/supervisor-release-cache.py"
sha256sum "$HC/supervisor-release-cache.py"                           # record it with $REV
```

In `release.py`, replace the three lines quoted at the top with the following
(it needs `import json`):

```python
plan = json.loads(sp.run(
    ['python3', '-I', str(Path(__file__).with_name('supervisor-release-cache.py')),
     '--tree', str(tree), '--tree-id', tree_id,
     '--features', 'project_environments,supervisor_full_access,provider_records,scoped_playbooks',
     '--out', str(STAGE / 'Dockerfile.supervisor-host')],
    check=True, capture_output=True, text=True).stdout)
print('supervisor target cache:', plan['mode'], plan['cache_id'], plan.get('reason', ''), flush=True)
```

Keep the `docker build` call as it is. The features passed to the script must
be the `CARGO_FEATURES` build argument. The string above is the current
production feature string (`PRODUCTION_FEATURES` in `scripts/release-pair.py`,
`CARGO_FEATURES` in `server-image.yml`). The adapter pins it, so update it
here too when it changes; see
[Production feature string](host-control.md#production-feature-string).

**Rollback:** copy `release.py.bak-*` back. Old `protected-tree-*` caches stay
in place and are not used again.

## Check

1. **Dry run against the current main tree**, without building. The output
   must say `"mode": "protected-content"`, and the diff must show only the
   cache id line:

   ```sh
   python3 -I $HC/supervisor-release-cache.py --tree "$Q" \
     --tree-id "$(git -C "$AQ_SERVER" rev-parse "$REV^{tree}")" \
     --features "$(python3 -I "$Q/scripts/release-pair.py" features)" --out /tmp/aq-cache-check/Dockerfile.supervisor-host
   diff "$Q/Dockerfile.supervisor-host" /tmp/aq-cache-check/Dockerfile.supervisor-host
   ```

2. **First preparation** through the adapter's `prepare` entry point, the same
   one production uses, for `$REV`. This one is cold. Record the elapsed time.
3. **Next preparation** for the next main revision, or a test-only one. It must
   show the same cache id, and `content-mtimes: N new or changed` in the build
   log. Cargo should compile only the crates that changed. Record the elapsed
   time.
4. Check the image labels:
   `docker image inspect aq-supervisor-base:sha-<sha12> --format '{{json .Config.Labels}}'`
   must show `org.opencontainers.image.revision` equal to the full commit, and
   `io.agent-q.supervisor-features` equal to the features.
5. Add the observed times and the cache id to the task. The operational issue
   is resolved only after a real production preparation has been recorded.

## Measurements

These are sandbox measurements, not host Docker timings and not CI timings.
They were taken on 2026-12-06 against aq-server main a024b5a2e069 plus this
change, on 8 cores (WSL2) with `CARGO_BUILD_JOBS=2` as in the Dockerfile. The
features were the production feature string of that time (it included the
since-retired `supervisor_full_access` flag), with the release profile. Each run emulated the build stage without Docker: archive, this
policy, a copy to one fixed build path with the archive's mtimes,
content-mtimes, then both cargo builds in the cache the policy chose.

| Preparation | Cache | aq-supervisor-host | aq-playbooks | Total | Binaries |
| --- | --- | --- | --- | --- | --- |
| First (empty cache) | content | 1046.6 s, 360 units | 211.5 s, 105 units | 1258.8 s | A |
| Test-only change (`crates/aq-server/tests`) | same | 0.8 s, 0 units | 0.1 s, 0 units | 1.7 s | identical to A |
| Command registry and vendored playbooks CLI changed, every mtime set to 2000-01-01 | same | 656.5 s, 3 units | 150.3 s, 1 unit | 807.6 s | B |
| Revert to A, every mtime set to 2000-01-01 | same | 712.8 s, 3 units | 155.8 s, 1 unit | 869.9 s | byte-identical to A |
| Independent clean build of B (warm cache moved aside) | new | 1256.3 s, 360 units | 185.1 s, 105 units | 1442.3 s | byte-identical to B |

B's host binary contains the changed registry text, and B's `aq-playbooks --help`
shows the changed description. Under the old rewrite, the test-only revision
would also have been a cold build, because it is a different tree.

The bottleneck that remains is any change to a crate that aq-server depends
on, or to aq-server itself. That means a release rebuild of aq-server (the
largest crate) plus the ThinLTO link of aq-supervisor-host, about 11 to 12
minutes here. Relinking the playbooks binary after a change to its CLI takes
about 2.5 minutes.
