# 0024: Environments managed in the database

Date: 2026-12-14. Draft for owner review. Spans aq-server, aq-worker,
aq-playbooks and aq-dashboard. Changes spec 0017 §6.1 to §6.3; the rest of
0017 (placement, needs, builders, the base template, nodes pulling admitted
images) stands.

## 1. Intent

Owner, 2026-12-14:

- "I think we need a way to manage environments in the dashboard (and with aq
  cli) and we should probably move the settings into the db instead of just a
  markdown file."
- On why: "we are moving towards everything in the database because we want to
  be able to deploy to the cloud (and we are working on this downstream)."
- On who changes an environment: agents too, by proposal (option 2).

An environment's recipe becomes a record in the server's database. The owner
and supervisors read and change it from the dashboard and from `aq`. An agent
changes it by attaching a draft to its task. Nothing reads a recipe from a
repository.

This reverses the owner's 2026-11-21 choice ("A, recipe in the repo", 0017
§6.1). That choice bought two things, and this spec treats them as follows:

- **A tool change and the code that needs it land together.** Kept: an agent's
  draft is admitted when its task's pull request merges (§4.3).
- **One review path.** Given up: the recipe is no longer in the pull request
  diff. It is reviewed in AQ (§4.4).

## 2. How it works today (origin/main, 2026-12-14)

- A recipe is `.aq/environments/<name>.md` in the project's repository:
  frontmatter (`name`, `default`, `provides`) and `## Install`, `## Check`,
  `## Warm` lists (0017 §6.1).
- `environment.build {subject}` finds the recipes at the task's result head
  through aq-git (`aq-environments/src/commands.rs`, `recipes_at`), queues a
  job, and a builder node fetches that commit and reads the files.
- `environment.admit` writes a row of `environment_versions` (image digest,
  `provides`, toolchain, harnesses, `recipe_sha256`, `recipe_blob_id`) and adds
  the version to the project binding's `allowed_environments`. The recipe text
  is not stored.
- Nodes read `GET /v1/worker/environments`, pull each image and report the
  ones they hold; migration 0290 records that per boot.
- The CLI has `aq environment try NAME` and `aq environment job show`, both
  for an agent in a task.
- The dashboard shows environments only by name: the project form's dropdown,
  the binding's allowed list and an execution profile's pin. Nothing shows a
  recipe, a version or node readiness.
- Other Settings documents (roles, execution profiles) are Markdown in
  `role_documents`, edited in the dashboard through one shared editor
  (`ProfileDocuments.tsx`). A save overwrites the row and a delete removes it;
  `revision` there is a concurrency check, not a history
  (`aq-role-settings/src/store/mutation.rs`).
- `## Warm` commands are not run by the builder. It returns them as metadata
  and nodes run them later for the build cache.
- The project's default environment is recorded twice: `default: true` in a
  recipe and `default_environment` in the binding.

## 3. Goals, non-goals, anti-goals

Goals:

- The database holds every recipe and every revision of it. A version can be
  rebuilt from its stored text.
- The owner and supervisors list, read, edit and retire environments in the
  dashboard and with `aq`. The two use the same commands.
- An agent proposes a change from its task, tries it, and it takes effect when
  the task merges.
- The dashboard shows, per environment: what it provides, its admitted
  versions, which nodes hold it, drafts waiting, and the last failed build.
- No recipe file remains in any repository, and the server has no code that
  reads one.

Non-goals:

- The AQ base template's recipe (aq-worker `packaging/sandbox`) and the boot
  config's seed definitions. The base is a release artifact built from
  aq-worker's source, and spec 0022 is changing how harnesses reach it. The
  page shows it read-only (§4.6). Owner agreed, 2026-12-14.
- Re-admitting an older version by hand. Saving the older text builds a new
  version. **(call)**
- Changes to placement, needs, builders or how nodes pull images.
- Merging environments into execution profiles (rejected 2026-12-14: a profile
  is shared across projects, a toolchain is not).

Anti-goals, a failure even if it works:

- Two sources of truth: a repository file that is still read, imported or
  synced after the cutover.
- Policy in server code. When to build, when to admit and whether the owner
  must approve are playbook decisions. The server provides the operations.
- An edit interrupts a running attempt, or a broken recipe stops a project.
  Attempts keep the version they started in; a failed build leaves the
  admitted version in place.
- An image that was not scanned and admitted runs a task.
- A hard-coded limit. Every bound is a Setting.

## 4. Design

### 4.1 Approaches considered

- **A. Database is the source; agent drafts ride on their task.** Chosen by
  the owner. Direct owner edits, and agent changes still land with their code.
  Cost: the recipe leaves the pull request diff.
- **B. Repository stays the source; dashboard and CLI sit on top**, an owner
  edit opening a pull request. Rejected: an edit is never immediate and the
  definition is not in the database, which the cloud deployment needs.
- **C. Repository file imported into the database.** Rejected: two sources of
  truth.

### 4.2 The record

An environment's recipe is Markdown in the 0017 §6.1 format, so the existing
parser and bounds apply, with one change: `default` leaves the frontmatter.
The binding's `default_environment` is the only record of the default, set
with the existing project settings command. **(call)**

Revisions get their own table. `role_documents` keeps no history and is not
scoped to a project, so it is not reused; the dashboard's Markdown editor
component is. **(call)**

Each revision has a state:

| State | Meaning |
|---|---|
| draft | Saved. Not built, or its build failed. |
| built | An image exists for these exact bytes, scanned, not admitted. |
| admitted | Recorded as an environment version. |
| retired | Removed by the owner. No new attempt is placed in it. |

A draft belongs either to the owner or supervisor who saved it, or to one
task. A task holds at most one draft per environment name; saving again
replaces it.

What is kept **(call)**:

- An admitted revision's text is kept as long as its version is (the existing
  `keep_versions` pruning), so any kept version can be rebuilt.
- A draft of a task that is still open is never deleted.
- Drafts of finished or abandoned tasks, owner drafts that were replaced, and
  failed builds are rolling records: keep the newest N per environment (a
  Setting), delete at completion.

`environment_versions` gains the revision it was built from and drops
`recipe_blob_id`. The environment's id stays `<project>.<name>`.

### 4.3 Commands

All in the command registry, so the dashboard, `aq` and supervisors share one
surface. Owner and supervisor commands follow the supervisor authority model
(global: every project; project supervisor: its own).

| Command | Who | Does |
|---|---|---|
| `environment.list` | any | Environments of a project: provides, current version, node readiness, drafts, last failure. |
| `environment.show` | any | One environment: recipe text, revisions, versions, build log of the last failure. |
| `environment.save` | owner, supervisor | Saves a revision and emits `aq.environment.saved`. With `draft: true` it only saves, so it can be tried first. |
| `environment.propose` | agent | Saves the task's draft for one environment. |
| `environment.try` | agent, owner, supervisor | Builds a draft on a builder and runs one command in it. Exists; now takes the draft, not a file in the workspace. |
| `environment.retire` | owner, supervisor | Marks it retired and removes it from the binding. Refused while it is the project's only or default environment, or an execution profile pins it. |

CLI: `aq environment list | show | save [--draft] | propose | try | retire`.
`save` and `propose` take the recipe from a file or stdin. `try` from a task
still pushes the workspace, because `--run` needs the task's code. An owner's
`try` runs against the project's main head.

A task that continues an attempt whose environment was retired is placed by
the project's rule (0017 §5.4) as if it continued none. **(call)**

Host commands for playbooks, in the next host catalog version:

- `environment.build {subject}` builds the task's drafts instead of comparing
  files at the result head. A new form, `environment.build {revision}`, builds
  one saved revision.
- `environment.admit` is unchanged in meaning; it records the revision.
- New event `aq.environment.saved {project, environment, revision}`.

### 4.4 Flows

**Owner edit.** Optionally save as a draft and try it. Then save in the
dashboard or `aq environment save`. The default
delivery playbook hears `aq.environment.saved`, calls `environment.build`,
then `environment.admit`. A failed build shows on the environment with its
log; the admitted version stays in use.

**Agent change.** `aq environment propose web < recipe.md`, then
`aq environment try web --run "pnpm test:e2e"`. On `aq.work.result_ready` the
playbook builds the task's drafts; a failure returns the task to its agent, as
today. When the pull request merges, the playbook admits those builds. If the
task is abandoned its drafts are deleted.

A build is of exact bytes. If the agent proposes again after a build, the next
result is built again, and admit takes only the builds made for the result
that merged. **(call)**

**A task that changes only an environment** has nothing to merge. This
includes a new project's "Set up the sandbox toolchain" task (0017 §6.8). The
playbook admits its builds when the task's result is accepted. **(call)**

**Review of an agent's draft** (owner agreed, 2026-12-14). No separate review
by default. Nobody reviews a recipe today either: the GitHub App merges once
checks pass. The gate is the build, the recipe's `Check` commands and the
scan, plus one rule in the default playbook: an agent's draft is admitted only
if an `environment.try` of those exact bytes passed with a `--run` command.
That replaces the proof the project's CI gave while the recipe was in the
repository, and it is the only proof for a task that changes only an
environment. The draft shows on the task as a diff against the admitted
recipe, in the dashboard and in `aq environment show`. Because this is the
playbook's rule, its Settings document can drop it or require an owner
decision for a project.

`environment.build` therefore reports, per draft, whether a passing try of
the same bytes exists; the playbook decides what to do with that.

**Two changes at once.** A draft records the revision it was written against.
If another revision was admitted since, the build is refused with
`environment_changed` and the agent proposes again on the new text. An owner
save always wins. The same check runs at admit. If it fails there the code has
already merged, so the admit is refused, the admitted version stays, and the
playbook tells the project's supervisor, which files a task to reconcile the
two recipes. **(call)**

### 4.5 Builder

A job carries the recipe bodies. The builder stops reading
`.aq/environments/` from its checkout. It still fetches the job's commit for a
try's `--run`. A job built from an owner save names the project's main head.
`## Warm` stays metadata that the builder returns and nodes run.

### 4.6 Dashboard

A new page, Settings › Environments, under Execution.

```
Environments                                   Project: aq-dashboard ▾   [New]

Name   Provides                 Version  Admitted     Nodes   Waiting
web    node, pnpm, playwright   7        2 days ago   3 of 3  1 draft (task 41c2)
full   node, pnpm, postgres     2        9 days ago   2 of 3  build failed

▸ web
  Recipe   [editor, the shared Settings document editor]      [Try] [Save]
  Versions 7 (current) · 6 · 5        each: digest, toolchain, admitted, by
  Nodes    desktop ready · laptop ready · desktop-pg ready
  Base     aq-base 12 (current)
  Drafts   task 41c2 "Add ffmpeg": diff against version 7, try passed
  Last failure  none

AQ base   version 12, admitted 3 days ago · all environments rebuilt on it
```

The base row is read-only: its versions, and for each environment the base it
was built on and whether a rebuild on a newer base is pending or failed.

Also: on Settings › Execution, the Environment column becomes "Pinned
environment" and reads "placed by project" when empty.

### 4.7 Limits

The existing `environment_limits` Settings bound a saved recipe as they bound
a file today. New Settings: drafts kept per environment, and failed builds
kept per environment.

## 5. Cutover

Behind a compile-time feature, `managed_environments`, in each repository,
merged to main and removed once the epic is confirmed. A clean cut:

1. A one-time command reads each project's recipes at its main head and saves
   each as revision 1. Where the bytes match an admitted version's
   `recipe_sha256`, the revision is marked admitted and linked to it;
   otherwise it is a draft and the owner is told. The recipe's
   `default: true` is checked against the binding's `default_environment`; a
   mismatch stops the import for that project.
   Older admitted versions whose text is not at main head stay without a
   revision, show as "recipe not recorded", and leave through the normal
   pruning. A base-change rebuild (0017 §6.4) uses the current revision, which
   the import always has. **(call)**
2. The feature turns on. The server and builder stop reading repositories.
3. A task per project deletes `.aq/environments/`.
4. The import command and `recipes_at` are deleted with the feature flag.

Migration numbers are assigned by delivery.

## 6. Order of work

1. aq-server: the document kind, revision states, `environment.list`, `show`,
   `save`, `propose`, `retire`, and the read route for the dashboard.
2. aq-server and aq-worker: jobs carry recipe bodies; `environment.build` and
   `try` take drafts and revisions.
3. aq-playbooks: the host catalog version, the saved event, and the default
   delivery playbook's two flows.
4. aq-server: `aq environment` subcommands.
5. aq-dashboard: the Environments page and the Execution relabel.
6. The import command, the cutover, and removing the repository files.

Steps 1 and 5 can be shown on their own: the page lists today's environments
read-only as soon as the import has run.

## 7. Decided by the owner, 2026-12-14

1. Agents change environments by proposal (§1).
2. The database is the only source; no repository file remains (§1, §5).
3. No separate review of an agent's draft by default; a passing try is
   required by the default playbook (§4.4).
4. The base template is out of scope and shown read-only (§3, §4.6).

## 8. Left to the builder

- Table and column names, and whether revision states live on the Settings
  document row or beside it.
- The exact refusal codes and messages.
- How node readiness is joined for `environment.list`.
- Whether the import is a CLI subcommand or a server start-up step behind the
  flag.
