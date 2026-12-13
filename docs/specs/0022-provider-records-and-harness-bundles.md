# 0022: Provider records and harness bundles

Date: 2026-12-11. Draft for owner review. Spans aq-server, aq-worker and aq-dashboard.

## Intent

Owner, 2026-12-11: "Can we unify the code so that when you add providers it can
automatically update worker templates?" and, on image size: "I don't mind if the
harnesses are baked into the worker and shared with everyone as long as it doesn't
balloon the worker image."

Adding a provider should be one owner action in Settings. Today it is nine steps
across three places, four of them hand edits to the server's startup config that
force a restart, and one a sandbox image rebuild that drains every node. On
2026-12-11 an Antigravity rollout stopped because the script that rewrites that
config no longer parses it and nothing generates the Antigravity entries.

## How it works today

1. **Settings › Providers** (`global.providers`) only masks providers in or out of
   selection. It creates nothing.
2. **Startup config** holds `[[intelligence.credentials]]`,
   `[[intelligence.qualified_harnesses]]`, the `[templates]` allowlist and the
   content-addressed `[[profiled_execution.definition_bodies]]`. It is read once;
   changing it needs higher revisions and a restart. Logins are imported with
   `aq-server import-login` on the server host.
3. **Sandbox image.** Every agent CLI is baked into one 554 MB (compressed) layer:
   Claude 323 MB, Codex 305 MB, Antigravity 305 MB, OpenCode 178 MB, Gemini 96 MB
   and Node 193 MB on disk. A node advertises a CLI only if its template image
   contains it and its `native.json` opts in. A version bump of one CLI re-ships
   all of them and restarts each node.
4. **Harness facts live in four places:** `packaging/sandbox/pins.json` (worker),
   `aq-selection::harness_catalog` (server; OpenCode and Antigravity only),
   `aq-admission::DOCKER_LOCAL_PROFILES` (server; no Antigravity row) and
   `aq-profiles::roles` (names, provider pairing).

## Goals

- One owner action adds a provider: no config file edit, no server restart, no
  image build, no node drain.
- A node holds only the CLIs its enabled providers need, and fetches one CLI when
  one changes.
- The sandbox image contains the OS, AQ tools and project tooling only.
- One harness catalog, checked into the repo, that server and worker both read.
- A provider can be limited to chosen machines.

## Non-goals

- Project tooling recipes and choosing an environment per project or task. That is
  spec 0017 (draft, PR #203).
- A docker-local executor for Gemini.
- The OpenCode Ollama launch itself (aq-worker task 385a723e). This spec only makes
  sure a provider record can describe it.
- Routing policy. Which model runs which task stays in profiles and playbooks.

## Anti-goals

- A build machine becoming part of adding a provider.
- A second copy of any login. The owner's personal logins stay one shared source
  per provider (worker-login-delivery.md).
- Hand-written content-addressed definitions anywhere in the new path.

## Approaches considered

- **A. Keep one image, automate the rebuild.** Settings triggers a template build
  and a rolling node update. Smallest change, but every user carries every CLI,
  each change drains nodes, and a build node is required. Rejected: it automates
  the thing the owner wants gone.
- **B. Per-CLI bundles fetched by nodes, provider records in the database.**
  Chosen by the owner on 2026-12-11.
- **C. One image layer per CLI, image assembled per node.** Smaller downloads than
  A, but still an image assembly and a drain per change. Rejected for the same
  reason as A.

## Design

### 1. Harness catalog

One data file, `harness-catalog.json`, in a new crate `aq-harness-catalog` in
aq-worker, vendored into aq-server the way `aq-admission` is. Per harness:

- name, exact CLI version, bundle source (URL, archive sha256, member, binary
  sha256, installed size), and any runtime it needs (none of the four executor
  harnesses need Node);
- adapter id, result profile, recipe id and recipe digest;
- routes: (provider, credential kind) → transport, including the credential-free
  local endpoint used by OpenCode with Ollama;
- model constraints (Antigravity's fixed list), reasoning levels, and the
  capabilities it requires (container confinement);
- the observation source and parser reference for each (provider, harness), so
  accounting sources are generated with the provider and never hand-written.

It replaces the four places listed above. A unit test in each repo fails when a
compiled recipe digest and the catalog disagree. A CLI version change is a catalog
change released with the worker, as it is today.

### 2. Provider records on the server

Credentials and harness entries move from startup config to database records,
written through commands.

- `provider.add` creates a provider record, one per account, so a provider may
  have several (two Claude subscriptions are two records, as two credentials are
  today): provider id, credential kind, account and endpoint reference, machine scope (`all` or a list of machines), optional
  shared source file on the server host, and for a local endpoint its host and
  port per machine. `provider.remove` disables it; running attempts keep their
  frozen view, as membership does today.
- `provider.login.import` uploads a login file as the newest stored version. It is
  the API form of `aq-server import-login` and applies the same format checks.
  The 60-second source adoption and worker write-back keep working unchanged.
- The server **generates** the composite adapter definition and the harness
  qualification for every (enabled harness, environment, runtime) from the catalog,
  and stores them with a deterministic version. This extends what spec 0017's
  `environments::harnesses` already derives in memory. Identity rules are
  unchanged: changed content always gets a new version.
- The registry digest is computed from the records, so a change takes effect at
  the next admission fence without a restart.
- Settings › Providers membership and the record become one thing: a provider is
  in the pool when at least one of its records is enabled.
- Accounting sources for a record's (provider, harness) pairs are generated from
  the catalog with it. Rate cards move to a Settings unit.
- This does not depend on spec 0017. It works with `project_environments` off;
  the generator is shared code that 0017's in-memory derivation switches to when
  that spec merges. The `[templates]` allowlist stays in config until 0017 owns it.
- Every limit involved (number of providers, login size, bundle size, fetch
  timeout) is a Setting.

**Cutover.** One release imports the existing config sections into records at
start and from then on refuses those sections in the config, with an error that
names them. The deploy script removes them before that release starts. No second
code path is kept. Existing definition bodies are imported byte for byte under
their current ids and versions, so running attempts, profiles and qualifications
keep resolving; generated definitions are used only for what is added or changed
afterwards.

### 3. Harness bundles on the node

- The control response gains the node's desired harness set: name, version and
  bundle digest, derived from the providers enabled for that machine. Older
  workers negotiate the previous schema and keep working from the image.
- The server sends no download location. The worker fetches only a bundle its own
  compiled catalog lists at that exact version and digest. When the two catalogs
  disagree the node installs nothing and reports a waiting reason naming the CLI
  and both versions, so a CLI version change still ships as a worker release
  followed by the server's vendored update.
- The worker downloads each missing bundle from the catalog's pinned source,
  verifies archive and binary digests, and installs it atomically under its state
  directory (`packaging/worker/install-harness.py` already does this for the
  worker image). It removes a bundle no enabled provider needs once no attempt
  holds it.
- At launch the worker binds the bundle read-only into the sandbox at the path
  used today (`/opt/aq/harnesses/<name>`), as a code-owned mount like the
  checkpoint worker. The runner verifies the executable's digest inside the
  sandbox before running it. The C2 launch policy document gains this mount.
- Runner changes produce new recipe versions; the catalog carries them and the
  server pins follow from the vendored catalog.
- The node advertises harnesses from its installed bundles, per node rather than
  per template. Placement checks the node's advertised version instead of the
  template's. Templates stop carrying `harness_versions`.
- Enabling a provider therefore needs no worker restart: bundles are picked up at
  the next slot cycle, and the per-launch host profile digest covers the bundle
  digests.
- Hand-started sessions on a node launch from the same bundles. Supervisors run
  from their own image on the server host and are out of scope: that image keeps
  its baked CLI, with its version read from the catalog at build time.

### 4. Sandbox image

The runtime layer keeps AQ's own tools, git and tmux. The agent CLIs and Node
leave it, and Gemini with them: it has no executor, so nothing fetches it. The
catalog format can name a runtime a harness depends on, but that is not built
until a Node-based harness has an executor. The shared part of the image goes
from about 666 MB to about 112 MB compressed. Project tooling stays a recipe on top (spec 0017).

### 5. Dashboard

Settings › Providers becomes the one place:

```
Providers                                             [ Add provider ]
┌────────────┬──────────────┬───────────────┬──────────────────────────┐
│ Provider   │ Sign-in      │ Machines      │ CLI on machines          │
├────────────┼──────────────┼───────────────┼──────────────────────────┤
│ Anthropic  │ Valid        │ All           │ Desktop ✓  Laptop ✓      │
│ OpenAI     │ Valid        │ All           │ Desktop ✓  Laptop ✓      │
│ Google     │ Needs import │ Desktop       │ Desktop  fetching 62%    │
│ Ollama     │ Not needed   │ Desktop       │ Desktop ✓ (OpenCode)     │
└────────────┴──────────────┴───────────────┴──────────────────────────┘
```

- **Add provider** asks for the provider, which machines, and the sign-in. For a
  subscription login it shows the one command to run on the machine that holds
  the login (`aq provider login import google --file …`); for a local endpoint it
  asks for host and port.
- After adding, the page links to Intelligence to add that provider's models to
  profiles. When a harness has exactly one credential, the execution profile's
  harness-to-credential mapping is filled in automatically.
- There is no template editor. Which tooling recipe a project uses is spec 0017.

## Delivery

An epic behind a compile-time flag (`provider_records`), merged to main in slices
and removed when the owner confirms it.

1. **Catalog.** The shared crate, both repos reading it, digest tests. No
   behaviour change.
2. **Provider records.** Records, generated definitions, the commands, login
   import over the API, config cutover. From here a provider needs no config edit
   or restart; CLIs still come from the image.
3. **Bundles.** Desired set in the control response, fetch and verify, launch
   mount, new recipes, node-level advertisement and placement.
4. **Dashboard.** The Providers page above.
5. **Slim image.** Remove CLIs from the runtime layer and the template opt-in
   files, flags and runbook.

Slice 2 alone removes what blocked the Antigravity rollout.

## Owner decisions

- **Logins are signed in with the provider's CLI and transferred from there**
  (owner, 2026-12-11: "ideally we login on the CLI and then transfer the
  authentication for use in workers"). `aq provider login import` uploads the
  file the CLI wrote; the dashboard shows status and that command and never
  handles credential bytes.
- **Antigravity is the first provider added through this path** (owner,
  2026-12-11: "I'm more interested in adding Antigravity"). Slice 2 is accepted
  when Google is added with no config edit or restart.
- **Nodes download bundles from the vendor's pinned URL**, verified by digest
  (owner, 2026-12-11). No mirror through the server's install gateway; a node
  without internet access is not supported by this spec.

## Left to the builder

- Wire schema numbers and the exact shape of the control and registration fields.
- The deterministic version scheme for generated definitions.
- Table layout and migration numbers.
- How a fetch failure is reported (a waiting reason naming the machine and CLI).
