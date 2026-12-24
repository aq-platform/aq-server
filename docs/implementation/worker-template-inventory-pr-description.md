# PR description: expose each worker boot's sandbox template inventory

Supervisors can inspect advertised templates in `dashboard.swarm` and retain
that evidence in a successful `worker.capabilities.refresh` receipt. Both add
`sandbox_template_inventory`; existing fields, including the digest-only
`sandbox_templates` array, remain unchanged. Refresh replay and
`worker.capabilities.refresh.show` return the saved body even after later reports.
Receipts recorded before this change retain their original JSON; collect new
evidence with a new refresh operation ID rather than replaying an old receipt.

New inventory fields are `boot_id`, `reported_at_ms`, `inventory_revision`,
`templates_reported`, and `templates`. Each template/harness entry includes
`boot_id`, `reported_at_ms`, `template_digest`, `harness`, `cli_version`,
`adapter_id`, and `adapter_digest`. Digests retain their source representation
(the advertisement digest is bare hex; adapter digests follow the artifact ref).
Multiple advertised harnesses produce multiple entries for a template.

The read joins the current boot's stored registration and capability snapshot.
An empty template harness list uses the node-level installed harness set, as
specified by the advertisement contract. Adapter fields come from an existing
capability snapshot with the same boot, harness name and CLI version. These are
the adapter Definitions resolved from the worker's reported qualifications;
they are not an independent binary probe. If several matching entries disagree
on the adapter, its fields remain unreported rather than choosing a Definition. No enrolment, placement, routing,
template build/publish or worker wire protocol changes are involved.

Unreported string fields explicitly contain `"unreported"`. Workers do not send
adapter fields in template advertisements; without a matching same-boot
capability entry these remain unreported. Unknown boot, report time and revision
are explicit JSON nulls. `templates_reported: true` with `templates: []` means
no advertised templates; false means the worker has not reported a template
list for that boot. `reported_at_ms` is the capability snapshot's server-side
observation time, not the dashboard read time or a new probe of the template.
It remains unchanged when reports lapse. A registration without a matching
snapshot has a null report time, and snapshots/registrations from other boots
never supply new inventory fields.

Example additive node fragment (the same inventory object is included at the
top level of a successful refresh response):

```json
{
  "sandbox_templates": ["sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
  "sandbox_template_inventory": {
    "boot_id": "11111111-1111-4111-8111-111111111111",
    "reported_at_ms": 1798092000000,
    "inventory_revision": 188527,
    "templates_reported": true,
    "templates": [
      {
        "boot_id": "11111111-1111-4111-8111-111111111111",
        "reported_at_ms": 1798092000000,
        "template_digest": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "harness": "opencode",
        "cli_version": "1.0.0",
        "adapter_id": "unreported",
        "adapter_digest": "unreported"
      }
    ]
  }
}
```

A successful refresh also retains its existing top-level `boot_id`,
`previous_inventory_revision` and `inventory_revision`. The new inventory body
and its revision are read in one SQL statement and saved in the audit receipt.

Verification covers template/harness pairs, exact adapter matching, fallback to
the node harness set, unreported fields, empty and missing inventories, boot
fencing, the existing digest array, and durable refresh replay/show. The dashboard
schema is regenerated from the Rust contract. Hosted CI and publication remain
AQ delivery steps.
