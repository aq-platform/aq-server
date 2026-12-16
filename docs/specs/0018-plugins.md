# Playbook plugins

AQ server loads operator-installed extensions to the playbook catalog. An
extension registers project-scoped commands and events under its own namespace
and executes commands through the `aq.plugin/1` process protocol.

## Installation

Mount each package in `server.plugins_dir`, which defaults to
`/opt/aq/plugins`. Set `server.state_root` to the writable state volume, which
defaults to `/var/lib/aq-plugins`. Mount the package read-only and restart
AQ server to discover it.

```text
<plugins_dir>/<name>/
  plugin.toml
  contracts/registry.json
  contracts/notes.json
  bin/<exe>
<state_root>/<name>/
  tmp/
<vault>/plugins/<name>/
  bindings.toml
  <secret files>
```

The executable runs in the AQ server image. It must work with the image's
read-only root filesystem. AQ creates the writable state and temporary
directories for each loaded plugin. The vault holds operator-managed
configuration and secrets in files with mode `0600`.

```toml
name = "example"
version = "0.1.0"
protocol = "aq.plugin/1"
exe = "bin/example"
contracts = "contracts/registry.json"
notes = "contracts/notes.json"
secrets = ["plugins/example/token"]
bindings = "plugins/example/bindings.toml"
```

The package directory and `name` must agree and match
`[a-z][a-z0-9_]{1,31}`. The executable, registry and notes paths are relative
to the package. Secret paths and the optional bindings path are relative to
the vault. AQ logs refusals for invalid packages and continues startup.
The installed version is recorded in startup logs for provenance.

The registry uses the existing `aq_playbooks_model::Registry` JSON format.
The notes use the same format as the host catalog's `notes.json`. Every
command and event name begins with `ext.<name>.`. A command declares
`recovery: keyed_idempotent`, scope `project`, capability `ext.<name>`, and a
required `refused {reason: string}` outcome with open reason values. The
reason string must admit `invalid_plugin_response` and `plugin_unavailable`.
An event declares the trusted producer `ext.<name>`, project scope,
`subject_field`, `revision_field` and `correlation_fields`.

AQ keeps each namespace's immutable base profile and overlays the installed
extensions. Owners can issue a project grant carrying `ext.<name>` while the
plugin is installed. Artifacts pin the contracts they use by name and
fingerprint. Fingerprints depend on the contract and stay stable across plugin
package version changes. Artifacts that use the base catalog retain their
existing sealing behavior. Activation requires matching pinned extension
contracts. When a plugin is removed or its contracts change, the next affected
call in an in-flight run returns `refused/plugin_unavailable`.

## Invocation

AQ starts one `<exe> invoke` process per call with the plugin's state directory
as its working directory. It gives the process precisely these environment
variables.

| Variable | Value |
| --- | --- |
| `PATH` | `/usr/local/bin:/usr/bin:/bin` |
| `HOME` | Plugin state directory |
| `TMPDIR` | `<state_dir>/tmp` |
| `AQ_PLUGIN_PROTOCOL` | `aq.plugin/1` |

The process reads one JSON object from stdin.

```json
{
  "protocol": "aq.plugin/1",
  "command": "ext.example.sync",
  "input": {},
  "idempotency_key": "<stable across redispatch of this intent>",
  "project_id": "<AQ project UUID>",
  "binding": {},
  "state_dir": "/var/lib/aq-plugins/example",
  "secret_paths": {"plugins/example/token": "/vault/plugins/example/token"},
  "deadline_ms": 7500
}
```

AQ rereads `bindings.toml` on every invocation and passes the table under
`projects.<project_id>`, including nested tables, or an empty object when
the file or project table is absent. Operators can edit these bindings without
repackaging or restarting. The process receives paths to the secret files.

The child budget is half the command contract's `deadline_ms`, capped by
the remaining intent time. The request carries the actual budget. AQ
terminates the process if it reaches that budget. A nonzero exit, timeout or
unparseable stdout leaves the outcome unknown. AQ redispatches while the
intent deadline remains open, using the same idempotency key. AQ captures up
to 64 KiB of stderr and logs it with the call identity. Dispatch blocks the
namespace's engine thread for the duration of the call. Interactive command
deadlines should be 10 to 15 seconds. Set outbound timeouts inside the plugin
and return a declared retryable outcome when possible.

On success, stdout carries one JSON object of up to 1 MiB. It must include
`outcome`, `output` and `events`. Use an empty array when there are no events.

```json
{
  "outcome": "completed",
  "output": {},
  "events": [{"name": "ext.example.synced", "payload": {}}]
}
```

Schema string length limits count UTF-8 bytes. Strings bound for
`message.send` may contain newline and tab among control characters.

## Scoped playbooks after a plugin change

When the server starts, it compares each saved playbook family with the
installed plugin command and event contracts. If a contract has changed
or disappeared, the driver omits that family from automatic activation
and logs its project and source. The saved project assignment stays in
place. Other compatible families and previously admitted runs can still
make progress. A call pinned to an unavailable plugin contract receives
`plugin_unavailable`. Restore the matching plugin package and restart the
server to restore the saved assignment, or save a compatible playbook.

## Retention and replay

For a repeated idempotency key, return a byte-identical response including
all events, with no repeated side effects. Store the response before writing
stdout. Document recovery steps for operators if plugin state can advance
ahead of AQ.

AQ validates the entire response. The event contract names the payload fields
used for the subject string, nonnegative integer revision and string
correlation values. Use a dotted path such as `subject.id` for a nested property. Each retained event envelope is bounded to 64 KiB. AQ derives
`event_id` as `sha256:<hex>` over the canonical UTF-8 JSON array containing
the intent ID and the zero-based event index. The
producer is `ext.<name>` for every version of the package. Plugins can only
produce events declared in their own extension.

AQ commits the command result and all validated events in the same
transaction. Events go through the existing trigger matcher and use the
contract's retention. An invalid outcome, output or event causes AQ to retain
`refused {reason: "invalid_plugin_response"}` and discard the entire event
list. AQ queues at most one notification to the owner per plugin per UTC day
using identity `plugin:<name>:invalid:<UTC date>`. A plugin that was refused
at startup is unavailable.

## Trust model

Plugins are trusted code that an operator installs. They run as the aq-server uid and can technically read anything aq-server can, including the vault. Clearing the environment prevents accidental leaks, not deliberate ones. Untrusted plugins need a future transport, such as a sidecar or a separate uid; this protocol allows that without changing the messages.

## Dashboard part

A trusted package may also ship a plain ES module. Add this to `plugin.toml`:

```toml
[dashboard]
entry = "dashboard/index.js"
host_api = 1
commands = ["ext.example.lookup"]
```

`entry` must be inside `dashboard/`. Every listed command must belong to this
package's server registry. Server fields `exe`, `contracts` and `notes` must
be all present or all absent; a dashboard-only package uses `commands = []`.
A missing entry drops only the dashboard part. A refused server catalog overlay
clears callable commands but can leave the UI available. Discovery and overlay
happen once at startup. Mount the package directory under `server.plugins_dir`
(default `/opt/aq/plugins`) and restart AQ to install or update it. Do not install
the acceptance fixture on a live host.

The module exports `register(host)`. Use `host.react` and `host.ui`; do not bundle
or import another React. Host API 1 offers `slots.workAction`, `slots.page`,
`commands.call`, `request` and `navigate`. A Work action receives the current
project and `close()`. A page receives the project and its route `subpath` and
must render deep links without relying on dialog state. Plugin navigation is
relative to its own namespace: `{to:"plugin", path:"lookup/AQ-23"}` reaches
`<base>/plugins/example/lookup/AQ-23`. The host supplies the current path base.
Slots, the host dialog, routing and browser containment require the paired
dashboard host implementation; the server does not execute the module.

`GET <base>/api/plugins` lists dashboard packages for signed-in people. The
example entry is `<base>/plugin-assets/example/index.js`. Assets require a
signed-in person (anonymous gets 404), reject traversal and symlinks, and use
`Cache-Control: no-cache` plus ETag. A plugin page deep link serves the dashboard
application. Unsupported host API versions must be handled by the dashboard
loader before import.

### Command wire contract

An Owner can submit the following, without a playbook `ext.example` grant:

```http
POST /api/plugins/example/commands/ext.example.lookup
Content-Type: application/json
X-AQ-Request: 1

{"project_id":"<bound project UUID>","idempotency_key":"example-lookup-1","input":{"reference":"AQ-23"}}
```

The response is HTTP 200:

```json
{"outcome":"ok","output":{"title":"Fixture AQ-23"}}
```

With a path base, use the identical body at
`/aq/team/api/plugins/example/commands/ext.example.lookup`. Discovery and module
URLs become `/aq/team/api/plugins` and
`/aq/team/plugin-assets/example/index.js`; the final page is
`/aq/team/plugins/example/lookup/AQ-23` (or `/plugins/example/lookup/AQ-23` at root).
The host module calls `commands.call("ext.example.lookup", {reference:"AQ-23"},
{projectId, idempotencyKey:"example-lookup-1"})`.

The dashboard CSRF rule applies first. `RequireOwner` then rejects Viewers with
403, before the existing human project `access()` check and plugin allowlist.
Nil projects get 400, unknown projects 404, and saved bindings for an unsupported
Graph adapter 503. An unlisted command, wrong plugin, dashboard-only package or
refused server overlay gets 404. Authorization refusals never start a child.

AQ derives `digest(("dashboard", project_id, command, idempotency_key))` using
canonical JSON and passes that key to the plugin, never the raw client key.
Resending the same project, command and key replays; changing the project or
command separates calls. AQ creates no dashboard response store. The plugin
keeps replay state. The full command, input and project reach the existing
transport; `remaining_ms` is the contract deadline, so the child receives half
that deadline. Plugin events from these calls are discarded and their count is
logged, including when output validation fails. No events are published.

| Invocation | HTTP | Exact body shape |
| --- | --- | --- |
| Valid response (including a plugin refusal) | 200 | `{"outcome":"<name>","output":{...}}` |
| Unavailable executable or bindings | 200 | `{"outcome":"refused","output":{"reason":"plugin_unavailable"}}` |
| Invalid response shape, outcome or output contract | 200 | `{"outcome":"refused","output":{"reason":"invalid_plugin_response"}}` |
| Unparseable stdout, crash, nonzero exit or deadline | 503 | `{"error":"plugin_outcome_unknown"}` |

The plugin's stdout still includes `events: []`; HTTP omits events. Output
validation is shared with playbooks. Playbooks retain their event validation,
publication and unknown-outcome recovery. On an unknown dashboard outcome, the
client may retry once with the same key.

### Disposable acceptance setup

The shared package is `crates/aq-server/tests/fixtures/plugins/example`, version
1.0.0, protocol `aq.plugin/1`. It has its own registry and notes, an executable
Python 3 child and `dashboard/index.js`. It exposes only `ext.example.lookup`,
uses no vendor, network or secrets, and stores replay responses in disposable
plugin state. Its action `lookup` is labelled “Look up reference”; its nav page
`lookup` is titled “Example lookup”. After submission it displays “Fixture
AQ-23”; “Open lookup” closes the dialog and navigates to the reference subpath.
A reload renders “Reference: AQ-23” from the URL alone.

Run the direct executable and module contract checks from the repository root:

```sh
python3 crates/aq-server/tests/fixtures/plugins/example/test_fixture.py
node crates/aq-server/tests/fixtures/plugins/example/test_module.mjs
```

The latter uses a host stub, not React, a router or a browser. It does not qualify
the paired browser scenario. The server integration tests use real discovery,
authentication, PostgreSQL and children, with a synthetic dashboard app bundle:

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
# DATABASE_URL must point only at disposable PostgreSQL 17.
cargo nextest run -p aq-server --locked --test it_dashboard -E 'test(/^dashboard_plugins::/)'
cargo nextest run -p aq-server --locked --test it_playbook -E 'test(/^playbook_plugins::/)'
cargo nextest run -p aq-playbook-host --locked --test catalog -E 'test(/^plugins::/)'
```

To reproduce against a disposable AQ listener, create temporary package/state/
vault directories, copy only `example/` beneath the package root, and configure
that listener's `server.plugins_dir`, `server.state_root` and vault to those
paths. Start/restart the disposable listener with a compatible dashboard bundle,
sign in as an Owner and select a bound project. In the browser open Work, click
“Look up reference”, submit AQ-23, check the title, click “Open lookup”, then
hard reload and check “Reference: AQ-23”. Repeat at root and `/aq/team`. Use
that listener's normal authenticated session for the sample POST, including
`X-AQ-Request: 1`. No interception or live install is needed. Stop the listener
and delete the temporary directories afterwards.

The server tests do not qualify the browser host, dialog focus, routing or
render containment. Fixture-only module checks and paired listener/browser runs
must be reported separately. This server checkout does not contain the paired
dashboard host/browser suite; those runs remain pending until it is available.
