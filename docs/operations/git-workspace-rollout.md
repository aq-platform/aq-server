# Git workspace rollout and recovery

Start with an ordinary repository, then advance the disposable pilot through
a private LFS repository, one direct child, six distinct direct children,
and a checkout with assets in a child. AQ qualifies LFS and direct mounts independently.
A mixed checkout requires the worker and selected environment to advertise
both `lfs_v1` and `submodule_v1`, and the parent and each child need their own
current source authority. Use conventional Git LFS and direct, mapped,
non-recursive children. Historical browsing, custom LFS protocols and locks,
extra hosts, nested children, repeated child repositories and unmanaged
dependencies are outside this rollout.

## Install readers and enroll the pilot

1. Use the immutable server and supervisor image digests from the protected
   release receipt. Keep the prior compatible release available. Before
   upgrading a disposable installation, record the active release, project
   bindings, environment qualifications, source receipts and current
   attempt IDs. Back up the database and protected Git storage together.
2. Keep `AQ_GIT_HTTP_SOCKET=/run/aq-git/git-http.sock` on central aq-git.
   Configure `[delivery].git_http_socket` with the same socket, and
   `[source_retention].git_socket` and `git_root` with the central UDS and
   persistent source root. Verify `aq-server readiness`, then verify
   `aq-git --socket /run/aq-git/central.sock --json capabilities` in the
   central container. Use the pinned worker runtime and run
   `aq-worker git-features` with the worker's actual config. Register the
   capable workers and verify the registered environments before enabling
   new assignments. Keep ordinary workers available during this step.

   The standard Compose installation uses these paths. `task_allowlist`
   contains the approved task UUIDs alongside any unrelated delivery tasks
   already scoped by this installation.

   ```toml
   [source_retention]
   git_socket = "/run/aq-git/central.sock"
   git_root = "/var/lib/aq/git"
   staging_root = "/var/lib/aq/source-staging"

   [delivery]
   git_http_socket = "/run/aq-git/git-http.sock"
   project_allowlist = ["<pilot project UUID>"]
   task_allowlist = ["<pilot task UUID>"]
   ```
3. Run an ordinary task and a two-worker checkpoint handoff. In CI the
   `update lifecycle suite` covers the updater's pre-update dump, upgrade,
   failed release rollback, and readiness. `two-worker recovery` restarts
   server and central readers after the first worker has checkpointed and
   stopped. The second worker uses a distinct store and picks up the saved
   edit before the ordinary dependent starts. Run these checks with
   `scripts/update-lifecycle` and `scripts/handoff-smoke --require-all`.
4. Read `git-rollout-<run_id>-<run_attempt>/readiness.json` from the protected
   `git-qualification` run for the exact commit and server digest. Use only
   the relevant pilot's `pass` to advance. The protected step resolves the
   release receipt independently and binds each result to its candidate,
   mode and qualification stage. `fail` records a failed check.
   `pending` names the missing prerequisite and includes its scheduled
   recheck when one is due. The X8 workflow rechecks on protected releases
   and its scheduled run. Fixture reports and the Linux image exercises
   supply their own evidence and cannot authorize a live pilot.
5. Use the disposable project and existing execution policy. Keep the
   repository ID, binding generation and commit together in the pilot
   record. For a direct child, establish the child's read share scoped to
   that parent and create the exact mapping through
   `POST /api/projects/{parent}/submodules`. Record the path, declaration
   digest, child binding and gitlink. For six children repeat this for each
   distinct repository. For a child with assets also verify its central
   inventory and scoped read grant. Scope new delivery with
   `[delivery].project_allowlist` and `task_allowlist` as described in
   [delivery enrollment](delivery-enrollment.md). Exercise only the
   intended stages using the candidate checked above.

## Diagnose and pause

Use task admission and readiness to inspect the affected task. Record its
source identity, exact commit, cause, responsible service, next action and
the recorded time. For `workspace_source_unavailable` read the detail and
the node inventory. A compatibility refusal belongs to worker runtime and
environment qualification. Register a compatible reader and let the
ordinary poll re-evaluate the task. For `slot_resources_short`, compare the
required and available disk bytes before clearing a disposable cache or
adding a compatible node. A lost notification is covered by subsequent
polls and the persisted observation. A `source_observation` wait is
revisited by the existing [bounded sweep](source-readiness.md). A missing
child mapping or share belongs to the source binding owner. Correct the
specific repository mapping, binding generation or scope, then observe
pickup of the same task. Inspect a failed handoff for
`handoff_candidate_not_ready` or the source observation and restore central
availability before checking the original candidate and successor.

Pause advance of the affected pilot and remove its **new** tasks from the
delivery task allowlist. Preserve the entries for unrelated delivery work.
Keep existing pilot recovery eligible where a successor still needs the
delivery route. Preserve project bindings, readers, Git sockets, child
shares, handles, caches, GitHub App access and authorized delivery
operations for in-flight work. Use a state-compatible release rollback and
verify readiness and an ordinary task again. On an updater-managed
installation use `aq-updater status` to confirm the previous release is
compatible and `aq-updater restore-previous` to select it, following the
existing updater procedure. An older image that cannot
read the retained sources is unsuitable while those consumers remain.
If a backup restore is needed, use an isolated installation first.

Recheck the specific failed operation against current authority using its
existing operation and receipt. If a source remains unavailable, record
the changed source diagnosis once for its responsible service. Leave the
task and attempt budget intact. Repeated polls on unchanged conditions
should leave one diagnostic. The scheduler matrix and submodule mapping
tests exercise deduplication, lost notifications, capability recovery and
pickup without an extra attempt.

## Restore and retire custody

For LFS, capture with `POST /api/source-retention/lfs-backups` using
`operation_id`, `backup_id`, `task_id`, and `expires_at_ms` before
releasing task consumers. Repeat an interrupted capture with the original
payload and operation ID. For direct child pins keep the parent checkpoint
receipt and all child dependency receipts and handles. Quiesce writers and
take the updater's PostgreSQL backup and a matching snapshot of the
protected source volume, including retained Git objects, custody records,
bundles and LFS bytes. Preserve their pairing and limit both to the
backup's authorized readers.

Restore the paired database and source snapshot with the originating
worker and the upstream offline. Verify
`POST /api/source-retention/lfs-backups/{backup}/restore` and the parent
checkpoint's child receipts. On a clean checkout compare the reverted
tip and the intermediate asset against the recorded object digests.
Unbundle the retained child and check its exact commit A, file hashes
and asset, even if the recorded upstream main was B. The source custody
suite `bash crates/aq-server/tests/check-child-source-custody.sh` exercises
these LFS and child proofs with the real pinned aq-git and fresh databases.

Allow backup references to expire or release a disposable backup with
`POST /api/source-retention/lfs-backups/{backup}/release` after verifying
that its restoration window is closed. Let the normal sweeps release
handles and bytes. Confirm that another live consumer still restores its
bytes and only unreferenced storage becomes eligible for collection.
Use normal child dependency release on completion. Keep the original
retention periods.

The protected report records stage measurements and prerequisite revisits.
The CI handoff record includes transfer counts and charged bytes, receipt
counts, worker store size and peak RSS, wait and restore durations, and
failed handoff diagnostics. Source tests report reused child handles and
exact commits and content hashes. Record database dump bytes, source
archive bytes and restore time alongside that output. Compare like runtime
modes when using the measurements to decide whether to expand a pilot.

See the [updater procedure](../operations.md) for maintenance and recovery
commands.
