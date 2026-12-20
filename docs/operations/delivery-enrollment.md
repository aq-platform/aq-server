# Enroll a repository in automatic delivery

One AQ project delivers a code task through one branch, `refs/heads/aq/<task-id>`, and one pull request into the repository's default branch. Start enrollment with a single task. Widen it after AQ has recorded the merge and a dependent task has started from a commit containing that merge. [Delivery specification](../specs/0019-integrated-delivery.md)

## Add a project in the dashboard

On a configured installation, go to **Settings → Projects → Add project** as the owner. Choose an existing repository with a default branch or create a private repository. Choose the installed GitHub owner, repository name, project name, worker environment and execution defaults. For new repositories the GitHub App path requires a free name and creates a README on main. The existing-repository path reads the default branch from GitHub.

AQ provisions a Graph workspace, registers and syncs the central Git repository, installs a project binding, and enables execution and pull request delivery for this binding generation. New tasks are eligible immediately. The installation's optional task allowlist still applies. Use a delivery playbook that accepts enrolled projects. Configuring the installation is a one-time step. The dashboard needs Graph workspace provisioning with the configured bootstrap identity, terminal protection, source retention, profiled execution, GitHub delivery, central Git smart HTTP, and a working GitHub connection. Credentials stay on the host. No project-specific vault edit or restart is needed.

For an interrupted setup, choose **Resume adding project** and **Retry same operation**. AQ reuses the original identifiers and resumes from the saved step. For a refusal, correct the problem before submitting a new request. An existing name requires the existing-repository flow when using the GitHub App.

Use **Configure** to change the display name and defaults. Use **Stop project** to prevent new launches. Before **Delete project**, settle held attempts, pending deliveries and open operations. Confirm the name and provide the removal reason. AQ keeps the history, the Graph workspace and the GitHub repository. Connecting the same repository again creates a fresh project.

The owner API exposes choices at `GET /api/repositories/projects`. To register, send `POST /api/repositories/projects` with a new operation UUID, mode (`existing` or `create`), name, github (owner and name), credential_profile, environment, default_role and default_intelligence. Reuse the identical request on an incomplete receipt. Only a bound receipt with execution enabled confirms setup.

## Prepare GitHub

1. Give the existing AQ GitHub App installation access to the repository. Verify its canonical owner/name, numeric repository ID, default branch and permitted merge methods with `gh api 'repos/{owner}/{repo}'` from the target checkout. AQ needs to create and update pull requests, read checks and branch rules, and write contents. An installation token scoped to the repository should be able to read its metadata and applicable rules.
2. Inspect a representative pull request's checks on its **head SHA**. Choose jobs that run on every eligible PR, including documentation-only changes. Release jobs triggered only by tags or pushes to the default branch cannot gate that PR. Run the jobs successfully before requiring them.
3. Require those checks on the default branch, pin the producer of each check, and require the tested branch to be current. Verify the effective rules using `gh api 'repos/{owner}/{repo}/rules/branches/main'` (substitute the default branch). Include classic branch protection in the check when present. Keep AQ subject to the same rules. For `aq-server`, the owner must add GitHub Actions job `deploy tests` to branch protection's required checks; it runs on pull requests and merge groups and checks the combined deployment-name inventory. For `aq-graph`, the pilot requires GitHub Actions jobs `check` and `deployment`. The latter exercises a disposable recovery drill.

### GitHub Free private repositories

When GitHub.com explicitly reports that branch rules require a plan upgrade, AQ independently verifies that the repository is private, the base branch is unprotected and no required checks are configured. An ordinary access denial still stops delivery. Protected-branch operations such as accepting a changed head continue to require actual protection.

Enable GitHub Actions and add a `pull_request` workflow that runs on every PR into the default branch. AQ requires at least one GitHub Actions job on the exact PR head, plus a successful result from every reported job, status and explicitly requested check. Skipped and neutral jobs cannot qualify. AQ rechecks the head before sending the merge. If no eligible CI appears, the checks log explains what to enable and verification fails at the configured deadline.

This gate applies to AQ merges. Other writers can still merge outside AQ on an unprotected branch. Use enforced branch rules where that distinction matters.

## Prepare central Git and AQ

1. Configure one central aq-git credential profile for the exact repository HTTPS URL. Mint renewable, single-repository App tokens for central Git. Its profile needs contents-write permission. Mount the App key only in the trusted components that mint tokens. The server performs PR operations with the App. Workers access central Git with their own attempt grants. [Central Git credential setup](https://github.com/ElectricJack/aq-git/blob/main/deploy/github-app/README.md)
2. Verify that the AQ project resolves to the same repository, binding generation and default branch. An existing seeded project may predate repository onboarding. Check its actual central Git origin, including for a public repository where anonymous reads succeed.
3. Verify that the binding permits the task-branch prefix. Run `scripts/add-task-ref-prefix.py PROJECT_ID` to inspect an existing binding. Its apply mode performs a drained generation change. Active transfers, checkpoints and candidates can belong to historical tasks. A refusal leaves that history in place. Resolve the migration strategy for those handles before modifying the live binding.
4. Select the named default branch as the source of new work. `scripts/bind-project.py PROJECT_ID --branch refs/heads/main` describes the change. Its apply mode syncs and retains a commit and emits the configuration entry. Preserve existing placement and priority when updating the entry. Increment the profiled execution revision when its content changes.
5. For a seeded project, record the verified delivery destination through the owner endpoint `POST /api/repositories/adopt`. Pin the operation ID, project, repository UUID, binding generation and canonical GitHub remote. AQ checks the retained base and forge identity. Save the receipt and reuse the operation ID on retry. PR-only projects grant writes to `refs/heads/aq/` and keep the default branch protected. The [seeded-project adoption guide](../implementation/D2.md#adopting-a-seeded-project) includes the request and CLI.
6. Use a server image that includes delivery (every ordinary build since the Epic 0 flag was retired), and install a compatible worker, its matching sandbox helpers and central aq-git with smart HTTP enabled. Verify the private Git socket, lookup of an enrolled attempt's grant, and the legacy result path on the same worker. Record a restorable backup before upgrading the live database and rehearse the upgrade on a separate copy.

## Verify task commit attribution

For a multi-user installation, use individual AQ logins. Tasks created with a shared desktop login carry the shared account's email. Git stores this address in the commit, including when the repository is public.

Upgrade worker-side aq-git and the workers before enabling the server that sends task authors. Create two tasks in the same repository from different AQ accounts. Compare the **Requested by** field on each task with the author of its task-branch commit. Repeat after returning one task for repair. Inspect the task commit SHA with:

```sh
git show -s --format='author    %an <%ae>%ncommitter %cn <%ce>' <task-commit-sha>
```

The author email should match the task creator's AQ account, and the committer should identify the worker. Check the PR's merge actor separately. Both tasks use the same repository binding.

## Activate and prove one task

Qualify the routing and delivery policies together against the target catalog. Each namespace pins its catalog. Preserve the old routing artifact, fixtures, approved capabilities and activation record when opening a new namespace. Verify that an ordinary routing task still reaches its intended level, and that a task outside enrollment still settles.

Scope the pilot policy and its host enrollment to the same project and task IDs. Verify the sealed artifact digest, its capability grant, the grant's lifetime and its active binding before making the task ready. A grant issued for a short rehearsal needs an enduring owner-approved replacement before unattended operation.

In the server vault, add the project UUID and first task UUID to the delivery configuration. Supply the actual private socket shared with central aq-git.

```toml
[delivery]
git_http_socket = "/run/aq-git/git-http.sock"
project_allowlist = ["<project UUID>"]
task_allowlist = ["<first task UUID>"]
```

The task list applies to both the configured project list and dashboard enrollments. An empty project list leaves only dashboard enrollments. An empty task list disables new delivery attempts. Omitting the task list enables delivery for all new tasks of enrolled projects. An attempt keeps the route recorded with its grant through worker restart and subsequent enrollment changes.

Watch AQ publish the task branch, open or recover the PR, observe all required checks on the candidate SHA and merge under branch protection. Compare GitHub's actual merge commit to AQ's persisted merge evidence. Verify the remote and central task refs are gone, and Graph has acknowledged completion. A manual merge cannot exercise these steps. For the first dependent task, verify that the retained checkout includes the recorded merge. Exercise repair on a failed check and reconciliation after a lost merge reply on an isolated stack.

Expand the project enrollment only after these checks pass. When pausing a rollout, stop handing new attempts to the delivery path and reconcile the attempts that already hold grants. Preserve their PRs, merge evidence and routing binding during recovery.

## Restore a saved delivery family after rollback

Use `aq playbook source show --source-id delivery` to check the active
predecessor (`active.artifact`) and the saved family (`latest.run`). Compare
both to the rollout record. Restore all of the children and the parent from
that exact authoring run with the owner's command.

```sh
aq playbook source restore --source-id delivery --run "$saved_run" \
  --expected-artifact "$active_artifact"
aq playbook source show --source-id delivery
aq playbook catalog activations
```

The source must still have the same document, record and facts as the
saved family. A newer authoring attempt, a different active predecessor or
an already active target causes a conflict. After a lost response, read
the source and bindings before deciding whether to retry. Check each child
digest as well as the parent. Existing runs keep their pinned artifacts.

If a pilot fails, verify that the target is still active and run
`aq playbook source rollback --source-id delivery` once. Confirm the prior
family is active and inspect in-flight work separately. Each rollback steps
back another version.

## Upgrade the retained modular delivery document once

This upgrade applies only to the original six-child modular policy, after
the family has passed a live pilot. The project owner must explicitly enable
delivery for a new project. The host issues an attempt grant for eligible
projects. The policy reads a granted result before making changes. It keeps
the existing per-project check lists and uses the forge's protected branch
requirements for new projects.

Back up the installation first. Use a protected operator environment with
`DATABASE_URL` pointing to that installation. Build the optional tool without
enabling scoped playbooks. The feature is absent from normal server builds.

```sh
cargo build --locked -p aq-playbook-authoring --release \
  --example delivery_enrollment --features delivery_enrollment
tool=target/release/examples/delivery_enrollment
"$tool" --plan "$active_artifact"
```

Review the policy change, case counts and replacement digest. The expected
baseline has six children and 62 parent cases. The upgrade produces 63
parent cases. Use the owner UUID of the active delivery namespace.

```sh
"$tool" --stage "$active_artifact" "$replacement_digest" "$owner_uuid"
aq playbook source show --source-id delivery
```

Staging saves the updated Settings document and an inactive family together.
It neither submits authoring work nor activates the replacement. Review
the saved run and active predecessor before using the restore command
above with the returned `staged_run`. Verify each binding after activation.
Rollback once to return to the original six-child family. Settings keeps
the updated document and the saved version remains available for restore.

## Automatic repair of held pull requests

AQ creates one repair task for a held PR head when required PR checks or
merge-group checks show a code or test failure. The task carries the failing
head, check names and redacted log excerpt, along with the original requirements
and acceptance criteria. Its dependency keeps the original task in delivery
with its result, source custody and receipts.

The repair receives a lease on the existing PR branch. AQ checks the submitted
commit's ancestry and publishes it to the same branch, which triggers the
PR's checks. AQ posts a finding on the PR and both tasks when the repair diff
shows possible test removal, weakened assertions, skipped tests or disabled
CI. This check needs central Git's `diff.patch` capability and the GitHub
App's permission to comment on the PR. Changes whose coverage is unclear
still need review.

Project pauses, task holds, draft PRs and explicit queue removals prevent repair
dispatch. Delivery verifies green checks before resuming and requires a fresh
queue approval for the final head when the PR has an approval hold.
`delivery-limits.repair_attempt_limit` defaults to two attempts per PR. If
the final attempt still leaves a confirmed failure, AQ opens an owner decision
and keeps the original task held. A failed check without enough evidence to
distinguish a code failure from a runner or setup failure stays in normal
delivery follow-up.

## Enable a development environment separately

Opt in each project's named deployment target and its approval policy. Use the recorded merge SHA to select a build, retain its immutable digest, dispatch the existing release mechanism and verify the running environment reports that revision or digest and passes readiness. Reconcile a delayed or repeated dispatch against the latest desired generation. Keep merge completion visible while a deployment waits or fails. Production promotion follows its own approval rule.

## Dynamic GitHub App profiles

For an owner registering repositories through the dashboard, use HTTPS with
`credential_profile` set to `aq-github-app`. The existing static profile
workflow above continues to work. Do this setup once for the installation.

1. Upgrade central Git to a build supporting the `github_app` profile. In the
   operator credential map add `"aq-github-app": {"kind": "github_app", "token_dir": "/run/aq-project-grants"}`.
   Preserve the other entries. An older binary cannot parse this profile.
2. Share one dedicated directory between the server and central Git, writable
   only by the server. Both processes run as the directory owner. Set the
   directory mode to 0700 and mount it read-only in central Git. Do not put
   existing credential maps or keys in this directory.
3. In the server vault set `github_app_token_dir = "/run/aq-project-grants"`
   under `[onboarding]` (use the server's mount path). The API base must
   match `[delivery.github]`. Configure one installation per supported
   owner. The installation needs access to eligible repositories, with
   contents and workflows write permissions. The latter permits publishing
   branches that include workflow changes. The existing App key stays in
   the server vault.
4. For **private repository creation** only, install the matching
   `aq-host-control` executable. On the host, opt in with the top-level
   `private_repository_owner = "your-organization"` in its configuration.
   Use the existing service account with an authenticated `/usr/bin/gh`
   authorized to create private repositories for that organization. Keep
   the host login on the host. The App must already cover newly created
   repositories. Host shell access is unnecessary.
5. Confirm existing Git profile labels and operations after deployment.
   Exercise a new repository with the dashboard and verify sync, a task
   branch and publication. The host accepts one fixed private-create request
   through the existing spool. It writes a receipt with the GitHub repository
   ID. An interrupted seed resumes against that same ID. An existing
   repository requires the onboarding workflow. Never delete or recreate
   a repository to recover from a lost receipt.

The server issues separate single-repository grants for Git transport,
verifies their numeric ID, remote identity, permissions and expiry, then
installs them atomically with mode 0600. The server checks every minute
and renews within 15 minutes of expiry. The Git process checks scope and
expiry on every operation. A stopped project retains its binding until
deletion. After a deletion or terminal onboarding refusal the next refresh
retires the local grant, leaving the source repository and AQ history intact.

For rollback, stop new enrollments and settle in-flight work. Keep the
issuer or arrange an alternative credential before retiring a profile still
used by an active repository. Remove the host owner opt-in to disable new
private creation. Restore the matching server configuration and image, and
restore the previous credential map before downgrading central Git.
