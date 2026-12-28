# 0023: Scoped playbooks, edited in the Playbooks tab

Date: 2026-12-12. Draft for owner review. Spans aq-server, aq-playbooks and aq-dashboard.

## Intent

Owner, 2026-12-12: "The delivery playbook should be a project setting, not
something global that is applied, each project should be able to have its own
playbooks." And: "All editing of playbooks should happen through the playbooks
tab."

A playbook becomes a library item the owner manages in one place. Any playbook
can be added, edited, compiled, looked back at and deleted in the Playbooks tab.
Each project chooses, in Settings, which playbook routes its tasks and which
delivers its results. A playbook split into a parent and children is browsed as a
tree, so each compiled workflow is small enough to follow.

Why now: the delivery document was split into a parent and six children on
2026-12-11. It still carries a table of enrolled projects because the playbook
has nowhere else to read a project's required checks, and three compiles in a row
stopped on feedback the owner could only see in the server log.

## How it works today

- **Two built-in playbooks.** `delivery` and `routing` are rebuilt in code at
  startup. Their Markdown lives in Settings (`global.documents.delivery`,
  `global.documents.routing`). Saving the setting compiles at once.
- **Registered playbooks** keep their Markdown on the source record and can be
  edited and removed, but only through commands. No dashboard page offers it.
- **One activation per binding, for every project.** The engine loads one
  namespace. An event's scope is the fixed word `project`, so the project of a
  result never chooses which playbook handles it.
- **Children exist.** Compiling one document can produce child playbooks, each
  stored as its own source under the parent. The source list hides them.
- **Every compile is kept**, but the API returns only the active one and the
  newest one.
- **Compile feedback is partial.** A compile ends saved, question, refused,
  unable or failed. A question names the previously proven cases that now behave
  differently, but the step and the differing value are written only to the log.
- **The Playbooks tab is read-only.** It lists compiled definitions with an
  "Other versions" expander and draws one workflow graph per definition.
- **Only the owner can start a run** (`playbook.run.start`). A playbook can
  create tasks; a task cannot run a playbook.

## Goals

1. Every playbook is editable. Nothing is built in after install.
2. A playbook has a scope: the server, or one project.
3. Each project chooses its routing playbook and its delivery playbook in
   Settings. A default pair is installed with AQ and applies to every project
   that has not chosen.
4. Playbooks read project facts (such as required checks) from project Settings.
5. The Playbooks tab adds, edits, compiles, deletes and shows old versions.
6. Parents and children are browsed as a tree; selecting a child shows the
   child's own compiled workflow.
7. Compile feedback is visible in the tab, down to the differing step and value.
8. Supervisors are told when a compile does not save and can fix it themselves.
9. A task's agent can run a playbook of its project and wait for the result.

## Non-goals

- A new kind of task. A task that runs a playbook is an ordinary task whose
  agent calls the run command.
- A per-playbook switch for which playbooks agents may run. Owner: agents may run
  anything in their project for now.
- A redesign of the project Settings page. It will need one as per-project
  settings grow; that is a separate spec. This one adds one section to it.
- A namespace per project in the engine.
- aq-playbooks as a product usable without AQ (a generic host, a compile
  command, a long-running driver, a file store). Raised by the owner on
  2026-12-12 and left for its own spec. To keep that door open, the playbook
  library added here (records, versions, compile feedback, scope) lives in a
  crate that does not depend on aq-server. (My call.)
- The supervisor role documents (`global.documents.global_supervisor`,
  `global.documents.project_supervisor`). They are not playbooks and stay in
  Settings.

## Anti-goals

- Constraints on what a playbook may express. Owner: "playbook workflows are a
  domain specific language. It's essentially a scripting system. We don't want
  constraints on that." No kinds, no permitted-command lists, no rules about
  which playbook may call which.
- A project that silently delivers nothing, or merges without checks, because
  nobody assigned or configured it.
- Two playbooks acting on the same result.
- A list of projects or their check names inside any playbook document.
- Feedback that can only be read in a server log.

## Approaches considered

**A. Assignment per project, one engine (chosen by the owner).** Each project's
choice becomes an activation scoped to that project. The engine already matches
an event to activations by a scope label; the label becomes the project. One
shared playbook is compiled once and assigned to many projects.

**B. A namespace per project.** Strongest isolation, but the server loads exactly
one namespace, so loading, the driver and every inspection route would change,
and a shared default would have to be copied into every namespace.

**C. A dispatcher playbook that calls each project's playbook.** No engine
change, but a playbook can only call playbooks named when it was compiled, so
every assignment change would recompile the dispatcher, and the project table
would be back in a document.

## Design

### 1. Playbook records

- A playbook has an ID, a name, a purpose, a scope, a Markdown description and
  its compiles. Scope is `server` or one project. A name is unique within its
  scope.
- The `builtin` kind is removed. `delivery` and `routing` become ordinary
  server-scope playbooks.
- **Install.** A new installation gets `delivery` and `routing` from files
  shipped in the server image: the Markdown and the artifact already compiled
  from it. No authoring agent is needed to start delivering. After that the
  server never overwrites them. (My call: a first compile that fails would leave
  a fresh install delivering nothing.)
- **Existing installations.** A migration copies the Markdown from
  `global.documents.delivery` and `global.documents.routing` onto the two
  records, keeps their active artifacts and history, and removes the two Settings
  keys.
- **Abilities come from the description alone.** Owner: "We should not be
  restricting what can be included in a playbook before it's compiled." A
  playbook has no kind and no list of permitted commands chosen in advance. The
  compiler may use any command and any event in the host's catalog that the
  description calls for. The compiled artifact then states exactly which
  commands it calls and which events it reacts to, and those are the playbook's
  abilities until the description is changed and compiled again.
- The tab shows a playbook's abilities ("Calls", "Reacts to") on its Workflow
  tab. A compile that changes them says so in its feedback, as the comparison
  already does today.
- Scope is where a playbook is kept and who sees it in their lists. It places no
  limit on what the playbook may do or call.
- Children stay as they are: records under a parent, produced by compiling the
  parent's document, with no document of their own. They take the parent's scope.
- Any playbook may call any other playbook its description names, in any scope.

### 2. Assignment in Settings

- `global.playbooks.delivery` and `global.playbooks.routing` name the default
  pair. They start as the installed `delivery` and `routing`.
- `project.<id>.playbooks.delivery` and `project.<id>.playbooks.routing` name a
  project's own choice. Empty means "use the default".
- A project may choose any server-scope playbook or any playbook of its own
  project. The server refuses anything else.
- The dropdowns list every playbook the project can see. Beside a choice whose
  compiled artifact does not react to that job's event, the page says so in
  plain words ("this playbook does not react to results becoming ready"). It is
  information, not a refusal.

### 3. Engine: activations scoped to a project

- An event carries the scope `project:<project id>` instead of `project`.
- For each project and each role (routing, delivery) the server keeps one
  activation of the assigned playbook's active artifact with that same scope.
  The engine's existing rule, "run the activations whose scope equals the
  event's", then picks exactly one playbook per result.
- The server rewrites the affected activations when a project's assignment
  changes, when the default changes, when a project is added, and when a
  playbook's compile is saved (for every project assigned to it). Children are
  activated with their parent, as today.
- A playbook assigned to no project has no activation and reacts to no event. It
  can still be run by hand or by an agent (section 7).
- Routing follows the same resolution as delivery wherever the server asks the
  routing playbook for a decision.
- **The home project goes.** Today the server treats the namespace's own project
  as "the project" in run start, the integration binding lookup, credential
  profiles and grants. All of these move to the project of the event or of the
  caller. This is in scope and is most of the server work in steps 3 and 4.
- A result already in a delivery run when its project's assignment changes
  finishes on the playbook that started it.

### 4. Project facts

- New project Settings: `project.<id>.delivery.required_checks` (list of check
  names) and `project.<id>.delivery.renumber_migrations` (yes or no). The
  repository name is already a project property.
- The host gives them to a playbook as facts of the event's project, next to the
  facts it already reads about the task.
- The installed delivery document loses its "Enrolled projects" table and the
  sentence that only aq-server renumbers. It reads the facts instead.
- A project whose required checks were never set is not delivered: its results
  are held with the reason "delivery is not configured for this project" and the
  project supervisor is told. An explicitly empty list is a valid answer for a
  project with no CI: its results merge without waiting for checks. (My call, to
  meet the first anti-goal without holding projects that have no checks.)
- The migration fills these settings for the seven projects from the table in
  today's document. That table holds only the repository, the project ID and the
  check names; the merge method is the same for all and stays in the document.

### 5. Editing and compiling

- Saving the Markdown no longer compiles. The record keeps the saved description
  and whether it differs from the one last compiled.
- When the owner finishes editing, the tab asks "Compile your changes to this
  playbook?" Compile starts a compile run; "Not now" keeps the saved text and
  marks the playbook "edited, not compiled". The active artifact changes only
  when a compile is saved.
- A compile ends as one of: saved, needs an answer, refused, unable, failed.
- **Feedback stored on the run.** For each previously proven case that now
  differs: the case's situation, the playbook (parent or child) and step where it
  diverged, what differed (a call's input field, an outcome, a missing call) and
  the expected and actual values. The API returns this with the run.
- **Answers.** "Keep the old behaviour" leaves the document to be corrected and
  compiled again. "This change is intended" accepts the new behaviour for the
  named cases and saves the compile.
- **Less churn.** The compile request gives the authoring agent the previous
  artifact, and tells it to keep the exact literal values of every step the
  document did not change. (My call. Three compiles on 2026-12-12 stopped on
  wording the agent was free to choose.)

### 6. Supervisors

- A compile that does not save notifies the supervisor that owns the playbook:
  the project's supervisor for a project-scope playbook, the global supervisor
  for a server-scope one.
- Supervisors may do everything the owner can to a playbook they own: edit,
  compile, answer either way, restore a version, add and delete. Owner: "We
  shouldn't restrict their capabilities on editing playbooks."
- `global.playbooks.supervisor_fix_attempts` (default 3) limits how many compiles
  in a row a supervisor starts for one playbook without one being saved. After
  that it escalates the usual way (project, global, owner).
- Every compile and edit records who made it, shown in the versions list.

### 7. Agents running playbooks

- A task's agent gets `playbook.run.start` for its own project: it may start any
  playbook that project can use (server scope or its own), at an entry the
  playbook offers for a manual start. The project is always the agent's own. The
  run records the task that started it.
- New command `playbook.run.wait`: given a run ID and a time limit, it returns
  when the run ends, with the outcome and the run's result. `playbook run show`
  is granted too.
- A playbook with no manual entry refuses the start with a message that says so.
- A run acts with the playbook's abilities, not the agent's. The owner accepted
  this with "agents may run anything in their project".
- `global.playbooks.max_run_depth` (default 3) limits nesting: a task started by
  a run whose agent starts a run, and so on. Past the limit the start is refused.

### 8. Playbooks tab

```
Playbooks                                    [ + Add playbook ]
┌─ Library ──────────────┐ ┌─ delivery ─────────────── [Delete] ─┐
│ Server                 │ │ Workflow | Description | Compile |  │
│ ▾ delivery   ● needs…  │ │ Versions                            │
│     judging  ✕ 4 cases │ ├─────────────────────────────────────┤
│     publishing ✓       │ │                                     │
│     landing    ✓       │ │   (the selected node's own          │
│ ▸ routing      ✓       │ │    compiled workflow graph)         │
│ aq-server              │ │                                     │
│ ▸ delivery-strict ✓    │ │                                     │
└────────────────────────┘ └─────────────────────────────────────┘
```

- **Left column: a tree.** Parents with their children nested, expandable, with
  keyboard support as a tree. Each node shows a status: compiled, compiling,
  edited and not compiled, needs an answer, failed.
- **Scope.** With one project selected the tree shows that project's playbooks
  and, under a separate heading, the server-scope ones it can use. With all
  projects selected it shows the server group and one group per project.
- **Add playbook** asks for a name, a scope (preset to the selected project) and
  a purpose, then opens the Description tab. It asks for nothing about what the
  playbook may do.
- **Delete** asks for confirmation. The server refuses while any project or
  default is assigned to the playbook, and the message lists where.
- **Workflow tab.** The selected node's own graph. Selecting a child shows only
  the child.
- **Following a call.** Double-clicking a "call playbook" step, or pressing
  "Open called playbook" in its inspector, switches to the called playbook: the
  tree selection moves to it and its graph loads. This works for a child and for
  any other playbook the step names. The inspector of a call step also shows
  what it passes in and which of the called playbook's outcomes each exit
  follows.
- **Following back.** After following a call, a trail above the graph shows the
  path taken, for example `delivery › step "Publish" › publish`. Each part is a
  link; the step link returns to the calling playbook with that call step
  selected and in view. The browser's Back button does the same, because each
  hop is a URL. A playbook opened directly lists "Called by" in its header, with
  the same links, so the way out exists even without a trail.
- **Description tab.** The Markdown, read by default, with Edit. Finishing an
  edit asks whether to compile (section 5). Children show the parent's section
  read-only with a link to the parent.
- **Compile tab.** The latest compile's outcome, and the feedback of section 5
  per case, with the two answers and "Compile again".
- **Versions tab.** Every saved compile, newest first: when, by whom, the
  description at that time and its workflow, and "Restore this version". The
  "Other versions" expander in the list is removed.
- **Run history** stays as the tab's second view, as today.
- The routing editor in Settings is removed; its content is the `routing`
  playbook in this tab.

### 9. Loading a playbook

Measured on the live server, 2026-12-12, for the active delivery playbook:

- **Failure.** Selecting a playbook asks the server for it pinned to the exact
  catalog version the list was loaded at. The server answers 409
  (`playbook_identity_conflict`) whenever the catalog has changed since: after
  any server restart or deploy, and after any saved compile. The tab never
  reloads the list by itself and does not retry, so every selection fails with
  "couldn't load current definition" until the page is reloaded.
- **Slowness.** The graph request returns 170 KB in 0.57 s and is rebuilt on
  every request. 133 KB of it is the description Markdown. The browser then lays
  out 104 steps and renders that Markdown before anything shows. The routing
  playbook (10 KB, 0.05 s) opens at once.
- With a project selected, every read answers 404 today, because the engine has
  one home project. Section 3 removes that.

Changes:

- On a 409 the tab reloads the list once and repeats the selection without
  showing an error. An error is shown only if that also fails.
- The tree and a node's workflow are read by playbook ID, not pinned to a list
  version. Only actions that change something (compile, restore, delete) state
  the version they expect.
- The graph response carries no description. The Description tab loads it when
  opened.
- The server keeps the built graph per artifact digest. An artifact never
  changes, so the entry is valid until the artifact is dropped.
- Parent and child graphs load per node, so no request carries more than one
  workflow. With delivery split into a parent and six children this alone brings
  each graph to a fraction of today's 104 steps.

### 10. A step explains itself

Owner, 2026-12-12: "I want questions like these to be obvious by clicking through
the compiled playbook and reading about the nodes", about a join step that says
only "Waits for results from earlier work before the workflow continues".

How the engine works, which the tab must make readable:

- A run is one saved record: the step it is on, a set of named values, and at
  most one pending operation. After every step the engine saves the whole record
  to its own database tables. Storing a result means adding a named value to
  that record. This is part of the playbook engine, not of AQ.
- A command that cannot answer at once answers "accepted" and leaves a handle to
  its operation in a named value. A join step names such values as its members,
  waits until each operation has answered, and matches the answers against the
  outcomes it accepts. It stores the answers under its own name.
- An answer stays recorded, so a second join on the same member answers at once.
  The compiler writes one join per possible outcome, chained by "no match". The
  chain is how a playbook branches on an answer that arrives later.

Today the server sends each step's kind, edges and a few ready-made phrases. It
withholds members, value names and references. The dashboard adds one fixed
slogan per kind and puts the rest behind a collapsed "Details".

Changes:

- **Nothing is collapsed.** A selected step shows all of its details.
- **Complete, as a requirement.** Owner: "we need to make sure it's possible to
  infer exactly what a node does in all cases." Every field of a compiled step
  is shown, for every step kind, with nothing withheld or summarised away. The
  test: from the inspector alone a reader can write the step's compiled form
  back out. The server's tests check this for each kind against the artifact,
  and a field the inspector does not render fails the build.
- **Expressions are shown in full**, as a readable formula with every literal
  value, wherever one appears: a decision's condition, a command's inputs, a
  for-each's list, a return's output. Each name in a formula links to the step
  that wrote it, or says it comes from the run's input. Known IDs are shown with
  their names beside them (a project ID with the project's name).
- **A decision** shows its whole condition and its three exits: true, false, and
  "unknown", which is taken when a value the condition reads is missing.
- **The compiled step itself** is shown last, as the exact JSON from the
  artifact, for anyone who wants the ground truth.
- **Structured detail per step from the server**, in place of phrases: for each
  member, the value it reads, the step that wrote that value and the command
  behind it; the value the step writes and its shape; every step that reads it.
  References and value names are no longer withheld (the route is owner-only).
- **One reference page per step kind, kept in the engine's repository.**
  `aq-playbooks/docs/steps/<kind>.md` for invoke, decide, wait, call, join,
  for_each and return: what the step does, its fields, its exits, what it writes
  to the run, and a worked example. The model crate includes these files at
  build time through an exhaustive match on the step kind, so a new kind cannot
  ship without its page and the text travels with the engine version in use.
- **The same pages are published** as a site built from that folder on each
  release of aq-playbooks. The inspector shows the page's opening section in
  place, from the copy built into the server, and links "Full reference" to the
  published page for that kind and version. The dashboard works without reaching
  the site. The dashboard's own slogans are deleted.
- **Ways out.** Every edge and the error exit are always listed: when it is
  taken, and a link to where it goes.
- **Values in this run.** A table beside the graph: each named value, the step
  that writes it, the steps that read it, and its shape. Selecting a value
  highlights those steps.
- **Every compiled step is drawn.** The graph stays one node per step. Owner:
  "If that's not what is happening under the hood that's more obfuscation not
  less." A chain of joins on the same member is drawn inside one labelled
  outline, "Branching on the answer to Publish", so the reader sees that the
  steps belong together without any of them being hidden. The server marks which
  steps form such a chain; the dashboard does not guess.
- **From the document.** The compiled playbook already records the document line
  each step came from. The inspector shows that line with a link into the
  Description tab.
- **A three-line primer** above the graph states the model in the first bullet
  above.

The decision "Renumber scope" in `delivery`, which today says only that it
checks `input.project`, then reads:

```
DECISION · renumber_scope

Condition
  input.project == "a22afccc-d61a-5f77-aef8-9fd73311c68a"   (aq-server)
  input.project: the project of the event that started this run

Ways out
  true     the condition holds             -> Renumber
  false    it does not                     -> Land
  unknown  input.project is missing        -> Failed (ends the run)
  error    none set: the run stops here and waits for recovery
```

**Calls pass values in and get one outcome back; nothing is shared.** A called
playbook is a separate run with its own values. The call step builds an input
from the caller's values, the called playbook declares what it requires and what
it can end with, and the outcome picks the caller's exit while the returned value
is stored under the call step's name. A call step must show all of that. Today it
shows only "stores result as landing". The call "Land" in `delivery` then reads:

```
CALL PLAYBOOK · land · calls "land" and waits for it      [Open called playbook]

Passes in                                         land requires
  head     = observed.facts.head   (Read task)    text
  task     = input.task            (run input)    text
  result   = input.result          (run input)    text
  project  = input.project         (run input)    text
  version  = input.version         (run input)    whole number
  required = chosen by input.project:             list of text
               aq-dashboard  -> "Browser checks (Playwright + axe)",
                                "Typecheck, unit tests and build"
               aq-git        -> "correctness"
               ... 5 more projects, all listed
               any other     -> (empty list)

Gets back
  One outcome from land, and the value that comes with it:
  merged             nothing            -> Complete
  checks_failed      { names: list }    -> Return checks
  conflict           nothing            -> Conflict scope
  closed             nothing            -> Hold closed
  merge_refused      nothing            -> Hold merge refused
  not_mergeable      nothing            -> Hold not mergeable
  checks_timed_out   nothing            -> Checks timed out (ends the run)
  operation_pending  nothing            -> Operation pending (ends the run)
  superseded         nothing            -> Superseded (ends the run)
  failed, cancelled  land did not finish -> Failed (ends the run)
  error              the call could not start -> Failed (ends the run)

Writes
  landing = the value that came back (for checks_failed: { names })
  Read by: Return checks (landing.names)

How a call works
  (the opening of docs/steps/call.md)                     Full reference ->
```

- Every field passed in is listed with its full formula and the type the called
  playbook requires for it. A long list is shown whole, scrollable, never cut.
- Every outcome the called playbook declares is listed with the shape of the
  value it returns and the exit it takes. An outcome the caller has no exit for
  is shown as missing, in red.
- A called playbook's header shows the other side of the same contract: "Takes"
  (its required inputs and types) and "Ends with" (each outcome and its value),
  and "Called by" with links.

The inspector for the join in `delivery.publish` then reads:

```
JOIN · await_refused · step 2 of 3 branching on the answer to Publish

What it does
  Checks the answer to Publish (branch.publish), started by step "Publish".
  That command answered "accepted", so its real answer arrives later. If it has
  already arrived, this step does not wait.

Waits for
  p = the operation in value `publication` (written by Publish)
  A match only if the answer is: refused
  Gives up 31 min after arriving; the operation keeps running

Writes
  publish_refused = { p: { participant, outcome, output } }
  Saved with the run in the engine's database.
  Read by: Refused Joined (publish_refused.p.output.reason)

Ways out
  completed  the answer was "refused"       -> Refused Joined
  no match   the answer was something else  -> Await Conflict
  timeout    no answer in 31 min            -> Operation Pending (ends the run)
  error      the step could not run         -> Failed (ends the run)

From the document (Publishing, line 75)
  "Publishing refused with reason no_branch, or opening refused: ..."

How a join works
  (the opening of docs/steps/join.md)            Full reference ->
```

## Delivery

Behind the compile-time flag `scoped_playbooks` in aq-server and aq-dashboard
until the owner confirms the epic. Migrations cannot be flagged, so they only
add: new columns and the Markdown copied onto the two records. With the flag off
the server keeps the built-in records. The `global.documents.delivery` and
`global.documents.routing` Settings keys and their columns are gone in both
builds since 2026-12-24 (one copy of each text, on the record); the `builtin`
kind is deleted in the change that removes the flag. Only `delivery` and `routing` exist on the live server, so no other
event-driven playbook is affected. Order:

1. aq-playbooks: event and activation scope may name a project.
2. aq-server: playbook records without `builtin`, Markdown on the record, the
   migration, save without compile, the versions and feedback API.
3. aq-server: assignment Settings, project facts, scoped activations.
4. aq-server: agent grants and `playbook.run.wait`; supervisor notification.
5. aq-dashboard: the tree, the four tabs, add and delete.
   Loading fixes (section 9) and step detail (section 10) land with it; the
   engine's step-kind explanations and the server's structured detail first.
6. aq-dashboard: the Settings dropdowns; remove the routing editor.
7. Rewrite the installed delivery document without the project table, compile,
   and assign.

## Owner decisions

- Per-project assignment through Settings dropdowns, not scope overriding.
- A default pair installed with AQ and used by every project that has not chosen.
- Approach A.
- Playbooks read project facts from project Settings.
- A task runs a playbook through commands given to agents, not a task kind.
- Agents may run any playbook of their project.
- Supervisors may make any change to playbooks.
- A playbook's abilities are defined only by its description, fixed by each
  compile.
- The graph draws every compiled step; join chains are outlined, not merged.
- One reference page per step kind in aq-playbooks, published as a site and
  shown in the inspector.

## Left to the builder

- The exact form of the scope label in the engine's contracts, and how old
  activations and in-flight runs are carried over when it changes.
- Table and column changes, and the shape of the versions and feedback API.
- How a manual-start entry is declared and what inputs an agent may pass.
- The tree component (the dashboard has none today) and the Markdown editor.
- Whether "Restore this version" also restores the description text (I expect
  yes: the version is the description and its artifact together).
