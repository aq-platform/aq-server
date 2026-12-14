# PR description: select OpenCode on node Ollama inventory

OpenCode Ollama offers require a node-reported, exact catalog route reference
and a model in that node's Ollama inventory. The manifest uses `opencode`
`1.18.35`, `model.provider = "ollama"`, the selected reported model name and
`credentials: []`. OpenCode execution profiles may omit a credential entry;
OpenAI still requires one at selection. The recipe Definition and adapter
digest are unchanged.
An Ollama-only advertisement refuses OpenAI candidates. Selection refusals
name the node, provider and model in the work view. Settings suggestions remove
cached Ollama presets and use unexpired admitted node inventories.

## Exact worker wire contract

`InventoryV2` keeps `schema_version: 1` and all existing required fields,
including the existing `qualifications` array. Add these two optional fields
at the inventory object's top level (both may be omitted; omission means empty;
`null` is not accepted):

* `template_harness_qualifications`: JSON object mapping string route keys to
  `ArtifactRef` objects with string `id`, string `version`, string `digest`.
  Maximum 16 entries; key length 1–128 bytes. Every key/reference must resolve
  exactly in the server route catalog; unknown keys, ids, versions or digests
  reject the inventory. This map does not replace harness qualifications.
* `ollama_models`: array of distinct nonempty model-name strings, maximum
  128 entries, 256 bytes per entry, no control characters. These are the models
  reported by the node's configured Ollama service. No endpoint or login
  material travels in this extension.

For the typed inventory request digest and replay identity, empty extension
fields serialize as omitted. This preserves old workers' inventory digests;
workers implementing the extension must use the same omission rule.

Example extension to an otherwise unchanged inventory:

```json
{
  "template_harness_qualifications": {
    "opencode-ollama": {
      "id": "opencode-ollama",
      "version": "1",
      "digest": "9f02f0a084d0156dd3b8d112152a38be3ec75c9d9bf0d7962c8dbb15726f0f1c"
    }
  },
  "ollama_models": ["qwen3.8:27b-96k", "qwen3.5:9b"]
}
```

The catalog digest is SHA-256 of these exact UTF-8 bytes, with no newline:

```text
{"harness":"opencode","provider":"ollama","cli_version":"1.18.35","credentials":[]}
```

The node must also list its existing owner-qualified OpenCode harness reference
in `qualifications`. The extension is copied onto its normalized OpenCode
harness entries, including derived environments. It does not itself qualify a
CLI, adapter, environment or confinement. There is no hardcoded node UUID:
only the desktop worker is configured to advertise this route. No database
migration is needed; requests and snapshots already use JSON storage.

## Selection and grants

Use an enabled Ollama provider record with credential kind `none` and a
loopback endpoint scoped to the machine running Ollama. Allow OpenCode in
the execution profile and include a model from that worker's current
inventory in the intelligence profile. New suggestions use raw Ollama tags.
An existing `ollama/<tag>` entry resolves to its literal tag when available,
then to `<tag>` if that exact tag is advertised.

The server applies provider switches, availability, placement and credential
delivery checks to the machine's local endpoint record. It seals that record
and revision in the selection and rechecks the current route and tag before
execution. OpenAI and other credentials are never used to launch this route.

Only phase-based preparation supports this route. Legacy credential-only
grants keep their published validation rules. The worker obtains a `local-endpoint`
lease with the two literal bytes `{}`. This is an empty OpenCode store.
The worker and server verify the profile, purpose, length and digest.
The lease has no login lineage and cannot write back an account. The
provider's machine binding authorizes the route. The worker owns the
loopback address and port.

## Deployment and rollback

Deploy the server and a worker with matching admission validation before
enabling OpenCode for the desktop. Verify the worker reports the exact
OpenCode qualification, route and available model tags. Run a controlled
task and check its retained output and selected provider, model and node.
Disable the provider for new placements and let active attempts finish
before reverting the worker or server. The registry keeps its previous
digest for unchanged endpoint records.
