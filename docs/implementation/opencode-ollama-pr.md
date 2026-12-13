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

## Already on main / deliberately reused

The supplied tree already pins OpenCode 1.18.35, validates adapter/confinement
and advertised template version, maps OpenAI subscription and Responses proxy routes, and
refuses Ollama for OpenCode ChatGPT login material. Those checks are reused.
This change adds credentialless selection and empty offer credentials; material
issuance also explicitly refuses every OpenCode Ollama selection.
The retry sandbox has neither Git history nor the optional `/aq/main` copy,
so current-main provenance cannot be independently confirmed here. Retained
implementation and regression coverage are reused rather than reimplemented.

## Validation and release coordination

Regression tests cover exact catalog resolution, old-shape inventory decoding,
node route/model selection, OpenAI exclusion, empty manifest credential
references, settings suggestions and work-view refusal text. Server inventory
tests cover old-shape recording and unknown-reference rejection.
Admission tests also verify independently optional extension fields and reject
nulls, wrong container types, empty/control-containing or oversized model names,
and excessive model counts.
Selection also rejects altered route keys, ids, versions and digests directly,
and keeps Ollama credentials empty with either OpenAI credential kind configured.
The material regression retains OpenAI API-key write-back rejection and checks
that switching an otherwise valid OpenAI selection to Ollama refuses lease
issuance with either an API-key or subscription-login credential configured.
It no longer tries to create an Ollama lease as a prerequisite for write-back.

Relay this exact wire contract to aq-worker task
385a723e-e279-438d-aef2-278f2cd12f61 before deploying its advertisement change.
The server ships first; only desktop node
863c386e-d38b-49a7-88c1-42bee4d9e4dc should configure the Ollama endpoint.
Worker configuration and deployment are outside this change. The existing
server preparation/grant protocol still requires material; end-to-end
credentialless launch is not established by these offer-selection changes.
